//! 2.4.5's core opt-ins as a location loads them: `home_memory` (`home-memory.test.ts`, with 2.4.6's maintenance
//! fixes of #67230), `project_overlay`
//! (`config/overlay.test.ts`) and the `sqlite_fts` plugin wiring (`opencode.config.session-search` starting the build,
//! `opencode.tool.session-search` adding `opencode.session.search`/`read` for Code Mode). Each stays off unless its
//! flag is on, as in a release build. The home memory tick runs its sessions against a mock OpenAI-compatible
//! provider on 127.0.0.1.

use std::path::Path;
use std::sync::Arc;

use oc_core::{app::App, runner::Engine};
use serde_json::{Value, json};

struct NoStore;
#[async_trait::async_trait]
impl oc_tools::websearch::WebSearchStore for NoStore {
    async fn kv_get(&self, _: &str) -> Option<Value> {
        None
    }
    async fn kv_set(&self, _: &str, _: Value) {}
    async fn kv_remove(&self, _: &str) {}
    async fn api_key(&self, _: &str) -> Option<String> {
        None
    }
}

fn write(file: &Path, content: &str) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, content).unwrap();
}

fn skill(name: &str, description: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n# {name}\n")
}

/// One app per scenario, each with its own folders, so a flag set in one global config can't leak into another.
async fn boot(root: &Path, global_config: Value) -> (Arc<App>, Arc<Engine>) {
    let g = |p: &str| {
        let d = root.join(p);
        std::fs::create_dir_all(&d).unwrap();
        d
    };
    let global = oc_util::Global {
        home: g("home"),
        data: g("data"),
        cache: g("cache"),
        config: g("config"),
        state: g("state"),
        tmp: g("tmp"),
        bin: g("bin"),
        log: g("log"),
        repos: g("repos"),
    };
    write(&global.config.join("opencode.json"), &global_config.to_string());
    let db = oc_storage::Database::memory().unwrap();
    let app = App::new(global, db, "2.4.5");
    let http = reqwest::Client::new();
    let services = oc_tools::tools::Services {
        formatter: Arc::new(oc_tools::formatter::Formatter::new()),
        ripgrep: Arc::new(oc_tools::ripgrep::Ripgrep::new(app.global.bin.clone(), http.clone())),
        shell: oc_tools::shell::service::ShellService::new(app.global.data.clone(), None),
        websearch: Arc::new(oc_tools::websearch::WebSearch::new(Arc::new(NoStore), http.clone())),
        http,
    };
    let engine = Engine::new(app.clone(), &services);
    (app, engine)
}

#[tokio::test]
async fn opt_ins_stay_off_without_their_flags_and_load_with_them() {
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_DISABLE_FILEWATCHER", "1");
        std::env::remove_var("OPENCODE_FLAGS");
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = oc_util::fs::canonicalize(tmp.path()).unwrap();

    // ---- home_memory: "gives sessions across projects the same personal workspace"
    let (app, engine) = boot(&root.join("on"), json!({"experimental": {"home_memory": true, "project_overlay": true, "sqlite_fts": true}})).await;
    let project = root.join("on-project");
    std::fs::create_dir_all(&project).unwrap();
    let home = engine.location(&app.global.home.display().to_string()).await.unwrap();
    let located = engine.location(&project.display().to_string()).await.unwrap();
    let files = |list: Vec<oc_core::reference::Info>| list.into_iter().find(|r| r.name == "files");
    let home_files = files(app.plugins.references(&home, &app.global).await).expect("files at home");
    let project_files = files(app.plugins.references(&located, &app.global).await).expect("files in a project");
    let directory = home_files.path.clone();
    assert!(Path::new(&directory).ends_with(Path::new("data").join("files")), "{directory}");
    assert_eq!(project_files.path, home_files.path);
    let description = home_files.description.clone().unwrap_or_default();
    assert!(description.contains(&Path::new(&directory).join("memory").join("projects").display().to_string()), "{description}");
    assert!(description.contains(&Path::new(&directory).join("scripts").display().to_string()), "{description}");
    assert!(description.contains(&Path::new("config").join("skills").join("<name>").join("SKILL.md").display().to_string()), "{description}");
    let mut folders: Vec<String> =
        std::fs::read_dir(&directory).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    folders.sort();
    assert_eq!(folders, ["docs", "memory", "scripts"]);
    assert!(Path::new(&directory).join("memory").join("projects").is_dir());

    // ---- sqlite_fts: the config plugin lets the build go, the tool plugin adds the two Code Mode tools.
    assert!(app.search_build.is_started());
    let mcp = engine.mcp(&located).await;
    let registry = engine.base_registry(&located, &mcp).await;
    let search: Vec<(String, Option<String>, bool)> = registry
        .list()
        .into_iter()
        .filter(|(_, tool)| oc_core::session_search::tools::is_search_tool(tool.as_ref()))
        .map(|(_, tool)| (tool.name().to_string(), tool.options().namespace.clone(), tool.options().codemode))
        .collect();
    assert_eq!(
        search,
        [("search".to_string(), Some("opencode.session".to_string()), true), ("read".to_string(), Some("opencode.session".to_string()), true)]
    );
    assert_eq!(
        oc_core::plugins::tool_plugin(registry.list().iter().find(|(_, t)| t.name() == "search").unwrap().1.as_ref()),
        Some("opencode.tool.session-search")
    );

    // ---- project_overlay: "loads skills, agents and config for its project only and wins over the repo"
    let repo = root.join("repo");
    let other = root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    write(&repo.join(".opencode/skills/shared/SKILL.md"), &skill("shared", "from repo"));
    write(&repo.join(".opencode/agents/reviewer.md"), "---\ndescription: from repo\n---\nrepo");
    write(&repo.join(".opencode/opencode.json"), &json!({"agents": {"helper": {"description": "from repo"}}}).to_string());
    let id = oc_core::project::resolve(&repo).await.id;
    let overlay = app.global.config.join("project").join(&id);
    write(&overlay.join("skills/shared/SKILL.md"), &skill("shared", "from overlay"));
    write(&overlay.join("skills/personal/SKILL.md"), &skill("personal", "from overlay"));
    write(&overlay.join("agents/reviewer.md"), "---\ndescription: from overlay\n---\noverlay");
    write(
        &overlay.join("opencode.json"),
        &json!({"agents": {"helper": {"description": "from overlay"}, "mine": {"description": "mine"}}}).to_string(),
    );
    let loaded = engine.location(&repo.display().to_string()).await.unwrap();
    let skills = oc_core::skills::list(&loaded, &app.global, "2.4.5").await;
    let skill_of = |name: &str| skills.iter().find(|s| s.name == name).and_then(|s| s.description.clone());
    assert_eq!(skill_of("personal").as_deref(), Some("from overlay"));
    assert_eq!(skill_of("shared").as_deref(), Some("from overlay"));
    let agents = loaded.agents(&app.global.home);
    let agent_of = |id: &str| agents.list().into_iter().find(|a| a.id == id).and_then(|a| a.description.clone());
    assert_eq!(agent_of("reviewer").as_deref(), Some("from overlay"));
    assert_eq!(agent_of("helper").as_deref(), Some("from overlay"));
    assert_eq!(agent_of("mine").as_deref(), Some("mine"));
    // The overlay is a source like the repo's own `.opencode` dirs, so it is watched and its files reload the config.
    assert!(loaded.sources.project.iter().any(|r| r.path == overlay));
    assert!(loaded.inputs.contains(&overlay.join("opencode.json")));
    let elsewhere = engine.location(&other.display().to_string()).await.unwrap();
    let skills = oc_core::skills::list(&elsewhere, &app.global, "2.4.5").await;
    assert!(!skills.iter().any(|s| s.name == "personal"));
    assert!(!elsewhere.agents(&app.global.home).list().into_iter().any(|a| a.id == "mine"));

    // ---- "stays off when the flag is off"
    let (app, engine) = boot(&root.join("off"), json!({})).await;
    let project = root.join("off-project");
    std::fs::create_dir_all(&project).unwrap();
    let home = engine.location(&app.global.home.display().to_string()).await.unwrap();
    let located = engine.location(&project.display().to_string()).await.unwrap();
    assert!(files(app.plugins.references(&home, &app.global).await).is_none());
    assert!(files(app.plugins.references(&located, &app.global).await).is_none());
    assert!(!oc_core::home_memory::directory(&app.global).exists());
    assert!(!app.search_build.is_started());
    let mcp = engine.mcp(&located).await;
    let registry = engine.base_registry(&located, &mcp).await;
    assert!(!registry.list().iter().any(|(_, tool)| oc_core::session_search::tools::is_search_tool(tool.as_ref())));
    // "leaves the overlay alone when project_overlay is off"
    let repo = root.join("off-repo");
    write(&repo.join(".opencode/opencode.json"), &json!({"experimental": {"project_overlay": false}}).to_string());
    let id = oc_core::project::resolve(&repo).await.id;
    let overlay = app.global.config.join("project").join(&id);
    write(&overlay.join("skills/personal/SKILL.md"), &skill("personal", "from overlay"));
    write(&overlay.join("opencode.json"), &json!({"agents": {"mine": {"description": "mine"}}}).to_string());
    let loaded = engine.location(&repo.display().to_string()).await.unwrap();
    assert!(!oc_core::skills::list(&loaded, &app.global, "2.4.5").await.iter().any(|s| s.name == "personal"));
    assert!(!loaded.agents(&app.global.home).list().into_iter().any(|a| a.id == "mine"));
}

fn sse(text: &str) -> axum::response::Response {
    let chunks = [
        json!({"id": "c", "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}}]}),
        json!({"id": "c", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
               "usage": {"prompt_tokens": 10, "completion_tokens": 7, "total_tokens": 17}}),
    ];
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    axum::response::Response::builder().header("content-type", "text/event-stream").body(axum::body::Body::from(body)).unwrap()
}

/// A mock OpenAI-compatible provider on 127.0.0.1 that answers every request with the same text.
async fn mock_provider() -> u16 {
    let router = axum::Router::new().route("/v1/chat/completions", axum::routing::post(|| async { sse("Done.") }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    port
}

/// The daily maintenance: the first tick marks where to start, a tick within the day does nothing, and a tick a day
/// on prompts an archived "Memory maintenance" session in the home directory, tagged `homeMemoryMaintenance`, with
/// the conversations since, which runs against the mock provider; each later day gets a fresh one (2.4.6), and a day
/// with nothing new only moves the mark.
#[tokio::test]
async fn home_memory_runs_a_daily_maintenance_session_archived_in_home() {
    let tmp = tempfile::tempdir().unwrap();
    let root = oc_util::fs::canonicalize(tmp.path()).unwrap();
    let port = mock_provider().await;
    let (app, engine) = boot(&root, json!({
        "experimental": {"home_memory": true},
        "model": "mock/m1",
        "providers": {"mock": {
            "name": "Mock",
            "package": "@opencode/ai/providers/openai-compatible",
            "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
            "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
        }}
    }))
    .await;
    engine.install();
    let idle = |id: String| {
        let app = app.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            tokio::time::timeout(std::time::Duration::from_secs(60), app.coordinator().await_idle(&id)).await.unwrap();
        }
    };
    let state_key = format!("{}state/global", oc_plugin::storage::namespace(oc_core::home_memory::PLUGIN_ID));
    let project = root.join("work");
    std::fs::create_dir_all(&project).unwrap();
    let at = oc_schema::types::LocationRef { directory: project.display().to_string(), workspace_id: None };
    let session = app
        .sessions
        .create(oc_core::session::CreateInput { location: Some(at), title: Some("Fix the login page".into()), ..Default::default() })
        .await
        .unwrap();
    app.sessions
        .prompt(&session.id, oc_core::session::PromptInput { text: "The login button is misaligned on mobile".into(), ..Default::default() })
        .await
        .unwrap();
    app.coordinator().wake(&session.id, oc_core::inbox::Scope::Input);
    idle(session.id.clone()).await;

    const DAY: i64 = 24 * 60 * 60 * 1000;
    let now = oc_storage::db::now_ms();
    let start = now - 2 * DAY;
    // Loading the work location started the hourly tick, whose first run marked the real time; start over from a
    // mark two days back. The next background run is an hour away.
    app.db.kv_remove(&state_key).unwrap();
    oc_core::home_memory::tick(&app, start).await.unwrap();
    assert_eq!(app.db.kv_get(&state_key).unwrap(), Some(json!({"last": start})));
    oc_core::home_memory::tick(&app, start + 60 * 60 * 1000).await.unwrap();
    assert_eq!(app.db.kv_get(&state_key).unwrap(), Some(json!({"last": start})));

    oc_core::home_memory::tick(&app, start + DAY).await.unwrap();
    let state = app.db.kv_get(&state_key).unwrap().unwrap();
    let maintenance = state["session"].as_str().expect("a maintenance session").to_string();
    idle(maintenance.clone()).await;
    assert_eq!(state, json!({"session": maintenance, "last": start + DAY}));
    let info = app.sessions.get(&maintenance).unwrap();
    assert_eq!(info.title.as_deref(), Some("Memory maintenance"));
    assert!(info.time.archived.is_some());
    assert_eq!(Path::new(&info.location.directory), app.global.home.as_path());
    assert_eq!(info.metadata.as_ref().and_then(|m| m.get("homeMemoryMaintenance")), Some(&json!(true)));
    let texts = |id: &str| -> Vec<String> {
        app.db
            .session_messages(id)
            .unwrap()
            .into_iter()
            .filter_map(|(_, m)| match m {
                oc_schema::Message::User { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    };
    let prompts = texts(&maintenance);
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert!(prompts[0].contains("<conversation title=\"Fix the login page\""), "{}", prompts[0]);
    assert!(prompts[0].contains("The login button is misaligned on mobile"));
    assert!(prompts[0].contains(&format!("Your personal workspace is {}, with memory/", oc_core::home_memory::directory(&app.global).display())));
    assert!(prompts[0].contains(&oc_core::home_memory::skills(&app.global).display().to_string()));

    // A day on, a fresh session takes the next run; no run reads a maintenance session.
    oc_core::home_memory::tick(&app, start + 2 * DAY + 1).await.unwrap();
    let state = app.db.kv_get(&state_key).unwrap().unwrap();
    let second = state["session"].as_str().expect("a second maintenance session").to_string();
    assert_ne!(second, maintenance);
    idle(second.clone()).await;
    assert_eq!(texts(&maintenance).len(), 1);
    let prompts = texts(&second);
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("The login button is misaligned on mobile"));
    assert!(!prompts[0].contains("Memory maintenance\""));
    // With nothing new since, a day on only moves the mark.
    oc_core::home_memory::tick(&app, now + 3 * DAY).await.unwrap();
    assert_eq!(app.db.kv_get(&state_key).unwrap(), Some(json!({"session": second, "last": now + 3 * DAY})));
    assert_eq!(texts(&second).len(), 1);
}

fn mock_config(port: u16) -> Value {
    json!({
        "experimental": {"home_memory": true},
        "model": "mock/m1",
        "providers": {"mock": {
            "name": "Mock",
            "package": "@opencode/ai/providers/openai-compatible",
            "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
            "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
        }}
    })
}

fn user_texts(app: &App, id: &str) -> Vec<String> {
    app.db
        .session_messages(id)
        .unwrap()
        .into_iter()
        .filter_map(|(_, m)| match m {
            oc_schema::Message::User { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

fn maintenance_sessions(app: &App) -> Vec<String> {
    app.db
        .with(|c| {
            let mut s = c.prepare(
                "SELECT id FROM session_v2 WHERE json_extract(metadata, '$.homeMemoryMaintenance') = 1 ORDER BY time_created, id",
            )?;
            s.query_map([], |r| r.get(0))?.collect()
        })
        .unwrap()
}

/// "retries without advancing state.last or orphaning sessions, then creates fresh tagged sessions per cycle": a
/// prompt that fails leaves the watermark where it was and remembers the session as `pending`, the retry reuses it,
/// the accepted prompt moves the watermark and clears `pending`, and the next cycle creates a new session and leaves
/// the earlier one out by its tag alone.
#[tokio::test]
async fn home_memory_retries_a_failed_prompt_with_its_pending_session() {
    let tmp = tempfile::tempdir().unwrap();
    let root = oc_util::fs::canonicalize(tmp.path()).unwrap();
    let port = mock_provider().await;
    let (app, engine) = boot(&root, mock_config(port)).await;
    engine.install();
    let idle = |id: String| {
        let app = app.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            tokio::time::timeout(std::time::Duration::from_secs(60), app.coordinator().await_idle(&id)).await.unwrap();
        }
    };
    let state_key = format!("{}state/global", oc_plugin::storage::namespace(oc_core::home_memory::PLUGIN_ID));
    let project = root.join("work");
    std::fs::create_dir_all(&project).unwrap();
    let at = oc_schema::types::LocationRef { directory: project.display().to_string(), workspace_id: None };
    let recent = app
        .sessions
        .create(oc_core::session::CreateInput { location: Some(at), title: Some("Recent chat".into()), ..Default::default() })
        .await
        .unwrap();
    app.sessions
        .prompt(&recent.id, oc_core::session::PromptInput { text: "Remember that I prefer concise replies.".into(), ..Default::default() })
        .await
        .unwrap();
    app.coordinator().wake(&recent.id, oc_core::inbox::Scope::Input);
    idle(recent.id.clone()).await;

    // Every prompt fails while this trigger stands.
    app.db
        .with(|c| c.execute_batch("CREATE TRIGGER fail_prompts BEFORE INSERT ON session_inbox BEGIN SELECT RAISE(ABORT, 'prompt failed'); END;"))
        .unwrap();
    let now = oc_storage::db::now_ms();
    app.db.kv_set(&state_key, &json!({"last": 0})).unwrap();
    assert!(oc_core::home_memory::tick(&app, now).await.is_err());
    assert!(oc_core::home_memory::tick(&app, now).await.is_err());
    let created = maintenance_sessions(&app);
    assert_eq!(created.len(), 1, "{created:?}");
    let first = created[0].clone();
    assert_eq!(app.db.kv_get(&state_key).unwrap(), Some(json!({"last": 0, "pending": first})));
    assert!(app.sessions.get(&first).unwrap().time.archived.is_some());

    // The retry prompts the pending session, then moves the mark and clears `pending`; a tick right after does nothing.
    app.db.with(|c| c.execute_batch("DROP TRIGGER fail_prompts;")).unwrap();
    oc_core::home_memory::tick(&app, now).await.unwrap();
    assert_eq!(app.db.kv_get(&state_key).unwrap(), Some(json!({"session": first, "last": now})));
    idle(first.clone()).await;
    assert_eq!(user_texts(&app, &first).len(), 1);
    oc_core::home_memory::tick(&app, now).await.unwrap();
    assert_eq!(user_texts(&app, &first).len(), 1);
    assert_eq!(maintenance_sessions(&app).len(), 1);

    // The next cycle gets a new session; the first one (updated, with user text, not named in the state) stays out
    // by its tag.
    app.db.kv_set(&state_key, &json!({"session": "ses_unrelated_old", "last": 0})).unwrap();
    oc_core::home_memory::tick(&app, now).await.unwrap();
    let created = maintenance_sessions(&app);
    assert_eq!(created.len(), 2);
    let second = app.db.kv_get(&state_key).unwrap().unwrap()["session"].as_str().unwrap().to_string();
    assert_eq!(second, created[1]);
    assert_ne!(second, first);
    idle(second.clone()).await;
    let prompt = user_texts(&app, &second).remove(0);
    assert!(prompt.contains("Remember that I prefer concise replies."));
    assert!(!prompt.contains("<conversation title=\"Memory maintenance\""), "{prompt}");
    assert_eq!(prompt.matches("Daily maintenance of your personal workspace").count(), 1);
}

/// "activates cold global.home from a project location without deadlocking and queues a tagged archived session":
/// loading only a project, with the home location not loaded yet, runs the tick, whose prompt loads the home location
/// while the tick holds the maintenance lock.
#[tokio::test]
async fn home_memory_activates_a_cold_home_from_a_project_without_deadlocking() {
    let tmp = tempfile::tempdir().unwrap();
    let root = oc_util::fs::canonicalize(tmp.path()).unwrap();
    let port = mock_provider().await;
    let (app, engine) = boot(&root, mock_config(port)).await;
    engine.install();
    let state_key = format!("{}state/global", oc_plugin::storage::namespace(oc_core::home_memory::PLUGIN_ID));
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let two_days_ago = oc_storage::db::now_ms() - 2 * 24 * 60 * 60 * 1000;
    app.db.kv_set(&state_key, &json!({"last": two_days_ago})).unwrap();
    let now = oc_storage::db::now_ms();
    let message: oc_schema::Message = serde_json::from_value(json!({
        "type": "user", "id": "msg_hm_user_1", "text": "Please remember my preferred test command.", "time": {"created": now - 1_000}
    }))
    .unwrap();
    app.db
        .with(|c| {
            c.execute("INSERT OR IGNORE INTO project (id, worktree, sandboxes, time_created, time_updated) VALUES ('global', ?1, '[]', 0, 0)", [project.display().to_string()])?;
            c.execute(
                "INSERT INTO session_v2 (id, project_id, slug, directory, title, version, time_created, time_updated) VALUES ('ses_home_mem_recent', 'global', 'ses_home_mem_recent', ?1, 'Project chat', 'test', ?2, ?2)",
                rusqlite::params![project.display().to_string(), now - 1_000],
            )?;
            c.execute(
                "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES ('msg_hm_user_1', 'ses_home_mem_recent', 'user', 1, ?1, ?1, ?2)",
                rusqlite::params![now - 1_000, message.to_row_data()],
            )
        })
        .unwrap();

    engine.location(&project.display().to_string()).await.unwrap();
    let committed = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if let Some(state) = app.db.kv_get(&state_key).unwrap()
                && let (Some(session), Some(last)) = (state["session"].as_str(), state["last"].as_i64())
                && last > two_days_ago
            {
                return session.to_string();
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the home memory tick deadlocked or timed out");
    let info = app.sessions.get(&committed).unwrap();
    assert!(info.time.archived.is_some());
    assert!(oc_core::home_memory::is_maintenance_session(info.metadata.as_ref()));
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    tokio::time::timeout(std::time::Duration::from_secs(60), app.coordinator().await_idle(&committed)).await.unwrap();
    let prompts = user_texts(&app, &committed);
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("Please remember my preferred test command."));
}
