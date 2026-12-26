//! ACP over the wire against a fake server (`packages/cli/test/acp/wire-fixture.ts`): the agent's JSON-RPC messages
//! go to an in-process client, and its HTTP calls to a fake opencode server whose event feed the test drives.

use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use futures::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use super::{Agent, Conn, dispatch};
use crate::client::{Client, Endpoint};

// ---------------------------------------------------------------------------------------------
// events (`wire-fixture.ts`)

pub fn durable_event(ty: &str, data: Value) -> Value {
    json!({"id": "", "created": 0, "type": ty, "durable": {"aggregateID": "test", "seq": 0, "version": 1}, "data": data})
}

pub fn ephemeral_event(ty: &str, data: Value) -> Value {
    json!({"id": "", "created": 0, "type": ty, "data": data})
}

pub fn delivered(sid: &str, inbox: &str) -> Value {
    durable_event("session.inbox.delivered", json!({"sessionID": sid, "inboxID": inbox}))
}

pub fn succeeded(sid: &str) -> Value {
    durable_event("session.execution.succeeded", json!({"sessionID": sid}))
}

pub fn interrupted(sid: &str) -> Value {
    durable_event("session.execution.interrupted", json!({"sessionID": sid, "reason": "user"}))
}

pub fn failed(sid: &str, error: Value) -> Value {
    durable_event("session.execution.failed", json!({"sessionID": sid, "error": error}))
}

pub fn turn(sid: &str, inbox: &str, events: Vec<Value>) -> Vec<Value> {
    let mut out = vec![delivered(sid, inbox)];
    out.extend(events);
    out.push(succeeded(sid));
    out
}

pub fn text_delta(sid: &str, message: &str, delta: &str) -> Value {
    ephemeral_event("session.text.delta", json!({"sessionID": sid, "assistantMessageID": message, "ordinal": 0, "delta": delta}))
}

pub fn step_ended(sid: &str, message: &str, finish: &str) -> Value {
    durable_event(
        "session.step.ended",
        json!({"sessionID": sid, "assistantMessageID": message, "finish": finish, "cost": 0, "tokens": {"input": 1, "output": 1, "reasoning": 0, "cache": {"read": 0, "write": 0}}}),
    )
}

pub fn child_created(sid: &str, parent: &str, title: &str) -> Value {
    durable_event(
        "session.created",
        json!({"sessionID": sid, "slug": sid, "projectID": "project", "location": {"directory": "/workspace"}, "parentID": parent, "title": title, "version": "test"}),
    )
}

pub fn tool_started(sid: &str, id: &str, name: &str) -> Value {
    durable_event("session.tool.input.started", json!({"sessionID": sid, "assistantMessageID": "msg_tools", "id": id, "name": name}))
}

pub fn tool_called(sid: &str, id: &str, input: Value) -> Value {
    durable_event("session.tool.called", json!({"sessionID": sid, "assistantMessageID": "msg_tools", "id": id, "input": input, "executed": false}))
}

pub fn tool_succeeded(sid: &str, id: &str, metadata: Value, text: &str) -> Value {
    let mut e = durable_event(
        "session.tool.success",
        json!({"sessionID": sid, "assistantMessageID": "msg_tools", "id": id, "metadata": metadata, "content": [{"type": "text", "text": text}], "executed": true}),
    );
    e["durable"]["version"] = json!(2);
    e
}

/// `permissionAsked`: `extra` overrides the defaults (action, resources, metadata) and adds `source`.
pub fn permission_asked(sid: &str, id: &str, extra: Value) -> Value {
    let mut data = json!({"id": id, "sessionID": sid, "action": "shell", "resources": ["*"], "metadata": {"command": "printf hello"}});
    if let Value::Object(extra) = extra {
        data.as_object_mut().unwrap().extend(extra);
    }
    ephemeral_event("permission.asked", data)
}

pub fn permission_replied(sid: &str, id: &str) -> Value {
    ephemeral_event("permission.replied", json!({"sessionID": sid, "requestID": id, "reply": "once"}))
}

pub fn tool_source(id: &str) -> Value {
    json!({"type": "tool", "messageID": "msg_tools", "id": id})
}

/// `question` (permission.test.ts): a one-question form.
pub fn question(sid: &str, id: &str) -> Value {
    ephemeral_event(
        "form.created",
        json!({"form": {"id": id, "sessionID": sid, "title": "Questions", "metadata": {"kind": "question"}, "fields": [{"key": "q0", "title": "Runtime", "type": "string", "options": [{"value": "Bun", "label": "Bun"}]}]}}),
    )
}

pub fn make_session(id: &str, parent: Option<&str>) -> Value {
    let mut s = json!({
        "id": id, "projectID": "global", "cost": 0, "tokens": {"input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}},
        "time": {"created": 0, "updated": 0}, "title": format!("Session {id}"), "location": {"directory": "/workspace"},
    });
    if let Some(p) = parent {
        s["parentID"] = json!(p);
    }
    s
}

// ---------------------------------------------------------------------------------------------
// fake server

type Hook = Box<dyn Fn(&str, &str, &str) -> Vec<Value> + Send + Sync>;

#[derive(Default)]
pub struct Fake {
    streams: Mutex<Vec<mpsc::UnboundedSender<String>>>,
    counter: AtomicI64,
    sessions_created: AtomicI64,
    pub sessions: Mutex<HashMap<String, Value>>,
    /// `(kind, sessionID, body)` of each prompt, command, compaction and synthetic submission.
    pub submissions: Mutex<Vec<(String, String, Value)>>,
    pub interrupts: Mutex<Vec<String>>,
    /// `(sessionID, requestID, decision)`
    pub replies: Mutex<Vec<(String, String, String)>>,
    /// `(sessionID, formID)`
    pub replied_forms: Mutex<Vec<(String, String)>>,
    pub cancelled_forms: Mutex<Vec<(String, String)>>,
    on_prompt: Mutex<Option<Hook>>,
    on_interrupt: Mutex<Option<Box<dyn Fn(&str) -> Vec<Value> + Send + Sync>>>,
    changed: Arc<tokio::sync::Notify>,
}

impl Fake {
    /// `send`: stamps and publishes events to every open feed, in order.
    pub fn send(&self, events: impl IntoIterator<Item = Value>) {
        let streams = self.streams.lock();
        for mut event in events {
            let seq = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
            event["id"] = json!(format!("evt_{seq}"));
            event["created"] = json!(seq);
            if event.get("durable").is_some() {
                event["durable"]["seq"] = json!(seq);
            }
            let chunk = format!("data: {event}\n\n");
            for s in streams.iter() {
                let _ = s.send(chunk.clone());
            }
        }
    }

    pub fn prompts(&self) -> Vec<Value> {
        self.submissions.lock().iter().filter(|(k, _, _)| k == "prompt").map(|(_, _, b)| b.clone()).collect()
    }

    pub fn decisions(&self) -> Vec<(String, String)> {
        self.replies.lock().iter().map(|(_, r, d)| (r.clone(), d.clone())).collect()
    }
}

fn catalog_route(query: &HashMap<String, String>, data: Value) -> Value {
    let directory = query.get("location[directory]").cloned().unwrap_or("/workspace".into());
    json!({"location": {"directory": directory, "project": {"id": "global", "directory": directory}}, "data": data})
}

fn test_model(id: &str, name: &str, variants: &[&str], context: i64) -> Value {
    json!({
        "id": id, "modelID": id, "providerID": "test", "name": name,
        "capabilities": {"tools": true, "input": ["text"], "output": ["text"]},
        "variants": variants.iter().map(|v| json!({"id": v})).collect::<Vec<_>>(),
        "time": {"released": 0}, "cost": [], "status": "active", "enabled": true, "limit": {"context": context, "output": 10000},
    })
}

async fn handle(fake: Arc<Fake>, req: axum::extract::Request) -> axum::response::Response {
    use axum::response::IntoResponse;
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let query: HashMap<String, String> = req
        .uri()
        .query()
        .map(|q| url::form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default();
    let bytes = axum::body::to_bytes(req.into_body(), usize::MAX).await.unwrap_or_default();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let ok = |v: Value| axum::Json(v).into_response();
    let none = || axum::http::StatusCode::NO_CONTENT.into_response();
    let not_found = |sid: &str| {
        (axum::http::StatusCode::NOT_FOUND, axum::Json(json!({"_tag": "SessionNotFoundError", "sessionID": sid, "message": "session not found"}))).into_response()
    };
    let enqueued = |sid: &str, id: &str, ty: &str| ok(json!({"data": {"id": id, "sessionID": sid, "time": {"created": 0}, "type": ty, "payload": {}, "delivery": "steer"}}));
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let response = match (method.as_str(), parts.as_slice()) {
        ("GET", ["api", "event"]) => {
            let (tx, rx) = mpsc::unbounded_channel::<String>();
            let _ = tx.send(format!("data: {}\n\n", json!({"id": "evt_connected", "type": "server.connected", "data": {}})));
            fake.streams.lock().push(tx);
            let stream = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|s| (Ok::<_, std::convert::Infallible>(s), rx)) });
            axum::response::Response::builder().header("content-type", "text/event-stream").body(axum::body::Body::from_stream(stream)).unwrap()
        }
        ("GET", ["api", "model"]) => ok(catalog_route(&query, json!([test_model("test-model", "Test Model", &["default", "high"], 100_000), test_model("second-model", "Second Model", &["low", "medium"], 200_000)]))),
        ("GET", ["api", "model", "default"]) => ok(catalog_route(&query, test_model("test-model", "Test Model", &["default", "high"], 100_000))),
        ("GET", ["api", "agent"]) => ok(catalog_route(
            &query,
            json!([
                {"id": "build", "name": "Build", "request": {"settings": {}, "headers": {}, "body": {}}, "mode": "primary", "hidden": false, "permissions": []},
                {"id": "plan", "name": "Plan", "description": "Plan first", "request": {"settings": {}, "headers": {}, "body": {}}, "mode": "primary", "hidden": false, "permissions": []},
            ]),
        )),
        ("GET", ["api", "command"]) => ok(catalog_route(&query, json!([{"name": "review", "description": "Review changes"}]))),
        ("GET", ["api", "plugin"]) => ok(catalog_route(&query, json!([{"id": "opencode.models.dev", "source": {"type": "builtin"}, "features": {"server": true}, "state": {"status": "active"}}]))),
        ("GET", ["api", "skill"]) => ok(catalog_route(&query, json!([]))),
        ("GET", ["api", "provider"]) => ok(catalog_route(&query, json!([{"id": "test", "name": "Test Provider", "activation": "auto", "package": ""}]))),
        ("GET", ["api", "location"]) => {
            let directory = query.get("location[directory]").cloned().unwrap_or("/workspace".into());
            ok(json!({"directory": directory, "project": {"id": "global", "directory": directory, "canonical": directory}}))
        }
        ("GET", ["api", "session"]) => {
            let parent = query.get("parentID");
            let sessions: Vec<Value> = fake.sessions.lock().values().filter(|s| parent.is_none_or(|p| s.get("parentID").and_then(Value::as_str) == Some(p))).cloned().collect();
            ok(json!({"data": sessions, "cursor": {}}))
        }
        ("POST", ["api", "session"]) => {
            let id = format!("ses_{}", fake.sessions_created.fetch_add(1, Ordering::SeqCst) + 1);
            let mut session = make_session(&id, None);
            session["location"] = body.get("location").cloned().unwrap_or(json!({"directory": "/workspace"}));
            fake.sessions.lock().insert(id, session.clone());
            ok(json!({"data": session}))
        }
        ("GET", ["api", "session", "active"]) => ok(json!({"data": {}})),
        ("GET", ["api", "session", sid]) => match fake.sessions.lock().get(*sid) {
            Some(s) => ok(json!({"data": s})),
            None => not_found(sid),
        },
        ("PATCH", ["api", "session", _]) => none(),
        ("DELETE", ["api", "session", sid]) => {
            if fake.sessions.lock().remove(*sid).is_some() {
                none()
            } else {
                not_found(sid)
            }
        }
        ("POST", ["api", "session", _, "model" | "agent"]) => none(),
        ("GET", ["api", "session", _, "message"]) => ok(json!({"data": [], "cursor": {}})),
        ("POST", ["api", "session", sid, "prompt"]) => {
            let id = body.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let text = body.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            fake.submissions.lock().push(("prompt".into(), sid.to_string(), body.clone()));
            let events = match fake.on_prompt.lock().as_ref() {
                Some(hook) => hook(sid, &id, &text),
                None => turn(sid, &id, vec![]),
            };
            fake.send(events);
            enqueued(sid, &id, "user")
        }
        ("POST", ["api", "session", sid, "command"]) => {
            fake.submissions.lock().push(("command".into(), sid.to_string(), body.clone()));
            none()
        }
        ("POST", ["api", "session", sid, "compact"]) => {
            let id = body.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            fake.submissions.lock().push(("compact".into(), sid.to_string(), body.clone()));
            fake.send(turn(sid, &id, vec![]));
            enqueued(sid, &id, "compaction")
        }
        ("POST", ["api", "session", sid, "synthetic"]) => {
            fake.submissions.lock().push(("synthetic".into(), sid.to_string(), body.clone()));
            enqueued(sid, "msg_synthetic", "synthetic")
        }
        ("POST", ["api", "session", sid, "interrupt"]) => {
            fake.interrupts.lock().push(sid.to_string());
            if !fake.sessions.lock().contains_key(*sid) {
                not_found(sid)
            } else {
                let events = fake.on_interrupt.lock().as_ref().map(|h| h(sid)).unwrap_or_default();
                let n = events.len();
                fake.send(events);
                ok(json!({"interrupted": n > 0}))
            }
        }
        ("POST", ["api", "session", sid, "permission", rid, "reply"]) => {
            let decision = body.get("decision").and_then(Value::as_str).unwrap_or("").to_string();
            fake.replies.lock().push((sid.to_string(), rid.to_string(), decision));
            none()
        }
        ("DELETE", ["api", "session", sid, "form", fid]) => {
            fake.cancelled_forms.lock().push((sid.to_string(), fid.to_string()));
            none()
        }
        ("POST", ["api", "session", sid, "form", fid, "reply"]) => {
            fake.replied_forms.lock().push((sid.to_string(), fid.to_string()));
            none()
        }
        ("PUT", ["api", "experimental", "mcp", _]) => none(),
        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
    };
    fake.changed.notify_waiters();
    response
}

// ---------------------------------------------------------------------------------------------
// client

/// What the client answers a permission or elicitation request with; it may wait for the agent to cancel it.
pub type Answer = Arc<dyn Fn(Value, watch::Receiver<bool>) -> BoxFuture<'static, Value> + Send + Sync>;

pub fn allow_once() -> Answer {
    Arc::new(|_, _| Box::pin(async { json!({"outcome": {"outcome": "selected", "optionId": "once"}}) }))
}

/// `untilWithdrawn`: answers `cancelled` once the agent cancels the request.
pub fn until_withdrawn() -> Answer {
    Arc::new(|_, mut cancelled| {
        Box::pin(async move {
            let _ = cancelled.wait_for(|c| *c).await;
            json!({"outcome": {"outcome": "cancelled"}})
        })
    })
}

/// An answer the test gives later (`Promise.withResolvers`).
#[derive(Clone)]
pub struct Gate(watch::Sender<Option<Value>>);

impl Gate {
    pub fn new() -> Gate {
        Gate(watch::channel(None).0)
    }
    pub fn resolve(&self, v: Value) {
        self.0.send_replace(Some(v));
    }
    pub async fn wait(&self) -> Value {
        let mut rx = self.0.subscribe();
        rx.wait_for(|v| v.is_some()).await.unwrap().clone().unwrap()
    }
}

pub fn gated(gate: &Gate) -> Answer {
    let gate = gate.clone();
    Arc::new(move |_, _| {
        let gate = gate.clone();
        Box::pin(async move { gate.wait().await })
    })
}

pub fn once_value() -> Value {
    json!({"outcome": {"outcome": "selected", "optionId": "once"}})
}

#[derive(Default)]
pub struct Options {
    pub on_prompt: Option<Hook>,
    pub on_interrupt: Option<Box<dyn Fn(&str) -> Vec<Value> + Send + Sync>>,
    pub permission: Option<Answer>,
    pub elicitation: Option<Answer>,
    pub capabilities: Value,
}

struct LineWriter {
    buf: Vec<u8>,
    tx: mpsc::UnboundedSender<Value>,
}

impl Write for LineWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(b);
        while let Some(i) = self.buf.iter().position(|c| *c == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            if let Ok(v) = serde_json::from_slice(&line) {
                let _ = self.tx.send(v);
            }
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone)]
pub struct Wire {
    pub server: Arc<Fake>,
    agent: Arc<Agent>,
    /// Every message the agent sent, in order.
    pub received: Arc<Mutex<Vec<Value>>>,
    changed: Arc<tokio::sync::Notify>,
    waiting: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    next_id: Arc<AtomicI64>,
    pub session_id: String,
}

impl Wire {
    /// `startSession`: a fake server, an agent talking to it, `initialize` and `session/new` in `/workspace`.
    pub async fn start(options: Options) -> Wire {
        let changed = Arc::new(tokio::sync::Notify::new());
        let fake = Arc::new(Fake { changed: changed.clone(), ..Default::default() });
        *fake.on_prompt.lock() = options.on_prompt;
        *fake.on_interrupt.lock() = options.on_interrupt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback({
            let fake = fake.clone();
            move |req: axum::extract::Request| handle(fake.clone(), req)
        });
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let conn = Arc::new(Conn { out: Mutex::new(Box::new(LineWriter { buf: vec![], tx })), next_id: AtomicI64::new(0), pending: Mutex::new(HashMap::new()) });
        let agent = Agent::new(conn, Client::new(&Endpoint { url, password: None }));
        let wire = Wire {
            server: fake,
            agent: agent.clone(),
            received: Arc::default(),
            changed: changed.clone(),
            waiting: Arc::default(),
            next_id: Arc::new(AtomicI64::new(1)),
            session_id: String::new(),
        };
        let (permission, elicitation) = (options.permission, options.elicitation);
        {
            let wire = wire.clone();
            tokio::spawn(async move {
                let mut cancels: HashMap<String, watch::Sender<bool>> = HashMap::new();
                while let Some(msg) = rx.recv().await {
                    wire.received.lock().push(msg.clone());
                    let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                    let id = msg.get("id").cloned();
                    match (method.as_str(), id) {
                        ("", Some(id)) => {
                            if let Some(tx) = id.as_i64().and_then(|n| wire.waiting.lock().remove(&n)) {
                                let _ = tx.send(msg.clone());
                            }
                        }
                        ("$/cancel_request", _) => {
                            if let Some(c) = cancels.get(&msg.pointer("/params/requestId").cloned().unwrap_or(Value::Null).to_string()) {
                                c.send_replace(true);
                            }
                        }
                        (m @ ("session/request_permission" | "elicitation/create"), Some(id)) => {
                            let is_permission = m == "session/request_permission";
                            let answer = if is_permission { permission.clone() } else { elicitation.clone() };
                            let (cancel, cancelled) = watch::channel(false);
                            cancels.insert(id.to_string(), cancel);
                            let params = msg.get("params").cloned().unwrap_or(Value::Null);
                            let agent = wire.agent.clone();
                            tokio::spawn(async move {
                                let result = match answer {
                                    Some(a) => a(params, cancelled).await,
                                    None if is_permission => json!({"outcome": {"outcome": "cancelled"}}),
                                    None => json!({"action": "cancel"}),
                                };
                                dispatch(&agent, json!({"jsonrpc": "2.0", "id": id, "result": result}));
                            });
                        }
                        _ => {}
                    }
                    changed.notify_waiters();
                }
            });
        }
        let mut wire = wire;
        let caps = if options.capabilities.is_null() { json!({}) } else { options.capabilities };
        let init = wire.request("initialize", json!({"protocolVersion": 1, "clientCapabilities": caps, "clientInfo": {"name": "test", "version": "1"}})).await;
        assert!(init.get("result").is_some(), "{init}");
        let created = wire.request("session/new", json!({"cwd": "/workspace", "mcpServers": []})).await;
        wire.session_id = created.pointer("/result/sessionId").and_then(Value::as_str).unwrap_or_else(|| panic!("{created}")).to_string();
        wire
    }

    /// Sends a request; the receiver gets the agent's whole response message.
    pub fn start_request(&self, method: &str, params: Value) -> oneshot::Receiver<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.waiting.lock().insert(id, tx);
        dispatch(&self.agent, json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        rx
    }

    pub async fn request(&self, method: &str, params: Value) -> Value {
        let rx = self.start_request(method, params);
        match tokio::time::timeout(Duration::from_secs(120), rx).await {
            Ok(Ok(v)) => v,
            _ => panic!("no response to {method}"),
        }
    }

    pub fn notify(&self, method: &str, params: Value) {
        dispatch(&self.agent, json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// A pending `session/prompt`: `.await` gives its result, panicking on an error.
    pub fn prompt(&self, sid: &str, text: &str) -> Pending {
        Pending(self.start_request("session/prompt", json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]})))
    }

    pub fn cancel(&self, sid: &str) {
        self.notify("session/cancel", json!({"sessionId": sid}));
    }

    /// Waits until `cond` holds, re-checking on every message and server request (a generous deadline turns a hang
    /// into a failure).
    pub async fn until(&self, what: &str, cond: impl Fn(&Wire) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if cond(self) {
                return;
            }
            if tokio::time::Instant::now() > deadline {
                panic!("timed out waiting for {what}");
            }
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }
    }

    /// The `session/update` notifications received, as `{sessionId, update}`.
    pub fn updates(&self) -> Vec<Value> {
        self.received.lock().iter().filter(|m| m.get("method").and_then(Value::as_str) == Some("session/update")).map(|m| m["params"].clone()).collect()
    }

    /// `turnUpdates`: the updates without command lists and usage.
    pub fn turn_updates(&self) -> Vec<Value> {
        self.updates()
            .into_iter()
            .map(|u| u["update"].clone())
            .filter(|u| !matches!(u.get("sessionUpdate").and_then(Value::as_str), Some("available_commands_update" | "usage_update")))
            .collect()
    }

    /// `[messageId, text]` of each `agent_message_chunk`.
    pub fn chunks(&self) -> Vec<(String, String)> {
        self.turn_updates()
            .iter()
            .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
            .map(|u| (u["messageId"].as_str().unwrap_or("").to_string(), u.pointer("/content/text").and_then(Value::as_str).unwrap_or("").to_string()))
            .collect()
    }

    pub fn has_chunk(&self, text: &str) -> bool {
        self.chunks().iter().any(|(_, t)| t == text)
    }

    pub fn requests(&self, method: &str) -> Vec<Value> {
        self.received.lock().iter().filter(|m| m.get("method").and_then(Value::as_str) == Some(method)).cloned().collect()
    }

    /// The `session/request_permission` params received.
    pub fn permissions(&self) -> Vec<Value> {
        self.requests("session/request_permission").into_iter().map(|m| m["params"].clone()).collect()
    }

    pub fn cancel_requests(&self) -> usize {
        self.requests("$/cancel_request").len()
    }
}

pub struct Pending(oneshot::Receiver<Value>);

impl Pending {
    /// The whole response message.
    pub async fn response(self) -> Value {
        match tokio::time::timeout(Duration::from_secs(120), self.0).await {
            Ok(Ok(v)) => v,
            _ => panic!("no response to session/prompt"),
        }
    }

    pub async fn result(self) -> Value {
        let r = self.response().await;
        r.get("result").cloned().unwrap_or_else(|| panic!("expected a result, got {r}"))
    }

    pub async fn stop_reason(self) -> String {
        self.result().await["stopReason"].as_str().unwrap_or("").to_string()
    }
}

// ---------------------------------------------------------------------------------------------
// 2.6.7 (#73743, #74441): `prompt.test.ts`, `turn.test.ts`, `permission.test.ts`

#[cfg(test)]
mod cases {
    use super::*;

    fn hook(f: impl Fn(&str, &str, &str) -> Vec<Value> + Send + Sync + 'static) -> Option<Hook> {
        Some(Box::new(f))
    }

    fn interrupts() -> Option<Box<dyn Fn(&str) -> Vec<Value> + Send + Sync>> {
        Some(Box::new(|sid: &str| vec![interrupted(sid)]))
    }

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    /// `prompt.test.ts` "maps … to an ACP error": an exhausted quota answers -32003 with the bare message and the
    /// same data; other failures keep -32603.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn maps_quota_failures_to_their_own_code() {
        let rows: Vec<(Box<dyn Fn(&str) -> Value + Send + Sync>, Value)> = vec![
            (
                Box::new(|sid: &str| failed(sid, json!({"type": "provider.quota", "message": "Weekly limit reached", "status": 429, "retryAfterMs": 3_600_000}))),
                json!({"code": -32003, "message": "Weekly limit reached", "data": {"service": "session", "errorName": "provider.quota", "status": 429, "retryAfterMs": 3_600_000}}),
            ),
            (
                Box::new(|sid: &str| {
                    durable_event("session.step.failed", json!({"sessionID": sid, "assistantMessageID": "msg_quota", "error": {"type": "provider.quota", "message": "Monthly limit reached", "status": 429}}))
                }),
                json!({"code": -32003, "message": "Monthly limit reached", "data": {"service": "session", "errorName": "provider.quota", "status": 429}}),
            ),
            (
                Box::new(|sid: &str| failed(sid, json!({"type": "provider.rate-limit", "message": "Rate limit reached", "status": 429, "retryAfterMs": 60_000}))),
                json!({"code": -32603, "message": "Internal error: Rate limit reached", "data": {"service": "session", "errorName": "provider.rate-limit", "status": 429, "retryAfterMs": 60_000}}),
            ),
        ];
        for (failure, expected) in rows {
            let failure = Arc::new(failure);
            let acp = Wire::start(Options {
                on_prompt: hook(move |sid, id, _| vec![delivered(sid, id), text_delta(sid, "msg_auth", "partial"), failure(sid), succeeded(sid)]),
                ..Default::default()
            })
            .await;
            let response = acp.prompt(&acp.session_id, "hello").response().await;
            assert_eq!(response["error"], expected);
        }
    }

    /// `prompt.test.ts` "streams a later wake after cancelling a prompt without a tracked child or shell".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streams_a_later_wake_after_cancelling_a_prompt_without_a_tracked_child_or_shell() {
        let lost = json!({"type": "provider.transport", "message": "stream connection lost"});
        let acp = Wire::start(Options {
            on_prompt: hook(move |sid, id, text| {
                if text != "hold" {
                    return turn(sid, id, vec![]);
                }
                vec![
                    delivered(sid, id),
                    text_delta(sid, "msg_held", "working"),
                    durable_event("session.step.failed", json!({"sessionID": sid, "assistantMessageID": "msg_held", "error": lost})),
                    durable_event("session.retry.scheduled", json!({"sessionID": sid, "assistantMessageID": "msg_held", "attempt": 1, "at": 0, "error": lost})),
                ]
            }),
            on_interrupt: interrupts(),
            ..Default::default()
        })
        .await;
        let sid = acp.session_id.clone();
        let prompt = acp.prompt(&sid, "hold");
        acp.until("the held turn streams", |a| a.has_chunk("working")).await;
        assert_eq!(acp.request("session/set_mode", json!({"sessionId": sid, "modeId": "build"})).await["result"], json!({}));
        acp.cancel(&sid);
        assert_eq!(prompt.stop_reason().await, "cancelled");
        acp.server.send(turn(&sid, "msg_notice", vec![text_delta(&sid, "msg_wake", "after cancel")]));
        acp.until("the wake after cancelling", |a| a.has_chunk("after cancel")).await;
    }

    /// `turn.test.ts` "streams successive wakes after end_turn without a tracked child or shell": a pushed MCP event
    /// and a media completion both deliver new inbox items without another ACP prompt.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streams_successive_wakes_after_end_turn_without_a_tracked_child_or_shell() {
        let acp = Wire::start(Options { on_prompt: hook(|sid, id, text| turn(sid, id, vec![text_delta(sid, id, text)])), ..Default::default() }).await;
        let sid = acp.session_id.clone();
        assert_eq!(acp.prompt(&sid, "launch").stop_reason().await, "end_turn");
        let mut events = turn(&sid, "msg_event", vec![text_delta(&sid, "msg_event_reply", "event reply")]);
        events.extend(turn(&sid, "msg_media", vec![text_delta(&sid, "msg_media_reply", "media reply")]));
        acp.server.send(events);
        acp.until("the media reply", |a| a.has_chunk("media reply")).await;
        assert_eq!(acp.prompt(&sid, "next").stop_reason().await, "end_turn");
        let texts: Vec<String> = acp.chunks().into_iter().map(|(_, t)| t).collect();
        assert_eq!(texts, ["launch", "event reply", "media reply", "next"]);
    }

    /// `turn.test.ts` "streams a wake that starts during admission of the next prompt".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streams_a_wake_that_starts_during_admission_of_the_next_prompt() {
        let acp = Wire::start(Options {
            on_prompt: hook(|sid, id, text| {
                if text == "launch" {
                    return turn(sid, id, vec![]);
                }
                let mut events = vec![delivered(sid, "msg_wake"), text_delta(sid, "msg_background", "background")];
                events.extend(turn(sid, id, vec![text_delta(sid, "msg_next", "next")]));
                events
            }),
            ..Default::default()
        })
        .await;
        let sid = acp.session_id.clone();
        acp.prompt(&sid, "launch").result().await;
        assert_eq!(acp.prompt(&sid, "next").stop_reason().await, "end_turn");
        assert_eq!(acp.turn_updates().len(), 2, "{:?}", acp.turn_updates());
        assert_eq!(acp.chunks(), pairs(&[("msg_background", "background"), ("msg_next", "next")]));
    }

    /// `turn.test.ts` "a slash command leaves an active wake streaming".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slash_command_leaves_an_active_wake_streaming() {
        let acp = Wire::start(Options::default()).await;
        let sid = acp.session_id.clone();
        acp.prompt(&sid, "launch").result().await;
        acp.server.send([delivered(&sid, "msg_wake"), text_delta(&sid, "msg_reply", "before")]);
        acp.until("the wake streams", |a| a.has_chunk("before")).await;
        assert_eq!(acp.prompt(&sid, "/review").stop_reason().await, "end_turn");
        acp.server.send([text_delta(&sid, "msg_reply", "after"), succeeded(&sid)]);
        acp.prompt(&sid, "next").result().await;
        assert_eq!(acp.turn_updates().len(), 2, "{:?}", acp.turn_updates());
        assert_eq!(acp.chunks(), pairs(&[("msg_reply", "before"), ("msg_reply", "after")]));
        assert_eq!(acp.server.submissions.lock().iter().filter(|(k, _, _)| k == "command").count(), 1);
    }

    /// `turn.test.ts` "streams the rest of an active wake until the new prompt is delivered".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streams_the_rest_of_an_active_wake_until_the_new_prompt_is_delivered() {
        let acp = Wire::start(Options {
            on_prompt: hook(|sid, id, text| {
                if text == "launch" {
                    return turn(sid, id, vec![]);
                }
                let mut events = vec![text_delta(sid, "msg_wake_reply", "after"), step_ended(sid, "msg_wake_reply", "length")];
                events.extend(turn(sid, id, vec![text_delta(sid, "msg_next", "next")]));
                events
            }),
            ..Default::default()
        })
        .await;
        let sid = acp.session_id.clone();
        acp.prompt(&sid, "launch").result().await;
        acp.server.send([delivered(&sid, "msg_wake"), text_delta(&sid, "msg_wake_reply", "before")]);
        acp.until("the wake streams", |a| a.has_chunk("before")).await;
        assert_eq!(acp.prompt(&sid, "next").result().await, json!({"stopReason": "end_turn", "_meta": {}}));
        assert_eq!(acp.turn_updates().len(), 3, "{:?}", acp.turn_updates());
        assert_eq!(acp.chunks(), pairs(&[("msg_wake_reply", "before"), ("msg_wake_reply", "after"), ("msg_next", "next")]));
    }

    /// `permission.test.ts` "withdraws a child's permission settled elsewhere after a sibling wakes the parent".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn withdraws_a_childs_permission_settled_elsewhere_after_a_sibling_wakes_the_parent() {
        let acp = Wire::start(Options {
            on_prompt: hook(|sid, id, _| turn(sid, id, vec![child_created("ses_first", sid, "First"), child_created("ses_second", sid, "Second")])),
            permission: Some(until_withdrawn()),
            ..Default::default()
        })
        .await;
        let sid = acp.session_id.clone();
        acp.prompt(&sid, "launch").result().await;
        acp.server.send([permission_asked("ses_first", "perm_first", json!({}))]);
        acp.until("child permission", |a| a.permissions().len() == 1).await;
        let mut events = vec![succeeded("ses_second")];
        events.extend(turn(&sid, "msg_second", vec![]));
        events.push(permission_replied("ses_first", "perm_first"));
        events.push(succeeded("ses_first"));
        events.extend(turn(&sid, "msg_first", vec![text_delta(&sid, "msg_reply", "first finished")]));
        acp.server.send(events);
        acp.until("the reply", |a| a.chunks().iter().any(|(m, _)| m == "msg_reply")).await;
        acp.until("the request withdrawn", |a| a.cancel_requests() > 0).await;
        assert!(acp.server.replies.lock().is_empty());
    }

    /// `permission.test.ts` "keeps a wake's outstanding child permissions across a new prompt".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn keeps_a_wakes_outstanding_child_permissions_across_a_new_prompt() {
        let first = Gate::new();
        let held = gated(&first);
        let acp = Wire::start(Options {
            on_prompt: hook(|sid, id, text| if text == "launch" { turn(sid, id, vec![]) } else { turn(sid, id, vec![text_delta(sid, "msg_next", "next")]) }),
            permission: Some(Arc::new(move |params: Value, cancelled| {
                if params.pointer("/toolCall/toolCallId") == Some(&json!("ses_first:perm_first")) { held(params, cancelled) } else { allow_once()(params, cancelled) }
            })),
            ..Default::default()
        })
        .await;
        let sid = acp.session_id.clone();
        acp.prompt(&sid, "launch").result().await;
        acp.server.send(turn(
            &sid,
            "msg_wake",
            vec![
                child_created("ses_first", &sid, "First"),
                child_created("ses_second", &sid, "Second"),
                permission_asked("ses_first", "perm_first", json!({})),
                permission_asked("ses_second", "perm_second", json!({})),
            ],
        ));
        acp.until("first child permission", |a| a.permissions().len() == 1).await;
        assert_eq!(acp.prompt(&sid, "next").stop_reason().await, "end_turn");
        assert_eq!(acp.cancel_requests(), 0);
        assert!(acp.server.replies.lock().is_empty());
        first.resolve(once_value());
        acp.until("both children answered", |a| a.server.replies.lock().len() == 2).await;
        assert_eq!(acp.server.decisions(), pairs(&[("perm_first", "once"), ("perm_second", "once")]));
    }

    /// `permission.test.ts` "keeps a wake's pending permission until another client answers it during prompt
    /// admission".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn keeps_a_wakes_pending_permission_until_another_client_answers_it_during_prompt_admission() {
        let acp = Wire::start(Options {
            on_prompt: hook(|sid, id, text| if text == "launch" { turn(sid, id, vec![]) } else { vec![text_delta(sid, "msg_wake_reply", "waiting")] }),
            permission: Some(until_withdrawn()),
            ..Default::default()
        })
        .await;
        let sid = acp.session_id.clone();
        acp.prompt(&sid, "launch").result().await;
        acp.server.send([delivered(&sid, "msg_wake"), permission_asked(&sid, "perm_wake", json!({}))]);
        acp.until("wake permission", |a| a.permissions().len() == 1).await;
        let prompt = acp.prompt(&sid, "next");
        acp.until("the wake's reply", |a| a.has_chunk("waiting")).await;
        assert_eq!(acp.cancel_requests(), 0);
        let next = acp.server.prompts()[1]["id"].as_str().unwrap().to_string();
        let mut events = vec![permission_replied(&sid, "perm_wake")];
        events.extend(turn(&sid, &next, vec![]));
        acp.server.send(events);
        assert_eq!(prompt.stop_reason().await, "end_turn");
        acp.until("the request withdrawn", |a| a.cancel_requests() > 0).await;
        assert!(acp.server.replies.lock().is_empty());
    }

    /// `permission.test.ts` "a child's permission during a later prompt does not hold up end_turn or its wake".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_childs_permission_during_a_later_prompt_does_not_hold_up_end_turn_or_its_wake() {
        let acp = Wire::start(Options {
            on_prompt: hook(|sid, id, text| {
                if text == "launch" { turn(sid, id, vec![child_created("ses_child", sid, "First")]) } else { turn(sid, id, vec![permission_asked("ses_child", "perm_child", json!({}))]) }
            }),
            permission: Some(until_withdrawn()),
            ..Default::default()
        })
        .await;
        let sid = acp.session_id.clone();
        acp.prompt(&sid, "launch").result().await;
        let next = acp.prompt(&sid, "next");
        acp.until("child permission", |a| a.permissions().len() == 1).await;
        assert_eq!(next.stop_reason().await, "end_turn");
        let mut events = vec![permission_replied("ses_child", "perm_child"), succeeded("ses_child")];
        events.extend(turn(&sid, "msg_notice", vec![text_delta(&sid, "msg_reply", "finished")]));
        acp.server.send(events);
        acp.until("the wake", |a| a.has_chunk("finished")).await;
        acp.until("the request withdrawn", |a| a.cancel_requests() > 0).await;
        assert!(acp.server.decisions().is_empty());
    }

    /// `permission.test.ts` "settles a queued prompt permission answered elsewhere while a child waits".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settles_a_queued_prompt_permission_answered_elsewhere_while_a_child_waits() {
        let child = Gate::new();
        let acp = Wire::start(Options {
            on_prompt: hook(|sid, id, text| {
                if text == "launch" {
                    return turn(sid, id, vec![child_created("ses_child", sid, "First")]);
                }
                let mut events = turn(sid, id, vec![permission_asked(sid, "perm_parent", json!({}))]);
                events.push(permission_replied(sid, "perm_parent"));
                events
            }),
            permission: Some(gated(&child)),
            ..Default::default()
        })
        .await;
        let sid = acp.session_id.clone();
        acp.prompt(&sid, "launch").result().await;
        acp.server.send([permission_asked("ses_child", "perm_child", json!({}))]);
        acp.until("child permission", |a| a.permissions().len() == 1).await;
        assert_eq!(acp.prompt(&sid, "next").stop_reason().await, "end_turn");
        child.resolve(once_value());
        acp.server.send([permission_asked("ses_child", "perm_later", json!({}))]);
        acp.until("the later permission answered", |a| a.server.replies.lock().iter().any(|(_, r, _)| r == "perm_later")).await;
        assert_eq!(acp.server.decisions(), pairs(&[("perm_child", "once"), ("perm_later", "once")]));
    }

    /// `permission.test.ts` "cancelling the next prompt leaves older child permissions and forms open".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_the_next_prompt_leaves_older_child_permissions_and_forms_open() {
        let child = Gate::new();
        let acp = Wire::start(Options {
            capabilities: json!({"elicitation": {"form": {}}}),
            on_prompt: hook(|sid, id, text| {
                if text == "launch" { turn(sid, id, vec![child_created("ses_child", sid, "First")]) } else { vec![delivered(sid, id), text_delta(sid, "msg_next", "next")] }
            }),
            on_interrupt: interrupts(),
            permission: Some(gated(&child)),
            elicitation: Some(Arc::new(|_, _| Box::pin(async { json!({"action": "accept", "content": {"q0": "Bun"}}) }))),
        })
        .await;
        let sid = acp.session_id.clone();
        acp.prompt(&sid, "launch").result().await;
        acp.server.send([permission_asked("ses_child", "perm_child", json!({"source": {"type": "tool", "messageID": "msg_child", "id": "call_child"}})), question("ses_child", "frm_child")]);
        acp.until("child permission", |a| a.permissions().len() == 1).await;
        let next = acp.prompt(&sid, "next");
        acp.until("the next prompt streams", |a| a.has_chunk("next")).await;
        acp.cancel(&sid);
        assert_eq!(next.stop_reason().await, "cancelled");
        assert_eq!(acp.cancel_requests(), 0);
        child.resolve(once_value());
        acp.until("the form answered", |a| a.server.replied_forms.lock().len() == 1).await;
        assert_eq!(acp.server.decisions(), pairs(&[("perm_child", "once")]));
        assert!(acp.server.cancelled_forms.lock().is_empty());
    }

    /// `permission.test.ts` "keeps an image job's permission raised %s a later prompt (%s)".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn keeps_an_image_jobs_permission_raised_around_a_later_prompt() {
        for (when, reason) in [("before", "cancelled"), ("during", "cancelled"), ("during", "end_turn")] {
            let overwrite = Gate::new();
            let acp = Wire::start(Options {
                on_prompt: hook(|sid, id, text| {
                    if text != "launch" {
                        return vec![delivered(sid, id), text_delta(sid, "msg_next", "next")];
                    }
                    turn(
                        sid,
                        id,
                        vec![
                            tool_started(sid, "call_image", "generate_image"),
                            tool_called(sid, "call_image", json!({"path": "art.png"})),
                            tool_succeeded(sid, "call_image", json!({"jobID": "img_1"}), "started"),
                        ],
                    )
                }),
                on_interrupt: interrupts(),
                permission: Some(gated(&overwrite)),
                ..Default::default()
            })
            .await;
            let sid = acp.session_id.clone();
            acp.prompt(&sid, "launch").result().await;
            let ask = async || {
                acp.server.send([permission_asked(&sid, "perm_overwrite", json!({"action": "edit", "resources": ["art.png"], "source": tool_source("call_image")}))]);
                acp.until("the job's permission", |a| a.permissions().len() == 1).await;
            };
            if when == "before" {
                ask().await;
            }
            let next = acp.prompt(&sid, "next");
            acp.until("the next prompt streams", |a| a.has_chunk("next")).await;
            if when == "during" {
                ask().await;
            }
            if reason == "cancelled" {
                acp.cancel(&sid);
            } else {
                acp.server.send([succeeded(&sid)]);
            }
            assert_eq!(next.stop_reason().await, reason, "{when} {reason}");
            assert!(acp.server.decisions().is_empty(), "{when} {reason}");
            assert_eq!(acp.cancel_requests(), 0, "{when} {reason}");
            overwrite.resolve(once_value());
            acp.until("the job's permission answered", |a| a.server.replies.lock().len() == 1).await;
            assert_eq!(acp.server.decisions(), pairs(&[("perm_overwrite", "once")]), "{when} {reason}");
        }
    }

    /// `permission.test.ts` "a script moving to the background keeps its permission open without delaying
    /// end_turn".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_script_moving_to_the_background_keeps_its_permission_open_without_delaying_end_turn() {
        let pending = Gate::new();
        let acp = Wire::start(Options {
            on_prompt: hook(|sid, id, _| {
                vec![
                    delivered(sid, id),
                    tool_started(sid, "call_script", "execute"),
                    tool_called(sid, "call_script", json!({"code": "return await tools.read({ path: 'file' })"})),
                    permission_asked(sid, "perm_read", json!({"action": "read", "source": tool_source("call_script")})),
                ]
            }),
            permission: Some(gated(&pending)),
            ..Default::default()
        })
        .await;
        let sid = acp.session_id.clone();
        let prompt = acp.prompt(&sid, "launch");
        acp.until("the script's permission", |a| a.permissions().len() == 1).await;
        acp.server.send([tool_succeeded(&sid, "call_script", json!({"jobID": "cm_1"}), "backgrounded"), succeeded(&sid)]);
        assert_eq!(prompt.stop_reason().await, "end_turn");
        pending.resolve(once_value());
        acp.until("the permission answered", |a| a.server.replies.lock().len() == 1).await;
        assert_eq!(acp.server.decisions(), pairs(&[("perm_read", "once")]));
    }

    /// `permission.test.ts` "withdraws an interrupted wake's tool permission before the next prompt asks".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn withdraws_an_interrupted_wakes_tool_permission_before_the_next_prompt_asks() {
        let acp = Wire::start(Options {
            on_prompt: hook(|sid, id, text| if text == "launch" { turn(sid, id, vec![]) } else { turn(sid, id, vec![permission_asked(sid, "perm_next", json!({}))]) }),
            permission: Some(Arc::new(|params: Value, cancelled| {
                if params.pointer("/toolCall/toolCallId") == Some(&json!("call_wake")) { until_withdrawn()(params, cancelled) } else { allow_once()(params, cancelled) }
            })),
            ..Default::default()
        })
        .await;
        let sid = acp.session_id.clone();
        acp.prompt(&sid, "launch").result().await;
        acp.server.send([
            delivered(&sid, "msg_wake"),
            tool_started(&sid, "call_wake", "shell"),
            tool_called(&sid, "call_queued", json!({"command": "pwd"})),
            permission_asked(&sid, "perm_wake", json!({"source": {"type": "tool", "messageID": "msg_wake", "id": "call_wake"}})),
            permission_asked(&sid, "perm_queued", json!({"source": {"type": "tool", "messageID": "msg_wake", "id": "call_queued"}})),
        ]);
        acp.until("the wake's permission", |a| a.permissions().len() == 1).await;
        acp.server.send([interrupted(&sid)]);
        assert_eq!(acp.prompt(&sid, "next").stop_reason().await, "end_turn");
        assert_eq!(acp.cancel_requests(), 1);
        assert_eq!(acp.server.decisions(), pairs(&[("perm_next", "once")]));
    }

    /// `permission.test.ts` "lets a directly prompted child handle its own permissions and forms until closed".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lets_a_directly_prompted_child_handle_its_own_permissions_and_forms_until_closed() {
        let child = "ses_child";
        let started = || durable_event("session.execution.started", json!({"sessionID": "ses_child"}));
        let acp = Wire::start(Options {
            capabilities: json!({"elicitation": {"form": {}}}),
            on_prompt: hook(move |sid, id, _| {
                if sid != child {
                    return turn(sid, id, vec![child_created(child, sid, "Child"), succeeded(child)]);
                }
                turn(
                    child,
                    id,
                    vec![
                        started(),
                        permission_asked(child, "perm_child", json!({})),
                        question(child, "frm_child"),
                        child_created("ses_nested", child, "Nested"),
                        tool_started("ses_nested", "call_read", "read"),
                        tool_called("ses_nested", "call_read", json!({"path": "notes.md"})),
                        permission_asked("ses_nested", "perm_nested", json!({"source": tool_source("call_read")})),
                        question("ses_nested", "frm_nested"),
                        succeeded("ses_nested"),
                    ],
                )
            }),
            permission: Some(allow_once()),
            elicitation: Some(Arc::new(|_, _| Box::pin(async { json!({"action": "accept", "content": {"q0": "Bun"}}) }))),
            ..Default::default()
        })
        .await;
        let sid = acp.session_id.clone();
        acp.prompt(&sid, "launch").result().await;
        acp.server.sessions.lock().insert(child.into(), make_session(child, Some(&sid)));
        let resumed = acp.request("session/resume", json!({"sessionId": child, "cwd": "/workspace", "mcpServers": []})).await;
        assert!(resumed.get("result").is_some(), "{resumed}");
        acp.prompt(child, "ask").result().await;
        let mut events = vec![started()];
        events.extend(turn(child, "msg_wake", vec![permission_asked(child, "perm_wake", json!({}))]));
        acp.server.send(events);
        let replied = |id: &'static str| move |a: &Wire| a.server.replies.lock().iter().any(|(_, r, _)| r == id);
        acp.until("perm_wake", replied("perm_wake")).await;

        // Both listeners also see new descendants without a listener of their own after the prompt ends.
        acp.server.send([child_created("ses_late", child, "Late"), permission_asked("ses_late", "perm_late", json!({}))]);
        acp.until("perm_late", replied("perm_late")).await;
        assert_eq!(acp.request("session/close", json!({"sessionId": child})).await["result"], json!({}));
        acp.server.send([started(), permission_asked(child, "perm_parent", json!({}))]);
        acp.until("perm_parent", replied("perm_parent")).await;
        let asked: Vec<(String, String)> = acp
            .permissions()
            .iter()
            .map(|p| (p["sessionId"].as_str().unwrap_or("").to_string(), p.pointer("/toolCall/toolCallId").and_then(Value::as_str).unwrap_or("").to_string()))
            .collect();
        assert_eq!(asked.len(), 5, "{asked:?}");
        assert_eq!(asked.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>(), [child, child, child, child, sid.as_str()]);
        assert_eq!(asked[1].1, "ses_nested:call_read");
        assert_eq!(asked[3].1, "ses_late:perm_late");
        assert_eq!(acp.server.decisions(), pairs(&[("perm_child", "once"), ("perm_nested", "once"), ("perm_wake", "once"), ("perm_late", "once"), ("perm_parent", "once")]));
        let elicited: Vec<String> = acp.requests("elicitation/create").iter().map(|m| m.pointer("/params/sessionId").and_then(Value::as_str).unwrap_or("").to_string()).collect();
        assert_eq!(elicited, [child, child]);
        let forms: Vec<String> = acp.server.replied_forms.lock().iter().map(|(_, f)| f.clone()).collect();
        assert_eq!(forms, ["frm_child", "frm_nested"]);
    }
}
