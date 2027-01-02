//! What a session may do comes from the config of its own project, whatever other projects the server works in at the
//! same time (`Permission.Service` and `Agent.Service` are a location's own).

use std::path::Path;
use std::sync::Arc;

use oc_core::app::App;
use oc_core::permission::{AssertInput, Reply};
use oc_core::runner::Engine;
use oc_core::session::CreateInput;
use oc_schema::types::{Effect, LocationRef};
use serde_json::json;

async fn session(app: &Arc<App>, directory: &Path) -> String {
    let location = Some(LocationRef { directory: directory.display().to_string(), workspace_id: None });
    app.sessions.create(CreateInput { location, ..Default::default() }).await.unwrap().id
}

fn shell(session_id: &str) -> AssertInput {
    AssertInput {
        id: None,
        session_id: session_id.into(),
        action: "shell".into(),
        resources: vec!["rm build".into()],
        save: Some(vec!["rm *".into()]),
        metadata: None,
        source: None,
        agent: Some("build".into()),
        location: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_project_decides_its_own_requests() {
    let root = tempfile::tempdir().unwrap();
    for (k, v) in [("XDG_DATA_HOME", "data"), ("XDG_CONFIG_HOME", "config"), ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache")] {
        // SAFETY: the only test in this binary.
        unsafe { std::env::set_var(k, root.path().join(v)) };
    }
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", root.path().join("home"));
    }
    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.6.7");
    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
    let project = |name: &str, shell: &str| {
        let directory = root.path().join(name);
        std::fs::create_dir_all(&directory).unwrap();
        let directory = oc_core::location::canonical_directory(&directory.canonicalize().unwrap().display().to_string());
        let config = json!({ "permission": { "*": "allow", "shell": shell } });
        std::fs::write(Path::new(&directory).join("opencode.json"), config.to_string()).unwrap();
        std::path::PathBuf::from(directory)
    };
    let (open, closed, asking, late) = (project("open", "allow"), project("closed", "deny"), project("asking", "ask"), project("late", "deny"));
    let (a, b, c, d) = (session(&app, &open).await, session(&app, &closed).await, session(&app, &asking).await, session(&app, &late).await);
    let effect = async |session_id: &str| app.permissions.ask(shell(session_id)).await.unwrap().1;

    // Whichever project was worked in last, each one's own rules decide.
    for last in [&open, &closed, &asking] {
        engine.use_location_agents(&last.display().to_string()).await.unwrap();
        assert_eq!(effect(&a).await, Effect::Allow, "after {last:?}");
        assert_eq!(effect(&b).await, Effect::Deny, "after {last:?}");
        assert_eq!(effect(&c).await, Effect::Ask, "after {last:?}");
    }

    // A project nothing has loaded yet is loaded before its request is decided.
    engine.use_location_agents(&open.display().to_string()).await.unwrap();
    assert_eq!(effect(&d).await, Effect::Deny);

    // "Always" in one project leaves what waits in another alone.
    app.permissions.list().iter().for_each(|request| assert_eq!(request.session_id, c));
    let waiting = app.permissions.list().len();
    let other = project("other", "ask");
    let e = session(&app, &other).await;
    // Folders outside a repository share saved approvals, so this one is for another command.
    let echo = AssertInput { resources: vec!["echo hi".into()], save: Some(vec!["echo *".into()]), ..shell(&e) };
    let (always, asked) = app.permissions.ask(echo).await.unwrap();
    assert_eq!(asked, Effect::Ask);
    engine.use_location_agents(&open.display().to_string()).await.unwrap();
    app.permissions.reply(&always, Reply::Always, None).await.unwrap();
    assert_eq!(app.permissions.list().len(), waiting, "another project's requests were approved");

    // A request made from another location than the session's own (an automation of the project it moved away from)
    // is decided there.
    let from = AssertInput { location: Some(closed.display().to_string()), ..shell(&a) };
    assert_eq!(app.permissions.ask(from).await.unwrap().1, Effect::Deny);

    // Rules that can't be loaded allow nothing.
    let gone = project("gone", "allow");
    let f = session(&app, &gone).await;
    std::fs::remove_dir_all(&gone).unwrap();
    assert_eq!(effect(&f).await, Effect::Deny);
}
