//! The `cancel` tool (`tool/plugin/cancel.ts`, 2.4.5, #68207) and the quiet job cancel behind it (`job.test.ts` "runs
//! a job's cancel hook when it is cancelled, alone or with its session"): with `full_codemode` on, the model cancels
//! its own background work by ID; a cancelled job leaves no `<background-result>`, no outbox row and no entry. Also
//! `opencode.session.interrupt` (`tool/plugin/session-interrupt.ts`), a Code Mode tool `full_codemode` added until
//! 2.4.6, which has it either way (#68976). Without the flag there is no `cancel`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use oc_core::app::App;
use oc_core::job::{Jobs, StartInput};
use oc_core::runner::Engine;
use oc_core::session::CreateInput;
use oc_schema::event::Delivery;
use oc_schema::types::LocationRef;
use oc_storage::Database;
use oc_tools::host::{JobRecovery, JobStatus, PermissionError, PermissionRequest, ToolHost};
use oc_tools::tool::ToolConfig;
use oc_tools::ToolContext;
use serde_json::{json, Value};

struct NoHost;

#[async_trait]
impl ToolHost for NoHost {
    async fn ask_permission(&self, _request: PermissionRequest) -> Result<(), PermissionError> {
        Ok(())
    }
}

fn codemode(session: &str, id: &str) -> JobRecovery {
    JobRecovery::Codemode { session_id: session.into(), job_id: id.into() }
}

/// Fires when the job's work is dropped (its run stopped).
struct Dropped(Option<tokio::sync::oneshot::Sender<()>>);
impl Drop for Dropped {
    fn drop(&mut self) {
        let _ = self.0.take().map(|tx| tx.send(()));
    }
}

fn start(jobs: &Arc<Jobs>, id: &str, recovery: JobRecovery, background: bool) -> tokio::sync::oneshot::Receiver<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    // Built outside the future, so a job cancelled before its first poll still reports being dropped.
    let dropped = Dropped(Some(tx));
    jobs.start_input(StartInput {
        id: id.into(),
        kind: "codemode".into(),
        title: Some("Code Mode script".into()),
        metadata_session: None,
        recovery: Some(recovery),
        notification_id: None,
        background,
        run: Box::pin(async move {
            let _dropped = dropped;
            futures::future::pending::<()>().await;
            Ok(String::new())
        }),
    });
    rx
}

fn rows(db: &Database) -> Vec<String> {
    db.with(|c| {
        let mut s = c.prepare("SELECT id FROM job ORDER BY id")?;
        let r = s.query_map([], |r| r.get(0))?.collect();
        r
    })
    .unwrap()
}

/// `jobs.cancel(id, {quiet: true})`: the work stops, the job leaves no entry or outbox row, and its waiters see it
/// gone; a finished job is not cancelled, so its notice still follows.
#[tokio::test]
async fn a_quiet_cancel_stops_the_work_and_leaves_no_entry_row_or_notice() {
    let db = Database::memory().unwrap();
    let jobs = Arc::new(Jobs::new(db.clone()));
    let dropped = start(&jobs, "cm_quiet", codemode("ses_quiet", "cm_quiet"), true);
    tokio::task::yield_now().await;
    assert_eq!(rows(&db), ["cm_quiet"]);
    let waiter = {
        let jobs = jobs.clone();
        tokio::spawn(async move { jobs.wait("cm_quiet").await })
    };
    tokio::task::yield_now().await;

    assert!(jobs.cancel_quiet("cm_quiet"));
    // Its work still sees a caller cancel as it stops (a subagent interrupts its child on that).
    assert!(jobs.is_cancelled("cm_quiet"));
    tokio::time::timeout(Duration::from_secs(30), dropped).await.unwrap().unwrap();
    assert!(jobs.get("cm_quiet").is_none());
    assert!(jobs.pending_background().iter().all(|job| job["id"] != "cm_quiet"));
    assert!(jobs.background_jobs().iter().all(|job| job.id != "cm_quiet"));
    assert!(rows(&db).is_empty());
    assert!(tokio::time::timeout(Duration::from_secs(30), waiter).await.unwrap().unwrap().is_none());
    // A second cancel finds nothing.
    assert!(!jobs.cancel_quiet("cm_quiet"));

    // A finished job is not cancelled quietly: its row stays for its notice.
    let done = jobs.start_input(StartInput {
        id: "cm_done".into(),
        kind: "codemode".into(),
        title: None,
        metadata_session: None,
        recovery: Some(codemode("ses_quiet", "cm_done")),
        notification_id: None,
        background: true,
        run: Box::pin(async { Ok("done".to_string()) }),
    });
    let finished = jobs.wait(&done.id).await.unwrap();
    assert_eq!(finished.status, JobStatus::Completed);
    assert!(!jobs.cancel_quiet("cm_done"));
    assert_eq!(rows(&db), ["cm_done"]);

    // `cancelSession(sessionID, {quiet: true})`: every running job of the session, quietly, and only that session's.
    let first = start(&jobs, "cm_s1", codemode("ses_many", "cm_s1"), true);
    let second = start(&jobs, "cm_s2", codemode("ses_many", "cm_s2"), true);
    let _other = start(&jobs, "cm_other", codemode("ses_else", "cm_other"), true);
    tokio::task::yield_now().await;
    jobs.cancel_session_quiet("ses_many");
    tokio::time::timeout(Duration::from_secs(30), first).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(30), second).await.unwrap().unwrap();
    assert!(jobs.get("cm_s1").is_none() && jobs.get("cm_s2").is_none());
    assert_eq!(rows(&db), ["cm_done", "cm_other"]);
    assert_eq!(jobs.get("cm_other").unwrap().status, JobStatus::Running);
    jobs.cancel("cm_other");
}

fn context(dir: &Path, session: &str) -> ToolContext {
    ToolContext {
        codemode: false,
        parent_call_id: None,
        calls: None,
        session_id: session.into(),
        message_id: "msg_cancel".into(),
        call_id: "call_cancel".into(),
        agent: "build".into(),
        directory: dir.to_path_buf(),
        worktree: dir.to_path_buf(),
        project_id: "prj".into(),
        workspace_id: None,
        global: Arc::new(oc_util::Global::resolve()),
        cancel: tokio_util::sync::CancellationToken::new(),
        stop: Default::default(),
        progress: Arc::new(|_| {}),
        config: Arc::new(ToolConfig::default()),
        host: Arc::new(NoHost),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cancel_tool_cancels_the_callers_own_background_work() {
    let root = tempfile::tempdir().unwrap();
    for (k, v) in [("XDG_DATA_HOME", "data"), ("XDG_CONFIG_HOME", "config"), ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache")] {
        // SAFETY: the only test in this binary that reads the environment.
        unsafe { std::env::set_var(k, root.path().join(v)) };
    }
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_DISABLE_FILEWATCHER", "1");
        std::env::set_var("OPENCODE_TEST_HOME", root.path().join("home"));
        std::env::remove_var("OPENCODE_FLAGS");
    }
    let project = |name: &str, flag: bool| {
        let dir = root.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        if flag {
            std::fs::write(dir.join("opencode.json"), json!({ "experimental": { "full_codemode": true } }).to_string()).unwrap();
        }
        dir.canonicalize().unwrap()
    };
    let on = project("on", true);
    let off = project("off", false);

    let global = oc_util::Global::acquire().unwrap();
    let db = Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.4.5");
    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
    engine.install();

    // `cancel` is a top-level tool, only with `full_codemode`.
    for (dir, expected) in [(&off, false), (&on, true)] {
        let location = engine.location(&dir.display().to_string()).await.unwrap();
        let mcp = engine.mcp(&location).await;
        let registry = engine.base_registry(&location, &mcp).await;
        let names: Vec<String> = registry.list().into_iter().map(|(id, _)| id).collect();
        assert_eq!(names.iter().any(|n| n == "cancel"), expected, "{names:?}");
        // internal-flag.test.ts (2.4.6, #68976): `opencode.session.interrupt` is not gated on `full_codemode`.
        assert!(names.iter().any(|n| n == "opencode_session_interrupt"), "{names:?}");
        assert!(registry.snapshot(&[]).direct_tool("opencode_session_interrupt").is_none());
        if expected {
            let snapshot = registry.snapshot(&[]);
            assert!(snapshot.direct_tool("cancel").is_some() && snapshot.codemode_tool("cancel").is_none());
            assert!(snapshot.direct_tool("opencode_session_interrupt").is_none());
            // Ordered by plugin: `opencode.tool.cancel` before `opencode.tool.session-interrupt`.
            let at = |id: &str| names.iter().position(|n| n == id).unwrap();
            assert!(at("cancel") < at("opencode_session_interrupt"));
        }
    }

    let session = |parent: Option<&str>| {
        let app = app.clone();
        let directory = on.display().to_string();
        let parent_id = parent.map(str::to_string);
        async move {
            app.sessions
                .create(CreateInput { parent_id, location: Some(LocationRef { directory, workspace_id: None }), ..Default::default() })
                .await
                .unwrap()
                .id
        }
    };
    let caller = session(None).await;
    let other = session(None).await;
    let tool = oc_core::cancel_tool::CancelTool::new(&app);
    let cancel = |ids: Value| {
        let tool = tool.clone();
        let ctx = context(&on, &caller);
        async move {
            let result = tool.execute(json!({ "ids": ids }), ctx).await.unwrap();
            result.output.unwrap().as_str().unwrap().to_string()
        }
    };

    // The caller's own background script is cancelled quietly; a repeated ID is answered once; another session's
    // job, a script still in the foreground and an unknown ID read as missing.
    let own = start(&app.jobs, "cm_own", codemode(&caller, "cm_own"), true);
    let _theirs = start(&app.jobs, "cm_theirs", codemode(&other, "cm_theirs"), true);
    let _foreground = start(&app.jobs, "cm_foreground", codemode(&caller, "cm_foreground"), false);
    tokio::task::yield_now().await;
    assert_eq!(
        cancel(json!(["cm_own", "cm_own", "cm_theirs", "cm_foreground", "cm_unknown"])).await,
        "Cancelled cm_own.\nNo running background work with id cm_theirs.\nNo running background work with id cm_foreground.\nNo running background work with id cm_unknown."
    );
    tokio::time::timeout(Duration::from_secs(30), own).await.unwrap().unwrap();
    assert!(app.jobs.get("cm_own").is_none());
    assert!(app.jobs.background_jobs().iter().all(|job| job.id != "cm_own"));
    assert_eq!(app.jobs.get("cm_theirs").unwrap().status, JobStatus::Running);
    assert_eq!(app.jobs.get("cm_foreground").unwrap().status, JobStatus::Running);
    // Nothing reports it to the caller.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let inbox = oc_core::inbox::list(&app.bus, &caller).unwrap();
    assert!(inbox.iter().all(|item| !item.payload["text"].as_str().unwrap_or_default().contains("cm_own")), "{inbox:?}");
    // Cancelled once, it is gone.
    assert_eq!(cancel(json!(["cm_own"])).await, "No running background work with id cm_own.");

    // A subagent is a child session of the caller: an idle one with no report on the way is missing, one whose report
    // waits in the caller's inbox had already finished, and a busy one is stopped with its work.
    let idle = session(Some(&caller)).await;
    assert_eq!(cancel(json!([idle.clone()])).await, format!("No running background work with id {idle}."));
    let reported = session(Some(&caller)).await;
    oc_core::inbox::admit(
        &app.bus,
        &app.sessions.locks,
        &caller,
        "msg_report",
        "synthetic",
        json!({ "text": "<background-result kind=\"subagent\">", "metadata": { "childID": reported } }),
        Delivery::Queue,
    )
    .await
    .unwrap();
    assert_eq!(cancel(json!([reported.clone()])).await, format!("{reported} had already finished."));
    let busy = session(Some(&caller)).await;
    let work = start(&app.jobs, "cm_child", codemode(&busy, "cm_child"), true);
    tokio::task::yield_now().await;
    assert_eq!(cancel(json!([busy.clone()])).await, format!("Cancelled {busy}."));
    tokio::time::timeout(Duration::from_secs(30), work).await.unwrap().unwrap();
    assert!(app.jobs.get("cm_child").is_none());
    // Another session's child reads as missing.
    let stranger = session(Some(&other)).await;
    assert_eq!(cancel(json!([stranger.clone()])).await, format!("No running background work with id {stranger}."));

    app.jobs.cancel("cm_theirs");
    app.jobs.cancel("cm_foreground");

    // `opencode.session.interrupt`: the caller and the sessions above it are refused, an unknown session fails, and
    // another session is interrupted with its jobs and its subagents' jobs, none of which reports.
    let interrupt = oc_core::session_interrupt_tool::SessionInterruptTool::new(&app);
    let call = |session: &str, target: &str| {
        let tool = interrupt.clone();
        let ctx = context(&on, session);
        let input = json!({ "sessionID": target });
        async move { tool.execute(input, ctx).await.map(|r| r.output.unwrap().as_str().unwrap().to_string()).map_err(|e| e.message) }
    };
    let refused = Err("A session can't interrupt itself or a session above it".to_string());
    assert_eq!(call(&caller, &caller).await, refused);
    assert_eq!(call(&busy, &caller).await, refused);
    assert_eq!(call(&caller, "ses_missing").await, Err("Unable to interrupt session ses_missing".to_string()));
    // A missing session's error has no message of its own, so a script sees the leaf too (as 2.4.6 shows it).
    let missing = interrupt.execute(json!({ "sessionID": "ses_missing" }), context(&on, &caller)).await.unwrap_err();
    assert_eq!(missing.model_message(), "Unable to interrupt session ses_missing");
    let target = session(None).await;
    let below = {
        let app = app.clone();
        let directory = on.display().to_string();
        let parent_id = Some(target.clone());
        app.sessions
            .create(CreateInput { parent_id, location: Some(LocationRef { directory, workspace_id: None }), ..Default::default() })
            .await
            .unwrap()
            .id
    };
    let top = start(&app.jobs, "cm_target", codemode(&target, "cm_target"), true);
    let nested = start(&app.jobs, "cm_below", codemode(&below, "cm_below"), true);
    tokio::task::yield_now().await;
    assert_eq!(call(&caller, &target).await, Ok(format!("Interrupted session {target}.")));
    tokio::time::timeout(Duration::from_secs(30), top).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(30), nested).await.unwrap().unwrap();
    assert!(app.jobs.get("cm_target").is_none() && app.jobs.get("cm_below").is_none());
    assert!(app.jobs.background_jobs().iter().all(|job| job.id != "cm_target" && job.id != "cm_below"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(oc_core::inbox::list(&app.bus, &target).unwrap().is_empty());
    assert!(oc_core::inbox::list(&app.bus, &below).unwrap().is_empty());
}
