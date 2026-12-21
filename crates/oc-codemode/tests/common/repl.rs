//! The runtime the REPL recordings run in (`tests/recorder/repl-cases.ts`) and the check that replays them through
//! a persistent session (`codemode_repl`): the language corpus's tools and extension `host` (without `open`), and the
//! extension `repl` with `wait(name)` (resolves with the name once a cell calls `open(name)`), `open(name)`, `hang()`
//! (never settles), `adder(n)` (a host function adding `n`) and `count()` (how many times it was called). Hooks
//! record each call's key; the store keeps blobs in memory under `k1`, `k2`, ... (a `drop` step loses one, and a
//! `storeMode` step makes its reads hang).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use oc_codemode::codemode::{CodeMode, ExecutionLimits};
use oc_codemode::host::{
    ExtensionInvocation, Host, HostCall, HostFunction, HostValue, SimpleExtension, ToolCallError, ToolInvocation,
};
use oc_codemode::session::{CellOptions, Session, SessionOptions, SessionStore, TrimOptions};
use oc_codemode::tool_runtime::{ToolDef, ToolEntry};
use serde_json::{json, Value as Json};

use super::common::json_eq_strict;

#[derive(Default)]
struct Gate {
    opened: bool,
    waiters: Vec<tokio::sync::oneshot::Sender<String>>,
}

/// What one script's host shares between its calls.
#[derive(Default)]
pub struct World {
    gates: Mutex<HashMap<String, Gate>>,
    counter: AtomicU64,
    hooks: Mutex<Vec<String>>,
    puts: Mutex<Vec<String>>,
    gets: Mutex<Vec<String>>,
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    added: AtomicU64,
    hang: std::sync::atomic::AtomicBool,
}

impl World {
    fn waiting(&self, name: &str) -> bool {
        self.gates.lock().unwrap().get(name).is_some_and(|g| !g.waiters.is_empty())
    }
}

struct Hooked {
    world: Arc<World>,
}

impl Host for Hooked {
    fn call(&self, path: &str, input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        let refused = path == "fail";
        Box::pin(async move { if refused { Err(ToolCallError::Failure("refused".into())) } else { Ok(input) } })
    }
    fn tool_before(&self, call: &ToolInvocation) -> BoxFuture<'static, Result<(), ToolCallError>> {
        self.world.hooks.lock().unwrap().push(format!("tool {} {}", call.name, call.key.clone().unwrap_or_default()));
        Box::pin(async { Ok(()) })
    }
    fn extension_before(&self, call: &ExtensionInvocation) -> BoxFuture<'static, Result<(), HostValue>> {
        self.world.hooks.lock().unwrap().push(format!("extension {} {}", call.name, call.key.clone().unwrap_or_default()));
        Box::pin(async { Ok(()) })
    }
}

type Reply = Box<dyn Fn(&Arc<World>, Vec<HostValue>) -> HostCall + Send + Sync>;

struct Function {
    name: &'static str,
    asynchronous: bool,
    world: Arc<World>,
    reply: Reply,
}

impl HostFunction for Function {
    fn name(&self) -> &str {
        self.name
    }
    fn asynchronous(&self) -> bool {
        self.asynchronous
    }
    fn call(&self, args: Vec<HostValue>) -> HostCall {
        (self.reply)(&self.world, args)
    }
}

struct Adder(f64);

impl HostFunction for Adder {
    fn name(&self) -> &str {
        "adder"
    }
    fn length(&self) -> usize {
        1
    }
    fn call(&self, args: Vec<HostValue>) -> HostCall {
        let x = match args.first() {
            Some(HostValue::Number(n)) => *n,
            _ => f64::NAN,
        };
        HostCall::Ready(Ok(HostValue::Number(x + self.0)))
    }
}

fn text(args: &[HostValue]) -> String {
    match args.first() {
        Some(HostValue::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn function(world: &Arc<World>, name: &'static str, asynchronous: bool, reply: Reply) -> (String, Arc<dyn HostFunction>) {
    (name.to_string(), Arc::new(Function { name, asynchronous, world: world.clone(), reply }))
}

fn extensions(world: &Arc<World>) -> Vec<Arc<dyn oc_codemode::host::Extension>> {
    let pending = |value: Result<HostValue, HostValue>| HostCall::Pending(Box::pin(async move { value }));
    let host = vec![
        function(world, "echo", false, Box::new(|_, args| HostCall::Ready(Ok(HostValue::Array(args))))),
        function(world, "echoAsync", true, Box::new(move |_, args| pending(Ok(HostValue::Array(args))))),
        function(
            world,
            "reject",
            true,
            Box::new(move |_, _| {
                pending(Err(HostValue::Error { name: "TypeError".into(), message: "nope".into(), cause: None, fields: vec![] }))
            }),
        ),
        function(world, "bytes", false, Box::new(|_, _| HostCall::Ready(Ok(HostValue::Buffer(b"host".to_vec()))))),
    ];
    let repl = vec![
        function(
            world,
            "wait",
            true,
            Box::new(|world, args| {
                let name = text(&args);
                let mut gates = world.gates.lock().unwrap();
                let gate = gates.entry(name.clone()).or_default();
                if gate.opened {
                    return HostCall::Pending(Box::pin(async move { Ok(HostValue::String(name)) }));
                }
                let (tx, rx) = tokio::sync::oneshot::channel();
                gate.waiters.push(tx);
                HostCall::Pending(Box::pin(async move { Ok(HostValue::String(rx.await.unwrap_or_default())) }))
            }),
        ),
        function(
            world,
            "open",
            false,
            Box::new(|world, args| {
                let name = text(&args);
                let mut gates = world.gates.lock().unwrap();
                let gate = gates.entry(name.clone()).or_default();
                gate.opened = true;
                for waiter in gate.waiters.drain(..) {
                    let _ = waiter.send(name.clone());
                }
                HostCall::Ready(Ok(HostValue::String(name)))
            }),
        ),
        function(
            world,
            "hang",
            true,
            Box::new(|world, _| {
                let (tx, rx) = tokio::sync::oneshot::channel::<String>();
                world.gates.lock().unwrap().entry("hang".into()).or_default().waiters.push(tx);
                HostCall::Pending(Box::pin(async move {
                    let _ = rx.await;
                    futures::future::pending::<()>().await;
                    Ok(HostValue::Undefined)
                }))
            }),
        ),
        function(
            world,
            "adder",
            false,
            Box::new(|_, args| {
                let n = match args.first() {
                    Some(HostValue::Number(n)) => *n,
                    _ => 0.0,
                };
                HostCall::Ready(Ok(HostValue::Function(Arc::new(Adder(n)))))
            }),
        ),
        function(
            world,
            "count",
            false,
            Box::new(|world, _| HostCall::Ready(Ok(HostValue::Number((world.counter.fetch_add(1, Ordering::SeqCst) + 1) as f64)))),
        ),
    ];
    vec![
        Arc::new(SimpleExtension { name: "host".into(), globals: host }),
        Arc::new(SimpleExtension { name: "repl".into(), globals: repl }),
    ]
}

fn limits(options: &Json) -> ExecutionLimits {
    let limits = options.get("limits").cloned().unwrap_or(json!({ "timeoutMs": 5000 }));
    ExecutionLimits {
        timeout_ms: limits["timeoutMs"].as_f64(),
        max_tool_calls: limits["maxToolCalls"].as_f64(),
        max_output_bytes: limits["maxOutputBytes"].as_f64(),
    }
}

/// The runtime of one script.
pub fn runtime(world: &Arc<World>, options: &Json) -> CodeMode {
    let tools = vec![
        ToolEntry::Tool(ToolDef::new("echo", "Echo the input", json!({})).with_output(json!({}))),
        ToolEntry::Tool(ToolDef::new("shop.show", "Show raw input", json!({ "type": "object" }))),
        ToolEntry::Tool(ToolDef::new("fail", "Fail", json!({}))),
    ];
    CodeMode::new(tools, Arc::new(Hooked { world: world.clone() }), extensions(world), limits(options)).unwrap()
}

struct Store {
    world: Arc<World>,
}

impl SessionStore for Store {
    fn put(&self, bytes: Vec<u8>) -> BoxFuture<'static, Result<String, String>> {
        let mut blobs = self.world.blobs.lock().unwrap();
        let key = format!("k{}", self.world.added.fetch_add(1, Ordering::SeqCst) + 1);
        blobs.insert(key.clone(), bytes);
        self.world.puts.lock().unwrap().push(key.clone());
        Box::pin(async move { Ok(key) })
    }
    fn get(&self, key: &str) -> BoxFuture<'static, Result<Vec<u8>, String>> {
        self.world.gets.lock().unwrap().push(key.to_string());
        if self.world.hang.load(Ordering::SeqCst) {
            // It waits on the gate "get", so a `start` step's `until: "get"` waits for it.
            let (tx, rx) = tokio::sync::oneshot::channel::<String>();
            self.world.gates.lock().unwrap().entry("get".into()).or_default().waiters.push(tx);
            return Box::pin(async move {
                let _ = rx.await;
                futures::future::pending::<Result<Vec<u8>, String>>().await
            });
        }
        let found = self.world.blobs.lock().unwrap().get(key).cloned();
        let key = key.to_string();
        Box::pin(async move { found.ok_or(format!("no blob {key}")) })
    }
}

fn pairs(value: Option<&Json>) -> Vec<(String, Json)> {
    value.and_then(Json::as_object).map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default()
}

fn cell_options(step: &Json, run_id: String) -> CellOptions {
    CellOptions { bindings: pairs(step.get("bindings")), run_id: Some(step["runId"].as_str().map(String::from).unwrap_or(run_id)), recorder: None }
}

fn attempt<T: serde::Serialize>(result: Result<T, oc_codemode::session::SessionError>, show: bool) -> Json {
    match result {
        Ok(value) if show => json!({ "ok": true, "value": serde_json::to_value(value).unwrap() }),
        Ok(_) => json!({ "ok": true }),
        Err(e) => json!({ "ok": false, "error": e.0 }),
    }
}

/// The steps' results of one script, as the recorder writes them.
pub async fn run_script(script: &Json) -> Vec<Json> {
    let options = script.get("options").cloned().unwrap_or(json!({}));
    let world = Arc::new(World::default());
    let runtime = runtime(&world, &options);
    let store: Option<Arc<dyn SessionStore>> =
        options.get("store").map(|_| Arc::new(Store { world: world.clone() }) as Arc<dyn SessionStore>);
    let session_options = SessionOptions {
        bindings: pairs(options.get("bindings")),
        run_id: Some(options["runId"].as_str().unwrap_or("session").to_string()),
        store,
        plain: false,
    };
    let mut session: Session = runtime.session(session_options.clone());
    let mut saved: Option<Vec<u8>> = None;
    let mut started: HashMap<String, tokio::task::JoinHandle<oc_codemode::codemode::ExecResult>> = HashMap::new();
    let mut results = Vec::new();
    let spawn = |session: &Session, step: &Json, run_id: String| {
        let session = session.clone();
        let code = step["code"].as_str().unwrap().to_string();
        let options = cell_options(step, run_id);
        tokio::spawn(async move { session.eval(&code, options).await })
    };
    let outcome = |joined: Result<oc_codemode::codemode::ExecResult, tokio::task::JoinError>| match joined {
        Ok(result) => result.to_json(),
        Err(_) => json!("interrupted"),
    };
    for (index, step) in script["steps"].as_array().unwrap().iter().enumerate() {
        let result = match step["op"].as_str().unwrap() {
            "eval" => {
                let handle = spawn(&session, step, format!("r{index}"));
                outcome(handle.await)
            }
            "start" => {
                let handle = spawn(&session, step, format!("r{index}"));
                if let Some(until) = step["until"].as_str() {
                    for _ in 0..20000 {
                        if world.waiting(until) || handle.is_finished() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                }
                started.insert(step["id"].as_str().unwrap().to_string(), handle);
                Json::Null
            }
            "join" => outcome(started.remove(step["id"].as_str().unwrap()).unwrap().await),
            "abort" => {
                let handle = started.get(step["id"].as_str().unwrap()).unwrap();
                handle.abort();
                while !handle.is_finished() {
                    tokio::task::yield_now().await;
                }
                Json::Null
            }
            "concurrent" => {
                let cells = step["cells"].as_array().unwrap();
                let handles: Vec<_> =
                    cells.iter().enumerate().map(|(i, cell)| spawn(&session, cell, format!("r{}", index * 100 + i))).collect();
                let mut out = Vec::new();
                for handle in handles {
                    out.push(outcome(handle.await));
                }
                Json::Array(out)
            }
            "bindings" => serde_json::to_value(session.bindings()).unwrap(),
            "save" => {
                let max = step["maxBytes"].as_u64().map(|n| n as usize);
                match session.save_snapshot(max).await {
                    Ok(snapshot) => {
                        saved = Some(snapshot.bytes);
                        let mut keys = snapshot.store_keys;
                        keys.sort();
                        json!({ "ok": true, "storeKeys": keys })
                    }
                    Err(e) => json!({ "ok": false, "error": e.0 }),
                }
            }
            "restore" => {
                let target = match step["extensions"].as_array() {
                    None => runtime.clone(),
                    Some(names) => {
                        let names: Vec<&str> = names.iter().filter_map(Json::as_str).collect();
                        runtime.select_extensions_named(&names).unwrap()
                    }
                };
                let result = target.restore_session(saved.as_deref().unwrap_or_default(), session_options.clone());
                match result {
                    Ok(restored) => {
                        session = restored;
                        json!({ "ok": true })
                    }
                    Err(e) => json!({ "ok": false, "error": e.0 }),
                }
            }
            "unload" => {
                let names = step["names"].as_array().map(|n| n.iter().filter_map(|v| v.as_str().map(String::from)).collect());
                attempt(session.unload(names).await, true)
            }
            "trim" => {
                let options = &step["options"];
                let options = TrimOptions {
                    idle_cells: options["idleCells"].as_f64().map(|n| n as i64),
                    min_bytes: options["minBytes"].as_f64(),
                    all: options["all"].as_bool() == Some(true),
                };
                attempt(session.trim(options).await, true)
            }
            "session" => {
                let options = SessionOptions { bindings: pairs(step.get("bindings")), ..session_options.clone() };
                match runtime.try_session(options) {
                    Ok(fresh) => {
                        session = fresh;
                        json!({ "ok": true })
                    }
                    Err(e) => json!({ "ok": false, "error": e.0 }),
                }
            }
            "legacy" => {
                // A session without a global object of its own, as 2.5.1's were.
                let plain = runtime.session(SessionOptions { bindings: Vec::new(), plain: true, ..session_options.clone() });
                for code in step["cells"].as_array().unwrap() {
                    plain.eval(code.as_str().unwrap(), CellOptions::default()).await;
                }
                if step["unload"].as_bool() == Some(true) {
                    plain.unload(None).await.unwrap();
                }
                saved = Some(plain.save(None).await.unwrap());
                Json::Null
            }
            "drop" => {
                world.blobs.lock().unwrap().remove(step["key"].as_str().unwrap());
                Json::Null
            }
            "storeMode" => {
                world.hang.store(step["mode"].as_str() == Some("hang"), Ordering::SeqCst);
                Json::Null
            }
            "hooks" => json!(std::mem::take(&mut *world.hooks.lock().unwrap())),
            "store" => json!({
                "put": std::mem::take(&mut *world.puts.lock().unwrap()),
                "get": std::mem::take(&mut *world.gets.lock().unwrap()),
            }),
            other => panic!("unknown op {other}"),
        };
        results.push(result);
    }
    results
}

/// A save's size, and the size of a group `trim` wrote, are ocd's own format's, not psychoscript's.
fn normalize(value: &Json) -> Json {
    match value {
        Json::Object(map) if map.contains_key("names") && map.get("bytes").is_some_and(Json::is_number) => {
            let mut map = map.clone();
            map.insert("bytes".into(), json!("N"));
            Json::Object(map.iter().map(|(k, v)| (k.clone(), normalize(v))).collect())
        }
        Json::String(s) if s.starts_with("The session's state takes ") => {
            let re = regex::Regex::new(r"takes \d+ bytes").unwrap();
            Json::String(re.replace(s, "takes N bytes").into_owned())
        }
        Json::Array(items) => Json::Array(items.iter().map(normalize).collect()),
        Json::Object(map) => Json::Object(map.iter().map(|(k, v)| (k.clone(), normalize(v))).collect()),
        other => other.clone(),
    }
}

/// Replays every script of `file` (under `tests/fixtures`); `skips` names the scripts ocd differs on, with why.
pub async fn check(file: &str, skips: &[(&str, &str)]) {
    unsafe { std::env::set_var("TZ", "UTC") };
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(file);
    let text = super::common::sanitize_surrogates(&std::fs::read_to_string(&path).unwrap());
    let scripts: Vec<Json> = serde_json::from_str(&text).unwrap();
    let only = std::env::var("CASES_ONLY").ok();
    let (mut failures, mut stale) = (Vec::new(), Vec::new());
    for script in &scripts {
        let name = script["name"].as_str().unwrap();
        if only.as_ref().is_some_and(|o| !name.contains(o.as_str())) {
            continue;
        }
        let ours = run_script(script).await;
        let mut differ = Vec::new();
        for (step, got) in script["steps"].as_array().unwrap().iter().zip(&ours) {
            let expected = step.get("result").cloned().unwrap_or(Json::Null);
            if !json_eq_strict(&normalize(got), &normalize(&expected)) {
                differ.push(format!("  {} {}\n    expected {expected}\n    got      {got}", step["op"], step["code"]));
            }
        }
        let skipped = skips.iter().any(|(s, _)| *s == name);
        match (differ.is_empty(), skipped) {
            (false, false) => failures.push(format!("{name}\n{}", differ.join("\n"))),
            (true, true) => stale.push(name.to_string()),
            _ => {}
        }
    }
    let report = failures.join("\n\n");
    std::fs::write(std::env::temp_dir().join("oc-codemode-repl.txt"), &report).ok();
    assert!(stale.is_empty(), "{file}: these scripts now match; delete their skips:\n{}", stale.join("\n"));
    assert!(failures.is_empty(), "{file}: {} of {} differ:\n\n{report}", failures.len(), scripts.len());
}
