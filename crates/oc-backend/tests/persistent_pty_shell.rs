//! persistent-pty.test.ts (2.6.4, #72231) "reads the shell from the session Location and falls back to the request
//! Location when the session is missing": a persistent terminal created without a `command` runs the shell its
//! session's location configures, or the request's location's when the session is unknown; a `command` is kept.

#![cfg(unix)]

mod common;

use std::sync::Arc;

use common::*;
use oc_persistent_pty::testing::FakeDaemon;
use serde_json::json;

fn which(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|p| p.is_file()).map(|p| p.display().to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_the_shell_from_the_session_location_then_the_request_location() {
    let (Some(configured), Some(fallback)) = (which("bash"), which("sh").or_else(|| Some("/bin/sh".into()))) else {
        return;
    };
    let h = harness();
    let root = h.root.path().canonicalize().unwrap();
    let fake = FakeDaemon::start(root.join("pty/inherited")).await;
    let no_spawn: oc_persistent_pty::BinaryFn = Arc::new(|| Box::pin(async { Err("spawning disabled in tests".to_string()) }));
    h.engine.set_persistent_pty_options(oc_persistent_pty::Options {
        root: Some(root.join("pty")),
        handoff: Some(fake.handoff()),
        binary: Some(no_spawn),
        ..Default::default()
    });
    let session_dir = root.join("session");
    let cwd_dir = root.join("cwd");
    let fallback_dir = root.join("fallback");
    for (dir, shell) in [(&session_dir, &configured), (&cwd_dir, &fallback), (&fallback_dir, &fallback)] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("opencode.json"), json!({ "shell": shell }).to_string()).unwrap();
    }
    let created = h.post("/api/session", json!({ "location": { "directory": session_dir } })).await;
    assert_eq!(created.status, 200, "{:?}", String::from_utf8_lossy(&created.body));
    let session = created.json()["data"]["id"].as_str().unwrap().to_string();
    let last_program = || fake.ops("create_pty").last().map(|r| r["program"].as_str().unwrap_or_default().to_string());

    let r = h
        .post(&format!("/api/experimental/session/{session}/terminal"), json!({ "args": [], "cwd": cwd_dir, "title": "configured", "env": {} }))
        .await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    assert_eq!(last_program().as_deref(), Some(configured.as_str()));

    let r = h
        .req_in(
            Some(&fallback_dir.display().to_string()),
            "POST",
            "/api/experimental/session/ses_missing_shell/terminal",
            Some(json!({ "args": [], "cwd": session_dir, "title": "fallback", "env": {} })),
        )
        .await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    assert_eq!(last_program().as_deref(), Some(fallback.as_str()));

    let r = h
        .post(
            &format!("/api/experimental/session/{session}/terminal"),
            json!({ "command": "/bin/sh", "args": ["-c", "exit 0"], "cwd": root, "title": "explicit", "env": {} }),
        )
        .await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    assert_eq!(last_program().as_deref(), Some("/bin/sh"));
    h.engine.persistent().await.shutdown().await.ok();
    fake.close();
}
