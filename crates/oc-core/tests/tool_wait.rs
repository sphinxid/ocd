//! The `wait` tool (`tool/plugin/wait.ts`, 2.6.4, `codemode_wait`: opt-in only, offered with `full_codemode` and
//! without `subagent_join`), `Job.collect` and `Job.deliver`: ports of `tool-wait.test.ts`. A wait returns results
//! already queued in the session's inbox, or holds the session's jobs until one ends, a steering user message or
//! automation arrives, or its cap passes; a result it returns inline sends no `<background-result>` of its own.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use oc_core::app::App;
use oc_core::codemode_job;
use oc_core::job::StartInput;
use oc_core::runner::Engine;
use oc_core::session::CreateInput;
use oc_core::wait_tool::{self, MAX_WAIT};
use oc_schema::event::Delivery;
use oc_schema::types::LocationRef;
use oc_schema::ToolContent;
use oc_tools::host::{JobRecovery, JobStatus, PermissionError, PermissionRequest, ToolHost};
use oc_tools::shell::result as shell_result;
use oc_tools::tool::ToolConfig;
use oc_tools::{ToolContext, ToolResult};
use serde_json::{json, Value};
use tokio::sync::oneshot;

const LIMIT: Duration = Duration::from_secs(60);

struct NoHost;

#[async_trait]
impl ToolHost for NoHost {
    async fn ask_permission(&self, _request: PermissionRequest) -> Result<(), PermissionError> {
        Ok(())
    }
}

fn context(dir: &Path, session: &str, wait: bool) -> ToolContext {
    ToolContext {
        codemode: false,
        parent_call_id: None,
        calls: None,
        session_id: session.into(),
        message_id: "msg_test".into(),
        call_id: "call_wait".into(),
        agent: "build".into(),
        directory: dir.to_path_buf(),
        worktree: dir.to_path_buf(),
        project_id: "prj".into(),
        workspace_id: None,
        global: Arc::new(oc_util::Global::resolve()),
        cancel: tokio_util::sync::CancellationToken::new(),
        stop: Default::default(),
        progress: Arc::new(|_| {}),
        config: Arc::new(ToolConfig { wait_offered: wait, ..ToolConfig::default() }),
        host: Arc::new(NoHost),
    }
}

fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|part| match part {
            ToolContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

struct Env {
    app: Arc<App>,
    dir: PathBuf,
}

impl Env {
    async fn session(&self, parent: Option<&str>) -> String {
        self.app
            .sessions
            .create(CreateInput {
                parent_id: parent.map(str::to_string),
                location: Some(LocationRef { directory: self.dir.display().to_string(), workspace_id: None }),
                ..Default::default()
            })
            .await
            .unwrap()
            .id
    }

    /// `execute(ctx, run, {background: true})`: a background Code Mode script whose result is `result` once `gate`
    /// opens. Returns its job ID.
    async fn script(&self, session: &str, gate: oneshot::Receiver<()>, result: ToolResult) -> String {
        let output = codemode_job::Output { max_lines: 2000, max_bytes: 51_200, data: self.app.global.data.clone() };
        let execute: codemode_job::Execute = Box::new(move |_ctx| {
            Box::pin(async move {
                let _ = gate.await;
                Ok(result)
            })
        });
        let options = codemode_job::Options { timeout: None, background: true };
        let receipt = codemode_job::run(self.app.clone(), codemode_job::id(), context(&self.dir, session, true), output, options, execute)
            .await
            .unwrap();
        receipt.metadata.unwrap()["jobID"].as_str().unwrap().to_string()
    }

    /// The `<background-result>` notices in a session's inbox that report `job`.
    fn notices(&self, session: &str, job: &str) -> Vec<Value> {
        oc_core::inbox::list(&self.app.bus, session)
            .unwrap()
            .into_iter()
            .filter(|row| row.payload["metadata"]["jobID"].as_str() == Some(job))
            .map(|row| row.payload)
            .collect()
    }

    async fn gone(&self, job: &str) {
        let wait = async {
            while self.app.jobs.background_jobs().iter().any(|item| item.id == job) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(LIMIT, wait).await.expect("the job stays listed");
    }

    /// A background Code Mode job started directly (`jobs.start`), running until `gate` opens (or forever).
    fn job(&self, session: &str, id: &str, gate: Option<oneshot::Receiver<()>>) {
        self.app.jobs.start_input(StartInput {
            id: id.into(),
            kind: "codemode".into(),
            title: None,
            metadata_session: None,
            recovery: Some(JobRecovery::Codemode { session_id: session.into(), job_id: id.into() }),
            notification_id: None,
            background: true,
            run: Box::pin(async move {
                match gate {
                    Some(gate) => {
                        let _ = gate.await;
                    }
                    None => futures::future::pending::<()>().await,
                }
                Ok("done".to_string())
            }),
        });
    }

    async fn admit(&self, session: &str, id: &str, kind: &str, payload: Value, delivery: Delivery) {
        oc_core::inbox::admit(&self.app.bus, &self.app.sessions.locks, session, id, kind, payload, delivery).await.unwrap();
    }
}

/// `wait` with the test hooks: the cap, and what runs once it holds its jobs.
async fn wait(app: &Arc<App>, session: &str, cap: Duration, on_holding: impl std::future::Future<Output = ()>) -> String {
    tokio::time::timeout(LIMIT, wait_tool::wait_with(app, session, cap, on_holding)).await.expect("wait never returned")
}

/// Runs `wait` in the background, returning once it holds its jobs.
async fn holding(app: &Arc<App>, session: &str) -> tokio::task::JoinHandle<String> {
    let (held, holds) = oneshot::channel();
    let (app, session) = (app.clone(), session.to_string());
    let waiting = tokio::spawn(async move {
        wait_tool::wait_with(&app, &session, MAX_WAIT, async move {
            let _ = held.send(());
        })
        .await
    });
    tokio::time::timeout(LIMIT, holds).await.unwrap().unwrap();
    waiting
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wait_tool() {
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
    let project = |name: &str, flags: Value| {
        let dir = root.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("opencode.json"), json!({ "experimental": flags }).to_string()).unwrap();
        dir.canonicalize().unwrap()
    };
    let off = project("off", json!({}));
    let full = project("full", json!({ "full_codemode": true }));
    let all = project("all", json!({ "full_codemode": true, "codemode_wait": true, "subagent_join": true }));
    let on = project("on", json!({ "full_codemode": true, "codemode_wait": true }));
    // `codemode_wait` is opt-in only: `all_flags` doesn't turn it on (`machines` stays off, as everywhere in the suite).
    let everything = project("everything", json!({ "all_flags": true, "machines": false, "full_codemode": true, "subagent_join": false }));

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.6.4");
    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));

    // "is not registered without full Code Mode", "requires explicit opt-in even with full Code Mode", "is not offered
    // with subagent_join": only full Code Mode with `codemode_wait`, and without `subagent_join`, has `wait`, a
    // top-level tool only.
    for (dir, expected) in [(&off, false), (&full, false), (&all, false), (&everything, false), (&on, true)] {
        let location = engine.location(&dir.display().to_string()).await.unwrap();
        assert_eq!(oc_core::runner::wait_offered(&location.entries), expected, "{}", dir.display());
        let mcp = engine.mcp(&location).await;
        let registry = engine.base_registry(&location, &mcp).await;
        let names: Vec<String> = registry.list().into_iter().map(|(id, _)| id).collect();
        assert_eq!(names.iter().any(|n| n == "wait"), expected, "{names:?}");
        if expected {
            let snapshot = registry.snapshot(&[]);
            assert!(snapshot.direct_tool("wait").is_some() && snapshot.codemode_tool("wait").is_none());
            let definition = snapshot.direct_tool("wait").unwrap().definition(&Default::default());
            assert_eq!(definition.description, wait_tool::DESCRIPTION);
            assert_eq!(definition.input_schema, json!({ "type": "object", "properties": {}, "additionalProperties": false }));
            // Ordered by plugin: `opencode.tool.cancel`, then `opencode.tool.wait`.
            let at = |id: &str| names.iter().position(|n| n == id).unwrap();
            assert!(at("cancel") < at("wait"));
        }
    }

    let env = Env { app: app.clone(), dir: on.clone() };

    // "drops the Code Mode wait hint" without `wait`: the receipt says the model will be notified.
    {
        let session = env.session(None).await;
        let output = codemode_job::Output { max_lines: 2000, max_bytes: 51_200, data: app.global.data.clone() };
        let execute: codemode_job::Execute = Box::new(|_| Box::pin(futures::future::pending()));
        let options = codemode_job::Options { timeout: None, background: true };
        let receipt = codemode_job::run(app.clone(), codemode_job::id(), context(&on, &session, false), output, options, execute).await.unwrap();
        let said = text(&receipt);
        assert!(said.contains("You'll be notified when it finishes. Don't poll, sleep, or run it again."), "{said}");
        assert!(!said.contains("`wait`"), "{said}");
        assert!(app.jobs.cancel_quiet(receipt.metadata.unwrap()["jobID"].as_str().unwrap()));
    }

    // "waits for the next result, returns it inline, and skips its notice".
    {
        let session = env.session(None).await;
        // Nothing pending returns at once.
        assert!(wait(&app, &session, MAX_WAIT, async {}).await.contains("No background jobs"));

        let big: String = (1..=200).map(|i| format!("line-{i}: {}", "x".repeat(60))).collect::<Vec<_>>().join("\n");
        let (open1, gate1) = oneshot::channel();
        let (_open2, gate2) = oneshot::channel::<()>();
        let id1 = env.script(&session, gate1, ToolResult::text(big.clone())).await;
        let id2 = env.script(&session, gate2, ToolResult::text("second-done")).await;
        // With `wait` offered the receipt points at it.
        let waiting = holding(&app, &session).await;
        open1.send(()).unwrap();
        let output = tokio::time::timeout(LIMIT, waiting).await.unwrap().unwrap();
        assert!(output.starts_with(&format!("Job {id1} (completed, took ")), "{output}");
        assert!(output.contains("line-1:"), "{output}");
        assert!(!output.contains("line-200:"), "{output}");
        let saved = output.split("full output saved to ").nth(1).unwrap().split(']').next().unwrap();
        assert!(Path::new(saved).starts_with(&app.global.data), "{saved}");
        assert_eq!(std::fs::read_to_string(saved).unwrap(), big);
        assert!(output.contains(&format!("Still running:\n- {id2} (Code Mode script, running for ")), "{output}");

        // The claimed job is acknowledged, and its result is not also sent as a <background-result>.
        env.gone(&id1).await;
        assert!(env.notices(&session, &id1).is_empty());
        assert!(app.jobs.cancel_quiet(&id2));
    }

    // The receipt of a script started while `wait` is offered.
    {
        let session = env.session(None).await;
        let output = codemode_job::Output { max_lines: 2000, max_bytes: 51_200, data: app.global.data.clone() };
        let execute: codemode_job::Execute = Box::new(|_| Box::pin(futures::future::pending()));
        let options = codemode_job::Options { timeout: None, background: true };
        let receipt = codemode_job::run(app.clone(), codemode_job::id(), context(&on, &session, true), output, options, execute).await.unwrap();
        let id = receipt.metadata.as_ref().unwrap()["jobID"].as_str().unwrap().to_string();
        assert_eq!(
            text(&receipt),
            format!("Script {id} started in the background. Do other work meanwhile, or call `wait` when you have nothing else to do; don't poll, sleep, or run it again.")
        );
        assert!(app.jobs.cancel_quiet(&id));
    }

    // "waits on a subagent's own background work".
    {
        let parent = env.session(None).await;
        let child = env.session(Some(&parent)).await;
        let (open, gate) = oneshot::channel();
        let id = env.script(&child, gate, ToolResult::text("child-result")).await;
        // The child's script job belongs to the child, so the parent is not waiting on it.
        assert!(app.jobs.background_jobs().iter().all(|item| item.session_id() != parent));
        let waiting = holding(&app, &child).await;
        open.send(()).unwrap();
        let output = tokio::time::timeout(LIMIT, waiting).await.unwrap().unwrap();
        assert!(output.contains("child-result"), "{output}");
        env.gone(&id).await;
        // Claimed by the child, so the child gets no duplicate notice and the parent hears nothing about it.
        assert!(oc_core::inbox::list(&app.bus, &child).unwrap().is_empty());
        assert!(oc_core::inbox::list(&app.bus, &parent).unwrap().is_empty());
    }

    // "keeps a claimed script's file results".
    {
        let session = env.session(None).await;
        let (open, gate) = oneshot::channel();
        let result = ToolResult {
            content: vec![
                ToolContent::Text { text: "made a chart".into() },
                ToolContent::File { uri: "data:image/png;base64,iVBORw0KGgo=".into(), mime: "image/png".into(), name: None },
            ],
            output: None,
            metadata: None,
        };
        let id = env.script(&session, gate, result).await;
        let waiting = holding(&app, &session).await;
        open.send(()).unwrap();
        let output = tokio::time::timeout(LIMIT, waiting).await.unwrap().unwrap();
        assert!(output.contains("made a chart"), "{output}");
        let saved = output.lines().find(|line| line.ends_with(".png")).unwrap_or_else(|| panic!("{output}"));
        assert!(std::fs::read(saved).unwrap().starts_with(b"\x89PNG"));
        env.gone(&id).await;
        assert!(env.notices(&session, &id).is_empty());
    }

    // "consumes queued background results and leaves other synthetic messages alone".
    {
        let session = env.session(None).await;
        env.admit(
            &session,
            "msg_queued_script",
            "synthetic",
            json!({
                "text": "<background-result kind=\"codemode\" id=\"cm_queued\" state=\"completed\">\nSCRIPT_BODY\n</background-result>",
                "metadata": { "source": "codemode", "jobID": "cm_queued", "state": "completed" },
            }),
            Delivery::Steer,
        )
        .await;
        // An image notice names its tool as the source, so only the job ID marks it.
        env.admit(&session, "msg_queued_image", "synthetic", json!({ "text": "IMAGE_BODY", "metadata": { "source": "generate_image", "jobID": "image_queued" } }), Delivery::Steer)
            .await;
        // A user's own shell command failing to start is synthetic but reports no job.
        env.admit(&session, "msg_shell_error", "synthetic", json!({ "text": "User shell command failed to start", "metadata": { "source": "shell" } }), Delivery::Steer)
            .await;
        let output = wait(&app, &session, MAX_WAIT, async {}).await;
        assert_eq!(output, "Job cm_queued (completed):\nSCRIPT_BODY\n\nJob image_queued (completed):\nIMAGE_BODY");
        let remaining: Vec<String> = oc_core::inbox::list(&app.bus, &session).unwrap().into_iter().map(|row| row.id).collect();
        assert_eq!(remaining, ["msg_shell_error"]);
    }

    // "keeps the shell exit after a character-limited preview claimed during wait": the shell job's run records where
    // the command's own text ends (`outputLength`), and its notifier sends nothing once `wait` took the result.
    {
        let session = env.session(None).await;
        let printed = format!("{}\n\nExit code: 0", "x".repeat(8_100));
        let outcome = shell_result::Output { output: printed.clone(), exit: Some(7), ..Default::default() };
        let full = format!("{printed}\n\n{}", shell_result::notice(&outcome, None).unwrap());
        let (finish, finished) = oneshot::channel::<()>();
        let id = "sh_wait_preview".to_string();
        app.jobs.start_input(StartInput {
            id: id.clone(),
            kind: "shell".into(),
            title: Some("build".into()),
            metadata_session: Some(session.clone()),
            recovery: Some(JobRecovery::shell(session.clone(), id.clone(), "build")),
            notification_id: None,
            background: true,
            // As the shell job's run does once the command settles (`annotate_on_settle`).
            run: Box::pin({
                let (app, id, full) = (app.clone(), id.clone(), full.clone());
                let metadata = shell_result::background_metadata(&outcome);
                async move {
                    let _ = finished.await;
                    app.jobs.annotate(&id, metadata);
                    Ok(full)
                }
            }),
        });
        // As the shell tool's notifier does.
        let notifier = {
            let (app, id, session) = (app.clone(), id.clone(), session.clone());
            tokio::spawn(async move {
                let info = app.jobs.wait(&id).await.unwrap();
                if !app.jobs.deliver(&id).await {
                    app.jobs.complete_background(info.notification_id.as_deref().unwrap());
                    return false;
                }
                let note = oc_tools::tools::shell::job_notice(&id, &info, "build", None);
                app.sessions.synthetic(&session, info.notification_id.clone(), note.text, Some("build".into()), Some(note.metadata), None).await.unwrap();
                app.jobs.complete_background(info.notification_id.as_deref().unwrap());
                true
            })
        };
        let output = wait(&app, &session, MAX_WAIT, async move {
            let _ = finish.send(());
        })
        .await;
        assert!(!tokio::time::timeout(LIMIT, notifier).await.unwrap().unwrap(), "the notice went out too");
        let saved = output.split("full output saved to ").nth(1).unwrap().split(']').next().unwrap();
        assert_eq!(std::fs::read_to_string(saved).unwrap(), format!("{printed}\n\nExit code: 7"));
        assert!(!output.contains(&"x".repeat(8_000)), "{output}");
        assert!(output.ends_with(&format!("[output truncated to preview; full output saved to {saved}]\n\nExit code: 7")), "{output}");
        assert!(oc_core::inbox::list(&app.bus, &session).unwrap().is_empty());
    }

    // The previews of queued shell notices.
    let preview = |printed: String, outcome: shell_result::Output| {
        let env = &env;
        let app = &app;
        async move {
            let session = env.session(None).await;
            let notice = shell_result::notice(&outcome, None);
            let full = [Some(printed.clone()), notice].into_iter().flatten().filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n\n");
            let settled = shell_result::Output { truncated: true, output: printed, ..outcome };
            let note = shell_result::notification("sh_preview", Some("sh_preview"), "build", "completed", &full, Some(&settled));
            env.admit(&session, &oc_schema::id::message(), "synthetic", json!({ "text": note.text, "metadata": note.metadata }), Delivery::Steer).await;
            wait(app, &session, MAX_WAIT, async {}).await
        }
    };
    let marker = "[output truncated to preview; full output saved to /project/build.log]";
    let log = format!("[full output saved to /project/build.log]\n{}\nExit code: 99", "line\n".repeat(150));

    // "keeps the shell exit code, never one printed by the command".
    let seven = preview(log.clone(), shell_result::Output { exit: Some(7), ..Default::default() }).await;
    assert!(seven.ends_with(&format!("{marker}\n\nExit code: 7")), "{seven}");
    let zero = preview(log.clone(), shell_result::Output { exit: Some(0), ..Default::default() }).await;
    assert!(zero.ends_with(marker), "{zero}");

    // "keeps a multiline shell notice together across the line cap".
    let printed = format!("[full output saved to /project/build.log]\n{}end", "line\n".repeat(146));
    let timeout = preview(printed.clone(), shell_result::Output { timeout: Some(true), signal: Some("unknown".into()), ..Default::default() }).await;
    assert!(
        timeout.ends_with(&format!(
            "{marker}\n\nCommand timed out. If it needs longer and isn't waiting for input, rerun with a larger timeout.\nExit code: unknown"
        )),
        "{timeout}"
    );
    assert_eq!(timeout.matches("Command timed out").count(), 1);
    let killed = "Command was killed: connection closed\n\nWorker stopped.";
    let result = preview(printed.clone(), shell_result::Output { killed: Some(killed.into()), timeout: Some(true), ..Default::default() }).await;
    assert!(result.ends_with(&format!("{marker}\n\n{killed}")), "{result}");
    assert_eq!(result.matches("Command was killed").count(), 1);

    // "falls back to the plain preview if the notice alone exceeds either limit".
    let long = preview(log.clone(), shell_result::Output { killed: Some("x".repeat(8_001)), ..Default::default() }).await;
    assert!(long.ends_with(marker), "{}", &long[long.len().saturating_sub(200)..]);
    let tall = preview(log.clone(), shell_result::Output { killed: Some("lost\n".repeat(151)), ..Default::default() }).await;
    assert!(tall.ends_with(marker), "{}", &tall[tall.len().saturating_sub(200)..]);

    // "ignores queued prompts until promoted to steer".
    {
        let session = env.session(None).await;
        let (_open, gate) = oneshot::channel();
        env.job(&session, "cm_queue", Some(gate));
        let id = oc_schema::id::message();
        let queued = wait(&app, &session, Duration::from_millis(40), async {
            env.admit(&session, &id, "user", json!({ "text": "later" }), Delivery::Queue).await;
        })
        .await;
        assert!(queued.starts_with("Wait timed out after 0s with no jobs finished."), "{queued}");
        let promoted = wait(&app, &session, Duration::from_millis(1_000), async {
            oc_core::inbox::set_delivery(&app.bus, &app.sessions.locks, &session, &id, Delivery::Steer).await.unwrap();
        })
        .await;
        assert!(promoted.contains("user message arrived"), "{promoted}");
        let inbox = oc_core::inbox::list(&app.bus, &session).unwrap();
        assert_eq!(inbox.iter().map(|row| (row.id.clone(), row.delivery)).collect::<Vec<_>>(), [(id.clone(), Delivery::Steer)]);
        assert!(app.jobs.cancel_quiet("cm_queue"));
    }

    // "an incoming or pending automation steer interrupts wait without being collected".
    {
        let session = env.session(None).await;
        env.job(&session, "cm_pending", None);
        let id = oc_schema::id::message();
        let interrupted = wait(&app, &session, Duration::from_millis(1_000), async {
            env.admit(&session, &id, "synthetic", json!({ "text": "Review the build", "metadata": { "source": "automation" } }), Delivery::Steer).await;
        })
        .await;
        assert!(interrupted.starts_with("Wait ended early because an automation arrived."), "{interrupted}");
        assert!(interrupted.contains("cm_pending"), "{interrupted}");
        let again = wait(&app, &session, Duration::from_millis(1_000), async {}).await;
        assert!(again.starts_with("Wait ended early because an automation arrived."), "{again}");
        let inbox = oc_core::inbox::list(&app.bus, &session).unwrap();
        assert_eq!(inbox.iter().map(|row| (row.id.clone(), row.delivery)).collect::<Vec<_>>(), [(id, Delivery::Steer)]);
        assert!(app.jobs.cancel_quiet("cm_pending"));
    }

    // "ends early for a user message and returns still running at the cap".
    {
        let session = env.session(None).await;
        let (_open, gate) = oneshot::channel();
        env.job(&session, "cm_slow", Some(gate));
        let waiting = holding(&app, &session).await;
        env.admit(&session, &oc_schema::id::message(), "user", json!({ "text": "check this first" }), Delivery::Steer).await;
        let interrupted = tokio::time::timeout(LIMIT, waiting).await.unwrap().unwrap();
        assert!(interrupted.starts_with("Wait ended early because a user message arrived.\n\nStill running:\n- cm_slow (Code Mode script, running for "), "{interrupted}");
        // Clear the steering message so the next wait blocks on the job.
        for row in oc_core::inbox::list(&app.bus, &session).unwrap() {
            app.cancel_inbox(&session, &row.id).await.unwrap();
        }
        let capped = wait(&app, &session, Duration::from_millis(40), async {}).await;
        assert!(capped.starts_with("Wait timed out after 0s with no jobs finished.\n\nStill running:\n- cm_slow (Code Mode script"), "{capped}");
        assert!(app.jobs.cancel_quiet("cm_slow"));
    }

    // "claims a finished job at most once across concurrent waits".
    {
        let session = env.session(None).await;
        let (open, gate) = oneshot::channel();
        let id = env.script(&session, gate, ToolResult::text("claimed-once")).await;
        let first = holding(&app, &session).await;
        let second = holding(&app, &session).await;
        open.send(()).unwrap();
        let outputs = [tokio::time::timeout(LIMIT, first).await.unwrap().unwrap(), tokio::time::timeout(LIMIT, second).await.unwrap().unwrap()];
        assert_eq!(outputs.iter().filter(|output| output.contains("claimed-once")).count(), 1, "{outputs:?}");
        assert_eq!(outputs.iter().filter(|output| output.contains("No background jobs")).count(), 1, "{outputs:?}");
        env.gone(&id).await;
        assert!(env.notices(&session, &id).is_empty());
    }

    // "delivers the background notice when a wait is interrupted": the job finishes while a wait holds it, and the
    // wait is dropped before it can claim the result.
    {
        let session = env.session(None).await;
        let (open, gate) = oneshot::channel();
        let id = env.script(&session, gate, ToolResult::text("delivered-after-interrupt")).await;
        let (held, holds) = oneshot::channel();
        let waiting = {
            let (app, session) = (app.clone(), session.clone());
            tokio::spawn(async move {
                wait_tool::wait_with(&app, &session, MAX_WAIT, async move {
                    let _ = held.send(());
                    futures::future::pending::<()>().await;
                })
                .await
            })
        };
        tokio::time::timeout(LIMIT, holds).await.unwrap().unwrap();
        open.send(()).unwrap();
        let completed = async {
            while app.jobs.get(&id).is_none_or(|info| info.status != JobStatus::Completed) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(LIMIT, completed).await.unwrap();
        // Held: the notice waits for the wait to let go.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(env.notices(&session, &id).is_empty());
        waiting.abort();
        env.gone(&id).await;
        let notices = env.notices(&session, &id);
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0]["text"].as_str().unwrap().contains("delivered-after-interrupt"));
    }
}
