//! 2.6.4 `server/test/session-asset.test.ts` (#69730, `session_asset`): `experimental.session.asset` lists the images,
//! videos, audio files and documents a session shows, by type, source, message and page, before a staged revert; the
//! index follows a listed session's events (a committed revert, a move); path attachments, `file://` URLs, legacy
//! notices, code blocks and a missing directory; documents; and an environment that can't be checked. The flag comes
//! from the server's base configuration.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::{Value, json};
use sha2::Digest;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const GIF: &str = "R0lGODlhAQABAIAAAP///wAAACH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==";
const FENCE: &str = "```";

fn sha(base64: &str) -> String {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(base64).unwrap();
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(&bytes)))
}

fn size(base64: &str) -> usize {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(base64).unwrap().len()
}

fn b64(text: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(text)
}

/// `pathToFileURL(path).href`.
fn file_url(path: &Path) -> String {
    url::Url::from_file_path(path).unwrap().to_string()
}

fn s(path: &Path) -> String {
    path.display().to_string()
}

/// A harness whose base configuration sets `experimental` (`session_asset` on, `media_blob` as given).
fn serve(media_blob: bool) -> Harness {
    let h = harness();
    std::fs::write(
        h.app.global.config.join("opencode.json"),
        json!({ "experimental": { "session_asset": true, "media_blob": media_blob } }).to_string(),
    )
    .unwrap();
    // Media blobs need a blob folder, which an in-memory database lacks.
    h.app.db.set_blob_dir(&h.app.global.data);
    h
}

fn root(h: &Harness) -> PathBuf {
    h.cwd.parent().unwrap().to_path_buf()
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Imports `messages` as a new session at `directory` (made from a template session there), returning its ID.
async fn import(h: &Harness, directory: &Path, messages: Value) -> String {
    let r = h.post("/api/session", json!({ "title": "Media", "location": { "directory": s(directory) } })).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let mut info = r.json()["data"].clone();
    let id = oc_schema::id::session();
    info["id"] = json!(id);
    let r = h
        .post("/api/experimental/session/import", json!({ "info": info, "location": { "directory": s(directory) }, "messages": messages }))
        .await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    id
}

async fn assets(h: &Harness, session: &str, query: &str) -> Value {
    let r = h.get(&format!("/api/experimental/session/{session}/asset{query}")).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    r.json()
}

fn ids(list: &Value) -> Vec<String> {
    list["data"].as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap().to_string()).collect()
}

fn assistant(id: &str, content: Value) -> Value {
    json!({
        "id": id, "type": "assistant", "agent": "build", "model": { "providerID": "test", "id": "test" },
        "content": content, "finish": "stop", "time": { "created": 110, "completed": 120 }
    })
}

fn tool(id: &str, name: &str, input: Value, content: Value) -> Value {
    json!({
        "type": "tool", "id": id, "name": name, "executed": true,
        "state": { "status": "completed", "input": input, "content": content },
        "time": { "created": 110, "ran": 111, "completed": 112 }
    })
}

#[tokio::test]
async fn indexes_a_sessions_media_and_lists_it_by_type_source_message_and_page_before_a_staged_revert() {
    let h = serve(true);
    let root = root(&h);
    let directory = root.join("project");
    let generated = root.join("generated").join("cat.png");
    let at = |parts: &[&str]| parts.iter().fold(directory.clone(), |path, part| path.join(part));
    write(&at(&["clip.mp4"]), "video");
    write(&at(&["out", "still.png"]), "image");
    write(&at(&["out", "render.png"]), "image");
    write(&at(&["out", "extra.wav"]), "audio");
    write(&generated, "image");
    let inline = json!({ "type": "inline" });
    let messages = json!([
        {
            "id": "msg_a", "type": "user", "text": "Look",
            "files": [
                { "data": PNG, "mime": "image/png", "source": inline, "name": "shot.png" },
                // The same bytes again show once.
                { "data": PNG, "mime": "image/png", "source": inline, "name": "copy.png" },
                { "data": GIF, "mime": "video/mp4", "source": inline, "name": "demo.mp4" },
                { "data": GIF, "mime": "text/plain", "source": inline, "name": "notes.txt" },
                // Read from a file that is still there: keyed by it, as the reply naming it below.
                { "data": GIF, "mime": "image/gif", "source": { "type": "uri", "uri": file_url(&at(&["out", "still.png"])) } }
            ],
            "time": { "created": 100 }
        },
        assistant("msg_b", json!([
            tool("call_read", "read", json!({}), json!([
                { "type": "text", "text": "Read it" },
                { "type": "file", "uri": format!("data:image/gif;base64,{GIF}"), "mime": "image/gif" }
            ])),
            tool("call_write", "write", json!({ "path": "out/render.png", "content": "" }), json!([{ "type": "text", "text": "Wrote it" }])),
            // Rooted at the project, with the project's folder repeated, missing, and a mention of a mention.
            { "type": "text", "text": "Rendered `clip.mp4` and `/out/still.png` (also `project/out/still.png`), not missing.mp4 or @shot.png." },
            // Each text part counts its own mentions, and a folder one names applies to bare names in the next.
            { "type": "text", "text": format!("Again: clip.mp4, in `{}{}`", s(&at(&["out"])), std::path::MAIN_SEPARATOR) },
            { "type": "text", "text": "Then `extra.wav`" }
        ])),
        {
            "id": "msg_c", "type": "synthetic", "text": format!("Image request finished. Saved image: {} (test/image).", s(&generated)),
            "metadata": { "source": "generate_image", "state": "completed" }, "time": { "created": 100 }
        },
        {
            "id": "msg_d", "type": "assistant", "agent": "build", "model": { "providerID": "test", "id": "test" },
            // Not finished, so what it names isn't read yet.
            "content": [{ "type": "text", "text": "Rendering `clip.mp4`" }], "time": { "created": 130 }
        },
        {
            "id": "msg_e", "type": "user", "text": "Later",
            // Its file is gone, so its bytes key it.
            "files": [{ "data": GIF, "mime": "image/gif", "source": { "type": "uri", "uri": file_url(&directory.join("gone.gif")) } }],
            "time": { "created": 100 }
        }
    ]);
    let sid = import(&h, &directory, messages).await;
    let all = assets(&h, &sid, "").await;
    let again = assets(&h, &sid, "").await;
    let distinct = assets(&h, &sid, "?distinct=true").await;
    let videos = assets(&h, &sid, "?type=video").await;
    let replies = assets(&h, &sid, "?source=reply&messageID=msg_b").await;
    let first = assets(&h, &sid, "?limit=3").await;
    let second = assets(&h, &sid, &format!("?limit=3&cursor={}", first["cursor"]["next"].as_str().unwrap())).await;
    let newest = assets(&h, &sid, "?order=desc&limit=5").await;
    let older = assets(&h, &sid, &format!("?order=desc&limit=5&cursor={}", newest["cursor"]["next"].as_str().unwrap())).await;
    let visual = assets(&h, &sid, "?type=image&type=video&distinct=true&counts=true").await;
    h.app.db.with(|c| c.execute("UPDATE session_v2 SET revert = ? WHERE id = ?", ["{\"messageID\":\"msg_c\"}", &sid])).unwrap();
    let reverted = assets(&h, &sid, "").await;
    let missing = h.get(&format!("/api/experimental/session/{}/asset", oc_schema::id::session())).await;

    let summary = |list: &Value| -> Vec<Vec<String>> {
        list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                let shown = a["path"].as_str().map(str::to_string).unwrap_or_else(|| a["blobID"].as_str().unwrap_or("").chars().take(5).collect());
                ["id", "source", "type", "key"].iter().map(|k| a[k].as_str().unwrap().to_string()).chain([shown]).collect()
            })
            .collect()
    };
    let file = |parts: &[&str]| format!("file:local:{}", s(&at(parts)));
    let row = |id: &str, source: &str, kind: &str, key: String, shown: String| vec![id.into(), source.into(), kind.into(), key, shown];
    assert_eq!(
        summary(&all),
        vec![
            row("msg_a:file:0", "user", "image", sha(PNG), "blob_".into()),
            row("msg_a:file:2", "user", "video", sha(GIF), "blob_".into()),
            row("msg_a:file:4", "user", "image", file(&["out", "still.png"]), s(&at(&["out", "still.png"]))),
            row("msg_b:tool:call_read:1", "tool", "image", sha(GIF), "blob_".into()),
            row("msg_b:written:call_write", "written", "image", file(&["out", "render.png"]), s(&at(&["out", "render.png"]))),
            row("msg_b:text:0:0", "reply", "video", file(&["clip.mp4"]), s(&at(&["clip.mp4"]))),
            row("msg_b:text:0:1", "reply", "image", file(&["out", "still.png"]), s(&at(&["out", "still.png"]))),
            row("msg_b:text:2:0", "reply", "audio", file(&["out", "extra.wav"]), s(&at(&["out", "extra.wav"]))),
            row("msg_c:generated:0", "generated", "image", format!("file:local:{}", s(&generated)), s(&generated)),
            row("msg_e:file:0", "user", "image", sha(GIF), "blob_".into()),
        ]
    );
    assert_eq!(all["cursor"], json!({}));
    // Keyed by its file, it keeps the bytes it was sent with.
    let still = all["data"].as_array().unwrap().iter().find(|a| a["id"] == "msg_a:file:4").unwrap();
    assert_eq!(still["environmentID"], "local");
    assert!(still["blobID"].as_str().unwrap().starts_with("blob_"));
    assert_eq!(still["bytes"], json!(size(GIF)));
    let clip = all["data"].as_array().unwrap().iter().find(|a| a["id"] == "msg_b:text:0:0").unwrap();
    assert_eq!(
        (&clip["sessionID"], &clip["messageID"], &clip["mime"], &clip["name"], &clip["bytes"]),
        (&json!(sid), &json!("msg_b"), &json!("video/mp4"), &json!("clip.mp4"), &json!(5))
    );
    // A row's time is its message's, not when it was indexed.
    assert_eq!(clip["time"]["created"], 110);
    // Indexing again changes nothing.
    assert_eq!(again["data"], all["data"]);
    assert_eq!(
        ids(&distinct),
        ["msg_a:file:0", "msg_a:file:2", "msg_a:file:4", "msg_b:written:call_write", "msg_b:text:0:0", "msg_b:text:2:0", "msg_c:generated:0"]
    );
    assert_eq!(ids(&videos), ["msg_a:file:2", "msg_b:text:0:0"]);
    assert_eq!(ids(&replies), ["msg_b:text:0:0", "msg_b:text:0:1", "msg_b:text:2:0"]);
    let paged: Vec<Value> = first["data"].as_array().unwrap().iter().chain(second["data"].as_array().unwrap()).cloned().collect();
    assert_eq!(paged, all["data"].as_array().unwrap()[..6]);
    assert!(second["cursor"]["next"].is_string());
    // Newest first, paged by keyset, and every page together is the whole list reversed.
    let mut reversed = all["data"].as_array().unwrap().clone();
    reversed.reverse();
    let paged: Vec<Value> = newest["data"].as_array().unwrap().iter().chain(older["data"].as_array().unwrap()).cloned().collect();
    assert_eq!(paged, reversed);
    assert_eq!(older["cursor"], json!({}));
    assert!(!visual["data"].as_array().unwrap().iter().any(|a| a["type"] == "audio"));
    assert_eq!(visual["counts"], json!({ "image": 4, "video": 2, "audio": 1, "document": 0 }));
    let messages: Vec<&str> = reverted["data"].as_array().unwrap().iter().map(|a| a["messageID"].as_str().unwrap()).collect();
    assert_eq!(messages, ["msg_a", "msg_a", "msg_a", "msg_b", "msg_b", "msg_b", "msg_b", "msg_b"]);
    assert_eq!(missing.status, 404);
    assert_eq!(missing.json()["_tag"], "SessionNotFoundError");
}

/// Waits for the asset event `kind` and returns its asset's ID.
async fn next_asset_event(events: &mut tokio::sync::broadcast::Receiver<oc_core::bus::Event>, kind: &str) -> String {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = events.recv().await.unwrap();
            if !event.kind.starts_with("session.asset.") {
                continue;
            }
            assert_eq!(event.kind, kind, "{:?}", event.data);
            let id = if kind == "session.asset.removed" { &event.data["assetID"] } else { &event.data["asset"]["id"] };
            return id.as_str().unwrap().to_string();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kind}"))
}

#[tokio::test]
async fn keeps_a_listed_sessions_assets_current_with_events() {
    let h = serve(false);
    let root = root(&h);
    let directory = root.join("project");
    let elsewhere = root.join("elsewhere");
    std::fs::create_dir_all(&directory).unwrap();
    // Only the folder the session moves to has the file its reply names.
    write(&elsewhere.join("clip.mp4"), "video");
    let inline = json!({ "type": "inline" });
    let sid = import(
        &h,
        &directory,
        json!([
            { "id": "msg_a", "type": "user", "text": "Look", "files": [{ "data": PNG, "mime": "image/png", "source": inline }], "time": { "created": 100 } },
            assistant("msg_b", json!([{ "type": "text", "text": "Rendered `clip.mp4`" }])),
            { "id": "msg_c", "type": "user", "text": "One more", "files": [{ "data": GIF, "mime": "image/gif", "source": inline }], "time": { "created": 130 } }
        ]),
    )
    .await;
    let before = assets(&h, &sid, "").await;
    let mut events = h.app.bus.subscribe();
    let r = h.post(&format!("/api/session/{sid}/revert/stage"), json!({ "messageID": "msg_c", "files": false })).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let r = h.post(&format!("/api/session/{sid}/revert/commit"), json!({})).await;
    assert_eq!(r.status, 204, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(next_asset_event(&mut events, "session.asset.removed").await, "msg_c:file:0");
    let after = assets(&h, &sid, "").await;
    let r = h.post(&format!("/api/session/{sid}/move"), json!({ "directory": s(&elsewhere) })).await;
    assert!(r.status.is_success(), "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(next_asset_event(&mut events, "session.asset.added").await, "msg_b:text:0:0");
    let moved = assets(&h, &sid, "").await;

    assert_eq!(ids(&before), ["msg_a:file:0", "msg_c:file:0"]);
    assert_eq!(ids(&after), ["msg_a:file:0"]);
    let shown: Vec<String> = moved["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["path"].as_str().or(a["id"].as_str()).unwrap().to_string())
        .collect();
    assert_eq!(shown, ["msg_a:file:0".to_string(), s(&elsewhere.join("clip.mp4"))]);
}

#[tokio::test]
async fn indexes_path_attachments_file_urls_and_legacy_notices_skips_code_blocks_and_survives_a_missing_directory() {
    let h = serve(false);
    let root = root(&h);
    let directory = root.join("project");
    let clip = root.join("clip.mov");
    let shot = root.join("shot-one.png");
    let legacy = root.join("old.png");
    let fenced = directory.join("fenced.png");
    let take = root.join("take.mov");
    std::fs::create_dir_all(&directory).unwrap();
    for (path, text) in [(&clip, "video"), (&shot, "image"), (&legacy, "image"), (&fenced, "image"), (&take, "video")] {
        write(path, text);
    }
    let read_shot = |id: &str| tool(id, "read", json!({ "path": s(&shot) }), json!([{ "type": "file", "uri": format!("data:image/png;base64,{PNG}"), "mime": "image/png" }]));
    let prose = [
        format!("Here it is: {}", file_url(&shot)),
        format!("Not {}.png.", "a".repeat(300)),
        format!("{FENCE}sh"),
        format!("open {}", s(&fenced)),
        FENCE.to_string(),
    ]
    .join("\n");
    let messages = json!([
        {
            "id": "msg_a", "type": "user", "text": "Cut this",
            // Desktop sends a video as a path on the server rather than inline bytes.
            "metadata": { "displayText": "Cut this", "comments": [],
                          "attachments": [{ "name": "clip.mov", "mime": "video/quicktime", "path": s(&clip) }, { "name": "broken" }] },
            "time": { "created": 100 }
        },
        {
            "id": "msg_b", "type": "synthetic", "text": format!("Image request finished. Saved image: {} (test/image).", s(&legacy)),
            "metadata": { "source": "experimental_image_generate", "state": "completed" }, "time": { "created": 100 }
        },
        assistant("msg_c", json!([
            // Read twice: one file, one key, kept current at its path.
            read_shot("call_r1"),
            read_shot("call_r2"),
            // A failed call's output is left out.
            {
                "type": "tool", "id": "call_failed", "name": "read", "executed": true,
                "state": { "status": "error", "input": { "path": s(&fenced) }, "error": { "type": "unknown", "message": "nope" },
                           "content": [{ "type": "file", "uri": format!("data:image/gif;base64,{GIF}"), "mime": "image/gif" }] },
                "time": { "created": 110, "ran": 111, "completed": 112 }
            },
            {
                "type": "text",
                // A file:// URL in prose, a name too long for the filesystem, and a file only a code block names.
                "text": prose
            }
        ])),
        {
            "id": "msg_f", "type": "user", "text": "And this",
            // A malformed first entry, and no inline files.
            "metadata": { "attachments": ["broken", { "name": "take.mov", "mime": "video/quicktime", "path": s(&take) }] },
            "time": { "created": 100 }
        }
    ]);
    let sid = import(&h, &directory, messages).await;
    let orphan = import(
        &h,
        &directory,
        json!([
            { "id": "msg_d", "type": "user", "text": "Old", "files": [{ "data": PNG, "mime": "image/png", "source": { "type": "inline" } }], "time": { "created": 100 } },
            assistant("msg_e", json!([{ "type": "text", "text": "See `clip.mov`" }]))
        ]),
    )
    .await;
    // Its directory is gone: what the database holds still lists, and the files it named don't.
    let gone = s(&root.join("gone")).replace('\\', "/");
    h.app.db.with(|c| c.execute("UPDATE session_v2 SET directory = ? WHERE id = ?", [&gone, &orphan])).unwrap();
    let edges = assets(&h, &sid, "?distinct=true").await;
    let orphaned = assets(&h, &orphan, "").await;

    let rows: Vec<(String, String, String, String, Value)> = edges["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            let t = |k: &str| a[k].as_str().unwrap().to_string();
            (t("id"), t("source"), t("type"), t("path"), a.get("text").cloned().unwrap_or(Value::Null))
        })
        .collect();
    let row = |id: &str, source: &str, kind: &str, path: &Path| (id.to_string(), source.to_string(), kind.to_string(), s(path), Value::Null);
    assert_eq!(
        rows,
        [
            row("msg_a:attachment:0", "user", "video", &clip),
            row("msg_b:generated:0", "generated", "image", &legacy),
            row("msg_c:tool:call_r1:0", "tool", "image", &shot),
            row("msg_f:attachment:1", "user", "video", &take),
        ]
    );
    let read = &edges["data"][2];
    assert_eq!((&read["key"], &read["environmentID"]), (&json!(format!("file:local:{}", s(&shot))), &json!("local")));
    let orphaned: Vec<(String, String)> = orphaned["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| (a["id"].as_str().unwrap().into(), a["key"].as_str().unwrap().into()))
        .collect();
    assert_eq!(orphaned, [("msg_d:file:0".to_string(), sha(PNG))]);
}

#[tokio::test]
async fn indexes_documents_users_attach_read_reads_write_writes_and_replies_name_and_no_text_file() {
    let h = serve(false);
    let directory = root(&h).join("project");
    let at = |parts: &[&str]| parts.iter().fold(directory.clone(), |path, part| path.join(part));
    let pdf = b64("%PDF-1.7");
    let docx = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
    for file in [
        &["spec.odt"][..],
        &["plan.docx"],
        &["paper.pdf"],
        &["out", "summary.docx"],
        &["slides.pptx"],
        &["letter.rtf"],
        &["draft.rtf"],
        &["logo.svg"],
        &["notes.md"],
        &["todo.txt"],
        &["src", "app.ts"],
        &["fake.png"],
    ] {
        write(&at(file), "bytes");
    }
    let inline = json!({ "type": "inline" });
    let attachment = |name: &str, mime: &str, path: PathBuf| json!({ "name": name, "mime": mime, "path": s(&path) });
    let messages = json!([
        {
            "id": "msg_a", "type": "user", "text": "Read these",
            "files": [
                { "data": pdf, "mime": "application/pdf", "source": inline, "name": "brief.pdf" },
                { "data": pdf, "mime": "text/markdown", "source": inline, "name": "notes.md" },
                { "data": pdf, "mime": "application/vnd.oasis.opendocument.text", "source": { "type": "uri", "uri": file_url(&at(&["spec.odt"])) } },
                { "data": PNG, "mime": "image/png", "source": inline, "name": "shot.png" },
                { "data": PNG, "mime": "text/plain", "source": inline, "name": "inline.svg" }
            ],
            "metadata": { "attachments": [
                attachment("plan.docx", docx, at(&["plan.docx"])),
                // Desktop sends text-like files by path as text/plain.
                attachment("draft.rtf", "text/plain", at(&["draft.rtf"])),
                attachment("logo.svg", "text/plain", at(&["logo.svg"])),
                attachment("notes.md", "text/plain", at(&["notes.md"])),
                attachment("todo.txt", "text/plain", at(&["todo.txt"])),
                attachment("app.ts", "text/plain", at(&["src", "app.ts"])),
                attachment("fake.png", "text/plain", at(&["fake.png"]))
            ] },
            "time": { "created": 100 }
        },
        assistant("msg_b", json!([
            tool("call_pdf", "read", json!({ "path": s(&at(&["paper.pdf"])) }), json!([
                { "type": "text", "text": "PDF read successfully" },
                { "type": "file", "uri": format!("data:application/pdf;base64,{pdf}"), "mime": "application/pdf", "name": s(&at(&["paper.pdf"])) }
            ])),
            tool("call_md", "read", json!({ "path": s(&at(&["notes.md"])) }), json!([{ "type": "text", "text": "# Notes" }])),
            // Only `read` reads the file at its path.
            tool("call_grep", "grep", json!({ "path": s(&at(&["letter.rtf"])) }), json!([{ "type": "text", "text": "Hi" }])),
            tool("call_doc", "write", json!({ "path": "out/summary.docx", "content": "" }), json!([{ "type": "text", "text": "Wrote" }])),
            tool("call_ts", "write", json!({ "path": "src/app.ts", "content": "" }), json!([{ "type": "text", "text": "Wrote" }])),
            { "type": "text", "text": "See `slides.pptx`, `notes.md`, todo.txt and `src/app.ts`." }
        ])),
        // Read as text, and named nowhere else.
        assistant("msg_c", json!([tool("call_rtf", "read", json!({ "path": s(&at(&["letter.rtf"])) }), json!([{ "type": "text", "text": "{\\rtf1 Hi}" }]))]))
    ]);
    let sid = import(&h, &directory, messages).await;
    let all = assets(&h, &sid, "").await;
    let documents = assets(&h, &sid, "?type=document&counts=true").await;

    let rows: Vec<Vec<String>> = all["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| ["id", "source", "type", "mime", "key"].iter().map(|k| a[k].as_str().unwrap().to_string()).collect())
        .collect();
    let file = |parts: &[&str]| format!("file:local:{}", s(&at(parts)));
    let row = |id: &str, source: &str, kind: &str, mime: &str, key: String| vec![id.into(), source.into(), kind.into(), mime.into(), key];
    assert_eq!(
        rows,
        vec![
            row("msg_a:file:0", "user", "document", "application/pdf", sha(&pdf)),
            row("msg_a:file:2", "user", "document", "application/vnd.oasis.opendocument.text", file(&["spec.odt"])),
            row("msg_a:file:3", "user", "image", "image/png", sha(PNG)),
            row("msg_a:attachment:0", "user", "document", docx, file(&["plan.docx"])),
            row("msg_a:attachment:1", "user", "document", "application/rtf", file(&["draft.rtf"])),
            row("msg_a:attachment:2", "user", "image", "image/svg+xml", file(&["logo.svg"])),
            row("msg_b:tool:call_pdf:1", "tool", "document", "application/pdf", file(&["paper.pdf"])),
            row("msg_b:written:call_doc", "written", "document", docx, file(&["out", "summary.docx"])),
            row(
                "msg_b:text:0:0",
                "reply",
                "document",
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                file(&["slides.pptx"])
            ),
            row("msg_c:read:call_rtf", "tool", "document", "application/rtf", file(&["letter.rtf"])),
        ]
    );
    let find = |id: &str| all["data"].as_array().unwrap().iter().find(|a| a["id"] == id).unwrap().clone();
    assert_eq!(find("msg_b:tool:call_pdf:1")["name"], "paper.pdf");
    let rtf = find("msg_c:read:call_rtf");
    assert_eq!((&rtf["callID"], &rtf["name"], &rtf["path"]), (&json!("call_rtf"), &json!("letter.rtf"), &json!(s(&at(&["letter.rtf"])))));
    let kinds: Vec<String> = all["data"].as_array().unwrap().iter().filter(|a| a["type"] == "document").map(|a| a["id"].as_str().unwrap().into()).collect();
    assert_eq!(ids(&documents), kinds);
    // Counts leave the type filter out, for every tab's badge.
    assert_eq!(documents["counts"], json!({ "image": 2, "video": 0, "audio": 0, "document": 8 }));
}

#[tokio::test]
async fn keeps_what_it_found_while_a_sessions_environment_cant_be_checked_and_shows_bytes_meanwhile() {
    let h = serve(false);
    let directory = root(&h).join("project");
    let shot = directory.join("shot.png");
    write(&shot, "image");
    let messages = |prefix: &str| {
        json!([
            { "id": format!("{prefix}_a"), "type": "user", "text": "Look",
              "files": [{ "data": PNG, "mime": "image/png", "source": { "type": "uri", "uri": file_url(&shot) } }], "time": { "created": 100 } },
            assistant(&format!("{prefix}_b"), json!([
                tool(&format!("{prefix}_read"), "read", json!({ "path": s(&shot) }),
                     json!([{ "type": "file", "uri": format!("data:image/gif;base64,{GIF}"), "mime": "image/gif" }])),
                { "type": "text", "text": "Read `shot.png`" }
            ]))
        ])
    };
    let warm = import(&h, &directory, messages("msg_w")).await;
    let cold = import(&h, &directory, messages("msg_c")).await;
    let before = assets(&h, &warm, "").await;
    // Both now live in a sandbox this server can't reach.
    h.app
        .db
        .with(|c| {
            c.execute("UPDATE session_v2 SET workspace_id = 'wrk_missing' WHERE id IN (?, ?)", [&warm, &cold])?;
            // And one of its messages is gone, as a revert committed elsewhere leaves it.
            c.execute("DELETE FROM session_part WHERE message_id = 'msg_w_b'", [])?;
            c.execute("DELETE FROM session_message WHERE id = 'msg_w_b'", [])
        })
        .unwrap();
    // A new index over the same database, as after a restart, indexes every session again.
    let restarted = oc_core::session_asset::SessionAssets::start(
        h.app.bus.clone(),
        Arc::new(oc_core::session_asset::ServerEnvironments { home: s(&h.app.global.home) }),
    );
    let list = |session: String| {
        let restarted = restarted.clone();
        async move {
            restarted
                .list(&session, &Default::default())
                .await
                .unwrap()
                .data
                .into_iter()
                .map(|row| (row.id, row.key))
                .collect::<Vec<_>>()
        }
    };
    let after_warm = list(warm.clone()).await;
    let after_cold = list(cold.clone()).await;

    let file = format!("file:local:{}", s(&shot));
    let pairs = |list: &Value| -> Vec<(String, String)> {
        list["data"].as_array().unwrap().iter().map(|a| (a["id"].as_str().unwrap().into(), a["key"].as_str().unwrap().into())).collect()
    };
    let pair = |id: &str, key: &str| (id.to_string(), key.to_string());
    assert_eq!(pairs(&before), [pair("msg_w_a:file:0", &file), pair("msg_w_b:tool:msg_w_read:0", &file)]);
    // The bytes it showed, not the file's.
    assert_eq!(before["data"][1]["bytes"], json!(size(GIF)));
    // Unchecked, what was found at a path stays rather than falling back to the bytes, unless its message is gone.
    assert_eq!(after_warm, [pair("msg_w_a:file:0", &file)]);
    // Never checked, what has bytes shows them, keyed by their hash; a mention with no bytes waits.
    assert_eq!(after_cold, [pair("msg_c_a:file:0", &sha(PNG)), pair("msg_c_b:tool:msg_c_read:0", &sha(GIF))]);
}

/// The query 2.6.4 decodes before the flag is read: `limit` is a positive integer from a string and `cursor` a
/// `<seq>.<position>` pair, each failing with its first issue (checked against the 2.6.4 binary).
#[tokio::test]
async fn decodes_the_limit_and_cursor_before_the_flag() {
    let base = format!("/api/experimental/session/{}/asset", oc_schema::id::session());
    let off = harness();
    for (query, message) in [
        ("limit=0", "Expected a value greater than 0\n  at [\"limit\"]"),
        ("limit=-1", "Expected a value greater than 0\n  at [\"limit\"]"),
        ("limit=", "Expected a value greater than 0\n  at [\"limit\"]"),
        ("limit=abc", "Expected an integer\n  at [\"limit\"]"),
        ("limit=1.5", "Expected an integer\n  at [\"limit\"]"),
        ("cursor=abc", "Expected a string matching the RegExp ^\\d+\\.\\d+$\n  at [\"cursor\"]"),
        ("cursor=1.", "Expected a string matching the RegExp ^\\d+\\.\\d+$\n  at [\"cursor\"]"),
        ("limit=0&cursor=x", "Expected a value greater than 0\n  at [\"limit\"]"),
    ] {
        let r = off.get(&format!("{base}?{query}")).await;
        assert_eq!(r.status, 400, "{query}");
        assert_eq!(r.json(), json!({ "_tag": "InvalidRequestError", "kind": "Query", "message": message }), "{query}");
    }
    // The order decodes before the limit.
    let r = off.get(&format!("{base}?order=bad&limit=0")).await;
    assert_eq!(r.status, 400);
    assert!(r.json()["message"].as_str().unwrap().ends_with("at [\"order\"]"), "{}", r.json());
    // A valid query is refused while the flag is off, and reaches the session with it on.
    assert_eq!(off.get(&format!("{base}?cursor=1.2&limit=3")).await.status, 503);
    let on = serve(false);
    let r = on.get(&format!("{base}?cursor=1.2&limit=3")).await;
    assert_eq!(r.status, 404);
    assert_eq!(r.json()["_tag"], "SessionNotFoundError");
}
