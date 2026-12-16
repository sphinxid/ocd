//! Instruction state at fork and revert boundaries (2.5.1, #69000; `core/test/session-runner.test.ts`). A fork
//! starts from the parent's instruction state at its boundary, so its prompt starts as the parent's did and reuses
//! the parent's prompt cache; before the parent's last compaction it falls back to the newest values with the copied
//! notices hidden. A committed revert keeps the baseline, folds the surviving updates and narrates the removed ones
//! again. Upstream's `test/context` source is a session context entry (`api/context`) here, and the agent switch
//! uses the built-in plan agent.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use axum::{body::Body, response::Response, routing::post, Router};
use oc_core::{app::App, inbox::Scope, runner::Engine, session::{CreateInput, PromptInput}};
use oc_schema::event::SessionEvent;
use oc_schema::types::LocationRef;
use oc_schema::Message;
use parking_lot::Mutex;
use serde_json::{json, Value};

fn sse(chunks: &[Value]) -> Response {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

fn text(text: &str) -> Vec<Value> {
    vec![
        json!({"id":"t","choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
        json!({"id":"t","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}),
    ]
}

#[derive(Default)]
struct Mock {
    turns: Mutex<VecDeque<Vec<Value>>>,
    requests: Mutex<Vec<Value>>,
}

const KEY: &str = "context";

/// The entry source's renderings (`entry_source`).
fn initial(v: &str) -> String {
    format!("<context key=\"{KEY}\">\n{v}\n</context>")
}
fn changed(v: &str) -> String {
    format!("The context under \"{KEY}\" changed and supersedes the previous value:\n{}", initial(v))
}
fn removed() -> String {
    format!("The context under \"{KEY}\" no longer applies. Disregard it.")
}

fn content(m: &Value) -> String {
    match &m["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
        other => other.to_string(),
    }
}

/// The request's leading system messages (the system prompt with the instruction baseline).
fn system(request: &Value) -> Vec<String> {
    let messages = request["messages"].as_array().unwrap();
    messages.iter().take_while(|m| m["role"] == "system").map(content).collect()
}

/// The conversation after the system prompt, as (role, text). An instruction notice travels as a
/// `<system-update>` block in a user message (adjacent ones share it); each block is its own `system` item here.
fn sent(request: &Value) -> Vec<(String, String)> {
    let messages = request["messages"].as_array().unwrap();
    let mut out = Vec::new();
    for m in messages.iter().skip_while(|m| m["role"] == "system") {
        let role = m["role"].as_str().unwrap_or_default().to_string();
        let mut rest = content(m);
        let mut user = String::new();
        while let Some(start) = rest.find("<system-update>\n") {
            user.push_str(&rest[..start]);
            let after = &rest[start + "<system-update>\n".len()..];
            let end = after.find("\n</system-update>").expect("a closed system update");
            let text = after[..end].replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&amp;", "&");
            out.push(("system".to_string(), text));
            rest = after[end + "\n</system-update>".len()..].to_string();
        }
        user.push_str(&rest);
        if !user.trim().is_empty() {
            out.push((role, user.trim().to_string()));
        }
    }
    out
}

/// The instruction notices among the conversation.
fn notices(request: &Value) -> Vec<String> {
    sent(request).into_iter().filter(|(r, _)| r == "system").map(|(_, t)| t).collect()
}

fn hash(v: &str) -> Value {
    Value::String(oc_core::instructions::hash(&Value::String(v.into())))
}

/// (epoch_start, through_seq, initial_values, current_values)
type StateRow = (i64, i64, Value, Value);

fn state(app: &App, session: &str) -> Option<StateRow> {
    use rusqlite::OptionalExtension;
    app.db
        .with(|c| {
            c.query_row(
                "SELECT epoch_start, through_seq, initial_values, current_values FROM instruction_state WHERE session_id = ?",
                [session],
                |r| {
                    let json = |s: String| serde_json::from_str::<Value>(&s).unwrap();
                    Ok((r.get(0)?, r.get(1)?, json(r.get(2)?), json(r.get(3)?)))
                },
            )
            .optional()
        })
        .unwrap()
}

fn set_context(app: &App, session: &str, value: Option<&str>) {
    let now = 1i64;
    app.db
        .with(|c| match value {
            Some(v) => c.execute(
                "INSERT INTO instruction_entry (session_id, key, value, removed, time_created, time_updated) VALUES (?1, ?2, ?3, 0, ?4, ?4)
                 ON CONFLICT (session_id, key) DO UPDATE SET value = ?3, removed = 0, time_updated = ?4",
                rusqlite::params![session, KEY, Value::String(v.into()).to_string(), now],
            ),
            None => c.execute(
                "UPDATE instruction_entry SET value = NULL, removed = 1, time_updated = ? WHERE session_id = ? AND key = ?",
                rusqlite::params![now, session, KEY],
            ),
        })
        .unwrap();
}

async fn idle(app: &App, session: &str) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::time::timeout(Duration::from_secs(60), app.coordinator().await_idle(session)).await.unwrap();
}

fn user_id(app: &App, session: &str, text: &str) -> String {
    app.db
        .session_messages(session)
        .unwrap()
        .into_iter()
        .rev()
        .find_map(|(_, m)| matches!(&m, Message::User { text: t, .. } if t == text).then(|| m.id().to_string()))
        .unwrap_or_else(|| panic!("no user message {text:?}"))
}

fn revert(app: &App, session: &str, to: &str) {
    app.bus.commit_one(SessionEvent::RevertCommitted { session_id: session.into(), to: to.into() }).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn instruction_state_at_fork_and_revert_boundaries() {
    let root = std::env::temp_dir().join(format!("oc-instruction-boundaries-{}", std::process::id()));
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
    let mock = Arc::new(Mock::default());
    let m = mock.clone();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: axum::Json<Value>| {
            let m = m.clone();
            async move {
                if body.0.to_string().contains("You name conversations") {
                    return sse(&text("Title"));
                }
                m.requests.lock().push(body.0.clone());
                let turn = m.turns.lock().pop_front().unwrap_or_else(|| text("Done."));
                sse(&turn)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let config = json!({
        "model": "mock/m1",
        "providers": {"mock": {
            "name": "Mock",
            "package": "@opencode/ai/providers/openai-compatible",
            "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
            "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
        }}
    });
    std::fs::write(project.join("opencode.json"), config.to_string()).unwrap();

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.5.1");
    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
    engine.install();
    let directory = project.display().to_string();
    let session = || {
        let app = app.clone();
        let directory = directory.clone();
        async move {
            let s = app
                .sessions
                .create(CreateInput { location: Some(LocationRef { directory, workspace_id: None }), ..Default::default() })
                .await
                .unwrap();
            set_context(&app, &s.id, Some("Initial context"));
            s.id
        }
    };
    // Admits `text`, runs the session to idle and returns the request it sent last.
    let run = |id: String, text: &'static str| {
        let app = app.clone();
        let mock = mock.clone();
        async move {
            app.sessions.prompt(&id, PromptInput { text: text.into(), ..Default::default() }).await.unwrap();
            app.coordinator().wake(&id, Scope::Input);
            idle(&app, &id).await;
            mock.requests.lock().last().cloned().unwrap()
        }
    };
    let compact = |id: String| {
        let app = app.clone();
        let mock = mock.clone();
        async move {
            mock.turns.lock().push_back(text("## Objective\n- summary"));
            app.sessions.compact(&id, None).await.unwrap();
            app.coordinator().wake(&id, Scope::Input);
            idle(&app, &id).await;
        }
    };

    // "seeds a fork with the parent's instructions at the boundary, so its prompt starts as the parent's did"
    {
        let sid = session().await;
        run(sid.clone(), "First").await;
        set_context(&app, &sid, Some("Changed context"));
        let parent = run(sid.clone(), "Second").await;
        let second = user_id(&app, &sid, "Second");
        set_context(&app, &sid, Some("Latest context"));
        run(sid.clone(), "Third").await;

        let forked = app.sessions.fork(&sid, Some(&second)).unwrap();
        let (_, _, initial_values, current_values) = state(&app, &forked.id).unwrap();
        assert_eq!(initial_values["api/context"], hash("Initial context"));
        assert_eq!(current_values["api/context"], hash("Changed context"));
        let request = run(forked.id.clone(), "Forked").await;

        // Everything the parent's request had before its prompt, then the change since, then the fork's prompt.
        assert_eq!(system(&request), system(&parent));
        assert!(system(&request).join("\n").contains(&initial("Initial context")));
        let before = sent(&parent).len() - 1;
        assert_eq!(sent(&request)[..before], sent(&parent)[..before]);
        assert_eq!(notices(&parent), [changed("Changed context")]);
        assert_eq!(
            sent(&request)[before..],
            [("system".to_string(), changed("Latest context")), ("user".to_string(), "Forked".to_string())]
        );
        assert_eq!(state(&app, &forked.id).unwrap().3["api/context"], hash("Latest context"));
    }

    // "rebuilds the same fork instructions when its fork event is projected again"
    {
        let sid = session().await;
        run(sid.clone(), "First").await;
        set_context(&app, &sid, Some("Changed context"));
        run(sid.clone(), "Second").await;
        let second = user_id(&app, &sid, "Second");
        set_context(&app, &sid, Some("Latest context"));
        run(sid.clone(), "Third").await;
        let third = user_id(&app, &sid, "Third");

        let mut events = app.bus.subscribe();
        let forked = app.sessions.fork(&sid, Some(&second)).unwrap();
        let fork_event = loop {
            let e = events.try_recv().expect("the fork event");
            if e.kind.starts_with("session.forked") {
                let mut data = e.data.clone();
                data["type"] = json!("session.forked");
                break serde_json::from_value::<SessionEvent>(data).unwrap();
            }
        };
        let reproject = || {
            app.db
                .with(|c| {
                    for table in ["instruction_state", "instruction_entry", "session_message"] {
                        c.execute(&format!("DELETE FROM {table} WHERE session_id = ?"), [&forked.id])?;
                    }
                    c.execute("DELETE FROM event_sequence WHERE aggregate_id = ?", [&forked.id])?;
                    c.execute("DELETE FROM session_v2 WHERE id = ?", [&forked.id])
                })
                .unwrap();
            let id = oc_schema::id::event();
            app.db
                .commit_session_event(oc_storage::projector::Committing {
                    id: &id,
                    created: 1,
                    metadata: None,
                    event: &fork_event,
                    media: false,
                    part_rows: false,
                })
                .unwrap();
            state(&app, &forked.id)
        };
        let projected = state(&app, &forked.id);
        assert_eq!(projected.as_ref().unwrap().3["api/context"], hash("Changed context"));

        // The parent's history through the boundary doesn't change when it moves on or reverts past the boundary.
        set_context(&app, &sid, Some("Even newer context"));
        run(sid.clone(), "Fourth").await;
        assert_eq!(reproject(), projected);
        revert(&app, &sid, &third);
        assert_eq!(reproject(), projected);

        // After the parent compacts, its baseline from before is gone, so the fork falls back to the values its event
        // recorded, with the copied notices hidden.
        compact(sid.clone()).await;
        let (epoch, _, initial_values, current_values) = reproject().unwrap();
        assert_eq!(initial_values["api/context"], hash("Latest context"));
        assert_eq!(current_values, initial_values);
        let copied = app.db.session_messages(&forked.id).unwrap().last().map(|(seq, _)| *seq).unwrap();
        assert_eq!(epoch, copied + 1);
    }

    // "starts a fork from before the parent's last compaction from the newest instructions"
    {
        let sid = session().await;
        run(sid.clone(), "First").await;
        set_context(&app, &sid, Some("Changed context"));
        run(sid.clone(), "Second").await;
        let second = user_id(&app, &sid, "Second");
        compact(sid.clone()).await;
        set_context(&app, &sid, Some("Latest context"));
        run(sid.clone(), "Third").await;

        // The parent's state at the boundary predates its epoch, so the fork takes the newest values and hides the
        // copied notices, which that baseline already covers.
        let forked = app.sessions.fork(&sid, Some(&second)).unwrap();
        let request = run(forked.id.clone(), "Forked").await;
        let prompt = system(&request).join("\n");
        assert!(prompt.contains(&initial("Latest context")), "{prompt}");
        assert!(!prompt.contains("Initial context"), "{prompt}");
        assert_eq!(notices(&request), Vec::<String>::new());
    }

    // "keeps the baseline when a committed revert removes an update, and narrates the change again"
    {
        let sid = session().await;
        run(sid.clone(), "First").await;
        set_context(&app, &sid, Some("Changed context"));
        run(sid.clone(), "Second").await;
        let second = user_id(&app, &sid, "Second");
        set_context(&app, &sid, Some("Latest context"));
        run(sid.clone(), "Third").await;

        // The "Latest context" update is delivered with "Third", after the boundary.
        revert(&app, &sid, &second);
        let request = run(sid.clone(), "Fourth").await;

        // The baseline, and so the prompt cache, survive; the surviving update stands and the removed one is sent
        // again.
        let prompt = system(&request).join("\n");
        assert!(prompt.contains(&initial("Initial context")), "{prompt}");
        assert_eq!(notices(&request), [changed("Changed context"), changed("Latest context")]);
    }

    // "keeps an update a revert left behind and narrates the source's removal again"
    {
        let sid = session().await;
        set_context(&app, &sid, None);
        run(sid.clone(), "First").await;
        set_context(&app, &sid, Some("Entered mode"));
        run(sid.clone(), "Second").await;
        let second = user_id(&app, &sid, "Second");
        set_context(&app, &sid, None);
        run(sid.clone(), "Third").await;

        // The removal is delivered with "Third"; the "Entered mode" update survives before "Second".
        revert(&app, &sid, &second);
        let request = run(sid.clone(), "Fourth").await;
        let users: Vec<String> = sent(&request).into_iter().filter(|(r, _)| r == "user").map(|(_, t)| t).collect();
        // A source that comes back is introduced with its initial text.
        assert_eq!(notices(&request), [initial("Entered mode"), removed()]);
        assert_eq!(users, ["First", "Fourth"]);
        assert!(!system(&request).join("\n").contains("Entered mode"));
    }

    // The agent switch is an instruction update like any other (upstream's "agent instructions").
    let plan = ("You are in Plan mode.".to_string(), oc_core::agent::PLAN_UNSELECTED.to_string());
    let agent_texts = |request: &Value| -> Vec<String> {
        sent(request).into_iter().filter(|(r, _)| r != "assistant").map(|(_, t)| t).collect()
    };

    // "enters the agent again after reverting past the switch into it"
    {
        let sid = session().await;
        run(sid.clone(), "First").await;
        let first = user_id(&app, &sid, "First");
        app.sessions.switch_agent(&sid, "plan").unwrap();
        run(sid.clone(), "Second").await;
        revert(&app, &sid, &first);
        let request = run(sid.clone(), "Third").await;

        // The baseline stays, and the switch is sent again.
        assert!(!system(&request).join("\n").contains(&plan.0));
        let texts = agent_texts(&request);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts[0].contains(&plan.0) && texts[1].contains("Third"), "{texts:?}");
    }

    // "leaves the agent again after reverting between entering and leaving it"
    {
        let sid = session().await;
        run(sid.clone(), "First").await;
        app.sessions.switch_agent(&sid, "plan").unwrap();
        run(sid.clone(), "Second").await;
        let second = user_id(&app, &sid, "Second");
        app.sessions.switch_agent(&sid, "build").unwrap();
        run(sid.clone(), "Third").await;
        revert(&app, &sid, &second);
        let request = run(sid.clone(), "Fourth").await;

        // Entering the agent came before "Second" and survives; leaving it is sent again.
        assert!(!system(&request).join("\n").contains(&plan.0));
        let texts = agent_texts(&request);
        assert_eq!(texts.len(), 4, "{texts:?}");
        assert!(texts[0].contains("First"), "{texts:?}");
        assert!(texts[1].contains(&plan.0), "{texts:?}");
        assert!(texts[2].contains(&plan.1), "{texts:?}");
        assert!(texts[3].contains("Fourth"), "{texts:?}");
    }

    std::fs::remove_dir_all(&root).ok();
}
