//! Restart recovery of Code Mode runs that can't be resumed (`durable-tool-restart.test.ts` and
//! `snapshot-sweep.test.ts`, 2.4.5): a running execute call whose run saved `{runID}` but left nothing this build can
//! resume (no file, or upstream's or another build's) is reported interrupted with `full_codemode` on and its part
//! failed, a script job is reported and its running call failed, the run's file is discarded, and the commands such a
//! call started are stopped. With the flag off a saved run is discarded silently. (`codemode_resume.rs` resumes one.) A dead Code Mode worker's call is failed without a notice (2.4.6).

use std::collections::HashSet;

use oc_core::app::App;
use oc_core::codemode_snapshots::{Header, Store};
use oc_core::runner::Engine;
use oc_core::session::CreateInput;
use oc_schema::event::SessionEvent;
use oc_schema::message::{AssistantContent, ToolState};
use oc_schema::types::{LocationRef, ModelRef};
use oc_schema::Message;
use serde_json::{json, Value};

fn codemode_notices(app: &App, session: &str) -> Vec<(String, String, Value)> {
    let mut out: Vec<(String, String, Value)> = app
        .db
        .session_messages(session)
        .unwrap()
        .into_iter()
        .filter_map(|(_, m)| match m {
            Message::Synthetic { id, text, metadata, .. } if text.starts_with("<background-result kind=\"codemode\"") => {
                Some((id, text, serde_json::to_value(metadata).unwrap()))
            }
            _ => None,
        })
        .collect();
    for (id, kind, payload, ..) in app.db.session_inbox(session).unwrap() {
        let text = payload["text"].as_str().unwrap_or_default().to_string();
        if kind == "synthetic" && text.starts_with("<background-result kind=\"codemode\"") {
            out.push((id, text, payload["metadata"].clone()));
        }
    }
    out
}

fn tool_state(app: &App, session: &str, call: &str) -> ToolState {
    app.db
        .session_messages(session)
        .unwrap()
        .into_iter()
        .find_map(|(_, m)| match m {
            Message::Assistant(a) => a.content.into_iter().find_map(|c| match c {
                AssistantContent::Tool { id, state, .. } if id == call => Some(state),
                _ => None,
            }),
            _ => None,
        })
        .unwrap()
}

fn header(run_id: &str, session: &str) -> Header {
    Header { fingerprint: "build".into(), run_id: run_id.into(), session_id: session.into(), state: json!({}) }
}

/// A turn the previous server left running: an execute call that saved `data`, and the session's claim still held.
fn running_execute(app: &App, session: &str, message: &str, call: &str, data: Option<Value>) {
    let model = ModelRef { id: "m".into(), provider_id: "p".into(), variant: None };
    let events = [
        SessionEvent::StepStarted {
            session_id: session.into(),
            assistant_message_id: message.into(),
            agent: "build".into(),
            model,
            credential_id: None,
            snapshot: None,
            started: 1,
        },
        SessionEvent::ToolInputStarted { session_id: session.into(), assistant_message_id: message.into(), id: call.into(), name: "execute".into() },
        SessionEvent::ToolInputEnded { session_id: session.into(), assistant_message_id: message.into(), id: call.into(), text: "{}".into() },
        SessionEvent::ToolCalled {
            session_id: session.into(),
            assistant_message_id: message.into(),
            id: call.into(),
            input: json!({ "code": "return 1" }).as_object().cloned().unwrap(),
            executed: false,
            native: None,
        },
    ];
    for event in events {
        app.bus.commit_one(event).unwrap();
    }
    if let Some(data) = data {
        app.bus
            .commit_one(SessionEvent::ToolDurable { session_id: session.into(), assistant_message_id: message.into(), id: call.into(), data })
            .unwrap();
    }
    app.db.with(|c| c.execute("UPDATE session_v2 SET time_suspended = 1 WHERE id = ?", [session])).unwrap();
}

fn insert_job(app: &App, notification: &str, id: &str, session: &str, status: &str) {
    app.db
        .with(|c| {
            c.execute(
                "INSERT INTO job (notification_id, id, session_id, child_session_id, kind, title, status, output, error, recovery, time_created, time_updated) VALUES (?, ?, ?, NULL, 'codemode', 'Code Mode script', ?, NULL, NULL, ?, 1, 1)",
                rusqlite::params![notification, id, session, status, json!({"kind": "codemode", "sessionID": session, "jobID": id}).to_string()],
            )
        })
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn code_mode_runs_are_reported_after_a_restart() {
    let root = std::env::temp_dir().join(format!("oc-codemode-restart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (k, v) in [("XDG_DATA_HOME", "data"), ("XDG_CONFIG_HOME", "config"), ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache")] {
        unsafe { std::env::set_var(k, root.join(v)) };
    }
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", root.join("home"));
        std::env::set_var("OPENCODE_DISABLE_FILEWATCHER", "1");
        std::env::remove_var("OPENCODE_FLAGS");
    }
    let project = |name: &str, flag: bool| {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        if flag {
            std::fs::write(dir.join("opencode.json"), json!({ "experimental": { "full_codemode": true } }).to_string()).unwrap();
        }
        dir.canonicalize().unwrap()
    };
    let on = project("on", true);
    let off = project("off", false);

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.4.5");
    let store = Store::new(&app.global.cache);
    let session = |dir: &std::path::Path| {
        let app = app.clone();
        let directory = dir.display().to_string();
        async move {
            app.sessions
                .create(CreateInput { location: Some(LocationRef { directory, workspace_id: None }), ..Default::default() })
                .await
                .unwrap()
                .id
        }
    };

    // A foreground execute call with no job row: the run it saved names the notice.
    let foreground = session(&on).await;
    running_execute(&app, &foreground, "msg_fg", "call_fg", Some(json!({ "runID": "cmr_0001fg" })));
    store.write("cmr_0001fg", &header("cmr_0001fg", &foreground), &[1]).unwrap();
    // A script job whose call still reads as running, and another session's snapshot under a run ID nobody owns here.
    let script = session(&on).await;
    running_execute(&app, &script, "msg_job", "call_job", Some(json!({ "runID": "cm_0001job" })));
    insert_job(&app, "msg_jobnotice", "cm_0001job", &script, "running");
    store.write("cm_0001job", &header("cm_0001job", &script), &[1]).unwrap();
    store.write("cmr_0001other", &header("cmr_0001other", "ses_other"), &[1]).unwrap();
    // A call that saved nothing (a build without durable execute) is left to the resumed turn.
    let plain = session(&on).await;
    running_execute(&app, &plain, "msg_plain", "call_plain", None);
    // With the flag off a saved run is discarded silently.
    let flag_off = session(&off).await;
    running_execute(&app, &flag_off, "msg_off", "call_off", Some(json!({ "runID": "cmr_0001off" })));
    store.write("cmr_0001off", &header("cmr_0001off", &flag_off), &[1]).unwrap();

    // Closed Code Mode workers (session-execution.test.ts, 2.4.6 #68401): one whose script job was still running, one
    // with a foreground call. Their scripts are discarded and their calls failed, with no notice to wake them.
    let worker = |parent: String| {
        let app = app.clone();
        let directory = on.display().to_string();
        async move {
            let id = app
                .sessions
                .create(CreateInput {
                    location: Some(LocationRef { directory, workspace_id: None }),
                    parent_id: Some(parent),
                    ..Default::default()
                })
                .await
                .unwrap()
                .id;
            let mut metadata = oc_schema::Metadata::new();
            metadata.insert("codemodeAgent".into(), json!({ "childID": id, "structured": false, "closed": true }));
            app.sessions.set_metadata(&id, metadata).unwrap();
            id
        }
    };
    let owner = session(&on).await;
    let dead_job = worker(owner.clone()).await;
    running_execute(&app, &dead_job, "msg_deadjob", "call_deadjob", Some(json!({ "runID": "cm_0001deadjob" })));
    insert_job(&app, "msg_deadjobnotice", "cm_0001deadjob", &dead_job, "running");
    store.write("cm_0001deadjob", &header("cm_0001deadjob", &dead_job), &[1]).unwrap();
    let dead_fg = worker(owner.clone()).await;
    running_execute(&app, &dead_fg, "msg_deadfg", "call_deadfg", Some(json!({ "runID": "cmr_0001deadfg" })));
    store.write("cmr_0001deadfg", &header("cmr_0001deadfg", &dead_fg), &[1]).unwrap();

    // `CodeModeSnapshotSweep.keep`: runs referenced by a running call of a claimed session or a running job.
    let kept: HashSet<String> = app.db.with(oc_core::codemode_snapshots::keep).unwrap();
    assert_eq!(
        kept,
        ["cmr_0001fg", "cm_0001job", "cmr_0001off", "cm_0001deadjob", "cmr_0001deadfg"].into_iter().map(String::from).collect()
    );

    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
    engine.install();
    // Commands the scripts started, by the execute call that started them (`metadata.callID`).
    #[cfg(unix)]
    let commands = {
        let mut ids = Vec::new();
        for (sid, call) in [(&foreground, "call_fg"), (&script, "call_job"), (&plain, "call_plain"), (&foreground, "call_unrelated")] {
            // Long enough to outlast the test on a loaded machine: each is stopped at the end.
            let invocation = oc_tools::host::ShellInvocation {
                command: "sleep 600".into(),
                cwd: on.display().to_string(),
                timeout: 0,
                shell: "/bin/sh".into(),
                env: Default::default(),
            };
            let placement = oc_tools::shell::daemon::Placement {
                project_id: String::new(),
                directory: on.display().to_string(),
                workspace_id: None,
                tool_call: None,
                waited: false,
            };
            let metadata = json!({ "sessionID": sid, "callID": call }).as_object().cloned().unwrap();
            ids.push(engine.shell.create(&invocation, metadata, &placement).await.unwrap().id);
        }
        ids
    };

    engine.resume_suspended().await.unwrap();

    let interrupted = |run: &str| format!("<background-result kind=\"codemode\" id=\"{run}\" state=\"cancelled\">\nInterrupted by server restart.\n</background-result>");
    let failed = |state: ToolState| match state {
        ToolState::Error { error, .. } => (error.kind, error.message),
        other => panic!("not failed: {other:?}"),
    };

    // durable-tool-restart.test.ts "reports a running execute call interrupted when its snapshot is missing and no
    // job row survives": the notice ID is the run's own ascending ID, and the part is failed.
    let notices = codemode_notices(&app, &foreground);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].0, "msg_0001fg");
    assert_eq!(notices[0].1, interrupted("cmr_0001fg"));
    assert_eq!(notices[0].2, json!({ "source": "codemode", "jobID": "cmr_0001fg", "state": "cancelled" }));
    assert_eq!(failed(tool_state(&app, &foreground, "call_fg")), ("aborted".into(), "Interrupted by server restart.".into()));
    assert!(store.read("cmr_0001fg").is_none());

    // "reports a codemode job interrupted when its snapshot is missing": the job's notice, then the part failed.
    let notices = codemode_notices(&app, &script);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].0, "msg_jobnotice");
    assert_eq!(notices[0].1, interrupted("cm_0001job"));
    assert_eq!(failed(tool_state(&app, &script, "call_job")), ("aborted".into(), "Interrupted by server restart.".into()));
    assert!(store.read("cm_0001job").is_none());
    assert!(app.jobs.pending_background().is_empty());
    // Another session's snapshot is left to its own caller.
    assert!(store.read("cmr_0001other").is_some());

    // "does not wake a dead worker for its interrupted Code Mode call": no notice in its inbox or history, the call
    // failed, the run discarded, the claim released and nothing running.
    for (dead, call, run) in [(&dead_job, "call_deadjob", "cm_0001deadjob"), (&dead_fg, "call_deadfg", "cmr_0001deadfg")] {
        assert!(codemode_notices(&app, dead).is_empty(), "{dead}");
        assert!(app.db.session_inbox(dead).unwrap().is_empty(), "{dead}");
        assert_eq!(failed(tool_state(&app, dead, call)), ("aborted".into(), "Interrupted by server restart.".into()));
        assert!(store.read(run).is_none(), "{run}");
        let suspended: Option<i64> =
            app.db.with(|c| c.query_row("SELECT time_suspended FROM session_v2 WHERE id = ?", [dead], |r| r.get(0))).unwrap();
        assert_eq!(suspended, None, "{dead}");
        assert!(!app.coordinator().is_active(dead), "{dead}");
    }

    // A call without saved data gets no Code Mode notice here.
    assert!(codemode_notices(&app, &plain).is_empty());

    // "discards a saved script without resuming it when full_codemode is off": no notice.
    assert!(codemode_notices(&app, &flag_off).is_empty());
    assert!(store.read("cmr_0001off").is_none());

    // "keeps a resumed script's shell and settles another call's shell after boot": the settled calls' commands
    // are stopped; a call that may still run (no saved run) and a plain shell call keep theirs. A stop signals the
    // command from a task of its own, so a slow machine can still list it for a moment.
    #[cfg(unix)]
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let running: HashSet<String> = loop {
            let running: HashSet<String> = engine.shell.list().into_iter().map(|info| info.id).collect();
            if !(running.contains(&commands[0]) || running.contains(&commands[1])) || std::time::Instant::now() > deadline {
                break running;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        assert!(!running.contains(&commands[0]), "the foreground script's command still runs");
        assert!(!running.contains(&commands[1]), "the job's command still runs");
        assert!(running.contains(&commands[2]), "a running call's command was stopped");
        assert!(running.contains(&commands[3]), "a plain shell call's command was stopped");
        for id in &commands {
            let _ = engine.shell.stop(id, oc_schema::message::ShellStatus::Killed);
        }
    }

    // A second restart finds no running part, so it doesn't repeat the notice.
    app.db.with(|c| c.execute("UPDATE session_v2 SET time_suspended = 1 WHERE id = ?", [&foreground])).unwrap();
    engine.resume_suspended().await.unwrap();
    assert_eq!(codemode_notices(&app, &foreground).len(), 1);

    std::fs::remove_dir_all(&root).ok();
}
