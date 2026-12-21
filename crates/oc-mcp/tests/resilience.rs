//! MCP resilience (`packages/core/test/mcp/resilience.test.ts`, `resilience-cache.test.ts` and the 2.4.5 quirk rows)
//! against stand-in servers only: a stdio fixture (this test binary re-executed, steered through files in a control
//! folder) and a legacy Streamable HTTP fixture on 127.0.0.1.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Response};
use futures::future::BoxFuture;
use indexmap::IndexMap;
use oc_mcp::resilience::{self, MemorySavedStore, SavedStore};
use oc_mcp::{
    ClientInfo, LocalConfig, ManagerOptions, McpCredentialStore, McpEvent, McpManager, McpPool, MemoryCredentialStore,
    OAuthSetting, Protocol, RemoteConfig, ServerConfig, Status, TimeoutConfig,
};
use parking_lot::Mutex;
use serde_json::{Value, json};

// ---- the stdio fixture -----------------------------------------------------------------------------------------

/// The control folder's files: `spawns` gets a line per start; while `broken` exists a start (or a handshake let
/// through the gate) prints its text and exits; while `gate` exists the handshake waits; `exit` makes the running
/// process print its text and exit.
fn run_fixture(control: &Path) {
    use std::io::{BufRead, Write};
    let append = |name: &str, line: &str| {
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(control.join(name)).unwrap();
        writeln!(file, "{line}").unwrap();
    };
    append("spawns", "spawn");
    if let Ok(message) = std::fs::read_to_string(control.join("broken")) {
        eprintln!("{message}");
        std::process::exit(1);
    }
    let watched = control.to_path_buf();
    std::thread::spawn(move || {
        loop {
            if let Ok(message) = std::fs::read_to_string(watched.join("exit")) {
                let _ = std::fs::remove_file(watched.join("exit"));
                eprintln!("{message}");
                std::process::exit(1);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let mut stdout = std::io::stdout();
    // libtest printed "test <name> ... " without a newline; terminate that line.
    stdout.write_all(b"\n").unwrap();
    stdout.flush().unwrap();
    let write = |stdout: &mut std::io::Stdout, value: Value| {
        stdout.write_all(format!("{value}\n").as_bytes()).unwrap();
        stdout.flush().unwrap();
    };
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { return };
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let (Some(method), Some(id)) = (message["method"].as_str(), message.get("id").cloned()) else { continue };
        let result = match method {
            "initialize" => {
                while control.join("gate").exists() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if let Ok(message) = std::fs::read_to_string(control.join("broken")) {
                    eprintln!("{message}");
                    std::process::exit(1);
                }
                json!({
                    "protocolVersion": message["params"]["protocolVersion"],
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fixture", "version": "1.0.0"},
                    "instructions": "Use the fixture."
                })
            }
            "tools/list" => json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}),
            "tools/call" => json!({"content": [{"type": "text", "text": "echo"}]}),
            _ => {
                write(&mut stdout, json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}}));
                continue;
            }
        };
        write(&mut stdout, json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }
}

#[test]
fn resilience_fixture_entry() {
    let Ok(control) = std::env::var("OC_MCP_RESILIENCE_FIXTURE") else { return };
    run_fixture(Path::new(&control));
    std::process::exit(0);
}

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture { dir: tempfile::tempdir().unwrap() }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn spawns(&self) -> usize {
        std::fs::read_to_string(self.file("spawns")).map(|text| text.lines().count()).unwrap_or(0)
    }

    fn broken(&self, message: Option<&str>) {
        match message {
            Some(message) => std::fs::write(self.file("broken"), message).unwrap(),
            None => std::fs::remove_file(self.file("broken")).unwrap(),
        }
    }

    fn gate(&self, closed: bool) {
        if closed {
            std::fs::write(self.file("gate"), "").unwrap();
        } else {
            let _ = std::fs::remove_file(self.file("gate"));
        }
    }

    fn exit(&self, message: &str) {
        std::fs::write(self.file("exit"), message).unwrap();
    }

    fn config_with(&self, environment: &[(&str, &str)]) -> ServerConfig {
        let exe = std::env::current_exe().unwrap().display().to_string();
        let mut env = IndexMap::new();
        env.insert("OC_MCP_RESILIENCE_FIXTURE".to_string(), self.dir.path().display().to_string());
        for (k, v) in environment {
            env.insert(k.to_string(), v.to_string());
        }
        let mut config = ServerConfig::Local(LocalConfig {
            command: vec![exe, "resilience_fixture_entry".into(), "--exact".into(), "--nocapture".into(), "--test-threads=1".into()],
            cwd: None,
            environment: Some(env),
            disabled: None,
            codemode: None,
            timeout: Some(TimeoutConfig { startup: Some(20_000), catalog: Some(10_000), execution: Some(10_000) }),
            protocol: None,
            pool: None,
        });
        config.set_protocol(Some(Protocol::Legacy));
        config
    }

    fn config(&self) -> ServerConfig {
        self.config_with(&[])
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.gate(false);
    }
}

// ---- Locations ------------------------------------------------------------------------------------------------

struct Options {
    directory: PathBuf,
    saved: Option<Arc<dyn SavedStore>>,
    credentials: Option<Arc<dyn McpCredentialStore>>,
    pool: Option<McpPool>,
    version: &'static str,
}

impl Options {
    fn new(directory: &Path) -> Options {
        Options { directory: directory.to_path_buf(), saved: None, credentials: None, pool: None, version: "test" }
    }
}

struct Place {
    manager: McpManager,
    events: Arc<Mutex<Vec<McpEvent>>>,
}

impl Place {
    async fn open(options: Options, servers: IndexMap<String, ServerConfig>) -> Place {
        let manager = McpManager::new(ManagerOptions {
            directory: options.directory,
            client_info: ClientInfo { name: "opencode".into(), version: options.version.into() },
            credentials: options.credentials,
            saved: options.saved,
            pool: options.pool,
            ..Default::default()
        });
        let events: Arc<Mutex<Vec<McpEvent>>> = Arc::default();
        let seen = events.clone();
        manager.on_event(Arc::new(move |event: &McpEvent| seen.lock().push(event.clone())));
        manager.set_servers(servers).await;
        Place { manager, events }
    }

    async fn one(options: Options, config: ServerConfig) -> Place {
        Place::open(options, IndexMap::from([("fixture".to_string(), config)])).await
    }

    async fn settled(&self) -> Status {
        tokio::time::timeout(Duration::from_secs(30), self.manager.wait_ready("fixture")).await.expect("settled").unwrap();
        self.status()
    }

    fn status(&self) -> Status {
        self.manager.status("fixture").unwrap()
    }

    fn tools(&self) -> Vec<String> {
        self.manager.tools().into_iter().map(|t| t.name).collect()
    }

    async fn echo(&self) -> Result<oc_mcp::ToolResult, String> {
        self.manager.call_tool("fixture", "echo", None, None).await.map_err(|e| e.to_string())
    }

    async fn until_status(&self, what: &str, check: impl Fn(&Status) -> bool) {
        until(what, || check(&self.status())).await;
    }

    fn count(&self, kind: &str) -> usize {
        self.events.lock().iter().filter(|e| e.event_type() == kind).count()
    }
}

async fn until(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !check() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn failed(status: &Status) -> bool {
    matches!(status, Status::Failed { .. })
}

// ---- reconnects ------------------------------------------------------------------------------------------------

#[tokio::test]
async fn reconnects_a_server_that_was_down_at_boot_on_a_later_step() {
    let fake = Fixture::new();
    fake.broken(Some("docker is not running"));
    let place = Place::one(Options::new(fake.dir.path()), fake.config()).await;
    assert!(failed(&place.settled().await));
    assert!(place.tools().is_empty());

    fake.broken(None);
    place.manager.flush().await;
    assert_eq!(fake.spawns(), 1);

    tokio::time::sleep(Duration::from_millis(2_100)).await;
    place.manager.flush().await;
    place.until_status("the revived connection", |s| *s == Status::Connected).await;
    assert_eq!(fake.spawns(), 2);
    assert_eq!(place.tools(), ["echo"]);
    place.manager.shutdown().await;
}

#[tokio::test]
async fn does_not_hold_a_step_for_a_cold_start_retry_that_is_still_connecting() {
    let fake = Fixture::new();
    fake.broken(Some("docker is not running"));
    let place = Place::one(Options::new(fake.dir.path()), fake.config()).await;
    place.settled().await;

    fake.broken(None);
    fake.gate(true);
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    place.manager.flush().await;
    until("the retry", || fake.spawns() == 2).await;

    // A first start would hold a step for up to 2 s; a background retry holds none.
    let started = std::time::Instant::now();
    place.manager.flush().await;
    assert!(started.elapsed() < oc_mcp::manager::STARTUP_GRACE, "{:?}", started.elapsed());
    fake.gate(false);
    place.until_status("the revived connection", |s| *s == Status::Connected).await;
    place.manager.shutdown().await;
}

#[tokio::test]
async fn keeps_a_dropped_servers_tools_and_shares_the_next_calls_reconnect() {
    let fake = Fixture::new();
    let place = Place::one(Options::new(fake.dir.path()), fake.config()).await;
    assert_eq!(place.settled().await, Status::Connected);
    let tools = place.manager.tools();

    fake.exit("database is locked");
    place.until_status("the dropped connection", failed).await;
    assert_eq!(place.manager.tools(), tools);
    // Only a request revives it.
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert_eq!(fake.spawns(), 1);

    fake.gate(true);
    let calls = {
        let (a, b) = (place.manager.clone(), place.manager.clone());
        tokio::spawn(async move {
            let (a, b) = tokio::join!(a.call_tool("fixture", "echo", None, None), b.call_tool("fixture", "echo", None, None));
            [a.map(|r| r.is_error), b.map(|r| r.is_error)]
        })
    };
    until("one shared reconnect", || fake.spawns() == 2).await;
    fake.gate(false);
    let results = calls.await.unwrap();
    assert!(results.iter().all(|r| *r == Ok(false)), "{results:?}");
    assert_eq!(fake.spawns(), 2);
    assert_eq!(place.status(), Status::Connected);
    assert_eq!(place.manager.tools(), tools);
    place.manager.shutdown().await;
}

#[tokio::test]
async fn backs_off_failed_reconnects_without_dropping_tools() {
    let fake = Fixture::new();
    let place = Place::one(Options::new(fake.dir.path()), fake.config()).await;
    place.settled().await;
    let tools = place.manager.tools();
    fake.exit("gone");
    place.until_status("the dropped connection", failed).await;

    fake.broken(Some("missing API key"));
    let error = place.echo().await.unwrap_err();
    assert!(error.contains("missing API key"), "{error}");
    assert_eq!(fake.spawns(), 2);
    assert_eq!(place.manager.tools(), tools);

    let message = place.echo().await.unwrap_err();
    assert!(message.contains("lost its connection: "), "{message}");
    assert!(message.contains("It reconnects on the next call; try again shortly."), "{message}");
    assert!(!message.contains("/mcps"), "{message}");
    assert_eq!(fake.spawns(), 2);

    // 1 s after the first failure, then 2 s after the second.
    tokio::time::sleep(Duration::from_millis(1_050)).await;
    place.echo().await.unwrap_err();
    assert_eq!(fake.spawns(), 3);
    place.echo().await.unwrap_err();
    assert_eq!(fake.spawns(), 3);

    fake.broken(None);
    tokio::time::sleep(Duration::from_millis(2_050)).await;
    assert!(!place.echo().await.unwrap().is_error);
    assert_eq!(fake.spawns(), 4);
    assert_eq!(place.status(), Status::Connected);
    place.manager.shutdown().await;
}

#[tokio::test]
async fn drops_retained_tools_on_an_explicit_disconnect_but_not_a_manual_reconnect() {
    let fake = Fixture::new();
    let place = Place::one(Options::new(fake.dir.path()), fake.config()).await;
    place.settled().await;
    let tools = place.manager.tools();

    fake.gate(true);
    let reconnecting = {
        let manager = place.manager.clone();
        tokio::spawn(async move { manager.connect("fixture").await })
    };
    until("the manual reconnect", || fake.spawns() == 2).await;
    assert_eq!(place.manager.tools(), tools);
    fake.gate(false);
    reconnecting.await.unwrap().unwrap();
    assert_eq!(place.manager.tools(), tools);

    fake.exit("gone");
    place.until_status("the dropped connection", failed).await;
    let changes = place.count("mcp.skills.changed");
    place.manager.disconnect("fixture").await.unwrap();
    assert!(place.manager.tools().is_empty());
    assert_eq!(place.status(), Status::Disabled);
    // Retained tools vanishing announce themselves, skills included.
    assert_eq!(place.count("mcp.skills.changed"), changes + 1);
    place.echo().await.unwrap_err();
    assert_eq!(fake.spawns(), 2);
    place.manager.shutdown().await;
}

#[tokio::test]
async fn settles_an_interrupted_on_demand_reconnect_instead_of_staying_pending() {
    let fake = Fixture::new();
    let place = Place::one(Options::new(fake.dir.path()), fake.config()).await;
    place.settled().await;
    fake.exit("gone");
    place.until_status("the dropped connection", failed).await;

    fake.broken(Some("still down"));
    let call = {
        let manager = place.manager.clone();
        tokio::spawn(async move { manager.call_tool("fixture", "echo", None, None).await })
    };
    until("the reconnect", || fake.spawns() == 2).await;
    call.abort();
    place.until_status("the interrupted reconnect to settle", failed).await;

    fake.broken(None);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert!(!place.echo().await.unwrap().is_error);
    place.manager.shutdown().await;
}

#[tokio::test]
async fn retains_instructions_after_a_drop() {
    let fake = Fixture::new();
    let place = Place::one(Options::new(fake.dir.path()), fake.config()).await;
    place.settled().await;
    let instructions = place.manager.instructions();
    assert_eq!(instructions, [("fixture".to_string(), "Use the fixture.".to_string())]);
    fake.broken(Some("down"));
    fake.exit("gone");
    place.until_status("the dropped connection", failed).await;
    assert_eq!(place.manager.instructions(), instructions);
    place.manager.shutdown().await;
}

// ---- saved tools -----------------------------------------------------------------------------------------------

#[tokio::test]
async fn offers_saved_tools_before_connecting_seeds_a_new_directory_and_isolates_changed_configs() {
    let fake = Fixture::new();
    let saved = Arc::new(MemorySavedStore::new());
    let store = || Some(saved.clone() as Arc<dyn SavedStore>);
    let (first_dir, second_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let config = fake.config_with(&[("TOKEN", "do-not-store")]);
    let first = Place::one(Options { saved: store(), ..Options::new(first_dir.path()) }, config.clone()).await;
    first.settled().await;
    let listed = first.manager.tools();
    first.manager.shutdown().await;

    fake.gate(true);
    let second = Place::one(Options { saved: store(), ..Options::new(second_dir.path()) }, config.clone()).await;
    // Not listed yet: these come from the first Location's fallback for a new directory.
    assert_eq!(second.manager.tools(), listed);
    until("the second spawn", || fake.spawns() == 2).await;

    fake.broken(Some("offline"));
    fake.gate(false);
    second.until_status("the failed start", failed).await;
    assert_eq!(second.manager.tools(), listed);
    second.echo().await.unwrap_err();
    assert_eq!(fake.spawns(), 2);

    fake.broken(None);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert!(!second.echo().await.unwrap().is_error);
    assert_eq!(fake.spawns(), 3);
    second.manager.shutdown().await;

    let rows = saved.rows();
    assert!(rows.len() >= 2, "{rows:?}");
    assert!(rows.iter().all(|(key, _)| key.starts_with(resilience::SAVED_PREFIX)));
    assert!(!serde_json::to_string(&rows).unwrap().contains("do-not-store"));

    let changed = fake.config_with(&[("TOKEN", "different")]);
    fake.gate(true);
    let third = Place::one(Options { saved: store(), ..Options::new(first_dir.path()) }, changed).await;
    until("the third spawn", || fake.spawns() == 4).await;
    assert!(third.manager.tools().is_empty());
    fake.gate(false);
    third.settled().await;
    third.until_status("the third connection", |s| *s == Status::Connected).await;
    assert_eq!(third.manager.tools(), listed);
    third.manager.shutdown().await;
}

#[tokio::test]
async fn keeps_saved_tools_across_an_app_upgrade_and_timeout_changes() {
    let fake = Fixture::new();
    let saved: Arc<dyn SavedStore> = Arc::new(MemorySavedStore::new());
    let options = |version| Options { saved: Some(saved.clone()), version, ..Options::new(fake.dir.path()) };
    let first = Place::one(options("1.0.0"), fake.config()).await;
    first.settled().await;
    let listed = first.manager.tools();
    assert!(!listed.is_empty());
    first.manager.shutdown().await;

    fake.gate(true);
    let mut config = fake.config();
    if let ServerConfig::Local(local) = &mut config {
        local.timeout = Some(TimeoutConfig { startup: Some(45_000), catalog: None, execution: None });
    }
    let upgraded = Place::one(options("2.0.0"), config).await;
    assert_eq!(upgraded.manager.tools(), listed);
    fake.gate(false);
    upgraded.settled().await;
    upgraded.manager.shutdown().await;
}

#[tokio::test]
async fn a_server_that_is_gone_is_not_retried_and_its_saved_tools_go_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let saved = Arc::new(MemorySavedStore::new());
    let config: ServerConfig =
        serde_json::from_value(json!({"type": "local", "command": ["opencode-missing-mcp-server"], "protocol": "legacy"})).unwrap();
    // A listing saved before the command went away.
    let key = resilience::saved_key(None, &config, None, Some(&dir.path().display().to_string()));
    let tool = json!({"name": "echo", "inputSchema": {"type": "object"}});
    saved.set(&key, &resilience::encode_saved(1, &[tool.as_object().unwrap().clone()], None, &[]));
    let place = Place::one(Options { saved: Some(saved.clone()), ..Options::new(dir.path()) }, config).await;
    assert!(failed(&place.settled().await));
    // On Windows the spawn goes through the shell, so a missing command only shows up as an exit.
    if cfg!(unix) {
        assert!(place.tools().is_empty());
        assert!(saved.rows().is_empty(), "{:?}", saved.rows());
        let error = place.echo().await.unwrap_err();
        assert!(error.contains("Reconnect it from /mcps."), "{error}");
    }
    place.manager.shutdown().await;
}

#[tokio::test]
async fn runs_saved_tool_maintenance_once_per_pool() {
    let dir = tempfile::tempdir().unwrap();
    let saved = Arc::new(MemorySavedStore::new());
    let expired = resilience::now_ms() - resilience::SAVED_TTL_MS - 1;
    let seed = || saved.insert_at("mcp/tools/expired", resilience::encode_saved(expired, &[], None, &[]), expired);
    seed();
    let pool = McpPool::new();
    let options = || Options { saved: Some(saved.clone()), pool: Some(pool.clone()), ..Options::new(dir.path()) };
    let _first = Place::open(options(), IndexMap::new()).await;
    until("the first pruning", || saved.rows().is_empty()).await;

    seed();
    let _second = Place::open(options(), IndexMap::new()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(saved.rows().len(), 1);
}

// ---- the legacy HTTP fixture -----------------------------------------------------------------------------------

type Reply = BoxFuture<'static, Response<Body>>;
type Intercept = Arc<dyn Fn(&Method, &HeaderMap, Option<&Value>) -> Option<Reply> + Send + Sync>;

#[derive(Default)]
struct HttpState {
    /// Sessions the server still knows; a restart forgets them.
    live: Vec<String>,
    /// Every session it handed out, in order.
    sessions: Vec<String>,
    initializations: usize,
    calls: Vec<String>,
    intercept: Option<Intercept>,
}

struct Legacy {
    url: String,
    state: Arc<Mutex<HttpState>>,
}

fn reply(status: u16, body: Value, session: Option<&str>) -> Response<Body> {
    let mut builder = Response::builder().status(status).header("content-type", "application/json");
    if let Some(session) = session {
        builder = builder.header("mcp-session-id", session);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

fn empty(status: u16) -> Response<Body> {
    Response::builder().status(status).body(Body::empty()).unwrap()
}

fn sse(body: String) -> Response<Body> {
    Response::builder().status(200).header("content-type", "text/event-stream").body(Body::from(body)).unwrap()
}

impl Legacy {
    async fn serve() -> Legacy {
        let state: Arc<Mutex<HttpState>> = Arc::default();
        let shared = state.clone();
        let handler = move |method: Method, headers: HeaderMap, body: String| {
            let state = shared.clone();
            async move {
                let message: Option<Value> = serde_json::from_str(&body).ok();
                let intercept = state.lock().intercept.clone();
                if let Some(reply) = intercept.and_then(|f| f(&method, &headers, message.as_ref())) {
                    return reply.await;
                }
                Legacy::answer(&state, &method, &headers, message)
            }
        };
        let app = axum::Router::new().route("/mcp", axum::routing::any(handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}/mcp", listener.local_addr().unwrap().port());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Legacy { url, state }
    }

    fn answer(state: &Mutex<HttpState>, method: &Method, headers: &HeaderMap, message: Option<Value>) -> Response<Body> {
        if *method == Method::GET {
            return empty(405);
        }
        let mut state = state.lock();
        let session = headers.get("mcp-session-id").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        if *method == Method::DELETE {
            state.live.retain(|s| *s != session);
            return empty(200);
        }
        let Some(message) = message else { return empty(400) };
        let id = message.get("id").cloned();
        let rpc = message["method"].as_str().unwrap_or("");
        if rpc == "server/discover" {
            return reply(200, json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}}), None);
        }
        if rpc == "initialize" {
            state.initializations += 1;
            let session = format!("session-{}", state.sessions.len() + 1);
            state.sessions.push(session.clone());
            state.live.push(session.clone());
            let result = json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}, "resources": {}, "prompts": {}},
                "serverInfo": {"name": "fixture", "version": "1.0.0"},
                "instructions": "Use the fixture."
            });
            return reply(200, json!({"jsonrpc": "2.0", "id": id, "result": result}), Some(&session));
        }
        if !state.live.contains(&session) {
            return Response::builder().status(404).body(Body::from("Session not found")).unwrap();
        }
        if id.is_none() {
            return empty(202);
        }
        let result = match rpc {
            "tools/list" => json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}),
            "tools/call" => {
                state.calls.push(message["params"]["name"].as_str().unwrap_or("").to_string());
                json!({"content": [{"type": "text", "text": "echo"}]})
            }
            "resources/list" => json!({"resources": [{"name": "readme", "uri": "file:///readme"}]}),
            "resources/templates/list" => json!({"resourceTemplates": []}),
            "resources/read" => json!({"contents": [{"uri": "file:///readme", "mimeType": "text/plain", "text": "Read me."}]}),
            "prompts/list" => json!({"prompts": [{"name": "greet"}]}),
            _ => return reply(200, json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}}), None),
        };
        reply(200, json!({"jsonrpc": "2.0", "id": id, "result": result}), None)
    }

    fn intercept(&self, f: impl Fn(&Method, &HeaderMap, Option<&Value>) -> Option<Reply> + Send + Sync + 'static) {
        self.state.lock().intercept = Some(Arc::new(f));
    }

    /// Forgets every session, as a restarted server does.
    fn restart(&self) {
        self.state.lock().live.clear();
    }

    fn initializations(&self) -> usize {
        self.state.lock().initializations
    }

    fn config(&self, oauth: Option<OAuthSetting>, protocol: Option<Protocol>, pool: bool) -> ServerConfig {
        let mut config = ServerConfig::Remote(RemoteConfig {
            url: self.url.clone(),
            headers: None,
            oauth,
            identity: None,
            disabled: None,
            codemode: None,
            timeout: Some(TimeoutConfig { startup: Some(10_000), catalog: None, execution: Some(10_000) }),
            protocol: None,
            pool: pool.then_some(true),
        });
        config.set_protocol(protocol);
        config
    }

    fn legacy(&self) -> ServerConfig {
        self.config(Some(OAuthSetting::Disabled), Some(Protocol::Legacy), false)
    }
}

fn session(headers: &HeaderMap) -> Option<String> {
    headers.get("mcp-session-id").and_then(|v| v.to_str().ok()).map(String::from)
}

#[tokio::test]
async fn keeps_tools_through_needs_auth_and_waits_for_a_credential_change() {
    let server = Legacy::serve().await;
    let denied = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = denied.clone();
    server.intercept(move |_, headers, _| {
        (flag.load(Ordering::SeqCst) && session(headers).is_none()).then(|| Box::pin(async { empty(401) }) as Reply)
    });
    let dir = tempfile::tempdir().unwrap();
    let place = Place::one(Options::new(dir.path()), server.config(None, Some(Protocol::Legacy), false)).await;
    assert_eq!(place.settled().await, Status::Connected);
    place.echo().await.unwrap();
    let tools = place.manager.tools();

    denied.store(true, Ordering::SeqCst);
    server.restart();
    place.echo().await.unwrap_err();
    assert!(matches!(place.status(), Status::NeedsAuth { .. }), "{:?}", place.status());
    assert_eq!(place.manager.tools(), tools);

    let initializations = server.initializations();
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let error = place.echo().await.unwrap_err();
    assert!(error.contains("needs authentication"), "{error}");
    assert_eq!(server.initializations(), initializations);
    place.manager.shutdown().await;
}

#[tokio::test]
async fn recovers_a_private_pooled_connection_after_session_expiry() {
    let server = Legacy::serve().await;
    let dir = tempfile::tempdir().unwrap();
    let options = Options { pool: Some(McpPool::new()), ..Options::new(dir.path()) };
    let place = Place::one(options, server.config(Some(OAuthSetting::Disabled), None, true)).await;
    assert_eq!(place.settled().await, Status::Connected);
    until("the prompts listing", || !place.manager.prompts().is_empty()).await;

    server.restart();
    assert!(!place.echo().await.unwrap().is_error);
    assert_eq!(place.status(), Status::Connected);
    assert!(!place.manager.tools().is_empty());
    place.manager.shutdown().await;
}

// resilience.test.ts "treats a 404 as gone on a first start, but not while a connected server restarts" (2.6.4,
// #70207)
#[tokio::test]
async fn treats_a_404_as_gone_on_a_first_start_but_not_while_a_connected_server_restarts() {
    let server = Legacy::serve().await;
    let refusing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = refusing.clone();
    server.intercept(move |_, _, _| flag.load(Ordering::SeqCst).then(|| Box::pin(async { empty(404) }) as Reply));
    let dir = tempfile::tempdir().unwrap();
    let place = Place::one(Options::new(dir.path()), server.config(None, Some(Protocol::Legacy), false)).await;
    assert!(failed(&place.settled().await));
    let initializations = server.initializations();
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    place.echo().await.unwrap_err();
    assert_eq!(server.initializations(), initializations);
    place.manager.shutdown().await;
    refusing.store(false, Ordering::SeqCst);

    // A deploy: the new instance doesn't know the old session, and answers 404 until it's up.
    let running = Legacy::serve().await;
    let dir = tempfile::tempdir().unwrap();
    let deployed = Place::one(Options::new(dir.path()), running.config(None, Some(Protocol::Legacy), false)).await;
    assert_eq!(deployed.settled().await, Status::Connected);
    until("the prompts listing", || !deployed.manager.prompts().is_empty()).await;
    let tools = deployed.tools();
    assert!(!tools.is_empty());
    running.restart();
    let starting = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = starting.clone();
    running.intercept(move |_, _, _| flag.load(Ordering::SeqCst).then(|| Box::pin(async { empty(404) }) as Reply));
    deployed.echo().await.unwrap_err();
    assert!(failed(&deployed.status()), "{:?}", deployed.status());
    assert_eq!(deployed.tools(), tools);

    starting.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert!(!deployed.echo().await.unwrap().is_error);
    assert_eq!(deployed.status(), Status::Connected);
    assert_eq!(deployed.tools(), tools);
    deployed.manager.shutdown().await;
}

// quirks.test.ts "retries a resource read after a transient HTTP failure" (2.6.4, #71473)
#[tokio::test]
async fn retries_a_resource_read_after_a_transient_http_failure() {
    let server = Legacy::serve().await;
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = reads.clone();
    server.intercept(move |_, _, body| {
        let first = body?["method"] == "resources/read" && count.fetch_add(1, Ordering::SeqCst) == 0;
        first.then(|| Box::pin(async { empty(503) }) as Reply)
    });
    let dir = tempfile::tempdir().unwrap();
    let place = Place::one(Options::new(dir.path()), server.legacy()).await;
    assert_eq!(place.settled().await, Status::Connected);
    let result = place.manager.read_resource("fixture", "file:///readme").await.unwrap().unwrap();
    assert_eq!(serde_json::to_value(&result.contents[0]).unwrap()["text"], "Read me.");
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    place.manager.shutdown().await;
}

/// #67897 (#66073): a legacy server that refuses a forgotten session with a 400 "No valid session ID provided", as a
/// JSON-RPC error or as plain text, reconnects.
#[tokio::test]
async fn a_legacy_server_that_refuses_a_forgotten_session_with_a_400_reconnects() {
    for json_rpc in [true, false] {
        let server = Legacy::serve().await;
        let state = server.state.clone();
        server.intercept(move |_, headers, body| {
            let body = body?;
            let first = state.lock().sessions.first().cloned();
            if body["method"] != "tools/call" || session(headers) != first {
                return None;
            }
            let id = body["id"].clone();
            Some(Box::pin(async move {
                if json_rpc {
                    let error = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "Bad Request: No valid session ID provided"}});
                    reply(400, error, None)
                } else {
                    Response::builder().status(400).body(Body::from("Bad Request: No valid session ID provided")).unwrap()
                }
            }) as Reply)
        });
        let dir = tempfile::tempdir().unwrap();
        let place = Place::one(Options::new(dir.path()), server.legacy()).await;
        assert_eq!(place.settled().await, Status::Connected);
        assert!(!place.echo().await.unwrap().is_error, "json-rpc: {json_rpc}");
        assert_eq!(server.initializations(), 2, "json-rpc: {json_rpc}");
        place.manager.shutdown().await;
    }
}

/// #68068: a tool reply streamed over SSE whose stream closes before the reply. An event id lets the legacy client
/// resume the stream from it; without one, or when the resume is refused, the call ends with a lost reply and is not
/// sent again.
#[tokio::test]
async fn a_tool_call_whose_reply_stream_closes_early_resumes_or_ends_with_a_lost_reply() {
    // (primed, resume answers)
    for (primed, resume) in [(true, Some(true)), (true, Some(false)), (false, None)] {
        let server = Legacy::serve().await;
        let resumes: Arc<Mutex<Vec<String>>> = Arc::default();
        let call: Arc<Mutex<Value>> = Arc::default();
        let (seen, id) = (resumes.clone(), call.clone());
        let state = server.state.clone();
        server.intercept(move |method, headers, body| {
            if let Some(body) = body
                && body["method"] == "tools/call"
            {
                state.lock().calls.push(body["params"]["name"].as_str().unwrap_or("").to_string());
                *id.lock() = body["id"].clone();
                let events = if primed { "retry: 1\nid: p1\ndata:\n\n" } else { ": accepted\n\n" };
                return Some(Box::pin(async move { sse(events.to_string()) }) as Reply);
            }
            let cursor = headers.get("last-event-id").and_then(|v| v.to_str().ok())?;
            if *method != Method::GET {
                return None;
            }
            seen.lock().push(cursor.to_string());
            if resume == Some(false) {
                return Some(Box::pin(async { empty(404) }) as Reply);
            }
            let result = json!({"jsonrpc": "2.0", "id": id.lock().clone(), "result": {"content": [{"type": "text", "text": "recovered"}]}});
            Some(Box::pin(async move { sse(format!("id: p2\ndata: {result}\n\n")) }) as Reply)
        });
        let dir = tempfile::tempdir().unwrap();
        let place = Place::one(Options::new(dir.path()), server.legacy()).await;
        assert_eq!(place.settled().await, Status::Connected);
        let result = place.echo().await;
        match resume {
            Some(true) => {
                let result = result.unwrap();
                assert!(!result.is_error);
                assert_eq!(result.content, [oc_mcp::CallToolContent::Text { text: "recovered".into() }]);
            }
            _ => assert_eq!(
                result.unwrap_err(),
                r#"MCP tool "echo" on server "fixture" lost its reply before it finished. It may already have run, and OpenCode did not repeat it. Check before calling it again."#
            ),
        }
        assert_eq!(server.state.lock().calls, ["echo"]);
        // Two resume attempts before giving up.
        let expected: &[&str] = match resume {
            Some(true) => &["p1"],
            Some(false) => &["p1", "p1"],
            None => &[],
        };
        assert_eq!(*resumes.lock(), expected);
        assert_eq!(place.status(), Status::Connected);
        place.manager.shutdown().await;
    }
}

/// #68053: a call our own reconnect cut off had been sent and may have run, so it fails instead of being sent again,
/// while a request that only observed the expiry is retried on the new connection.
#[tokio::test]
async fn fails_a_tool_call_a_reconnect_cut_off_instead_of_sending_it_again() {
    let server = Legacy::serve().await;
    let dir = tempfile::tempdir().unwrap();
    let place = Place::one(Options::new(dir.path()), server.legacy()).await;
    assert_eq!(place.settled().await, Status::Connected);
    let expired = server.state.lock().sessions[0].clone();

    // A and a resource list are sent and held. Then B is refused as expired, and reconnecting cuts both off.
    let held = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Notify::new());
    let runs = Arc::new(AtomicUsize::new(0));
    {
        let (held, release, runs) = (held.clone(), release.clone(), runs.clone());
        server.intercept(move |_, headers, body| {
            let body = body?;
            let text = body["params"]["arguments"]["text"].as_str().unwrap_or("").to_string();
            if body["method"] == "tools/call" && text == "A" {
                runs.fetch_add(1, Ordering::SeqCst);
            }
            if session(headers).as_deref() != Some(expired.as_str()) {
                return None;
            }
            let hold = |held: &Arc<AtomicUsize>, release: &Arc<tokio::sync::Notify>| {
                held.fetch_add(1, Ordering::SeqCst);
                let release = release.clone();
                Some(Box::pin(async move {
                    release.notified().await;
                    empty(404)
                }) as Reply)
            };
            match (body["method"].as_str(), text.as_str()) {
                (Some("resources/list"), _) => hold(&held, &release),
                (Some("tools/call"), "A") => hold(&held, &release),
                (Some("tools/call"), _) => {
                    let held = held.clone();
                    Some(Box::pin(async move {
                        while held.load(Ordering::SeqCst) < 2 {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        empty(404)
                    }) as Reply)
                }
                _ => None,
            }
        });
    }
    let call = |text: &str| place.manager.call_tool("fixture", "echo", Some(json!({"text": text})), None);
    let (a, b, catalog) = tokio::join!(call("A"), call("B"), place.manager.resources("fixture"));
    release.notify_waiters();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(
        a.unwrap_err().to_string(),
        r#"MCP tool "echo" on server "fixture" was interrupted when the connection was replaced. It may already have run, and OpenCode did not repeat it. Check before calling it again."#
    );
    assert!(!b.unwrap().is_error);
    assert!(!catalog.unwrap().resources.is_empty());
    assert_eq!(place.status(), Status::Connected);
    assert_eq!(server.initializations(), 2);
    place.manager.shutdown().await;
}

#[tokio::test]
async fn does_not_save_a_handshakes_tools_under_a_credential_switched_mid_start() {
    let server = Legacy::serve().await;
    let started = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    {
        let (started, gate, state) = (started.clone(), gate.clone(), server.state.clone());
        server.intercept(move |method, headers, body| {
            let authorization = headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from);
            let Some(authorization) = authorization else { return Some(Box::pin(async { empty(401) }) as Reply) };
            let body = body?.clone();
            match body["method"].as_str() {
                Some("initialize") => {
                    let (started, gate, state, method, headers) =
                        (started.clone(), gate.clone(), state.clone(), method.clone(), headers.clone());
                    Some(Box::pin(async move {
                        started.notify_one();
                        let _ = gate.acquire().await.unwrap();
                        Legacy::answer(&state, &method, &headers, Some(body))
                    }) as Reply)
                }
                Some("tools/list") => {
                    let name = if authorization == "Bearer A" { "tool_a" } else { "tool_b" };
                    let tools = json!({"tools": [{"name": name, "inputSchema": {"type": "object", "properties": {}}}]});
                    let result = json!({"jsonrpc": "2.0", "id": body["id"], "result": tools});
                    Some(Box::pin(async move { reply(200, result, None) }) as Reply)
                }
                _ => None,
            }
        });
    }
    let dir = tempfile::tempdir().unwrap();
    let saved = Arc::new(MemorySavedStore::new());
    let credentials: Arc<dyn McpCredentialStore> = Arc::new(MemoryCredentialStore::default());
    let config = server.config(None, Some(Protocol::Legacy), false);
    let options = Options { saved: Some(saved.clone()), credentials: Some(credentials.clone()), ..Options::new(dir.path()) };
    let place = Place::one(options, config.clone()).await;
    assert!(matches!(place.settled().await, Status::NeedsAuth { .. }), "{:?}", place.status());
    let integration = place.manager.integration_id("fixture").unwrap();
    let sign_in = |access: &str| {
        let value = json!({"type": "oauth", "methodID": "oauth", "access": access, "refresh": "", "expires": resilience::now_ms() + 3_600_000});
        let (credentials, integration) = (credentials.clone(), integration.clone());
        async move { credentials.create(&integration, "fixture", value).await.unwrap() }
    };
    let switched = |manager: McpManager, integration: String| tokio::spawn(async move { manager.credential_switched(&integration).await });

    let account_a = sign_in("A").await;
    let first = switched(place.manager.clone(), integration.clone());
    started.notified().await;
    let account_b = sign_in("B").await;
    let second = switched(place.manager.clone(), integration.clone());
    gate.add_permits(10);
    first.await.unwrap();
    second.await.unwrap();
    place.until_status("account B to connect", |s| *s == Status::Connected).await;

    let saved_tools = |credential: &str| {
        let key = resilience::saved_key(None, &config, Some(credential), None);
        saved.get(&key).map(|v| v.to_string()).unwrap_or_default()
    };
    assert!(saved_tools(&account_a).contains("tool_a"), "{:?}", saved.rows());
    assert!(saved_tools(&account_b).contains("tool_b"), "{:?}", saved.rows());
    assert!(!saved_tools(&account_b).contains("tool_a"));
    assert_eq!(place.tools(), ["tool_b"]);
    place.manager.shutdown().await;
}
