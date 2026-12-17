//! Write-only environment secrets (2.5.1 #68325, `core/test/env-secret.test.ts`), opt-in only (`env_secrets`): the
//! store (rotation keeping the ID, a project's secrets cascading with it, retired values still scrubbed, no value in
//! any summary or event, the refusals), and with a session at a location that turns the flag on: secrets injected
//! into shell commands and scrubbed from their output (raw and base64, and in 12-byte pages), from other tools'
//! results and failures, `request_secret` (already set, set through the form, declined, cancelled, still unset) and
//! the `core/secrets` instructions. With the flag off nothing of it happens. Every secret is a throwaway value.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::{Router, body::Body, response::Response, routing::post};
use oc_core::{
    app::App,
    env_secret::{Error, Invalid},
    inbox::Scope,
    session::{CreateInput, PromptInput},
};
use oc_schema::Message;
use oc_schema::message::{AssistantContent, ToolState};
use oc_schema::types::LocationRef;
use serde_json::{Value, json};

const SECRET: &str = "sk_eleven_live_9876543210";
const REQUESTED: &str = "sk_stripe_live_5555555555";

fn sse(chunks: &[Value]) -> Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

fn tool_call(id: &str, name: &str, arguments: Value) -> Response {
    sse(&[
        json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":""}}]}}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":arguments.to_string()}}]}}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}),
    ])
}

fn text(content: &str) -> Response {
    sse(&[
        json!({"id":"t","choices":[{"index":0,"delta":{"role":"assistant","content":content}}]}),
        json!({"id":"t","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}),
    ])
}

/// Each tool part of a session: its name, whether it completed, and its stored state as JSON.
fn tool_parts(messages: &[Message]) -> Vec<(String, bool, String)> {
    let mut out = Vec::new();
    for message in messages {
        let Message::Assistant(assistant) = message else { continue };
        for part in &assistant.content {
            let AssistantContent::Tool { name, state, .. } = part else { continue };
            let done = matches!(state, ToolState::Completed { .. });
            out.push((name.clone(), done, serde_json::to_string(state).unwrap()));
        }
    }
    out
}

fn invalid(error: Error) -> Invalid {
    match error {
        Error::Invalid(invalid) => invalid,
        Error::Store(e) => panic!("{e}"),
    }
}

#[tokio::test]
async fn env_secrets() {
    let root = std::env::temp_dir().join(format!("oc-env-secrets-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (k, v) in [("XDG_DATA_HOME", "data"), ("XDG_CONFIG_HOME", "config"), ("XDG_STATE_HOME", "state"), ("XDG_CACHE_HOME", "cache")] {
        unsafe { std::env::set_var(k, root.join(v)) };
    }
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", root.join("home"));
        std::env::remove_var("OPENCODE_FLAGS");
    }

    // The model's turns, in order: a shell command printing the secret (POSIX shells only), a file read and a failed
    // read that leak it, `request_secret` five times, then text. Each prompt starts where the last left off.
    let script: Vec<(&str, &str, Value)> = vec![
        ("call_shell", "shell", json!({"command": "printf 'len=%s raw=%s b64=%s\\n' \"${#ELEVENLABS_API_KEY}\" \"$ELEVENLABS_API_KEY\" \"$(printf '%s' \"$ELEVENLABS_API_KEY\" | base64)\"", "description": "Print"})),
        ("call_read", "read", json!({"path": "LEAK"})),
        ("call_read_missing", "read", json!({"path": format!("MISSING/{SECRET}.txt")})),
        ("call_already", "request_secret", json!({"name": "ELEVENLABS_API_KEY"})),
        ("call_cancel", "request_secret", json!({"name": "CANCELLED_KEY"})),
        ("call_unsaved", "request_secret", json!({"name": "UNSAVED_KEY"})),
        ("call_skipped", "request_secret", json!({"name": "SKIPPED_KEY"})),
        ("call_saved", "request_secret", json!({"name": "STRIPE_API_KEY", "reason": "Needed for Stripe CLI"})),
    ];
    let calls = Arc::new(AtomicUsize::new(0));
    let leak = Arc::new(parking_lot::Mutex::new(String::new()));
    let requests = Arc::new(parking_lot::Mutex::new(Vec::<Value>::new()));
    let (c2, l2, r2) = (calls.clone(), leak.clone(), requests.clone());
    let script = Arc::new(script);
    let s2 = script.clone();
    let mock = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::Json<Value>| {
            let is_title = body.0.to_string().contains("You name conversations");
            if !is_title {
                r2.lock().push(body.0.clone());
            }
            // A tool result answers with text, so the step ends; the next prompt takes the next call.
            let last_is_tool = body.0["messages"].as_array().and_then(|m| m.last()).is_some_and(|m| m["role"] == "tool");
            let turn = if is_title || last_is_tool { None } else { Some(c2.fetch_add(1, Ordering::SeqCst)) };
            let leak = l2.lock().clone();
            let script = s2.clone();
            async move {
                let Some(n) = turn else { return text("Done.") };
                match script.get(n) {
                    Some((id, name, args)) => {
                        // The path as JSON string text (backslashes escaped on Windows).
                        let leak = json!(leak).to_string();
                        let leak = &leak[1..leak.len() - 1];
                        let args = args.to_string().replace("MISSING", &format!("{leak}.d")).replace("LEAK", leak);
                        let args = serde_json::from_str::<Value>(&args).unwrap();
                        tool_call(id, name, args)
                    }
                    None => text("Done."),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.5.1");
    let services = oc_tools::tools::Services {
        formatter: Arc::new(oc_tools::formatter::Formatter::new()),
        ripgrep: Arc::new(oc_tools::ripgrep::Ripgrep::new(app.global.bin.clone(), reqwest::Client::new())),
        shell: oc_tools::shell::service::ShellService::new(app.global.data.clone(), None),
        websearch: Arc::new(oc_tools::websearch::WebSearch::new(Arc::new(NoStore), reqwest::Client::new())),
        http: reqwest::Client::new(),
    };
    let engine = oc_core::runner::Engine::new(app.clone(), &services);
    engine.install();
    let secrets = app.plugins.env_secrets.clone();

    let config = |flag: bool| {
        json!({
            "model": "mock/m1",
            "experimental": { "env_secrets": flag },
            "providers": {"mock": {
                "name": "Mock",
                "package": "@opencode/ai/providers/openai-compatible",
                "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
                "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
            }}
        })
        .to_string()
    };
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("opencode.json"), config(true)).unwrap();
    std::fs::write(project.join("leak.txt"), format!("token={SECRET}\n")).unwrap();
    *leak.lock() = project.join("leak.txt").display().to_string();
    let location = LocationRef { directory: project.display().to_string(), workspace_id: None };
    let s = app.sessions.create(CreateInput { location: Some(location.clone()), ..Default::default() }).await.unwrap();
    let project_id = s.project_id.clone();

    // ---- the store (EnvSecret.Service) ------------------------------------------------------------------------
    let mut events = app.bus.subscribe();
    let global = secrets.set("ELEVENLABS_API_KEY", "sk_global_111111", "global", None).unwrap();
    assert_eq!((global.name.as_str(), global.scope.as_str(), global.project_id.as_deref()), ("ELEVENLABS_API_KEY", "global", None));
    assert!(global.id.starts_with("sec_"));
    assert!(!global.to_json().to_string().contains("sk_global_111111"));
    let created = secrets.set("ELEVENLABS_API_KEY", "sk_project_222222", "project", Some(&project_id)).unwrap();
    assert_eq!(created.project_id.as_deref(), Some(project_id.as_str()));
    assert_eq!(secrets.resolve(&project_id).unwrap(), vec![("ELEVENLABS_API_KEY".to_string(), "sk_project_222222".to_string())]);
    // Rotation keeps the ID, and the value it replaced is still scrubbed.
    let rotated = secrets.set("ELEVENLABS_API_KEY", SECRET, "project", Some(&project_id)).unwrap();
    assert_eq!(rotated.id, created.id);
    assert_eq!(
        secrets.redactor(&project_id).text(&format!("sk_project_222222 and {SECRET}")),
        "[REDACTED:ELEVENLABS_API_KEY] and [REDACTED:ELEVENLABS_API_KEY]"
    );
    let listed = secrets.list(Some(&project_id), None).unwrap();
    assert_eq!(listed.iter().map(|s| s.scope.as_str()).collect::<Vec<_>>(), ["global", "project"]);
    let first = loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap();
        if event.kind == "env_secret.updated" {
            break event;
        }
    };
    assert_eq!(first.data, json!({ "name": "ELEVENLABS_API_KEY", "scope": "global" }));
    assert!(first.location.is_none());
    // The refusals, each naming its field.
    let refused = |name: &str, value: &str, scope: &str, project: Option<&str>| invalid(secrets.set(name, value, scope, project).unwrap_err());
    assert_eq!(refused("MY_KEY", "secret_value_1234", "project", None).field, Some("projectID"));
    assert_eq!(refused("MY_KEY", "secret_value_1234", "global", Some("proj_unexpected")).message, "projectID must be omitted for global secrets");
    let reserved = refused("PATH", "/evil/bin", "global", None);
    assert_eq!((reserved.field, reserved.message.as_str()), (Some("name"), "Environment variable name is reserved: PATH"));
    assert_eq!(refused("MY_KEY", "secret_value_1234", "project", Some("prj_missing")).message, "Unknown project: prj_missing");
    assert_eq!(refused("MY_KEY", "a\0b", "global", None).field, Some("value"));
    assert_eq!(invalid(secrets.remove("MY_KEY", "global", Some(&project_id)).unwrap_err()).field, Some("projectID"));
    // Removing nothing is no change.
    secrets.remove("NEVER_SET", "global", None).unwrap();

    // ---- a session with the flag on ---------------------------------------------------------------------------
    let run = |text: &'static str| {
        let app = app.clone();
        let id = s.id.clone();
        async move {
            app.sessions.prompt(&id, PromptInput { text: text.into(), ..Default::default() }).await.unwrap();
            app.coordinator().wake(&id, Scope::Input);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let idle = |app: Arc<App>, id: String| async move {
        tokio::time::timeout(Duration::from_secs(60), app.coordinator().await_idle(&id)).await.unwrap();
    };
    // The forms `request_secret` opens, answered as a client would.
    let forms = Arc::new(parking_lot::Mutex::new(Vec::<Value>::new()));
    {
        let (app, forms, secrets, project_id) = (app.clone(), forms.clone(), secrets.clone(), project_id.clone());
        let mut events = app.bus.subscribe();
        tokio::spawn(async move {
            while let Ok(event) = events.recv().await {
                if event.kind != "form.created" {
                    continue;
                }
                let form = event.data["form"].clone();
                forms.lock().push(form.clone());
                let id = form["id"].as_str().unwrap().to_string();
                let answer = |status: &str| json!({ "status": status, "scope": "project" }).as_object().unwrap().clone();
                match form["metadata"]["name"].as_str().unwrap() {
                    "CANCELLED_KEY" => app.forms.cancel(&id, None).unwrap(),
                    "UNSAVED_KEY" => app.forms.reply(&id, answer("saved")).unwrap(),
                    "SKIPPED_KEY" => app.forms.reply(&id, answer("skipped")).unwrap(),
                    _ => {
                        secrets.set("STRIPE_API_KEY", REQUESTED, "project", Some(&project_id)).unwrap();
                        app.forms.reply(&id, answer("saved")).unwrap();
                    }
                }
            }
        });
    }

    let mut expected = Vec::new();
    if cfg!(unix) {
        expected.push("shell");
    } else {
        // The shell turn is POSIX-only: skip it.
        calls.fetch_add(1, Ordering::SeqCst);
    }
    expected.extend(["read", "read", "request_secret", "request_secret", "request_secret", "request_secret", "request_secret"]);
    for _ in 0..expected.len() {
        run("next").await;
        idle(app.clone(), s.id.clone()).await;
    }
    let messages: Vec<Message> = app.db.session_messages(&s.id).unwrap().into_iter().map(|(_, m)| m).collect();
    let parts = tool_parts(&messages);
    assert_eq!(parts.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), expected, "{parts:#?}");
    // What the tools gave back never holds a value (the model's own input is kept as sent, as in 2.5.1).
    for (name, _, state) in &parts {
        let mut state: Value = serde_json::from_str(state).unwrap();
        state.as_object_mut().unwrap().remove("input");
        let state = state.to_string();
        assert!(!state.contains(SECRET) && !state.contains(REQUESTED) && !state.contains("sk_project_222222"), "{name}: {state}");
    }
    let mut parts = parts.into_iter();
    if cfg!(unix) {
        let (_, done, state) = parts.next().unwrap();
        assert!(done, "{state}");
        assert!(state.contains(&format!("len={}", SECRET.len())), "{state}");
        assert!(state.contains("raw=[REDACTED:ELEVENLABS_API_KEY] b64=[REDACTED:ELEVENLABS_API_KEY]"), "{state}");
    }
    // A completed read and a failed one: content, metadata and the failure message are scrubbed.
    let (_, done, state) = parts.next().unwrap();
    assert!(done && state.contains("token=[REDACTED:ELEVENLABS_API_KEY]"), "{state}");
    let (_, done, state) = parts.next().unwrap();
    assert!(!done && state.contains("[REDACTED:ELEVENLABS_API_KEY].txt"), "{state}");
    // `request_secret`: already set; cancelled; answered without the value; declined; set during the form.
    let (_, done, state) = parts.next().unwrap();
    assert!(done, "{state}");
    assert!(state.contains("ELEVENLABS_API_KEY is already set (project scope) and available in shell commands."), "{state}");
    assert!(state.contains(r#""metadata":{"name":"ELEVENLABS_API_KEY","scope":"project","status":"already_set""#), "{state}");
    let (_, done, state) = parts.next().unwrap();
    assert!(!done && state.contains("The secret request for CANCELLED_KEY was cancelled before a value was provided."), "{state}");
    let (_, done, state) = parts.next().unwrap();
    assert!(!done && state.contains("UNSAVED_KEY is still not set. The user has to add it in OpenCode Secrets"), "{state}");
    let (_, done, state) = parts.next().unwrap();
    assert!(!done && state.contains("The user chose not to provide SKIPPED_KEY now."), "{state}");
    let (_, done, state) = parts.next().unwrap();
    assert!(done && state.contains("STRIPE_API_KEY is now set (project scope) and available in shell commands."), "{state}");

    // The forms: the secret card's metadata, with the generic form's message saying where to add the value.
    let forms = forms.lock().clone();
    assert_eq!(forms.len(), 4, "{forms:#?}");
    let saved = forms.iter().find(|f| f["metadata"]["name"] == "STRIPE_API_KEY").unwrap();
    assert_eq!(saved["title"], "Provide STRIPE_API_KEY");
    assert_eq!(saved["metadata"]["kind"], "env-secret");
    assert_eq!(saved["metadata"]["reason"], "Needed for Stripe CLI");
    assert_eq!(saved["metadata"]["defaultScope"], "project");
    assert_eq!(saved["metadata"]["projectID"], project_id.as_str());
    assert!(saved["metadata"]["message"].as_str().unwrap().starts_with("Needed for Stripe CLI\n\nAdd STRIPE_API_KEY in OpenCode Secrets"));
    assert!(saved["metadata"]["message"].as_str().unwrap().contains("Settings › Secrets"));
    assert_eq!(saved["fields"][0]["options"][1], json!({ "value": "skipped", "label": "Not now" }));
    assert!(forms.iter().find(|f| f["metadata"]["name"] == "SKIPPED_KEY").unwrap()["metadata"].get("reason").is_none());

    // The model was offered `request_secret` and told which secrets are set, never their values.
    let sent = requests.lock().clone();
    let last = sent.last().unwrap();
    let offered: Vec<&str> = last["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str()).collect();
    assert!(offered.contains(&"request_secret"), "{offered:?}");
    let all = serde_json::to_string(&sent).unwrap();
    assert!(all.contains("<env-secrets>") && all.contains("  - ELEVENLABS_API_KEY (project)"), "secrets block missing");
    assert!(all.contains("The available environment secrets have been updated:"), "update notice missing");
    // Tool results and instructions sent back to the model hold no value (only its own call named one).
    for message in sent.iter().flat_map(|r| r["messages"].as_array().unwrap()).filter(|m| m["role"] != "assistant") {
        let text = message.to_string();
        assert!(!text.contains(SECRET) && !text.contains(REQUESTED), "{text}");
    }

    // Paged output of a finished command never shows half a secret (POSIX shells only).
    #[cfg(unix)]
    {
        let mut invocation = oc_tools::host::ShellInvocation {
            command: "printf 'raw=%s done\\n' \"$ELEVENLABS_API_KEY\"".into(),
            cwd: project.display().to_string(),
            timeout: 0,
            shell: "/bin/sh".into(),
            env: std::env::vars().collect(),
        };
        app.plugins.shell_before(&location.directory, &mut invocation).await.unwrap();
        assert_eq!(invocation.env.get("ELEVENLABS_API_KEY").map(String::as_str), Some(SECRET));
        let info = services.shell.spawn(&invocation, Default::default(), &project_id).await.unwrap();
        let _ = services.shell.wait(&info.id).await;
        let redactor = oc_core::env_secret::shell_redactor(&app.plugins, &location.directory).unwrap();
        let (mut cursor, mut combined) = (0, String::new());
        for _ in 0..30 {
            let page = services.shell.output_with(&info.id, Some(cursor), Some(12), Some(&redactor)).unwrap();
            combined.push_str(&page.output);
            if page.cursor >= page.size || page.cursor == cursor {
                break;
            }
            cursor = page.cursor;
        }
        assert_eq!(combined, "raw=[REDACTED:ELEVENLABS_API_KEY] done\n");
        let whole = services.shell.result_with(&info, None, 2000, 51200, Some(&redactor)).await;
        assert_eq!(whole.capture.unwrap().output, "raw=[REDACTED:ELEVENLABS_API_KEY] done\n");
    }

    // A project's secrets go with it; the global ones stay.
    app.db.with(|c| c.execute("DELETE FROM project WHERE id = ?", [&project_id])).unwrap();
    let left = secrets.list(None, None).unwrap();
    assert_eq!(left.iter().map(|s| (s.name.as_str(), s.scope.as_str())).collect::<Vec<_>>(), [("ELEVENLABS_API_KEY", "global")]);

    // ---- the flag off -----------------------------------------------------------------------------------------
    let off = root.join("off");
    std::fs::create_dir_all(&off).unwrap();
    std::fs::write(off.join("opencode.json"), config(false)).unwrap();
    let s2 = app
        .sessions
        .create(CreateInput { location: Some(LocationRef { directory: off.display().to_string(), workspace_id: None }), ..Default::default() })
        .await
        .unwrap();
    secrets.set("HIDDEN_SECRET_KEY", "should_not_be_injected_1234", "project", Some(&s2.project_id)).unwrap();
    let seen = requests.lock().len();
    app.sessions.prompt(&s2.id, PromptInput { text: "hello".into(), ..Default::default() }).await.unwrap();
    app.coordinator().wake(&s2.id, Scope::Input);
    tokio::time::sleep(Duration::from_millis(50)).await;
    idle(app.clone(), s2.id.clone()).await;
    let off_requests = requests.lock()[seen..].to_vec();
    assert!(!off_requests.is_empty());
    for request in &off_requests {
        let offered: Vec<&str> = request["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str()).collect();
        assert!(!offered.contains(&"request_secret"), "{offered:?}");
        assert!(!request.to_string().contains("<env-secrets>") && !request.to_string().contains("&lt;env-secrets&gt;"));
    }
    #[cfg(unix)]
    {
        let mut invocation = oc_tools::host::ShellInvocation {
            command: "printf 'present=%s %s\\n' \"${HIDDEN_SECRET_KEY:+yes}\" should_not_be_injected_1234".into(),
            cwd: off.display().to_string(),
            timeout: 0,
            shell: "/bin/sh".into(),
            env: std::env::vars().filter(|(k, _)| k != "HIDDEN_SECRET_KEY").collect(),
        };
        app.plugins.shell_before(&off.display().to_string(), &mut invocation).await.unwrap();
        assert!(!invocation.env.contains_key("HIDDEN_SECRET_KEY"));
        assert!(oc_core::env_secret::shell_redactor(&app.plugins, &off.display().to_string()).is_none());
        let info = services.shell.spawn(&invocation, Default::default(), &s2.project_id).await.unwrap();
        let result = services.shell.result(&info, 2000, 51200).await;
        assert_eq!(result.capture.unwrap().output, "present= should_not_be_injected_1234\n");
    }
    std::fs::remove_dir_all(&root).ok();
}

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
