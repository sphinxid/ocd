//! `codemode_agents` (2.4.5): Code Mode's `agent()`, `agent.start()` and `llm()` against a scripted provider
//! (`codemode-agents-e2e.test.ts`, `agents.test.ts`): a schema answer corrected through `structured_output`, a
//! worker's asks in order and its close, `llm()` asked again with what was wrong, the script's end stopping what it
//! started, the instructions and skill, restart cleanup, and nothing at all with the flag off.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::{body::Body, http::HeaderMap, response::Response, routing::post, Router};
use oc_core::{app::App, inbox::Scope, runner::Engine, session::{CreateInput, PromptInput, SessionError}};
use oc_schema::message::{AssistantContent, ToolState};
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

fn tool_call(id: &str, name: &str, args: Value) -> Vec<Value> {
    vec![
        json!({"id":"c","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":""}}]}}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":args.to_string()}}]}}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}),
    ]
}

fn text(text: &str) -> Vec<Value> {
    vec![
        json!({"id":"t","choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
        json!({"id":"t","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}),
    ]
}

/// A message's text, whether its content is a string or a list of parts.
fn content(message: &Value) -> String {
    match &message["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn last_user(body: &Value) -> String {
    body["messages"].as_array().into_iter().flatten().rev().find(|m| m["role"] == "user").map(content).unwrap_or_default()
}

fn last_role(body: &Value) -> String {
    body["messages"].as_array().and_then(|m| m.last()).and_then(|m| m["role"].as_str()).unwrap_or_default().to_string()
}

fn last_tool(body: &Value) -> String {
    body["messages"].as_array().into_iter().flatten().rev().find(|m| m["role"] == "tool").map(content).unwrap_or_default()
}

fn tool_names(body: &Value) -> Vec<String> {
    body["tools"].as_array().into_iter().flatten().filter_map(|t| t["function"]["name"].as_str().map(String::from)).collect()
}

/// Every request a session sent, in order.
#[derive(Default)]
struct Recorded(Mutex<Vec<(String, Value)>>);

impl Recorded {
    fn of(&self, session: &str) -> Vec<Value> {
        self.0.lock().iter().filter(|(s, _)| s == session).map(|(_, b)| b.clone()).collect()
    }
}

fn children(app: &App, parent: &str) -> Vec<String> {
    app.db
        .with(|c| {
            let mut s = c.prepare("SELECT id FROM session_v2 WHERE parent_id = ? ORDER BY id")?;
            s.query_map([parent], |r| r.get(0))?.collect()
        })
        .unwrap()
}

fn marker(app: &App, id: &str) -> Value {
    let session = app.sessions.get(id).unwrap();
    session.metadata.and_then(|m| m.get("codemodeAgent").cloned()).unwrap_or(Value::Null)
}

fn completed(app: &App, session: &str, call: &str) -> String {
    let part = app.db.session_messages(session).unwrap().into_iter().find_map(|(_, m)| match m {
        Message::Assistant(a) => a.content.into_iter().find(|p| matches!(p, AssistantContent::Tool { id, .. } if id == call)),
        _ => None,
    });
    match part {
        Some(AssistantContent::Tool { state: ToolState::Completed { content, .. }, .. }) => content
            .iter()
            .filter_map(|c| match c {
                oc_schema::ToolContent::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("not completed: {other:?}"),
    }
}

/// The tool errors a session's assistant messages recorded, in order.
fn tool_errors(app: &App, session: &str) -> Vec<String> {
    app.db
        .session_messages(session)
        .unwrap()
        .into_iter()
        .flat_map(|(_, m)| match m {
            Message::Assistant(a) => a
                .content
                .into_iter()
                .filter_map(|p| match p {
                    AssistantContent::Tool { state: ToolState::Error { error, .. }, .. } => Some(error.message),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect()
}

/// The texts of a session's user messages.
fn user_texts(app: &App, session: &str) -> Vec<String> {
    app.db
        .session_messages(session)
        .unwrap()
        .into_iter()
        .filter_map(|(_, m)| match m {
            Message::User { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

async fn idle(app: &App, session: &str) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::time::timeout(Duration::from_secs(120), app.coordinator().await_idle(session)).await.unwrap();
}

#[tokio::test]
async fn codemode_agents_end_to_end() {
    let root = std::env::temp_dir().join(format!("oc-codemode-agents-{}", std::process::id()));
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

    // The scripts the main sessions run, by the word their prompt names.
    let scripts: Arc<Mutex<HashMap<String, String>>> = Arc::default();
    let recorded = Arc::new(Recorded::default());
    let (s, r) = (scripts.clone(), recorded.clone());
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, body: axum::Json<Value>| {
            let (scripts, recorded) = (s.clone(), r.clone());
            async move {
                let body = body.0;
                if body.to_string().contains("You name conversations") {
                    return sse(&text("Title"));
                }
                let session = headers.get("x-opencode-session-id").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
                recorded.0.lock().push((session, body.clone()));
                let user = last_user(&body);
                let after_tool = last_role(&body) == "tool";
                // llm(): one forced `respond` call.
                if tool_names(&body) == ["respond"] {
                    let answer = if user.contains("Your previous answer did not match") { json!({"k": "ok"}) } else { json!({"k": 1}) };
                    return sse(&tool_call("r1", "respond", answer));
                }
                if user.contains("You are a subagent started by a Code Mode script") || user.contains("structured_output") {
                    // The first answer misses the schema, and the reminder turn fails.
                    if body.to_string().contains("EXPLODE task") {
                        if user.starts_with("You ended without calling structured_output.") {
                            let error = json!({"error": {"message": "provider exploded", "type": "invalid_request_error"}});
                            return Response::builder()
                                .status(400)
                                .header("content-type", "application/json")
                                .body(Body::from(error.to_string()))
                                .unwrap();
                        }
                        return sse(&text("I forgot"));
                    }
                    // Answered once the script's `agent("HANG agent")` reached the model, so the script ends with it running.
                    if user.contains("AFTER-HANG") {
                        let reached = || recorded.0.lock().iter().any(|(_, b)| last_user(b).contains("HANG agent"));
                        let wait = async {
                            while !reached() {
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                        };
                        tokio::time::timeout(Duration::from_secs(120), wait).await.unwrap();
                        return sse(&text("ready"));
                    }
                    if user.contains("HANG") {
                        tokio::time::sleep(Duration::from_secs(600)).await;
                        return sse(&text("late"));
                    }
                    // Hangs until the test interrupts the child from outside.
                    if user.contains("INTERRUPT task") {
                        tokio::time::sleep(Duration::from_secs(600)).await;
                        return sse(&text("late"));
                    }
                    if user.contains("SIBLING task") {
                        return sse(&text("sibling done"));
                    }
                    if user.contains("TASK one") {
                        if !after_tool {
                            return sse(&tool_call("so1", "structured_output", json!({"n": "x"})));
                        }
                        if last_tool(&body).contains("does not match") {
                            return sse(&tool_call("so2", "structured_output", json!({"n": 5})));
                        }
                        return sse(&text("UNEXPECTED"));
                    }
                    if user.contains("ASK two") {
                        if !after_tool {
                            return sse(&tool_call("so3", "structured_output", json!({"value": "second"})));
                        }
                        return sse(&text("UNEXPECTED"));
                    }
                    if user.contains("ASK one") {
                        return sse(&text("first answer"));
                    }
                }
                // A main session: run the named script, then finish.
                if after_tool {
                    return sse(&text("done"));
                }
                let found = scripts.lock().iter().find(|(word, _)| user.contains(&format!("RUN {word}"))).map(|(w, c)| (w.clone(), c.clone()));
                match found {
                    Some((word, code)) => sse(&tool_call(&format!("call_{word}"), "execute", json!({ "code": code }))),
                    None => sse(&text("idle")),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let project = |name: &str, flag: Option<bool>| {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = json!({
            "model": "mock/m1",
            "providers": {"mock": {
                "name": "Mock",
                "package": "@opencode/ai/providers/openai-compatible",
                "settings": {"baseURL": format!("http://127.0.0.1:{port}/v1"), "apiKey": "test"},
                "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}
            }},
            "permission": {"subagent": "allow"}
        });
        if let Some(flag) = flag {
            config["experimental"] = json!({ "codemode_agents": flag });
        }
        std::fs::write(dir.join("opencode.json"), config.to_string()).unwrap();
        dir
    };
    let on = project("on", Some(true));
    let off = project("off", None);

    let global = oc_util::Global::acquire().unwrap();
    let db = oc_storage::Database::open(&global.database("latest"), &global.data).unwrap();
    let app = App::new(global, db, "2.4.5");
    let engine = Engine::new(app.clone(), &oc_core::services::default_services(&app));
    engine.install();

    let session = |dir: &std::path::Path| {
        let app = app.clone();
        let directory = dir.display().to_string();
        async move {
            app.sessions
                .create(CreateInput { location: Some(LocationRef { directory, workspace_id: None }), ..Default::default() })
                .await
                .unwrap()
        }
    };
    let run = |session: String, word: &str, code: &str| {
        scripts.lock().insert(word.to_string(), code.to_string());
        let (app, word) = (app.clone(), word.to_string());
        async move {
            app.sessions.prompt(&session, PromptInput { text: format!("RUN {word}"), ..Default::default() }).await.unwrap();
            app.coordinator().wake(&session, Scope::Input);
            idle(&app, &session).await;
            completed(&app, &session, &format!("call_{word}"))
        }
    };

    // ---- Flag off: no globals, tool, instructions or skill.
    let s_off = session(&off).await;
    let selected = engine.select(&s_off.id).await.unwrap();
    assert!(!selected.snapshot.agents);
    assert!(selected.snapshot.direct.iter().all(|(n, _)| n != "structured_output"));
    assert!(selected.snapshot.registered.iter().all(|(n, _)| n != "structured_output"));
    assert!(selected.skills.iter().all(|s| s.id != "codemode-agents"));
    let out = run(s_off.id.clone(), "off", "return [typeof agent, typeof llm].join(',')").await;
    assert!(out.contains("undefined,undefined"), "{out}");
    let first = &recorded.of(&s_off.id)[0];
    assert!(!first.to_string().contains("agent(), agent.start() and llm()"));
    assert!(!tool_names(first).contains(&"structured_output".to_string()));

    // ---- Flag on: the globals, the guide and the skill; `structured_output` is registered but no main session sees it.
    let s_on = session(&on).await;
    let selected = engine.select(&s_on.id).await.unwrap();
    assert!(selected.snapshot.agents);
    assert!(selected.snapshot.registered.iter().any(|(n, _)| n == "structured_output"));
    assert!(selected.snapshot.direct.iter().all(|(n, _)| n != "structured_output"));
    let skill = selected.skills.iter().find(|s| s.id == "codemode-agents").expect("the Code Mode agents skill");
    assert_eq!(skill.name, "Code Mode agents");
    assert_eq!(skill.content, oc_core::codemode_agents::SKILL_CONTENT);
    let out = run(
        s_on.id.clone(),
        "shape",
        "return [typeof agent, typeof agent.start, typeof llm, typeof agents, agent.length, agent.start.length, llm.length, Object.keys(agent).join('|')].join(',')",
    )
    .await;
    assert!(out.contains("function,function,function,undefined,0,1,1,start"), "{out}");
    let first = &recorded.of(&s_on.id)[0];
    assert!(first.to_string().contains("## agent(), agent.start() and llm() in Code Mode"));
    assert!(!tool_names(first).contains(&"structured_output".to_string()));

    // Argument checks fail the call with upstream's messages.
    let out = run(
        s_on.id.clone(),
        "args",
        r#"const out = [];
for (const f of [() => agent(""), () => agent("x", { shema: {} }), () => llm("x", { retries: 4 }), () => agent("x", { schema: 5 })]) {
  try { await f(); out.push("ok") } catch (e) { out.push(e.name + ": " + e.message) }
}
return out.join("\n")"#,
    )
    .await;
    assert!(out.contains("TypeError: agent(prompt, options?) needs a non-empty prompt string."), "{out}");
    assert!(out.contains("agent() options are invalid (valid options: agent, model, label, schema, retries): Expected no excess property"), "{out}");
    assert!(out.contains("llm() options are invalid (valid options: model, system, label, schema, retries): Expected a value between 0 and 3"), "{out}");
    assert!(out.contains("TypeError: agent(): schema must be a JSON Schema object."), "{out}");

    // ---- agent() with a schema: the first answer misses it, the correction names the problem, the second is the
    // result and ends the child's turn.
    let schema = json!({"type": "object", "properties": {"n": {"type": "number"}}, "required": ["n"]});
    let out = run(
        s_on.id.clone(),
        "schema",
        &format!("const r = await agent('TASK one', {{ schema: {schema}, label: 'first' }}); return JSON.stringify(r)"),
    )
    .await;
    assert!(out.contains(r#"{"n":5}"#), "{out}");
    let kids = children(&app, &s_on.id);
    assert_eq!(kids.len(), 1);
    let child = &kids[0];
    let info = app.sessions.get(child).unwrap();
    assert_eq!(info.title.as_deref(), Some("first"));
    assert_eq!(marker(&app, child), json!({"childID": child, "structured": false, "closed": true}));
    let requests = recorded.of(child);
    assert_eq!(requests.len(), 2, "the accepted result ends the turn");
    assert!(tool_names(&requests[0]).contains(&"structured_output".to_string()));
    let tool = requests[0]["tools"].as_array().unwrap().iter().find(|t| t["function"]["name"] == "structured_output").unwrap();
    assert_eq!(tool["function"]["parameters"]["properties"], schema["properties"]);
    let output = oc_core::codemode_schema::output(&schema).unwrap();
    let issues = oc_core::codemode_schema::check(&output, &json!({"n": "x"})).unwrap_err();
    assert_eq!(
        tool_errors(&app, child),
        vec![format!("The result does not match the required schema:\n{issues}\n\nCall structured_output again with a corrected result.")]
    );
    // A closed child takes no more input.
    let refused = app.sessions.prompt(child, PromptInput { text: "more".into(), ..Default::default() }).await.unwrap_err();
    assert!(matches!(&refused, SessionError::Closed(id) if id == child), "{refused:?}");
    assert_eq!(refused.to_string(), format!("Session is closed and read-only: {child}"));

    // ---- A worker: asks answered in order, a wrapped schema answer, and a closed handle refusing more.
    let out = run(
        s_on.id.clone(),
        "worker",
        r#"const w = await agent.start({ label: "w" });
const keys = Object.keys(w).join("|");
const [a, b] = await Promise.all([w.ask("ASK one"), w.ask("ASK two", { schema: { type: "string" } })]);
await w.close();
let err;
try { await w.ask("again") } catch (e) { err = e.message }
return JSON.stringify({ id: w.id, keys, a, b, err })"#,
    )
    .await;
    let kids = children(&app, &s_on.id);
    let worker = kids.iter().find(|k| *k != child).unwrap().clone();
    assert!(out.contains(r#""keys":"id|ask|jobs|stop|close""#), "{out}");
    assert!(out.contains(r#""a":"first answer""#), "{out}");
    assert!(out.contains(r#""b":"second""#), "{out}");
    assert!(out.contains(&format!(r#""err":"Worker {worker} is closed.""#)), "{out}");
    assert_eq!(marker(&app, &worker), json!({"childID": worker, "structured": false, "kind": "worker", "closed": true}));
    assert!(!oc_core::codemode_agents::is_open_worker(&worker));
    let texts: Vec<String> = app
        .db
        .session_messages(&worker)
        .unwrap()
        .into_iter()
        .filter_map(|(_, m)| match m {
            Message::User { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(texts[0].starts_with("You are a subagent started by a Code Mode script.") && texts[0].ends_with("Task:\nASK one"));
    assert!(texts[1].starts_with("ASK two\n\nWhen you are done, call the `structured_output` tool once"));

    // ---- agent() whose reminder turn fails ends with that turn's error and the child session (2.5.1, #68616).
    let before = children(&app, &s_on.id);
    let out = run(
        s_on.id.clone(),
        "explode",
        r#"return await agent("EXPLODE task", { schema: { type: "object", properties: { bugs: { type: "array", items: { type: "string" } } }, required: ["bugs"], additionalProperties: false } }).then(() => "no error", (error) => error.message)"#,
    )
    .await;
    let exploded: Vec<String> = children(&app, &s_on.id).into_iter().filter(|k| !before.contains(k)).collect();
    assert_eq!(exploded.len(), 1);
    assert!(out.contains(&format!("provider exploded (session {})", exploded[0])), "{out}");

    // ---- codemode-agents-e2e.test.ts (2.6.4, #71173) "fails only this call when something else interrupts its child":
    // an outside interrupt of a child (as `opencode.session.interrupt` does) rejects that `agent()` call, not the run
    // or its sibling, and the interrupt is not a failed attempt that retries the task.
    let before = children(&app, &s_on.id);
    let pending = tokio::spawn(run(
        s_on.id.clone(),
        "interrupt",
        r#"const [a, b] = await Promise.allSettled([agent("INTERRUPT task", { retries: 1 }), agent("SIBLING task")])
return JSON.stringify([a.status, a.reason?.message ?? null, b.status, b.value ?? null])"#,
    ));
    let child = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let found = children(&app, &s_on.id)
                .into_iter()
                .filter(|k| !before.contains(k))
                .find(|k| recorded.of(k).iter().any(|b| last_user(b).contains("INTERRUPT task")));
            if let Some(child) = found {
                break child;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the hanging child's request");
    assert!(app.stop_execution(&child, oc_core::coordinator::Reason::User).await);
    let out = tokio::time::timeout(Duration::from_secs(120), pending).await.unwrap().unwrap();
    let result: Value = serde_json::from_str(&out).unwrap_or_else(|_| panic!("{out}"));
    assert_eq!(result[0], json!("rejected"), "{out}");
    assert!(result[1].as_str().is_some_and(|m| m.ends_with(&format!("(session {child})"))), "{out}");
    assert_eq!((&result[2], &result[3]), (&json!("fulfilled"), &json!("sibling done")), "{out}");
    let prompts = user_texts(&app, &child).into_iter().filter(|t| t.contains("INTERRUPT task")).count();
    assert_eq!(prompts, 1, "the interrupt is not retried");

    // ---- llm(): no tools but `respond`, no history, and asked again with what was wrong.
    let out = run(
        s_on.id.clone(),
        "llm",
        r#"const r = await llm("CLASSIFY this", { schema: { type: "object", properties: { k: { type: "string" } }, required: ["k"] }, system: "Be brief." });
return JSON.stringify(r)"#,
    )
    .await;
    assert!(out.contains(r#"{"k":"ok"}"#), "{out}");
    let calls: Vec<Value> = recorded.of(&s_on.id).into_iter().filter(|b| tool_names(b) == ["respond"]).collect();
    assert_eq!(calls.len(), 2);
    for call in &calls {
        assert_eq!(call["tool_choice"], json!({"type": "function", "function": {"name": "respond"}}));
        let roles: Vec<&str> = call["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["system", "user"], "only the system text and the prompt");
        // The `generate` hooks add the identity after the caller's system text.
        assert_eq!(content(&call["messages"][0]), "Be brief.\n# Your Model\n- Name: Mock One\n- Provider ID: mock\n- Model ID: m1");
    }
    assert_eq!(content(&calls[0]["messages"][1]), "CLASSIFY this");
    assert!(content(&calls[1]["messages"][1]).starts_with("CLASSIFY this\n\nYour previous answer did not match the required schema:\n- k: "));

    // ---- A durable `agent()` call the script never yields after starts nothing, as in 2.4.5.
    let before = children(&app, &s_on.id);
    let out = run(s_on.id.clone(), "never", "agent(\"NEVER agent\");\nreturn \"gone\";").await;
    assert!(out.contains("gone"), "{out}");
    assert_eq!(children(&app, &s_on.id), before);
    let stray: Vec<String> = recorded
        .0
        .lock()
        .iter()
        .filter(|(_, b)| last_user(b).contains("NEVER agent"))
        .map(|(s, b)| format!("{s}: {}", last_user(b)))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");

    // ---- The script's end closes its workers and stops the agents it never waited for.
    let out = run(
        s_on.id.clone(),
        "end",
        r#"const w = await agent.start();
const v = await agent.start();
w.ask("HANG worker");
agent("HANG agent");
await v.ask("AFTER-HANG");
return "left";"#,
    )
    .await;
    assert!(out.contains("left"), "{out}");
    let started: Vec<String> = children(&app, &s_on.id).into_iter().filter(|k| !before.contains(k)).collect();
    assert_eq!(started.len(), 3);
    let mut kinds = Vec::new();
    for id in &started {
        let marker = marker(&app, id);
        assert_eq!(marker["closed"], json!(true), "{id}");
        assert!(!app.coordinator().is_active(id), "{id} still runs");
        kinds.push(marker["kind"].as_str().unwrap_or_default().to_string());
    }
    kinds.sort();
    // A closed `agent()` child's marker is `{childID, structured: false, closed: true}`, with no kind.
    assert_eq!(kinds, ["", "worker", "worker"]);

    // ---- Restart: an unclosed marker session no script drives is released and marked closed, never resumed.
    let orphan = app
        .sessions
        .create(CreateInput {
            parent_id: Some(s_on.id.clone()),
            location: Some(LocationRef { directory: on.display().to_string(), workspace_id: None }),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut metadata = orphan.metadata.clone().unwrap_or_default();
    metadata.insert("codemodeAgent".into(), json!({"childID": orphan.id, "structured": false, "kind": "worker"}));
    app.sessions.set_metadata(&orphan.id, metadata).unwrap();
    app.db.with(|c| c.execute("UPDATE session_v2 SET time_suspended = 1 WHERE id = ?", [&orphan.id])).unwrap();
    engine.resume_suspended().await.unwrap();
    assert_eq!(marker(&app, &orphan.id), json!({"childID": orphan.id, "structured": false, "closed": true}));
    let suspended: Option<i64> =
        app.db.with(|c| c.query_row("SELECT time_suspended FROM session_v2 WHERE id = ?", [&orphan.id], |r| r.get(0))).unwrap();
    assert_eq!(suspended, None);
    assert!(!app.coordinator().is_active(&orphan.id));

    let _ = std::fs::remove_dir_all(&root);
}
