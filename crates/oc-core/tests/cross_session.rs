//! `opencode.tool.cross-session` (`tool/plugin/cross-session.ts`, 2.6.4): `opencode.session.create` and
//! `opencode.session.prompt` (tool-cross-session.test.ts), and `Session.FolderNotFoundError` for a child of a session
//! whose folder is gone (session-create.test.ts, #70244).

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use oc_core::app::App;
use oc_core::session::{CreateInput, SessionError};
use oc_schema::types::LocationRef;
use oc_storage::Database;
use oc_tools::host::{PermissionError, PermissionRequest, ToolHost};
use oc_tools::tool::{Tool, ToolConfig};
use oc_tools::ToolContext;
use serde_json::{json, Value};

struct NoHost;

#[async_trait]
impl ToolHost for NoHost {
    async fn ask_permission(&self, _request: PermissionRequest) -> Result<(), PermissionError> {
        Ok(())
    }
}

fn context(dir: &Path, session: &str, depth: Option<u64>) -> ToolContext {
    ToolContext {
        codemode: true,
        parent_call_id: None,
        calls: None,
        session_id: session.into(),
        message_id: "msg_cross".into(),
        call_id: "call_cross".into(),
        agent: "build".into(),
        directory: dir.to_path_buf(),
        worktree: dir.to_path_buf(),
        project_id: "prj".into(),
        workspace_id: None,
        global: Arc::new(oc_util::Global::resolve()),
        cancel: tokio_util::sync::CancellationToken::new(),
        stop: Default::default(),
        progress: Arc::new(|_| {}),
        config: Arc::new(ToolConfig { subagent_depth: depth, ..Default::default() }),
        host: Arc::new(NoHost),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cross_session_tools() {
    let root = tempfile::tempdir().unwrap();
    for (k, v) in [("XDG_DATA_HOME", "data"), ("XDG_CONFIG_HOME", "config"), ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache")] {
        // SAFETY: the only test in this binary.
        unsafe { std::env::set_var(k, root.path().join(v)) };
    }
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", root.path().join("home"));
    }
    let dir = root.path().join("project");
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let global = oc_util::Global::acquire().unwrap();
    let db = Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.6.4");
    let tools = oc_core::cross_session::tools(&app);
    let (create, prompt) = (tools[0].clone(), tools[1].clone());
    assert!(create.options().pinned && create.options().codemode);
    assert!(!prompt.options().pinned && prompt.options().codemode);

    let session = |parent: Option<&str>| {
        let app = app.clone();
        let location = parent.is_none().then(|| LocationRef { directory: dir.display().to_string(), workspace_id: None });
        let parent_id = parent.map(str::to_string);
        async move { app.sessions.create(CreateInput { parent_id, location, ..Default::default() }).await.unwrap().id }
    };
    let run = |tool: &Arc<dyn Tool>, caller: &str, input: Value, depth: Option<u64>| {
        let tool = tool.clone();
        let ctx = context(&dir, caller, depth);
        async move { tool.execute(input, ctx).await.map(|r| r.output.unwrap()).map_err(|e| e.model_message()) }
    };
    let origin = |session: &str| -> Vec<Value> {
        oc_core::inbox::list(&app.bus, session).unwrap().into_iter().map(|row| row.payload["metadata"]["sessionOrigin"].clone()).collect()
    };

    // "create delivers its prompt with the calling session as the origin"
    let caller = session(None).await;
    let created = run(&create, &caller, json!({ "prompt": "hi" }), None).await.unwrap();
    assert_eq!(created["directory"], json!(dir.display().to_string()));
    let new = created["sessionID"].as_str().unwrap().to_string();
    assert_eq!(origin(&new), [json!({ "sessionID": caller })]);
    assert_eq!(app.sessions.get(&new).unwrap().agent.as_deref(), Some("build"));
    // A directory that doesn't exist is refused.
    let missing = run(&create, &caller, json!({ "directory": "nowhere" }), None).await.unwrap_err();
    assert_eq!(missing, format!("Directory does not exist: {}", dir.join("nowhere").display()));

    // "create refuses an agent that can't run a session"
    let refused = run(&create, &caller, json!({ "agent": "compaction" }), None).await.unwrap_err();
    assert!(refused.contains("Agent compaction can't run a session."), "{refused}");
    let refused = run(&create, &caller, json!({ "agent": "explore" }), None).await.unwrap_err();
    assert!(refused.contains("Agent explore can't run a session."), "{refused}");

    // "prompt delivers to the caller itself and to a subagent"
    let caller = session(None).await;
    let subagent = session(Some(&caller)).await;
    let to = |target: &str| json!({ "sessionID": target, "text": "hi" });
    assert_eq!(run(&prompt, &caller, to(&caller), None).await, Ok(json!({ "delivered": true })));
    assert_eq!(origin(&caller), [json!({ "sessionID": caller })]);
    assert_eq!(run(&prompt, &caller, to(&subagent), None).await, Ok(json!({ "delivered": true })));
    // `queue` waits for the session's current work.
    run(&prompt, &caller, json!({ "sessionID": subagent, "text": "later", "queue": true }), None).await.unwrap();
    let deliveries: Vec<_> = oc_core::inbox::list(&app.bus, &subagent).unwrap().into_iter().map(|row| row.delivery).collect();
    assert_eq!(deliveries, [oc_schema::event::Delivery::Steer, oc_schema::event::Delivery::Queue]);
    let unknown = run(&prompt, &caller, to("ses_missing"), None).await.unwrap_err();
    assert_eq!(unknown, "Unable to prompt session ses_missing");

    // "prompt from a subagent reaches its parent and another top-level session"
    let parent = session(None).await;
    let other = session(None).await;
    let subagent = session(Some(&parent)).await;
    assert_eq!(run(&prompt, &subagent, to(&parent), None).await, Ok(json!({ "delivered": true })));
    assert_eq!(run(&prompt, &subagent, to(&other), None).await, Ok(json!({ "delivered": true })));

    // "refuses a subagent caller at the subagent depth limit"
    let subagent = session(Some(&session(None).await)).await;
    let nested = session(Some(&subagent)).await;
    assert_eq!(run(&create, &subagent, json!({}), Some(2)).await.unwrap()["directory"], json!(dir.display().to_string()));
    let limit = |n: u64| format!("Subagent depth limit reached ({n}), so this session can't reach other sessions. Put the result in your final response instead.");
    assert_eq!(run(&create, &nested, json!({}), Some(2)).await, Err(limit(2)));
    assert_eq!(run(&create, &nested, json!({}), None).await, Err(limit(2)));
    assert_eq!(run(&create, &subagent, json!({}), Some(1)).await, Err(limit(1)));
    assert_eq!(run(&prompt, &subagent, to(&caller), Some(1)).await, Err(limit(1)));

    // session-create.test.ts "inherits location from an existing parent, and refuses once its folder is gone"
    let gone = root.path().join("worktree");
    std::fs::create_dir_all(&gone).unwrap();
    let gone = gone.canonicalize().unwrap();
    let parent = app
        .sessions
        .create(CreateInput { location: Some(LocationRef { directory: gone.display().to_string(), workspace_id: None }), ..Default::default() })
        .await
        .unwrap();
    let child = session(Some(&parent.id)).await;
    assert_eq!(app.sessions.get(&child).unwrap().location, parent.location);
    std::fs::remove_dir_all(&gone).unwrap();
    let error = app.sessions.create(CreateInput { parent_id: Some(parent.id.clone()), ..Default::default() }).await.unwrap_err();
    assert!(matches!(&error, SessionError::FolderNotFound(d) if *d == parent.location.directory), "{error:?}");
    assert_eq!(
        error.to_string(),
        format!(
            "Session folder {} no longer exists. Move this session to an existing folder with session.move or recreate it, then retry.",
            parent.location.directory
        )
    );
}
