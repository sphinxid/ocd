//! 2.6.4 `core/test/session-asset.test.ts` and `session-asset-extract.test.ts` (#69730): what a message shows as
//! assets, and the index that follows listed sessions' events, each in its own environment. The sandboxes are memory
//! disks a test can make slow, failing, refusing or cold, as upstream's are.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use oc_core::app::App;
use oc_core::session::CreateInput;
use oc_core::session_asset::{
    AssetEnvironment, AssetEnvironments, Availability, CheckError, FileInfo, Kind, ListInput, SessionAssets, extract,
};
use oc_schema::event::SessionEvent;
use oc_schema::types::LocationRef;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::watch;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const WAIT: Duration = Duration::from_secs(20);

// ---- extract (session-asset-extract.test.ts) --------------------------------------------------------------------

fn reply_message(content: Value) -> Value {
    json!({
        "id": "msg_r", "type": "assistant", "agent": "build", "model": {"providerID": "test", "id": "test"},
        "content": content, "finish": "stop", "time": {"created": 110, "completed": 120}
    })
}

/// A call still running when its content is undefined.
fn call(id: &str, content: Option<Value>) -> Value {
    let state = match content {
        Some(content) => json!({"status": "completed", "input": {}, "content": content}),
        None => json!({"status": "running", "input": {}, "metadata": {}}),
    };
    json!({"type": "tool", "id": id, "name": "render", "executed": true, "state": state, "time": {"created": 110}})
}

fn image(uri: &str) -> Value {
    json!({"type": "file", "uri": uri, "mime": "image/png"})
}

fn notice(text: &str) -> Value {
    json!({
        "id": "msg_n", "type": "synthetic", "text": text,
        "metadata": {"source": "generate_image", "state": "completed"}, "time": {"created": 100}
    })
}

fn candidates_of(message: &Value, directory: &str, home: Option<&str>) -> Vec<Option<Vec<String>>> {
    extract(message, directory, home).into_iter().map(|draft| draft.candidates).collect()
}

fn some(paths: &[&str]) -> Option<Vec<String>> {
    Some(paths.iter().map(|p| p.to_string()).collect())
}

#[test]
fn reads_a_windows_servers_file_urls_as_its_own_paths() {
    let message = json!({
        "id": "msg_w", "type": "user", "text": "Look",
        "files": [{"data": PNG, "mime": "image/png", "source": {"type": "uri", "uri": "file:///C:/proj/out/a.png"}}],
        "time": {"created": 0}
    });
    assert_eq!(candidates_of(&message, "C:\\proj", None), [some(&["C:\\proj\\out\\a.png"])]);
}

#[test]
fn uses_the_environment_home_for_tool_paths_and_never_roots_a_machine_path_in_the_project() {
    let written = |path: &str| {
        let mut part = call(path, None);
        part["name"] = json!("write");
        part["state"] = json!({"status": "completed", "input": {"path": path}, "content": [{"type": "text", "text": "done"}]});
        part
    };
    let message = reply_message(json!([written("~/report.rtf"), written("gpu:/out/report.rtf")]));
    assert_eq!(candidates_of(&message, "/project", Some("/home/user")), [some(&["/home/user/report.rtf"])]);
    assert_eq!(extract(&message, "/project", None), []);
}

#[test]
fn names_nothing_for_a_malformed_media_uri_a_tool_returns() {
    let hash = "a".repeat(64);
    let message = reply_message(json!([call("call_a", Some(json!([image("media:oops"), image(&format!("media:{hash}"))])))]));
    let drafts: Vec<(String, Option<String>)> = extract(&message, "/proj", None).into_iter().map(|d| (d.slot, d.hash)).collect();
    assert_eq!(drafts, [("tool:call_a:1".to_string(), Some(hash))]);
}

#[test]
fn keeps_each_assets_position_while_parallel_calls_complete_out_of_order() {
    let shown = image(&format!("data:image/png;base64,{PNG}"));
    let text = json!({"type": "text", "text": "See `a.png`"});
    let positions = |content: Value| -> HashMap<String, i64> {
        extract(&reply_message(content), "/proj", None).into_iter().map(|d| (d.slot, d.position)).collect()
    };
    let first = positions(json!([call("c1", None), call("c2", Some(json!([shown]))), text]));
    let both = positions(json!([call("c1", Some(json!([shown]))), call("c2", Some(json!([shown]))), text]));
    assert_eq!(both["tool:c2:0"], first["tool:c2:0"]);
    assert_eq!(both["text:0:0"], first["text:0:0"]);
    assert!(both["tool:c1:0"] < both["tool:c2:0"]);
    assert!(both["tool:c2:0"] < both["text:0:0"]);
}

#[test]
fn checks_no_path_on_another_host_whatever_names_it_unless_the_sessions_folder_is_there() {
    let share = "file:////evil/share/a.png";
    let user = json!({
        "id": "msg_u", "type": "user", "text": "Look",
        "files": [{"data": PNG, "mime": "image/png", "source": {"type": "uri", "uri": share}}],
        "metadata": {"attachments": [
            {"name": "a.png", "mime": "image/png", "path": "\\\\evil\\share\\a.png"},
            {"name": "b.png", "mime": "image/png", "path": "out\\b.png"}
        ]},
        "time": {"created": 100}
    });
    let candidates = |message: &Value, directory: &str| -> Vec<(String, Option<Vec<String>>)> {
        extract(message, directory, None).into_iter().map(|d| (d.slot, d.candidates)).collect()
    };
    let slot = |s: &str, c: Option<Vec<String>>| (s.to_string(), c);
    // The file keeps its bytes, and the attachment on the other host shows nothing.
    assert_eq!(candidates(&user, "C:\\proj"), [slot("file:0", None), slot("attachment:1", some(&["C:\\proj\\out\\b.png"]))]);
    assert_eq!(
        candidates(&user, "\\\\nas\\share\\proj"),
        [slot("file:0", None), slot("attachment:1", some(&["\\\\nas\\share\\proj\\out\\b.png"]))]
    );
    // A session at the root of a POSIX server isn't on another host, so a path that is isn't checked. (POSIX reads
    // `//evil` in a file: URL as the folder /evil.)
    assert_eq!(
        candidates(&user, "/"),
        [slot("file:0", some(&["/evil/share/a.png"])), slot("attachment:1", some(&["/out\\b.png"]))]
    );
    let message = reply_message(json!([call("call_a", Some(json!([image(share)]))), {"type": "text", "text": "At \\\\evil\\share\\c.png"}]));
    assert_eq!(candidates(&message, "C:\\proj"), []);
    assert_eq!(candidates(&notice("Image request finished. Saved image: //evil/share/d.png (test/image)."), "/proj"), []);
}

#[test]
fn reads_every_file_a_generated_image_notice_saved_also_when_it_stopped_early() {
    let saved = |text: &str| candidates_of(&notice(text), "/proj", None);
    assert_eq!(
        saved("Image request finished. Saved 2 images: /o/a.png, /o/b (1).png (test/image).\nUse the read tool on these paths to view the images."),
        [some(&["/o/a.png"]), some(&["/o/b (1).png"])]
    );
    assert_eq!(
        saved("Saved 1 of 2 images: /o/a.png (test/image); stopped at /o/b.png: disk full (28).\nUse the read tool on the saved path to view the image."),
        [some(&["/o/a.png"])]
    );
    assert_eq!(saved("Image request finished. Saved image: /o/c (copy).png (test/image)."), [some(&["/o/c (copy).png"])]);
}

#[test]
fn takes_a_generated_file_with_a_documents_name_for_the_media_the_notice_says_it_saved() {
    let drafts: Vec<(String, String)> = extract(&notice("Image request finished. Saved image: /o/a.pdf (test/image)."), "/proj", None)
        .into_iter()
        .map(|d| (d.kind.as_str().to_string(), d.mime))
        .collect();
    assert_eq!(drafts, [("image".to_string(), "image/png".to_string())]);
}

// ---- the index (session-asset.test.ts) ---------------------------------------------------------------------------

/// Pauses a sandbox's file checks: each check says it entered, then waits to be resumed (or never returns).
struct Gate {
    never: bool,
    entered: watch::Sender<bool>,
    resume: watch::Sender<bool>,
}

/// Sandboxes whose files a test can make slow, failing or cold, each its own memory disk. `refused` and `offline` hold
/// `<id>:<path>`: a path the sandbox refuses, as one it may not read, or one it can't check while its link is down.
#[derive(Default)]
struct World {
    files: Mutex<HashMap<String, HashMap<String, u64>>>,
    cold: Mutex<HashSet<String>>,
    failing: Mutex<HashSet<String>>,
    refused: Mutex<HashSet<String>>,
    offline: Mutex<HashSet<String>>,
    no_home: Mutex<HashSet<String>>,
    gates: Mutex<HashMap<String, Arc<Gate>>>,
    /// Every path checked, as `<id>:<path>`.
    checks: Mutex<Vec<String>>,
}

impl World {
    fn write(&self, id: &str, path: &str) {
        self.files.lock().entry(id.into()).or_default().insert(path.into(), 1);
    }

    fn remove(&self, id: &str, path: &str) {
        self.files.lock().entry(id.into()).or_default().remove(path);
    }

    fn checked(&self) -> Vec<String> {
        self.checks.lock().clone()
    }

    /// Holds the sandbox's next checks until resumed.
    fn block(&self, id: &str) -> Arc<Gate> {
        let gate = Arc::new(Gate { never: false, entered: watch::channel(false).0, resume: watch::channel(false).0 });
        self.gates.lock().insert(id.into(), gate.clone());
        gate
    }

    fn hang(&self, id: &str) {
        let gate = Arc::new(Gate { never: true, entered: watch::channel(false).0, resume: watch::channel(false).0 });
        self.gates.lock().insert(id.into(), gate);
    }
}

impl Gate {
    async fn entered(&self) {
        let mut rx = self.entered.subscribe();
        tokio::time::timeout(WAIT, rx.wait_for(|v| *v)).await.expect("the check never started").unwrap();
    }

    fn resume(&self) {
        self.resume.send_replace(true);
    }
}

struct Sandbox {
    id: String,
    world: Arc<World>,
}

#[async_trait]
impl AssetEnvironment for Sandbox {
    async fn home(&self) -> Option<String> {
        (!self.world.no_home.lock().contains(&self.id)).then(|| "/home/me".to_string())
    }

    async fn stat(&self, path: &str) -> Result<FileInfo, CheckError> {
        let gate = self.world.gates.lock().get(&self.id).cloned();
        if let Some(gate) = gate {
            if gate.never {
                std::future::pending::<()>().await;
            }
            gate.entered.send_replace(true);
            let mut resume = gate.resume.subscribe();
            let _ = resume.wait_for(|v| *v).await;
        }
        let at = format!("{}:{path}", self.id);
        self.world.checks.lock().push(at.clone());
        if self.world.failing.lock().contains(&self.id) || self.world.offline.lock().contains(&at) {
            return Err(CheckError::Failed { transient: true });
        }
        if self.world.refused.lock().contains(&at) {
            return Err(CheckError::Failed { transient: false });
        }
        let files = self.world.files.lock();
        let disk = files.get(&self.id);
        if let Some(size) = disk.and_then(|disk| disk.get(path)) {
            return Ok(FileInfo { kind: Kind::File, size: *size });
        }
        let folder = format!("{}/", path.trim_end_matches('/'));
        if disk.is_some_and(|disk| disk.keys().any(|file| file.starts_with(&folder))) {
            return Ok(FileInfo { kind: Kind::Directory, size: 0 });
        }
        Err(CheckError::NotFound)
    }
}

struct Sandboxes(Arc<World>);

#[async_trait]
impl AssetEnvironments for Sandboxes {
    async fn availability(&self, id: &str) -> Availability {
        if self.0.cold.lock().contains(id) { Availability::Cold } else { Availability::Ready }
    }

    async fn get(&self, id: &str) -> Option<Arc<dyn AssetEnvironment>> {
        Some(Arc::new(Sandbox { id: id.into(), world: self.0.clone() }))
    }
}

struct Fx {
    app: Arc<App>,
    world: Arc<World>,
    assets: Arc<SessionAssets>,
    clock: Arc<AtomicI64>,
    root: tempfile::TempDir,
}

fn global(root: &std::path::Path) -> oc_util::Global {
    let g = |p: &str| {
        let d = root.join(p);
        std::fs::create_dir_all(&d).unwrap();
        d
    };
    oc_util::Global {
        home: g("home"),
        data: g("data"),
        cache: g("cache"),
        config: g("config"),
        state: g("state"),
        tmp: g("tmp"),
        bin: g("bin"),
        log: g("log"),
        repos: g("repos"),
    }
}

fn fixture_with(check_timeout: Duration) -> Fx {
    unsafe { std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1") };
    let root = tempfile::tempdir().unwrap();
    let app = App::new(global(root.path()), oc_storage::Database::memory().unwrap(), "2.6.4");
    let world = Arc::new(World::default());
    let clock = Arc::new(AtomicI64::new(1_000_000));
    let now = clock.clone();
    let assets = SessionAssets::start_with(
        app.bus.clone(),
        Arc::new(Sandboxes(world.clone())),
        Arc::new(move || now.load(Ordering::SeqCst)),
        check_timeout,
    );
    Fx { app, world, assets, clock, root }
}

fn fixture() -> Fx {
    fixture_with(oc_core::session_asset::CHECK_TIMEOUT)
}

fn reply(text: &str) -> Value {
    json!({
        "time": {"created": 110, "completed": 120}, "agent": "build", "model": {"providerID": "test", "id": "test"},
        "content": [{"type": "text", "text": text}], "finish": "stop"
    })
}

fn user(data: &str) -> Value {
    json!({"text": "Look", "files": [{"data": data, "mime": "image/png", "source": {"type": "inline"}}], "time": {"created": 100}})
}

fn b64(text: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(text)
}

impl Fx {
    /// A session in its own sandbox `id`, at `/p`, whose one message (`msg_<id>`) is `data`.
    async fn seed(&self, id: &str, data: Value, kind: &str) -> String {
        let location = LocationRef { directory: self.root.path().display().to_string(), workspace_id: None };
        let session = self.app.sessions.create(CreateInput { location: Some(location), ..Default::default() }).await.unwrap();
        self.app
            .db
            .with(|c| c.execute("UPDATE session_v2 SET directory = '/p', workspace_id = ? WHERE id = ?", [id, &session.id]))
            .unwrap();
        self.insert(&session.id, &format!("msg_{id}"), 100, data, kind);
        session.id
    }

    fn seed_reply(&self, id: &str) -> impl std::future::Future<Output = String> + '_ {
        let id = id.to_string();
        async move { self.seed(&id, reply("Rendered `clip.mp4`"), "assistant").await }
    }

    fn insert(&self, session: &str, id: &str, seq: i64, data: Value, kind: &str) {
        self.app
            .db
            .with(|c| {
                c.execute(
                    "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?, ?, ?, ?, 100, 100, ?)",
                    rusqlite::params![id, session, kind, seq, data.to_string()],
                )
            })
            .unwrap();
    }

    fn sql(&self, sql: &str, args: &[&str]) {
        self.app.db.with(|c| c.execute(sql, rusqlite::params_from_iter(args.iter()))).unwrap();
    }

    async fn listed(&self, session: &str) -> Vec<String> {
        self.assets.list(session, &ListInput { limit: Some(1000), ..Default::default() }).await.unwrap().data.into_iter().map(|r| r.key).collect()
    }

    fn commit(&self, event: Value) -> oc_core::bus::Event {
        self.app.bus.commit_one(serde_json::from_value::<SessionEvent>(event).unwrap()).unwrap()
    }

    fn settled(&self, session: &str) {
        self.commit(json!({"type": "session.execution.succeeded", "sessionID": session}));
    }

    fn rename(&self, session: &str) {
        self.commit(json!({"type": "session.renamed", "sessionID": session, "title": "Renamed"}));
    }

    /// Every asset event from now on, as `type id`.
    fn record(&self) -> Recorder {
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let mut rx = self.app.bus.subscribe();
        tokio::spawn(async move {
            while let Ok(event) = rx.recv().await {
                if !event.kind.starts_with("session.asset.") {
                    continue;
                }
                let id = if event.kind == "session.asset.removed" { &event.data["assetID"] } else { &event.data["asset"]["id"] };
                seen.lock().push(format!("{} {}", event.kind, id.as_str().unwrap_or_default()));
            }
        });
        Recorder { events }
    }
}

struct Recorder {
    events: Arc<Mutex<Vec<String>>>,
}

impl Recorder {
    fn events(&self) -> Vec<String> {
        self.events.lock().clone()
    }

    async fn wait(&self, expected: &str) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while !self.events.lock().iter().any(|e| e == expected) {
            assert!(tokio::time::Instant::now() < deadline, "Missing {expected}; got {}", self.events().join(", "));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// Lets spawned work (event handling) run.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indexes_one_sessions_events_while_anothers_environment_doesnt_answer() {
    let fx = fixture();
    let record = fx.record();
    let slow = fx.seed_reply("wrk_slow").await;
    let fast = fx.seed_reply("wrk_fast").await;
    fx.world.write("wrk_slow", "/p/clip.mp4");
    assert_eq!(fx.listed(&slow).await, ["file:wrk_slow:/p/clip.mp4"]);
    assert!(fx.listed(&fast).await.is_empty());

    let gate = fx.world.block("wrk_slow");
    fx.world.write("wrk_fast", "/p/clip.mp4");
    fx.settled(&slow);
    fx.settled(&fast);
    record.wait("session.asset.added msg_wrk_fast:text:0:0").await;
    fx.world.gates.lock().remove("wrk_slow");
    gate.resume();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_applies_queued_events_without_probing_unrelated_files_but_rebuilds_across_a_gap() {
    let fx = fixture();
    let session = fx.seed_reply("wrk_queue").await;
    fx.world.write("wrk_queue", "/p/clip.mp4");
    fx.insert(&session, "msg_tail", 101, reply("See `tail.png`"), "assistant");
    assert_eq!(fx.listed(&session).await, ["file:wrk_queue:/p/clip.mp4"]);

    // Hold the worker inside its first file check. A list queues for the same lock before the next event.
    let worker = fx.world.block("wrk_queue");
    let before = fx.world.checked().len();
    fx.settled(&session);
    worker.entered().await;
    let assets = fx.assets.clone();
    let id = session.clone();
    let list = tokio::spawn(async move {
        assets.list(&id, &ListInput { limit: Some(1000), ..Default::default() }).await.unwrap().data.into_iter().map(|r| r.key).collect::<Vec<_>>()
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    fx.rename(&session);
    worker.resume();
    assert_eq!(list.await.unwrap(), ["file:wrk_queue:/p/clip.mp4"]);
    assert_eq!(fx.world.checked()[before..], ["wrk_queue:/p/tail.png".to_string()]);

    // A message persisted without a live event still has to be discovered on the next read.
    fx.insert(&session, "msg_missed", 105, user(PNG), "user");
    assert_eq!(fx.listed(&session).await.len(), 2);
    assert!(fx.world.checked()[before..].contains(&"wrk_queue:/p/clip.mp4".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publishes_generated_media_only_when_the_inbox_item_is_delivered() {
    let fx = fixture();
    let session = fx.seed_reply("wrk_inbox").await;
    fx.world.write("wrk_inbox", "/p/finished.mp4");
    assert!(fx.listed(&session).await.is_empty());
    let record = fx.record();
    let inbox = oc_schema::id::ascending("msg");
    fx.commit(json!({
        "type": "session.inbox.enqueued", "sessionID": session, "inboxID": inbox,
        "item": {"type": "synthetic", "delivery": "queue", "payload": {
            "text": "Saved video: /p/finished.mp4.", "metadata": {"source": "generate_video", "state": "completed"}
        }}
    }));
    assert!(fx.listed(&session).await.is_empty());
    fx.commit(json!({"type": "session.inbox.delivered", "sessionID": session, "inboxID": inbox}));
    let added = format!("session.asset.added {inbox}:generated:0");
    record.wait(&added).await;
    assert_eq!(record.events(), [added]);
    assert_eq!(fx.listed(&session).await, ["file:wrk_inbox:/p/finished.mp4"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_list_leaves_a_queued_generation_for_the_worker_to_publish() {
    let fx = fixture();
    let session = fx.seed_reply("wrk_cancel").await;
    fx.world.write("wrk_cancel", "/p/output.png");
    assert!(fx.listed(&session).await.is_empty());
    let record = fx.record();
    let worker = fx.world.block("wrk_cancel");
    fx.settled(&session);
    worker.entered().await;
    let assets = fx.assets.clone();
    let id = session.clone();
    let list = tokio::spawn(async move { assets.list(&id, &ListInput::default()).await.map(|r| r.data.len()) });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let notice = fx.commit(json!({
        "type": "session.synthetic", "sessionID": session, "text": "Saved image: /p/output.png (test/image).",
        "metadata": {"source": "generate_image", "state": "completed"}
    }));
    // The list takes the session's writer next, and holds it inside the notice's file check.
    let reader = {
        fx.world.gates.lock().remove("wrk_cancel");
        fx.world.block("wrk_cancel")
    };
    worker.resume();
    reader.entered().await;
    list.abort();
    let _ = list.await;
    reader.resume();
    let added = format!("session.asset.added {}:generated:0", oc_schema::id::message_from_event(&notice.id));
    record.wait(&added).await;
    assert_eq!(fx.listed(&session).await, ["file:wrk_cancel:/p/output.png"]);
    assert_eq!(record.events(), [added]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_retries_an_unavailable_file_even_when_a_queued_event_is_still_backing_off() {
    let fx = fixture();
    let session = fx.seed_reply("wrk_retry").await;
    fx.world.write("wrk_retry", "/p/clip.mp4");
    fx.insert(&session, "msg_retry_tail", 101, reply("See `tail.png`"), "assistant");
    fx.world.offline.lock().insert("wrk_retry:/p/clip.mp4".into());
    assert!(fx.listed(&session).await.is_empty());
    fx.world.offline.lock().remove("wrk_retry:/p/clip.mp4");

    let worker = fx.world.block("wrk_retry");
    fx.settled(&session);
    worker.entered().await;
    let assets = fx.assets.clone();
    let id = session.clone();
    let list = tokio::spawn(async move {
        assets.list(&id, &ListInput { limit: Some(1000), ..Default::default() }).await.unwrap().data.into_iter().map(|r| r.key).collect::<Vec<_>>()
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    fx.rename(&session);
    worker.resume();
    assert_eq!(list.await.unwrap(), ["file:wrk_retry:/p/clip.mp4"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ready_environment_retries_home_paths_after_a_transient_home_lookup_failure() {
    let fx = fixture();
    let session = fx.seed("wrk_home_retry", reply("See ~/report.pdf"), "assistant").await;
    fx.world.write("wrk_home_retry", "/home/me/report.pdf");
    fx.world.no_home.lock().insert("wrk_home_retry".into());
    assert!(fx.listed(&session).await.is_empty());
    fx.world.no_home.lock().remove("wrk_home_retry");
    assert_eq!(fx.listed(&session).await, ["file:wrk_home_retry:/home/me/report.pdf"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settles_the_unfinished_reply_when_the_run_ends_without_a_step_end() {
    let fx = fixture();
    let session = fx.seed_reply("wrk_unfinished").await;
    fx.world.write("wrk_unfinished", "/p/still.png");
    let unfinished = json!({
        "time": {"created": 130}, "agent": "build", "model": {"providerID": "test", "id": "test"},
        "content": [{"type": "text", "text": "Rendering `still.png`"}]
    });
    fx.insert(&session, "msg_unfinished", 101, unfinished, "assistant");
    assert!(fx.listed(&session).await.is_empty());
    let record = fx.record();
    fx.settled(&session);
    record.wait("session.asset.added msg_unfinished:text:0:0").await;
    assert_eq!(fx.listed(&session).await, ["file:wrk_unfinished:/p/still.png"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gives_up_on_a_file_check_that_doesnt_answer_in_time() {
    let fx = fixture_with(Duration::from_millis(300));
    let session = fx.seed_reply("wrk_hung").await;
    fx.world.write("wrk_hung", "/p/clip.mp4");
    fx.world.hang("wrk_hung");
    // Not checked, so a mention with no bytes waits.
    assert!(fx.listed(&session).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_a_files_row_while_its_environment_fails_and_checks_it_again_once_it_answers() {
    let fx = fixture();
    let record = fx.record();
    let session = fx.seed_reply("wrk_flaky").await;
    fx.world.write("wrk_flaky", "/p/clip.mp4");
    assert_eq!(fx.listed(&session).await, ["file:wrk_flaky:/p/clip.mp4"]);

    fx.world.failing.lock().insert("wrk_flaky".into());
    fx.settled(&session);
    // A list waits for the session's writer, so the event is handled by then.
    assert_eq!(fx.listed(&session).await, ["file:wrk_flaky:/p/clip.mp4"]);
    assert!(!record.events().iter().any(|e| e.starts_with("session.asset.removed")));

    // It answers again, and the file is gone: nothing happened in the session, yet the next list checks.
    fx.world.failing.lock().remove("wrk_flaky");
    fx.world.remove("wrk_flaky", "/p/clip.mp4");
    assert!(fx.listed(&session).await.is_empty());
    record.wait("session.asset.removed msg_wrk_flaky:text:0:0").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follows_a_session_listed_while_its_environment_is_cold_and_checks_its_files_once_it_is_ready() {
    let fx = fixture();
    let record = fx.record();
    fx.world.cold.lock().insert("wrk_cold".into());
    let session = fx.seed_reply("wrk_cold").await;
    fx.world.write("wrk_cold", "/p/clip.mp4");
    assert!(fx.listed(&session).await.is_empty());

    fx.world.cold.lock().remove("wrk_cold");
    // An event that names no message is enough.
    fx.commit(json!({"type": "session.renamed", "sessionID": session, "title": "Awake"}));
    record.wait("session.asset.added msg_wrk_cold:text:0:0").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_a_home_relative_file_when_the_sandbox_wakes() {
    let fx = fixture();
    fx.world.cold.lock().insert("wrk_home".into());
    let session = fx.seed("wrk_home", reply("See ~/report.pdf"), "assistant").await;
    fx.world.write("wrk_home", "/home/me/report.pdf");
    assert!(fx.listed(&session).await.is_empty());
    fx.world.cold.lock().remove("wrk_home");
    assert_eq!(fx.listed(&session).await, ["file:wrk_home:/home/me/report.pdf"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tells_clients_of_no_row_a_staged_revert_hides_when_it_first_indexes_a_session() {
    let fx = fixture();
    let record = fx.record();
    let reverted = fx.seed("wrk_reverted", user(PNG), "user").await;
    fx.insert(&reverted, "msg_later", 101, user(&b64("other")), "user");
    fx.sql("UPDATE session_v2 SET revert = '{\"messageID\":\"msg_later\"}' WHERE id = ?", &[&reverted]);
    let shown = fx.assets.list(&reverted, &ListInput::default()).await.unwrap();
    assert_eq!(shown.data.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["msg_wrk_reverted:file:0"]);
    // Events reach subscribers in order, so a later session's first list marks the end of this one's.
    let marker = fx.seed("wrk_marker", user(PNG), "user").await;
    fx.listed(&marker).await;
    record.wait("session.asset.added msg_wrk_marker:file:0").await;
    let events: Vec<String> = record.events().into_iter().filter(|e| !e.contains("wrk_marker")).collect();
    assert_eq!(events, ["session.asset.added msg_wrk_reverted:file:0"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn looks_up_the_blobs_of_more_media_than_one_statement_may_bind() {
    let fx = fixture();
    let files: Vec<Value> = (0..120)
        .map(|index| json!({"data": b64(&format!("image {index}")), "mime": "image/png", "source": {"type": "inline"}}))
        .collect();
    let many = fx.seed("wrk_many", json!({"text": "Look", "files": files, "time": {"created": 100}}), "user").await;
    assert_eq!(fx.listed(&many).await.len(), 120);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tries_the_next_place_a_file_may_be_when_the_environment_refuses_one_and_counts_the_message_checked() {
    let fx = fixture();
    // Rooted at the project, as agents write it: /root/a.png is refused, /p/root/a.png is the file.
    let denied = fx.seed("wrk_denied", reply("Saved `/root/a.png`"), "assistant").await;
    fx.world.refused.lock().insert("wrk_denied:/root/a.png".into());
    fx.world.write("wrk_denied", "/p/root/a.png");
    assert_eq!(fx.listed(&denied).await, ["file:wrk_denied:/p/root/a.png"]);
    // Checked, so neither events nor lists check its files again.
    fx.rename(&denied);
    fx.rename(&denied);
    assert_eq!(fx.listed(&denied).await, ["file:wrk_denied:/p/root/a.png"]);
    assert_eq!(fx.world.checked().iter().filter(|c| *c == "wrk_denied:/p/root/a.png").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checks_again_only_the_messages_whose_files_it_could_not_check() {
    let fx = fixture();
    let partly = fx.seed_reply("wrk_partly").await;
    fx.insert(&partly, "msg_other", 101, reply("And `other.mp4`"), "assistant");
    fx.world.write("wrk_partly", "/p/clip.mp4");
    fx.world.write("wrk_partly", "/p/other.mp4");
    fx.world.offline.lock().insert("wrk_partly:/p/other.mp4".into());
    assert_eq!(fx.listed(&partly).await, ["file:wrk_partly:/p/clip.mp4"]);

    fx.world.offline.lock().remove("wrk_partly:/p/other.mp4");
    assert_eq!(fx.listed(&partly).await, ["file:wrk_partly:/p/clip.mp4", "file:wrk_partly:/p/other.mp4"]);
    assert_eq!(fx.world.checked().iter().filter(|c| *c == "wrk_partly:/p/clip.mp4").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waits_before_events_check_again_files_its_ready_environment_could_not_check() {
    let fx = fixture();
    let record = fx.record();
    let flaky = fx.seed_reply("wrk_backoff").await;
    fx.world.write("wrk_backoff", "/p/clip.mp4");
    fx.world.offline.lock().insert("wrk_backoff:/p/clip.mp4".into());
    assert!(fx.listed(&flaky).await.is_empty());

    fx.world.offline.lock().remove("wrk_backoff:/p/clip.mp4");
    fx.rename(&flaky);
    settle().await;
    assert!(record.events().is_empty());

    fx.clock.fetch_add(30_000, Ordering::SeqCst);
    fx.rename(&flaky);
    record.wait("session.asset.added msg_wrk_backoff:text:0:0").await;
    assert_eq!(record.events(), ["session.asset.added msg_wrk_backoff:text:0:0"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tells_clients_of_no_change_to_rows_a_staged_revert_hides_and_hides_them_from_a_stale_session() {
    let fx = fixture();
    let record = fx.record();
    let staged = fx.seed_reply("wrk_staged").await;
    fx.world.write("wrk_staged", "/p/clip.mp4");
    fx.world.write("wrk_staged", "/p/still.png");
    assert_eq!(fx.listed(&staged).await, ["file:wrk_staged:/p/clip.mp4"]);
    fx.sql("UPDATE session_v2 SET revert = '{\"messageID\":\"msg_wrk_staged\"}' WHERE id = ?", &[&staged]);

    // A reply settles behind the revert: its file is indexed, and no client hears of it.
    fx.insert(&staged, "msg_behind", 101, reply("Also `still.png`"), "assistant");
    fx.settled(&staged);
    // And the reply the revert starts at no longer names its file, which no client hears of either.
    fx.sql("DELETE FROM session_message WHERE id = 'msg_behind'", &[]);
    fx.sql("UPDATE session_message SET data = ? WHERE id = 'msg_wrk_staged'", &[&reply("Nothing").to_string()]);
    fx.settled(&staged);
    assert!(fx.listed(&staged).await.is_empty());

    let marker = fx.seed("wrk_staged_marker", user(PNG), "user").await;
    fx.listed(&marker).await;
    record.wait("session.asset.added msg_wrk_staged_marker:file:0").await;
    let events: Vec<String> = record.events().into_iter().filter(|e| e.contains("wrk_staged") && !e.contains("marker")).collect();
    assert_eq!(events, ["session.asset.added msg_wrk_staged:text:0:0"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn links_no_blob_that_no_message_references_any_more() {
    use sha2::Digest;
    let fx = fixture();
    let bytes = oc_core::session_asset::node_base64(PNG);
    let hash = hex::encode(sha2::Sha256::digest(&bytes));
    let blob = |id: &str| {
        fx.app
            .db
            .with(|c| {
                c.execute(
                    "INSERT INTO blob_v2 (id, hash, mime, bytes, time_created, time_updated) VALUES (?, ?, 'image/png', ?, 0, 0)",
                    rusqlite::params![id, hash, bytes.len() as i64],
                )
            })
            .unwrap();
    };
    let blobs = |session: String| {
        let assets = fx.assets.clone();
        async move { assets.list(&session, &ListInput::default()).await.unwrap().data.into_iter().map(|r| r.blob_id).collect::<Vec<_>>() }
    };
    let swept = fx.seed("wrk_swept", user(PNG), "user").await;
    blob("blob_swept");
    assert_eq!(blobs(swept).await, [None]);

    let kept = fx.seed("wrk_kept", user(PNG), "user").await;
    blob("blob_referenced");
    fx.sql("INSERT INTO blob_ref_v2 (session_id, message_id, blob_id, seq) VALUES (?, 'msg_wrk_kept', 'blob_referenced', 100)", &[&kept]);
    assert_eq!(blobs(kept).await, [Some("blob_referenced".to_string())]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn includes_completed_code_mode_document_calls_without_duplicating_a_returned_pdf() {
    let fx = fixture();
    let nested = |id: &str, calls: Value, files: Vec<Value>| {
        let mut content = vec![json!({"type": "text", "text": "ok"})];
        content.extend(files);
        let mut message = reply("");
        message["content"] = json!([{
            "type": "tool", "id": id, "name": "execute",
            "state": {"status": "completed", "input": {}, "content": content, "metadata": {"toolCalls": calls}},
            "time": {"created": 110, "ran": 111, "completed": 112}
        }]);
        message
    };
    let first = fx
        .seed(
            "wrk_script",
            nested(
                "text",
                json!([
                    {"tool": "read", "status": "completed", "input": {"path": "source.rtf"}},
                    {"tool": "write", "status": "error", "input": {"path": "unchanged.rtf"}},
                    {"tool": "write", "status": "completed", "input": {"path": "draft.rtf"}}
                ]),
                vec![],
            ),
            "assistant",
        )
        .await;
    fx.insert(
        &first,
        "msg_pdf",
        101,
        nested(
            "pdf",
            json!([
                {"tool": "read", "status": "completed", "input": {"path": "sub/report.pdf"}},
                {"tool": "read", "status": "completed", "input": {"path": "report.pdf"}}
            ]),
            vec![json!({"type": "file", "name": "sub/report.pdf", "mime": "application/pdf", "uri": "data:application/pdf;base64,JVBERg=="})],
        ),
        "assistant",
    );
    fx.insert(&first, "msg_doc_again", 102, reply("Here: report.pdf"), "assistant");
    for name in ["source.rtf", "unchanged.rtf", "draft.rtf", "sub/report.pdf", "report.pdf"] {
        fx.world.write("wrk_script", &format!("/p/{name}"));
    }
    let before = fx.world.checked().len();
    let result = fx.assets.list(&first, &ListInput { distinct: true, ..Default::default() }).await.unwrap();
    let rows: Vec<(Option<String>, String, Option<String>)> =
        result.data.iter().map(|r| (r.path.clone(), r.source.clone(), r.call_id.clone())).collect();
    let row = |path: &str, source: &str, call: &str| (Some(path.to_string()), source.to_string(), Some(call.to_string()));
    assert_eq!(
        rows,
        [
            row("/p/source.rtf", "tool", "text"),
            row("/p/draft.rtf", "written", "text"),
            row("/p/sub/report.pdf", "tool", "pdf"),
            row("/p/report.pdf", "tool", "pdf"),
        ]
    );
    assert_eq!(result.data[2].name.as_deref(), Some("report.pdf"));
    assert_eq!(result.data[2].bytes, Some(4));
    assert_eq!(fx.world.checked()[before..].iter().filter(|c| *c == "wrk_script:/p/sub/report.pdf").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indexes_direct_reads_and_nested_writes_stored_as_separate_tool_parts() {
    let fx = fixture();
    for name in ["read", "execute"] {
        let id = format!("wrk_split_{name}");
        let mut message = reply("");
        message["content"] = json!([]);
        let split = fx.seed(&id, message, "assistant").await;
        let input = json!({"path": "/p/letter.rtf"});
        fx.world.write(&id, "/p/letter.rtf");
        let mut state = json!({
            "status": "completed", "input": if name == "read" { input.clone() } else { json!({}) },
            "content": [{"type": "text", "text": "Hi"}]
        });
        if name == "execute" {
            state["metadata"] = json!({"toolCalls": [{"tool": "write", "status": "completed", "input": input}]});
        }
        let part = json!({
            "type": "tool", "id": "call_rtf", "name": name, "executed": true, "state": state,
            "time": {"created": 110, "ran": 111, "completed": 112}
        });
        fx.app
            .db
            .with(|c| {
                c.execute(
                    "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) \
                     VALUES (?, ?, 0, 'tool', 'call_rtf', 110, 110, ?)",
                    rusqlite::params![format!("msg_{id}"), split, part.to_string()],
                )
            })
            .unwrap();
        assert_eq!(fx.listed(&split).await, [format!("file:{id}:/p/letter.rtf")]);
    }
}

/// A committed revert removes the rows of the messages it deleted, and a deleted session is no longer followed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_committed_revert_removes_the_rows_of_the_messages_it_deleted() {
    let fx = fixture();
    let record = fx.record();
    let session = fx.seed("wrk_commit", user(PNG), "user").await;
    fx.insert(&session, "msg_gone", 101, user(&b64("gone")), "user");
    assert_eq!(fx.listed(&session).await.len(), 2);
    // The revert deletes the message it starts at and every later one.
    fx.commit(json!({"type": "session.revert.committed", "sessionID": session, "to": "msg_gone"}));
    record.wait("session.asset.removed msg_gone:file:0").await;
    assert_eq!(fx.listed(&session).await.len(), 1);
}
