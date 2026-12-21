//! `POST /api/experimental/job/{id}/cancel` and the ephemeral `experimental.job.updated` event (2.4.1, #64790):
//! clients follow listed jobs through the event, and cancel one through the route.

mod common;

use std::time::Duration;

use common::*;
use oc_core::job::StartInput;
use oc_tools::host::JobRecovery;
use serde_json::{Value, json};

/// The next `experimental.job.updated` event: its `info`, and whether it has a location.
async fn next_located(rx: &mut tokio::sync::broadcast::Receiver<oc_core::bus::Event>) -> (Value, bool) {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.expect("an update").unwrap();
        if event.kind == "experimental.job.updated" {
            return (event.data["info"].clone(), event.location.is_some());
        }
    }
}

/// The next update, which happened at the job's session's location.
async fn next_update(rx: &mut tokio::sync::broadcast::Receiver<oc_core::bus::Event>) -> Value {
    let (info, located) = next_located(rx).await;
    assert!(located, "{info}");
    info
}

fn subset(actual: &Value, expected: Value) {
    for (key, value) in expected.as_object().unwrap() {
        assert_eq!(actual.get(key), Some(value), "{key} in {actual}");
    }
}

#[tokio::test]
async fn cancels_jobs_and_publishes_their_updates() {
    let h = harness();
    let session = h.session().await;
    let mut rx = h.app.bus.subscribe();
    let shell = |id: &str| JobRecovery::Shell { session_id: session.clone(), shell_id: format!("sh_{id}"), command: "sleep 100".into(), persistent: None };
    let start = |id: &str, background: bool, run: futures::future::BoxFuture<'static, Result<String, String>>| {
        h.app.jobs.start_input(StartInput {
            id: id.into(),
            kind: "shell".into(),
            title: None,
            metadata_session: None,
            recovery: Some(shell(id)),
            notification_id: None,
            background,
            run,
        })
    };

    // A job started in the background is listed right away.
    start("job_bg", true, Box::pin(futures::future::pending()));
    let info = next_update(&mut rx).await;
    assert_eq!(info.as_object().unwrap().keys().collect::<Vec<_>>(), ["kind", "id", "sessionID", "status", "time", "shellID", "command"]);
    subset(&info, json!({"kind": "shell", "id": "job_bg", "sessionID": session, "status": "running", "shellID": "sh_job_bg", "command": "sleep 100"}));

    // Cancelling it through the route interrupts it and lists it as cancelled.
    let cancelled = h.post("/api/experimental/job/job_bg/cancel", json!({})).await;
    assert_eq!(cancelled.status.as_u16(), 204);
    assert!(cancelled.body.is_empty());
    // The cancel came through a global request, so its update has no location.
    let (info, located) = next_located(&mut rx).await;
    assert!(!located);
    subset(&info, json!({"id": "job_bg", "status": "cancelled"}));
    assert!(info["time"]["completed"].is_u64());
    assert_eq!(h.app.jobs.get("job_bg").map(|job| job.status), Some(oc_tools::host::JobStatus::Cancelled));

    // Cancelling a finished or unknown job does nothing.
    assert_eq!(h.post("/api/experimental/job/job_bg/cancel", json!({})).await.status.as_u16(), 204);
    assert_eq!(h.post("/api/experimental/job/job_missing/cancel", json!({})).await.status.as_u16(), 204);

    // A foreground job is listed once it moves to the background, and again when it ends.
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    start("job_fg", false, Box::pin(async move {
        let _ = released.await;
        Ok("done".to_string())
    }));
    h.app.jobs.background("job_fg");
    subset(&next_update(&mut rx).await, json!({"id": "job_fg", "status": "running"}));
    release.send(()).unwrap();
    subset(&next_update(&mut rx).await, json!({"id": "job_fg", "status": "completed"}));

    // A job without a recovery is not listed.
    h.app.jobs.start("job_plain".into(), "shell".into(), None, None, Box::pin(async { Ok(String::new()) }));
    h.app.jobs.wait("job_plain").await;
    start("job_last", false, Box::pin(async { Ok(String::new()) }));
    subset(&next_update(&mut rx).await, json!({"id": "job_last", "status": "completed"}));
}

// job.test.ts (2.6.4, #71528) "cancels background jobs quietly when asked, and emits a cancelled notice otherwise":
// `?quiet=true` cancels without a notice (no outbox row, no entry), no `quiet` or `quiet=false` the usual way.
#[tokio::test]
async fn cancels_background_jobs_quietly_when_asked() {
    let h = harness();
    let session = h.session().await;
    let mut stopped = Vec::new();
    for id in ["sh_quiet", "sh_default", "sh_false"] {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        stopped.push(rx);
        // Dropped when the job's work is interrupted.
        struct Gate(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Gate {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let gate = Gate(Some(tx));
        h.app.jobs.start_input(StartInput {
            id: id.into(),
            kind: "shell".into(),
            title: Some(id.into()),
            metadata_session: None,
            recovery: Some(JobRecovery::Shell { session_id: session.clone(), shell_id: id.into(), command: id.into(), persistent: None }),
            notification_id: None,
            background: false,
            run: Box::pin(async move {
                let _gate = gate;
                futures::future::pending::<()>().await;
                Ok(String::new())
            }),
        });
        h.app.jobs.background(id);
    }

    for (path, expect) in [
        ("/api/experimental/job/sh_quiet/cancel?quiet=true", 204),
        ("/api/experimental/job/sh_default/cancel", 204),
        ("/api/experimental/job/sh_false/cancel?quiet=false", 204),
    ] {
        assert_eq!(h.post(path, json!({})).await.status.as_u16(), expect, "{path}");
    }
    for rx in stopped {
        tokio::time::timeout(Duration::from_secs(5), rx).await.expect("the work stops").ok();
    }

    let listed = h.get(&format!("/api/experimental/job?sessionID={session}")).await;
    assert_eq!(listed.status, 200);
    let mut listed: Vec<(String, String)> = listed
        .json()["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| (j["id"].as_str().unwrap().to_string(), j["status"].as_str().unwrap().to_string()))
        .collect();
    listed.sort();
    let cancelled = vec![("sh_default".to_string(), "cancelled".to_string()), ("sh_false".to_string(), "cancelled".to_string())];
    assert_eq!(listed, cancelled);
    let mut pending: Vec<(String, String)> = h
        .app
        .jobs
        .pending_background()
        .iter()
        .map(|j| (j["id"].as_str().unwrap().to_string(), j["status"].as_str().unwrap().to_string()))
        .collect();
    pending.sort();
    assert_eq!(pending, cancelled);
    assert!(h.app.jobs.get("sh_quiet").is_none());
    assert_eq!(h.app.jobs.get("sh_default").map(|job| job.status), Some(oc_tools::host::JobStatus::Cancelled));
    assert_eq!(h.app.jobs.get("sh_false").map(|job| job.status), Some(oc_tools::host::JobStatus::Cancelled));
}

/// A Code Mode host whose every tool call reports its name and then waits for good.
struct Waiting(tokio::sync::mpsc::UnboundedSender<String>);

impl oc_codemode::host::Host for Waiting {
    fn call(
        &self,
        path: &str,
        _input: Option<oc_codemode::host::Json>,
    ) -> futures::future::BoxFuture<'static, Result<Option<oc_codemode::host::Json>, oc_codemode::host::ToolCallError>> {
        let _ = self.0.send(path.to_string());
        Box::pin(futures::future::pending())
    }
}

// session-revert.test.ts (2.5.1, #69185) "cancels user-backgrounded and directly backgrounded REPL jobs on revert
// without touching non-REPL jobs": a REPL script the session's background request moved is marked at once; one whose
// job went to the background by itself is found among the running background jobs; a script job that isn't a live
// REPL run is left running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_staged_revert_cancels_backgrounded_repl_jobs_but_not_other_scripts() {
    let h = harness();
    let session = h.session().await;
    let r = h.post(&format!("/api/session/{session}/prompt"), json!({ "text": "seed", "resume": false })).await;
    assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.body));
    h.promote(&session).await;
    let prompt = h
        .app
        .db
        .session_messages(&session)
        .unwrap()
        .into_iter()
        .find_map(|(_, m)| match m {
            oc_schema::Message::User { id, .. } => Some(id),
            _ => None,
        })
        .expect("the prompt");
    let repl = oc_core::codemode_repl::global();
    let (started_tx, mut started) = tokio::sync::mpsc::unbounded_channel();
    // One tool inventory for both cells, as one runtime serves them upstream.
    let start_cell = |id: &str, tool: &str| {
        let entries = ["waitUser", "waitDirect"]
            .into_iter()
            .map(|path| {
                oc_codemode::tool_runtime::ToolEntry::Tool(oc_codemode::tool_runtime::ToolDef {
                    path: path.into(),
                    description: "wait".into(),
                    input: oc_codemode::tool_schema::ToolSchema::Json(json!({ "type": "object", "properties": {} })),
                    freeform: false,
                    output: None,
                })
            })
            .collect();
        let runtime = oc_core::codemode_repl::Runtime::new(
            entries,
            oc_codemode::codemode::ExecutionLimits::default(),
            std::sync::Arc::new(Waiting(started_tx.clone())),
            Vec::new(),
        );
        let cell = oc_core::codemode_repl::Cell {
            db: Some(h.app.db.clone()),
            session_id: session.clone(),
            message_id: Some(prompt.clone()),
            run_id: id.into(),
            runtime,
            mode_key: "full:plain".into(),
            location: None,
            subagent: None,
            code: format!("await tools.{tool}({{}})"),
            bindings: Vec::new(),
            on_parse_error: None,
            journal: None,
        };
        let repl = repl.clone();
        h.app.jobs.start_input(StartInput {
            id: id.into(),
            kind: "codemode".into(),
            title: Some("Code Mode script".into()),
            metadata_session: None,
            recovery: Some(JobRecovery::Codemode { session_id: session.clone(), job_id: id.into() }),
            notification_id: None,
            background: false,
            run: Box::pin(async move {
                repl.run(cell).await;
                Ok(String::new())
            }),
        });
    };
    let (user, direct, plain) = ("cm_user_bg", "cm_direct_bg", "cm_plain_bg");

    start_cell(user, "waitUser");
    let mut blocker = Box::pin(h.app.jobs.block(user, &session));
    assert!(futures::poll!(&mut blocker).is_pending());
    assert_eq!(tokio::time::timeout(Duration::from_secs(30), started.recv()).await.unwrap().as_deref(), Some("waitUser"));
    // The session's background request marks the live REPL run at once, before any waiter handles the move.
    assert_eq!(h.post(&format!("/api/session/{session}/background"), json!({})).await.status.as_u16(), 204);
    assert!(repl.background_runs(&session).contains(&user.to_string()));
    assert!(matches!(blocker.await, Some(oc_tools::host::JobBlockResult::Backgrounded(_))));

    start_cell(direct, "waitDirect");
    assert_eq!(tokio::time::timeout(Duration::from_secs(30), started.recv()).await.unwrap().as_deref(), Some("waitDirect"));
    // Moved to the background without the REPL being told.
    h.app.jobs.background(direct);
    assert!(!repl.background_runs(&session).contains(&direct.to_string()));

    h.app.jobs.start_input(StartInput {
        id: plain.into(),
        kind: "codemode".into(),
        title: Some("Code Mode script".into()),
        metadata_session: None,
        recovery: Some(JobRecovery::Codemode { session_id: session.clone(), job_id: plain.into() }),
        notification_id: None,
        background: true,
        run: Box::pin(futures::future::pending()),
    });

    let staged = h.post(&format!("/api/session/{session}/revert/stage"), json!({ "messageID": prompt, "files": false })).await;
    assert_eq!(staged.status.as_u16(), 200, "{:?}", String::from_utf8_lossy(&staged.body));
    assert_eq!(h.app.jobs.get(user).map(|job| job.status), Some(oc_tools::host::JobStatus::Cancelled));
    assert_eq!(h.app.jobs.get(direct).map(|job| job.status), Some(oc_tools::host::JobStatus::Cancelled));
    assert_eq!(h.app.jobs.get(plain).map(|job| job.status), Some(oc_tools::host::JobStatus::Running));
    for id in [user, direct, plain] {
        h.app.jobs.cancel(id);
    }
    repl.forget(&session);
}
