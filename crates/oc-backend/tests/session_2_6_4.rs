//! Session and runner behaviour of 2.6.4 seen through the API (S3 of the 2.6.4 catch-up).

mod common;

use common::*;
use oc_schema::event::SessionEvent;
use serde_json::json;

/// session-revert.test.ts "preserves edits made after staging files: false when later staging and clearing a file
/// revert" (2.6.4, #72170): a metadata-only stage takes no snapshot and touches no file, so a later file revert and
/// its clear bring back what the user wrote after it.
#[tokio::test]
async fn a_metadata_only_revert_takes_no_snapshot() {
    if !git_available() {
        return;
    }
    let h = harness();
    let tracked = h.cwd.join("tracked.txt");
    git(&h.cwd, &["init", "-q"]);
    std::fs::write(&tracked, "Original content.\n").unwrap();
    git(&h.cwd, &["-c", "core.fsmonitor=false", "add", "."]);

    let id = h.session().await;
    let r = h.post(&format!("/api/session/{id}/prompt"), json!({ "text": "Edit the file", "resume": false })).await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    h.promote(&id).await;
    let prompt = h.get(&format!("/api/session/{id}/message")).await.json()["data"][0]["id"].as_str().unwrap().to_string();

    let loc = h.engine.locations.get(&h.dir()).await.unwrap();
    let before = loc.snapshots.capture().await.expect("initial snapshot");
    let assistant = oc_schema::id::message();
    let commit = |event: SessionEvent| h.app.bus.commit_one(event).unwrap();
    commit(SessionEvent::StepStarted {
        session_id: id.clone(),
        assistant_message_id: assistant.clone(),
        agent: "build".into(),
        model: oc_schema::types::ModelRef { id: "test-model".into(), provider_id: "test-provider".into(), variant: None },
        credential_id: None,
        snapshot: Some(before.0.clone()),
        started: 0,
    });
    std::fs::write(&tracked, "Assistant edit.\n").unwrap();
    let after = loc.snapshots.capture().await.expect("edited snapshot");
    let files = loc.snapshots.files(&before, &after).await.unwrap();
    assert_eq!(files, vec!["tracked.txt".to_string()]);
    let ended = serde_json::from_value::<SessionEvent>(json!({
        "type": "session.step.ended",
        "sessionID": id,
        "assistantMessageID": assistant,
        "finish": "stop",
        "cost": 0,
        "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
        "snapshot": after.0,
        "files": files,
    }))
    .unwrap();
    commit(ended);

    let r = h.post(&format!("/api/session/{id}/revert/stage"), json!({ "messageID": prompt, "files": false })).await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    let staged = r.json()["data"].clone();
    assert!(staged.get("snapshot").is_none_or(|s| s.is_null()), "{staged}");
    assert_eq!(staged["files"], json!([]));
    assert_eq!(std::fs::read_to_string(&tracked).unwrap(), "Assistant edit.\n");

    std::fs::write(&tracked, "User edit after files:false.\n").unwrap();
    let r = h.post(&format!("/api/session/{id}/revert/stage"), json!({ "messageID": prompt })).await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    assert!(r.json()["data"]["snapshot"].is_string());
    assert_eq!(std::fs::read_to_string(&tracked).unwrap(), "Original content.\n");

    assert_eq!(h.req("DELETE", &format!("/api/session/{id}/revert"), None).await.status, 204);
    assert_eq!(std::fs::read_to_string(&tracked).unwrap(), "User edit after files:false.\n");
    assert!(h.get(&format!("/api/session/{id}")).await.json()["data"].get("revert").is_none_or(|r| r.is_null()));
}

/// session-create.test.ts "inherits location from an existing parent, and refuses once its folder is gone" through
/// the route (2.6.4, #70244): `Session.FolderNotFoundError` answers `400 InvalidRequestError` with its message.
#[tokio::test]
async fn a_child_of_a_session_whose_folder_is_gone_is_a_bad_request() {
    let h = harness();
    let folder = h.cwd.join("worktree");
    std::fs::create_dir_all(&folder).unwrap();
    let folder = folder.canonicalize().unwrap();
    let r = h.post("/api/session", json!({ "location": { "directory": folder.display().to_string() } })).await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    let parent = r.json()["data"]["id"].as_str().unwrap().to_string();
    let directory = r.json()["data"]["location"]["directory"].as_str().unwrap().to_string();
    let r = h.post("/api/session", json!({ "parentID": parent, "title": "child" })).await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json()["data"]["location"]["directory"], json!(directory));

    // Removed outside opencode, so the parent still points at it.
    std::fs::remove_dir_all(&folder).unwrap();
    let r = h.post("/api/session", json!({ "parentID": parent, "title": "orphan" })).await;
    assert_eq!(r.status, 400, "{:?}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json()["_tag"], "InvalidRequestError");
    assert_eq!(
        r.json()["message"],
        json!(format!(
            "Session folder {directory} no longer exists. Move this session to an existing folder with session.move or recreate it, then retry."
        ))
    );
}
