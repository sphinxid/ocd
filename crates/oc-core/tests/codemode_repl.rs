//! The Code Mode REPL host (`codemode_repl`), ported from upstream 2.6.4 `test/codemode/repl.test.ts`. Its suspend
//! and resume cases (a cell suspended across a handoff, multi-cell siblings dropped on resume, `globalThis` across a
//! suspend, a failed flush after a suspend, two suspended cells handed off) belong to resume by replay: ocd refuses
//! every suspend (see `oc_core::codemode_runs`).

use std::sync::Arc;

use futures::future::BoxFuture;
use oc_codemode::codemode::{ExecResult, ExecutionLimits};
use oc_codemode::host::{Host, Json, ToolCallError};
use oc_codemode::tool_runtime::{ToolDef, ToolEntry};
use oc_codemode::tool_schema::ToolSchema;
use oc_core::codemode_repl::{self as repl_mod, Cell, ManualClock, Repl, Runtime};
use oc_storage::Database;
use serde_json::{json, Value};

const NOW: i64 = 1_796_731_200_000;
/// Over `session.trim()`'s 16 KiB minimum, so a binding this big unloads after the next cell that doesn't use it.
const BIG: usize = 64 * 1024;

fn setup() -> Database {
    let db = Database::memory().unwrap();
    db.with(|c| {
        c.execute(
            "INSERT INTO project (id, worktree, time_created, time_updated, sandboxes) VALUES ('global', '/project', ?1, ?1, '[]')",
            [NOW],
        )
    })
    .unwrap();
    db
}

fn insert_session(db: &Database, id: &str) {
    db.with(|c| {
        c.execute(
            "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated) VALUES (?1, 'global', ?1, '/project', 'test', ?2, ?2)",
            rusqlite::params![id, NOW],
        )
    })
    .unwrap();
}

fn insert_message(db: &Database, session: &str, id: &str, seq: i64) {
    db.with(|c| {
        c.execute(
            "INSERT INTO session_message (id, session_id, seq, type, data, time_created, time_updated) VALUES (?1, ?2, ?3, 'assistant', '{}', ?4, ?4)",
            rusqlite::params![id, session, seq, NOW],
        )
    })
    .unwrap();
}

fn count(db: &Database, sql: &str) -> i64 {
    db.with(|c| c.query_row(sql, [], |r| r.get(0))).unwrap()
}

fn refs(db: &Database, session: &str) -> Vec<String> {
    db.with(|c| oc_storage::codemode_repl::refs(c, session)).unwrap()
}

fn row(db: &Database, session: &str) -> Option<oc_storage::codemode_repl::Row> {
    db.with(|c| oc_storage::codemode_repl::row(c, session)).unwrap()
}

/// Tools `ping` ({ n } → { out: n + 1 }), `pong` (→ { ok: true }) and `wait` (blocks until released).
struct Tools {
    gate: Option<Arc<tokio::sync::Semaphore>>,
}

impl Host for Tools {
    fn call(&self, path: &str, input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        let path = path.to_string();
        let gate = self.gate.clone();
        Box::pin(async move {
            match path.as_str() {
                "ping" => Ok(Some(json!({ "out": input.and_then(|i| i["n"].as_f64()).unwrap_or(0.0) + 1.0 }))),
                "pong" => Ok(Some(json!({ "ok": true }))),
                "wait" => {
                    if let Some(gate) = gate {
                        let _ = gate.acquire().await;
                    }
                    Ok(Some(json!("done")))
                }
                other => Err(ToolCallError::failure(format!("unknown tool {other}"))),
            }
        })
    }
}

fn tool(path: &str, input: Value, output: Value) -> ToolEntry {
    ToolEntry::Tool(ToolDef {
        path: path.into(),
        description: path.into(),
        input: ToolSchema::Json(input),
        freeform: false,
        output: Some(ToolSchema::Json(output)),
    })
}

fn ping() -> ToolEntry {
    tool(
        "ping",
        json!({ "type": "object", "properties": { "n": { "type": "number" } }, "required": ["n"] }),
        json!({ "type": "object", "properties": { "out": { "type": "number" } }, "required": ["out"] }),
    )
}

fn pong() -> ToolEntry {
    tool("pong", json!({ "type": "object", "properties": {} }), json!({ "type": "object", "properties": { "ok": { "type": "boolean" } } }))
}

fn runtime(tools: Vec<ToolEntry>) -> Runtime {
    Runtime::new(tools, ExecutionLimits::default(), Arc::new(Tools { gate: None }), Vec::new())
}

struct Run<'a> {
    db: &'a Database,
    session: &'a str,
    message: Option<&'a str>,
    mode: &'a str,
    location: Option<&'a str>,
    subagent: Option<bool>,
    bindings: Vec<(String, Value)>,
}

impl<'a> Run<'a> {
    fn new(db: &'a Database, session: &'a str) -> Self {
        Run { db, session, message: None, mode: "full:plain", location: None, subagent: None, bindings: Vec::new() }
    }

    fn cell(&self, run: &str, code: &str, runtime: Runtime) -> Cell {
        Cell {
            db: Some(self.db.clone()),
            session_id: self.session.into(),
            message_id: self.message.map(str::to_string),
            run_id: run.into(),
            runtime,
            mode_key: self.mode.into(),
            location: self.location.map(str::to_string),
            subagent: self.subagent,
            code: code.into(),
            bindings: self.bindings.clone(),
            on_parse_error: None,
            journal: None,
        }
    }
}

/// `{ ok, value }` or `{ ok: false, error }` of an outcome.
fn result(outcome: &ExecResult) -> Value {
    match outcome {
        ExecResult::Success { value, .. } => json!({ "ok": true, "value": value }),
        ExecResult::Failure { error, .. } => json!({ "ok": false, "error": error.message }),
    }
}

fn ok(value: Value) -> Value {
    json!({ "ok": true, "value": value })
}

fn new_repl() -> (Arc<Repl>, ManualClock) {
    let clock = ManualClock::default();
    (Repl::with_clock(Arc::new(clock.clone()), false), clock)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persists_bindings_unloads_cold_vars_to_blobs_and_lazily_restores_after_forget() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_repl_1";
    insert_session(&db, sid);
    insert_message(&db, sid, "msg_1", 1);
    let mut at = Run::new(&db, sid);
    at.message = Some("msg_1");
    let rt = || runtime(vec![ping()]);

    // Cell 1 declares a big string and a closure using a tool.
    let c1 = repl
        .run(at.cell("r1", "const old = 'x'.repeat(20000); const fn = async () => old.length + (await tools.ping({ n: 4 })).out; old.length", rt()))
        .await;
    assert_eq!(result(&c1), ok(json!(20000)));

    // The next cells leave `old` and `fn` idle, so they spill into codemode_repl_blob.
    for i in 2..=3 {
        let res = repl.run(at.cell(&format!("r{i}"), &format!("const v{i} = {i}; v{i}"), rt())).await;
        assert_eq!(result(&res), ok(json!(i)));
    }
    let blobs = count(&db, "SELECT count(*) FROM codemode_repl_blob");
    assert!(blobs > 0);
    assert_eq!(refs(&db, sid).len() as i64, blobs);

    // A server restart drops the warm interpreter.
    repl.forget(sid);
    let empty = repl.is_empty(&db, sid, "full:plain");
    let after = repl.run(at.cell("r_after", "await fn()", rt())).await;
    assert_eq!(result(&after), ok(json!(20005)));
    assert!(!empty);

    // A tool inventory change (a new tool on a new runtime) keeps every binding.
    let empty = repl.is_empty(&db, sid, "full:plain");
    let swapped = repl.run(at.cell("r_swap", "[old.length, (await tools.pong({})).ok]", runtime(vec![ping(), pong()]))).await;
    assert_eq!(result(&swapped), ok(json!([20000, true])));
    assert!(!empty);

    // A fork shares the blobs and keeps them when the parent goes.
    let fork = "ses_repl_fork";
    insert_session(&db, fork);
    db.immediate(|c| Ok(repl.fork(c, sid, fork, Some(1))?)).unwrap();
    db.immediate(|c| Ok(repl.release_session(c, sid)?)).unwrap();
    assert!(row(&db, fork).is_some());
    let read = repl.run(Run::new(&db, fork).cell("rf1", "v2 + old.length", runtime(vec![ping(), pong()]))).await;
    assert_eq!(result(&read), ok(json!(20002)));

    // A fork before the latest cell starts empty, with no blobs copied.
    let early = "ses_repl_early_fork";
    insert_session(&db, early);
    db.immediate(|c| Ok(repl.fork(c, fork, early, Some(-1))?)).unwrap();
    assert!(repl.is_empty(&db, early, "full:plain"));
    assert!(refs(&db, early).is_empty());
    let early_read = repl.run(Run::new(&db, early).cell("ref1", "typeof old", runtime(vec![ping(), pong()]))).await;
    assert_eq!(result(&early_read), ok(json!("undefined")));

    // A revert past the latest cell deletes the row and every blob no one refers to (twice is harmless).
    db.immediate(|c| Ok(repl.release_from(c, fork, 0)?)).unwrap();
    db.immediate(|c| Ok(repl.release_from(c, fork, 0)?)).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM codemode_repl_blob"), 0);
    assert!(repl.is_empty(&db, fork, "full:plain"));
    let reverted = repl.run(Run::new(&db, fork).cell("rf_after_revert", "typeof old", runtime(vec![ping(), pong()]))).await;
    assert_eq!(result(&reverted), ok(json!("undefined")));
    db.immediate(|c| Ok(repl.release_session(c, fork)?)).unwrap();
    db.immediate(|c| Ok(repl.release_session(c, early)?)).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resets_when_the_mode_key_changes_and_scopes_inputs_to_their_cell() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_repl_2";
    insert_session(&db, sid);
    let rt = || runtime(vec![ping()]);
    let mut with_inputs = Run::new(&db, sid);
    with_inputs.bindings = vec![("inputs".into(), json!({ "text": "hello" }))];
    let r1 = repl.run(with_inputs.cell("a1", "const keep = inputs.text; keep", rt())).await;
    assert_eq!(result(&r1), ok(json!("hello")));

    // The next cell sees `keep`, not `inputs`.
    let r2 = repl.run(Run::new(&db, sid).cell("a2", "[keep, typeof inputs]", rt())).await;
    assert_eq!(result(&r2), ok(json!(["hello", "undefined"])));

    // Another mode key reads the row as empty and starts afresh.
    assert!(repl.is_empty(&db, sid, "full:agents"));
    let mut agents = Run::new(&db, sid);
    agents.mode = "full:agents";
    let r3 = repl.run(agents.cell("a3", "const fresh = 7; [typeof keep, fresh]", rt())).await;
    assert_eq!(result(&r3), ok(json!(["undefined", 7])));

    repl.forget(sid);
    let r4 = repl.run(agents.cell("a4", "fresh", rt())).await;
    assert_eq!(result(&r4), ok(json!(7)));
    db.immediate(|c| Ok(repl.release_session(c, sid)?)).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM codemode_repl_blob"), 0);
}

fn message(value: Value) -> oc_schema::Message {
    serde_json::from_value(value).unwrap()
}

#[test]
fn asks_for_the_empty_notice_only_after_an_execute_call_or_a_compaction_without_repeating() {
    let time = json!({ "created": 1 });
    let checkpoint = message(json!({
        "type": "compaction", "id": "c", "time": time, "status": "completed", "reason": "auto", "summary": "s"
    }));
    let emitted = message(json!({
        "type": "synthetic", "id": "n", "time": time, "text": repl_mod::EMPTY_NOTICE, "metadata": { "notice": repl_mod::NOTICE_KIND }
    }));
    let execute = message(json!({
        "type": "assistant", "id": "a", "agent": "build", "model": { "id": "m", "providerID": "p" },
        "time": { "created": 1, "completed": 2 },
        "content": [{
            "type": "tool", "id": "call_1", "name": "execute",
            "state": { "status": "completed", "input": {}, "content": [] },
            "time": { "created": 1, "ran": 1, "completed": 2 }
        }]
    }));
    assert!(!repl_mod::needs_empty_notice(&[]));
    assert!(repl_mod::needs_empty_notice(std::slice::from_ref(&checkpoint)));
    assert!(!repl_mod::needs_empty_notice(&[checkpoint.clone(), emitted.clone()]));
    assert!(repl_mod::needs_empty_notice(&[checkpoint, emitted, execute]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn evicts_subagents_sooner_drops_idle_entries_when_a_location_closes_and_restores_from_sqlite() {
    let db = setup();
    let (repl, clock) = new_repl();
    let (primary, child, other, busy) = ("ses_evict_primary", "ses_evict_child", "ses_evict_other", "ses_evict_busy");
    for id in [primary, child, other, busy] {
        insert_session(&db, id);
    }
    let rt = || runtime(Vec::new());
    let at = |session, location, subagent| {
        let mut run = Run::new(&db, session);
        run.location = Some(location);
        run.subagent = subagent;
        run
    };
    repl.run(at(primary, "/project/a", None).cell("r1", "const val = 'primary'", rt())).await;
    repl.run(at(child, "/project/a", Some(true)).cell("r2", "const val = 'child'", rt())).await;
    repl.run(at(other, "/project/b", None).cell("r3", "const val = 'other'", rt())).await;
    assert!(repl.is_warm(primary) && repl.is_warm(child) && repl.is_warm(other));

    // After 5 minutes the subagent's interpreter goes; primary sessions stay warm.
    clock.advance(5 * 60_000);
    repl.sweep_idle(None);
    assert!(!repl.is_warm(child));
    assert!(repl.is_warm(primary) && repl.is_warm(other));

    // The evicted subagent restores from SQLite on its next cell.
    let restored = repl.run(at(child, "/project/a", Some(true)).cell("r4", "val", rt())).await;
    assert_eq!(result(&restored), ok(json!("child")));
    assert!(repl.is_warm(child));

    // Moving primary to /project/b re-tags it, so closing /project/a leaves it warm.
    repl.run(at(primary, "/project/b", None).cell("r5", "val", rt())).await;

    // A busy cell at /project/a: neither a location closing nor the sweep touches it.
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let wait = tool("wait", json!({ "type": "object", "properties": {} }), json!({ "type": "string" }));
    let busy_rt = Runtime::new(vec![wait], ExecutionLimits::default(), Arc::new(Tools { gate: Some(gate.clone()) }), Vec::new());
    let busy_cell = at(busy, "/project/a", None).cell("r_busy", "const b = await tools.wait(); b", busy_rt);
    let task = {
        let repl = repl.clone();
        tokio::spawn(async move { repl.run(busy_cell).await })
    };
    while !repl.is_warm(busy) {
        tokio::task::yield_now().await;
    }
    while repl.active_runs(busy, None).is_empty() {
        tokio::task::yield_now().await;
    }

    // Closing /project/a (with a trailing slash) evicts the idle child there and keeps the busy one.
    repl.forget_location("/project/a/");
    assert!(!repl.is_warm(child));
    assert!(repl.is_warm(busy) && repl.is_warm(primary) && repl.is_warm(other));

    // After 30 minutes primary sessions go too; the busy entry stays.
    clock.advance(30 * 60_000);
    repl.sweep_idle(None);
    assert!(!repl.is_warm(primary) && !repl.is_warm(other));
    assert!(repl.is_warm(busy));

    gate.add_permits(1);
    assert_eq!(result(&task.await.unwrap()), ok(json!("done")));
    let back = repl.run(at(primary, "/project/b", None).cell("r6", "val", rt())).await;
    assert_eq!(result(&back), ok(json!("primary")));
    for id in [primary, child, other, busy] {
        repl.forget(id);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skips_saving_an_empty_row_for_a_first_cell_without_bindings() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_empty_skip";
    insert_session(&db, sid);
    let outcome = repl.run(Run::new(&db, sid).cell("empty_1", "1 + 1", runtime(Vec::new()))).await;
    assert_eq!(result(&outcome), ok(json!(2)));
    assert!(row(&db, sid).is_none());
    repl.forget(sid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_is_empty_read_only_on_a_mode_mismatch_and_ignores_background_markers_of_other_runs() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_readonly_empty";
    insert_session(&db, sid);
    insert_message(&db, sid, "msg_seed", 12);
    repl.mark_background(sid, "non_repl_run");
    assert!(repl.background_runs(sid).is_empty());
    repl.unmark_background("non_repl_run");

    let mut seed = Run::new(&db, sid);
    seed.message = Some("msg_seed");
    repl.run(seed.cell("seed", "const base = 7", runtime(Vec::new()))).await;
    repl.forget(sid);
    assert!(repl.is_empty(&db, sid, "full:agents"));
    assert_eq!(row(&db, sid).map(|r| r.visible_seq), Some(12));
    repl.forget(sid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gives_each_session_an_empty_global_this_that_persists_across_cells_and_a_restore() {
    let db = setup();
    let (repl, _) = new_repl();
    let (a, b, empty) = ("ses_gt_a", "ses_gt_b", "ses_gt_empty");
    for id in [a, b, empty] {
        insert_session(&db, id);
    }
    let run = |session: &'static str, id: &'static str, code: &'static str| {
        let cell = Run::new(&db, session).cell(id, code, runtime(Vec::new()));
        let repl = repl.clone();
        async move { result(&repl.run(cell).await) }
    };

    // An untouched one-shot cell still saves nothing.
    assert_eq!(run(empty, "e1", "return 1 + 1").await, ok(json!(2)));
    assert!(row(&db, empty).is_none());
    repl.forget(empty);
    assert!(repl.is_empty(&db, empty, "full:plain"));

    // A first cell that only writes globalThis (no declarations) is saved.
    assert_eq!(run(a, "a1", "const initial = Object.keys(globalThis); return initial").await, ok(json!([])));
    assert_eq!(run(b, "b1", "globalThis.x = 42; globalThis.fn = (n) => n * 2; return globalThis.x").await, ok(json!(42)));
    assert!(row(&db, b).is_some());

    // Each session has its own, and bare names reach its properties in later cells (2.6.4).
    assert_eq!(run(a, "a2", "[Object.keys(globalThis), typeof x]").await, ok(json!([[], "undefined"])));
    assert_eq!(
        run(b, "b2", "[globalThis.x, globalThis.fn(21), Object.keys(globalThis), typeof x, fn(x)]").await,
        ok(json!([42, 42, ["x", "fn"], "number", 84]))
    );

    // Evicted and restored from SQLite, it keeps its data and its closures.
    repl.forget(b);
    assert!(!repl.is_warm(b));
    assert!(!repl.is_empty(&db, b, "full:plain"));
    assert_eq!(run(b, "b3", "[globalThis.x, globalThis.fn(10), Object.keys(globalThis)]").await, ok(json!([42, 20, ["x", "fn"]])));

    // A big globalThis spills to the blob store once a cell leaves it idle, and loads back.
    let pad = format!("globalThis.pad = \"g\".repeat({BIG})");
    repl.run(Run::new(&db, b).cell("b_pad", &pad, runtime(Vec::new()))).await;
    repl.run(Run::new(&db, b).cell("b_idle", "1", runtime(Vec::new()))).await;
    assert!(!refs(&db, b).is_empty());
    repl.forget(b);
    assert_eq!(run(b, "b_fault", "[globalThis.x, globalThis.fn(5)]").await, ok(json!([42, 10])));
    for id in [a, b, empty] {
        repl.forget(id);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restores_a_trimmed_global_this_on_the_first_cell_of_a_cold_process_and_keeps_working_warm() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_gt_cold";
    insert_session(&db, sid);
    let at = Run::new(&db, sid);
    let first = format!("globalThis.n = 1; globalThis.pages = \"p\".repeat({BIG})");
    assert_eq!(result(&repl.run(at.cell("w1", &first, runtime(Vec::new()))).await)["ok"], json!(true));
    assert_eq!(result(&repl.run(at.cell("w2", "n += 1; [n, typeof missing]", runtime(Vec::new()))).await), ok(json!([2, "undefined"])));
    // A cell that leaves the big globalThis idle unloads it to a blob before the session is saved.
    assert_eq!(result(&repl.run(at.cell("w3", "1", runtime(Vec::new()))).await), ok(json!(1)));
    assert_eq!(refs(&db, sid).len(), 1);

    // A new process restores the session, and its first cell misses, reads and writes the unloaded globalThis.
    let (cold, _) = new_repl();
    let code = "[typeof missing, globalThis.n += 1, n, pages.length, Object.keys(globalThis)]";
    assert_eq!(result(&cold.run(at.cell("c1", code, runtime(Vec::new()))).await), ok(json!(["undefined", 3, 3, BIG, ["n", "pages"]])));
    cold.forget(sid);

    // The cold cell's write was saved: this process restores it.
    repl.forget(sid);
    assert_eq!(result(&repl.run(at.cell("w4", "[n, globalThis.n]", runtime(Vec::new()))).await), ok(json!([3, 3])));
    repl.forget(sid);
}

fn insert_row(db: &Database, sid: &str, raw: &[u8], build: &str) {
    db.with(|c| {
        c.execute(
            "INSERT INTO codemode_repl_session (session_id, visible_seq, root_blob, bytes, metadata, time_updated) VALUES (?, 1, ?, ?, ?, ?)",
            rusqlite::params![sid, zstd::bulk::compress(raw, 1).unwrap(), raw.len() as i64, oc_storage::codemode_repl::metadata_json("full:plain", build), NOW],
        )
    })
    .unwrap();
}

fn interpreter() -> oc_codemode::codemode::CodeMode {
    oc_codemode::codemode::CodeMode::new(Vec::new(), Arc::new(Tools { gate: None }), Vec::new(), ExecutionLimits::default()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restores_a_snapshot_saved_outside_the_repl_with_its_global_this() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_gt_legacy";
    insert_session(&db, sid);
    let outside = interpreter().session(Default::default());
    outside.eval("const prior = 9", Default::default()).await;
    insert_row(&db, sid, &outside.save(None).await.unwrap(), repl_mod::build_id());
    let outcome = repl
        .run(Run::new(&db, sid).cell("legacy_1", "globalThis.added = prior + 1; [prior, added, Object.keys(globalThis)]", runtime(Vec::new())))
        .await;
    assert_eq!(result(&outcome), ok(json!([9, 10, ["added"]])));
    repl.forget(sid);

    // A session 2.5.1's host seeded with `const globalThis = {}` (a plain one, without a global object of its own)
    // adopts that binding as its global object.
    let seeded = "ses_gt_seeded";
    insert_session(&db, seeded);
    let plain = interpreter().session(oc_codemode::session::SessionOptions { plain: true, ..Default::default() });
    plain.eval("const globalThis = {}", Default::default()).await;
    plain.eval("globalThis.kept = 1; const other = 2", Default::default()).await;
    insert_row(&db, seeded, &plain.save(None).await.unwrap(), repl_mod::build_id());
    let outcome = repl.run(Run::new(&db, seeded).cell("s1", "[kept, other, Object.keys(globalThis)]", runtime(Vec::new()))).await;
    assert_eq!(result(&outcome), ok(json!([1, 2, ["kept"]])));
    repl.forget(seeded);
}

// Beyond upstream's file: what the host adds around the engine.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_another_build_wrote_reads_as_empty_and_is_replaced() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_other_build";
    insert_session(&db, sid);
    // Upstream's row: a psychoscript snapshot ocd can't read, tagged with upstream's build.
    db.with(|c| {
        c.execute(
            "INSERT INTO codemode_repl_session (session_id, visible_seq, root_blob, bytes, metadata, time_updated) VALUES (?, 3, ?, 4, ?, ?)",
            rusqlite::params![sid, zstd::bulk::compress(b"\x00\x01\x02\x03", 1).unwrap(), oc_storage::codemode_repl::metadata_json("full:plain", "psychoscript 0.15.0"), NOW],
        )
    })
    .unwrap();
    assert!(repl.is_empty(&db, sid, "full:plain"));
    let outcome = repl.run(Run::new(&db, sid).cell("o1", "const kept = typeof prior; kept", runtime(Vec::new()))).await;
    assert_eq!(result(&outcome), ok(json!("undefined")));
    let (mode, build) = row(&db, sid).unwrap().mode_and_build();
    assert_eq!((mode.as_deref(), build.as_deref()), (Some("full:plain"), Some(repl_mod::build_id())));
    assert!(!repl.is_empty(&db, sid, "full:plain"));
    repl.forget(sid);
}

/// A blob that is undecodable, decodes to other bytes or is missing fails the cell that loads it, in words that
/// tell the model to store what it needs under a new name, and keeps the rest of the saved state (2.6.4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_the_saved_state_when_a_blob_is_bad() {
    let junk = zstd::bulk::compress(b"junk", 1).unwrap();
    let cases: [(&str, &str, Option<&[u8]>); 3] = [
        ("undecodable", "Unreadable REPL blob", Some(b"not zstd")),
        ("other_bytes", "Unreadable REPL blob", Some(&junk)),
        ("missing", "Missing REPL blob", None),
    ];
    for (name, error, data) in cases {
        let db = setup();
        let (repl, _) = new_repl();
        let sid = format!("ses_repl_bad_blob_{name}");
        insert_session(&db, &sid);
        let at = Run::new(&db, &sid);
        let seed = format!("const big = \"x\".repeat({BIG}); const keep = 99; keep");
        repl.run(at.cell("seed", &seed, runtime(Vec::new()))).await;
        repl.run(at.cell("idle", "keep", runtime(Vec::new()))).await;
        repl.forget(&sid);
        let hashes = refs(&db, &sid);
        assert_eq!(hashes.len(), 1, "{name}");
        let hash = &hashes[0];
        match data {
            None => db.with(|c| c.execute("DELETE FROM codemode_repl_blob WHERE hash = ?", [hash])).unwrap(),
            Some(data) => db.with(|c| c.execute("UPDATE codemode_repl_blob SET data = ? WHERE hash = ?", rusqlite::params![data, hash])).unwrap(),
        };
        let failed = result(&repl.run(at.cell("fault", "big.length", runtime(Vec::new()))).await);
        assert_eq!(failed["ok"], json!(false), "{name}");
        let message = failed["error"].as_str().unwrap();
        assert!(message.contains(&format!("{error} {hash}")), "{name}: {message}");
        assert!(message.contains("under a new name"), "{name}: {message}");
        assert_eq!(result(&repl.run(at.cell("after", "keep", runtime(Vec::new()))).await), ok(json!(99)), "{name}");
        assert!(row(&db, &sid).is_some(), "{name}");
        repl.forget(&sid);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_cells_share_the_interpreter_and_save_once_both_end() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_concurrent";
    insert_session(&db, sid);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let wait = tool("wait", json!({ "type": "object", "properties": {} }), json!({ "type": "string" }));
    let waiting = Runtime::new(vec![wait.clone()], ExecutionLimits::default(), Arc::new(Tools { gate: Some(gate.clone()) }), Vec::new());
    let slow = Run::new(&db, sid).cell("bg", "const slow = await tools.wait(); slow", waiting);
    let task = {
        let repl = repl.clone();
        tokio::spawn(async move { repl.run(slow).await })
    };
    while repl.active_runs(sid, None).is_empty() {
        tokio::task::yield_now().await;
    }
    repl.mark_background(sid, "bg");
    assert_eq!(repl.background_runs(sid), vec!["bg".to_string()]);
    let same = Runtime::new(vec![wait], ExecutionLimits::default(), Arc::new(Tools { gate: Some(gate.clone()) }), Vec::new());
    let fast = repl.run(Run::new(&db, sid).cell("fg", "const quick = 1; quick", same)).await;
    assert_eq!(result(&fast), ok(json!(1)));
    // Still running: nothing saved yet.
    assert!(row(&db, sid).is_none());
    assert_eq!(repl.active_runs(sid, Some("bg")), vec!["bg".to_string()]);
    gate.add_permits(1);
    assert_eq!(result(&task.await.unwrap()), ok(json!("done")));
    assert!(row(&db, sid).is_some());
    assert!(repl.background_runs(sid).is_empty());
    repl.forget(sid);
    let both = repl.run(Run::new(&db, sid).cell("after", "[slow, quick]", runtime(Vec::new()))).await;
    assert_eq!(result(&both), ok(json!(["done", 1])));
    repl.forget(sid);
}

// 2.5.1 (#69036, #69186, #69309): parse errors, read errors, failed saves, forks onto a session, warm-empty sessions
// and older rows.

/// Makes every REPL save fail (upstream's `setFailTx`): the row's write aborts, which rolls the save back.
fn fail_saves(db: &Database, on: bool) {
    db.with(|c| {
        if on {
            c.execute_batch(
                "CREATE TRIGGER fail_repl_insert BEFORE INSERT ON codemode_repl_session BEGIN SELECT RAISE(ABORT, 'SQLITE_BUSY'); END;
                 CREATE TRIGGER fail_repl_update BEFORE UPDATE ON codemode_repl_session BEGIN SELECT RAISE(ABORT, 'SQLITE_BUSY'); END;",
            )
        } else {
            c.execute_batch("DROP TRIGGER fail_repl_insert; DROP TRIGGER fail_repl_update;")
        }
    })
    .unwrap();
}

/// Makes reading a blob fail (upstream's `setFailSql` on the blob SELECT): the table is out of the way for a while.
fn fail_blob_reads(db: &Database, on: bool) {
    let sql = if on {
        "ALTER TABLE codemode_repl_blob RENAME TO codemode_repl_blob_away"
    } else {
        "ALTER TABLE codemode_repl_blob_away RENAME TO codemode_repl_blob"
    };
    db.with(|c| c.execute_batch(sql)).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skips_rewriting_the_saved_snapshot_on_a_parse_error_without_dropping_prior_state() {
    let db = setup();
    let (repl, _) = new_repl();
    let (sid, fresh) = ("ses_repl_parse_skip", "ses_repl_parse_fresh");
    insert_session(&db, sid);
    insert_session(&db, fresh);
    insert_message(&db, sid, "msg_parse_1", 1);
    insert_message(&db, sid, "msg_parse_2", 2);
    let kind = |outcome: &ExecResult| match outcome {
        ExecResult::Failure { error, .. } => error.kind.as_str(),
        ExecResult::Success { .. } => "ok",
    };

    let broken = repl.run(Run::new(&db, fresh).cell("f1", "const broken = (", runtime(Vec::new()))).await;
    assert_eq!(kind(&broken), "ParseError");
    assert!(row(&db, fresh).is_none());

    let mut first = Run::new(&db, sid);
    first.message = Some("msg_parse_1");
    assert_eq!(result(&repl.run(first.cell("r1", "let x = 1; x", runtime(Vec::new()))).await), ok(json!(1)));
    let before = row(&db, sid).unwrap();
    assert_eq!(before.visible_seq, 1);

    // A later clock would show in `time_updated` had the row been written again.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let mut second = Run::new(&db, sid);
    second.message = Some("msg_parse_2");
    let failed = repl.run(second.cell("r2", "x = 99; const broken = (", runtime(Vec::new()))).await;
    assert_eq!(kind(&failed), "ParseError");
    assert_eq!(row(&db, sid).unwrap(), before);

    repl.forget(sid);
    assert_eq!(result(&repl.run(first.cell("r3", "x", runtime(Vec::new()))).await), ok(json!(1)));
    repl.forget(sid);
    repl.forget(fresh);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn still_saves_what_a_cell_changed_before_a_runtime_syntax_error() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_repl_runtime_syntax";
    insert_session(&db, sid);
    insert_message(&db, sid, "msg_rt_syntax_1", 1);
    insert_message(&db, sid, "msg_rt_syntax_2", 2);
    let mut first = Run::new(&db, sid);
    first.message = Some("msg_rt_syntax_1");
    let mut second = Run::new(&db, sid);
    second.message = Some("msg_rt_syntax_2");
    assert_eq!(result(&repl.run(first.cell("r1", "let x = 1; x", runtime(Vec::new()))).await), ok(json!(1)));
    let failed = repl.run(second.cell("r2", "x = 2; JSON.parse(\"{\")", runtime(Vec::new()))).await;
    match &failed {
        ExecResult::Failure { error, .. } => assert_eq!(error.kind.as_str(), "ExecutionFailure"),
        other => panic!("{other:?}"),
    }
    assert_eq!(row(&db, sid).unwrap().visible_seq, 2);
    repl.forget(sid);
    assert_eq!(result(&repl.run(second.cell("r3", "x", runtime(Vec::new()))).await), ok(json!(2)));
    repl.forget(sid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_the_saved_state_when_reading_a_blob_fails() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_repl_transient_read";
    insert_session(&db, sid);
    let at = Run::new(&db, sid);
    let seed = format!("const big = \"x\".repeat({BIG}); const keep = 99; keep");
    repl.run(at.cell("seed", &seed, runtime(Vec::new()))).await;
    repl.run(at.cell("idle", "keep", runtime(Vec::new()))).await;
    assert_eq!(count(&db, "SELECT count(*) FROM codemode_repl_blob"), 1);
    repl.forget(sid);

    fail_blob_reads(&db, true);
    let failed = repl.run(at.cell("fault_fail", "big.length", runtime(Vec::new()))).await;
    fail_blob_reads(&db, false);
    assert_eq!(result(&failed)["ok"], json!(false));
    assert!(row(&db, sid).is_some());
    assert_eq!(count(&db, "SELECT count(*) FROM codemode_repl_blob"), 1);
    assert_eq!(refs(&db, sid).len(), 1);
    assert_eq!(result(&repl.run(at.cell("fault_ok", "[keep, big.length]", runtime(Vec::new()))).await), ok(json!([99, BIG])));
    repl.forget(sid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_its_changes_dirty_when_a_save_fails_and_saves_them_with_the_next_cell() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_repl_batch_limit";
    let count_of = 105;
    insert_session(&db, sid);
    for i in 1..=count_of {
        insert_message(&db, sid, &format!("msg_batch_{i}"), i);
    }
    repl.run(Run::new(&db, sid).cell("seed", "let n = 0; n", runtime(Vec::new()))).await;
    // Refs a crash left behind, which the next save prunes with their blobs.
    let stale = zstd::bulk::compress(b"x", 1).unwrap();
    db.with(|c| {
        for i in 0..count_of {
            c.execute("INSERT INTO codemode_repl_blob (hash, bytes, data) VALUES (?, 1, ?)", rusqlite::params![format!("stale_{i}"), stale])?;
            c.execute("INSERT INTO codemode_repl_blob_ref (session_id, hash) VALUES (?, ?)", rusqlite::params![sid, format!("stale_{i}")])?;
        }
        Ok(())
    })
    .unwrap();
    repl.forget(sid);

    fail_saves(&db, true);
    for i in 1..=count_of {
        let mut at = Run::new(&db, sid);
        let message = format!("msg_batch_{i}");
        at.message = Some(&message);
        assert_eq!(result(&repl.run(at.cell(&format!("b_{i}"), "++n", runtime(Vec::new()))).await), ok(json!(i)));
    }
    fail_saves(&db, false);
    assert_eq!(row(&db, sid).unwrap().visible_seq, 0);

    // A parse error marks nothing dirty: the commit after it saves only because the failed saves left the entry
    // dirty with its messages.
    repl.run(Run::new(&db, sid).cell("flush", "const broken = (", runtime(Vec::new()))).await;
    assert_eq!(row(&db, sid).unwrap().visible_seq, count_of);
    assert_eq!(count(&db, "SELECT count(*) FROM codemode_repl_blob"), 0);
    repl.forget(sid);
    assert_eq!(result(&repl.run(Run::new(&db, sid).cell("after", "n", runtime(Vec::new()))).await), ok(json!(count_of)));
    repl.forget(sid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_onto_a_session_drops_its_old_refs_and_a_warm_session_whose_cells_declared_nothing_is_not_empty() {
    let db = setup();
    let (repl, _) = new_repl();
    let (src, dst, empty) = ("ses_fork_a", "ses_fork_b", "ses_empty");
    for id in [src, dst, empty] {
        insert_session(&db, id);
    }
    repl.run(Run::new(&db, src).cell("s1", &format!("const s = \"a\".repeat({BIG})"), runtime(Vec::new()))).await;
    repl.run(Run::new(&db, src).cell("s2", "1", runtime(Vec::new()))).await;
    repl.run(Run::new(&db, dst).cell("d1", &format!("const d = \"b\".repeat({BIG})"), runtime(Vec::new()))).await;
    repl.run(Run::new(&db, dst).cell("d2", "1", runtime(Vec::new()))).await;
    assert_eq!(count(&db, "SELECT count(*) FROM codemode_repl_blob"), 2);
    db.immediate(|c| Ok(repl.fork(c, src, dst, Some(0))?)).unwrap();
    db.immediate(|c| Ok(repl.fork(c, src, src, Some(0))?)).unwrap();
    assert_eq!(count(&db, "SELECT count(*) FROM codemode_repl_blob"), 1);
    assert_eq!(refs(&db, dst), refs(&db, src));
    assert_eq!(result(&repl.run(Run::new(&db, dst).cell("d3", "[s.length, typeof d]", runtime(Vec::new()))).await), ok(json!([BIG, "undefined"])));
    assert_eq!(result(&repl.run(Run::new(&db, src).cell("s3", "s.length", runtime(Vec::new()))).await), ok(json!(BIG)));

    // A live interpreter ran every cell since it started, so a cell that declared nothing lost nothing (2.6.4; 2.5.1
    // read such a REPL as empty).
    repl.run(Run::new(&db, empty).cell("e1", "1 + 1", runtime(Vec::new()))).await;
    assert!(repl.is_warm(empty));
    assert!(!repl.is_empty(&db, empty, "full:plain"));
    for id in [src, dst, empty] {
        repl.forget(id);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_the_saved_refs_when_a_save_fails_and_adds_the_new_ones_on_the_retry() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_repl_publish_retry";
    insert_session(&db, sid);
    let at = Run::new(&db, sid);
    repl.run(at.cell("a", &format!("const a = \"a\".repeat({BIG})"), runtime(Vec::new()))).await;
    repl.run(at.cell("b", &format!("const b = \"b\".repeat({BIG})"), runtime(Vec::new()))).await;
    let saved = refs(&db, sid);
    assert_eq!(saved.len(), 1);
    // This cell leaves `b` idle too, but the save that would add its ref fails.
    fail_saves(&db, true);
    repl.run(at.cell("n", "const n = 1", runtime(Vec::new()))).await;
    fail_saves(&db, false);
    assert_eq!(refs(&db, sid), saved);
    repl.run(at.cell("retry", "n", runtime(Vec::new()))).await;
    let retried = refs(&db, sid);
    assert_eq!(retried.len(), 2);
    assert!(saved.iter().all(|hash| retried.contains(hash)));
    repl.forget(sid);
    assert_eq!(result(&repl.run(at.cell("after", "[a.length, b.length, n]", runtime(Vec::new()))).await), ok(json!([BIG, BIG, 1])));
    repl.forget(sid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn starts_empty_once_over_a_row_an_earlier_release_saved() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_repl_old_build";
    insert_session(&db, sid);
    db.with(|c| {
        c.execute(
            "INSERT INTO codemode_repl_session (session_id, visible_seq, root_blob, bytes, metadata, time_updated) VALUES (?, 1, ?, 2, ?, ?)",
            rusqlite::params![sid, zstd::bulk::compress(b"{}", 1).unwrap(), oc_storage::codemode_repl::metadata_json("full:plain", "0.15.0+0123456789abcdef"), NOW],
        )
    })
    .unwrap();
    assert!(repl.is_empty(&db, sid, "full:plain"));
    // The step before this cell already reported the old row, so a cell that declares nothing reports nothing more.
    assert_eq!(result(&repl.run(Run::new(&db, sid).cell("first", "1 + 1", runtime(Vec::new()))).await), ok(json!(2)));
    assert!(!repl.is_empty(&db, sid, "full:plain"));
    let fresh = repl.run(Run::new(&db, sid).cell("fresh", "const fresh = 1; typeof prior", runtime(Vec::new()))).await;
    assert_eq!(result(&fresh), ok(json!("undefined")));
    repl.forget(sid);
    assert!(!repl.is_empty(&db, sid, "full:plain"));

    // A current row looks restorable before the cell, so the fresh REPL that replaces it when the restore fails
    // reports it.
    let broken = "ses_repl_unrestorable";
    insert_session(&db, broken);
    insert_row(&db, broken, b"{}", repl_mod::build_id());
    assert!(!repl.is_empty(&db, broken, "full:plain"));
    assert_eq!(result(&repl.run(Run::new(&db, broken).cell("after", "1 + 1", runtime(Vec::new()))).await), ok(json!(2)));
    assert!(repl.is_empty(&db, broken, "full:plain"));
    repl.forget(broken);
}

// The saved refs are the store keys the snapshot names (2.5.1, #69309): a redeclared binding that was unloaded is
// loaded back first, so the closure still reading the old value keeps it after its blob goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redeclared_unloaded_binding_survives_its_pruned_blob() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_repl_redeclared";
    insert_session(&db, sid);
    let at = Run::new(&db, sid);
    repl.run(at.cell("r1", &format!("let r = \"o\".repeat({BIG}); const readR = () => r.length; 0"), runtime(Vec::new()))).await;
    repl.run(at.cell("r2", "1", runtime(Vec::new()))).await;
    assert_eq!(refs(&db, sid).len(), 1);
    assert_eq!(result(&repl.run(at.cell("r3", "let r = 2; readR()", runtime(Vec::new()))).await), ok(json!(BIG)));
    repl.forget(sid);
    assert_eq!(result(&repl.run(at.cell("r4", "[r, readR()]", runtime(Vec::new()))).await), ok(json!([2, BIG])));
    let keys = refs(&db, sid);
    let blobs: i64 = count(&db, "SELECT count(*) FROM codemode_repl_blob");
    assert_eq!(blobs as usize, keys.len());
    repl.forget(sid);
}

// 2.6.4 (#70216): compression runs off the async runtime, and a revert, fork or removal landing while saved state
// loads or a snapshot compresses wins.

use oc_core::codemode_repl::zstd_hold::{self, Op};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_a_committing_repl_warm_while_its_snapshot_is_compressing() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_repl_slow_compress";
    insert_session(&db, sid);
    repl.run(Run::new(&db, sid).cell("seed", "const x = 1; x", runtime(Vec::new()))).await;
    let mut held = zstd_hold::hold(sid, Op::Compress);
    let running = {
        let (repl, cell) = (repl.clone(), Run::new(&db, sid).cell("slow", "const y = 2; y", runtime(Vec::new())));
        tokio::spawn(async move { repl.run(cell).await })
    };
    held.entered().await;
    assert_eq!(repl.sweep_idle(Some(u64::MAX)), 0);
    assert!(repl.is_warm(sid));
    held.release();
    assert_eq!(result(&running.await.unwrap()), ok(json!(2)));
    repl.forget(sid);
    assert_eq!(result(&repl.run(Run::new(&db, sid).cell("cold", "[x, y]", runtime(Vec::new()))).await), ok(json!([1, 2])));
    repl.forget(sid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doesnt_recreate_a_repl_row_released_while_its_snapshot_was_compressing() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_repl_release_compress";
    insert_session(&db, sid);
    repl.run(Run::new(&db, sid).cell("seed", "const x = 1; x", runtime(Vec::new()))).await;
    let mut held = zstd_hold::hold(sid, Op::Compress);
    let running = {
        let (repl, cell) = (repl.clone(), Run::new(&db, sid).cell("slow", "const y = 2; y", runtime(Vec::new())));
        tokio::spawn(async move { repl.run(cell).await })
    };
    held.entered().await;
    db.immediate(|c| Ok(repl.release_from(c, sid, 0)?)).unwrap();
    held.release();
    assert_eq!(result(&running.await.unwrap()), ok(json!(2)));
    assert!(row(&db, sid).is_none());
    repl.forget(sid);
}

const RESET: &str = "was reset while its saved state was loading";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doesnt_revive_a_repl_released_while_its_saved_state_was_decompressing() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_repl_release_restore";
    insert_session(&db, sid);
    repl.run(Run::new(&db, sid).cell("seed", "const x = 1; x", runtime(Vec::new()))).await;
    repl.forget(sid);
    let mut held = zstd_hold::hold(sid, Op::Decompress);
    let running = {
        let (repl, cell) = (repl.clone(), Run::new(&db, sid).cell("cold", "x", runtime(Vec::new())));
        tokio::spawn(async move { repl.run(cell).await })
    };
    held.entered().await;
    db.immediate(|c| Ok(repl.release_from(c, sid, 0)?)).unwrap();
    held.release();
    let failed = result(&running.await.unwrap());
    assert!(failed["error"].as_str().is_some_and(|m| m.contains(RESET)), "{failed}");
    assert_eq!(result(&repl.run(Run::new(&db, sid).cell("after", "typeof x", runtime(Vec::new()))).await), ok(json!("undefined")));
    repl.forget(sid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doesnt_revive_a_repl_released_while_a_runtime_swap_was_unloading_it() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_repl_release_swap";
    insert_session(&db, sid);
    repl.run(Run::new(&db, sid).cell("seed", "const s = \"x\".repeat(4096); s.length", runtime(Vec::new()))).await;
    let mut held = zstd_hold::hold(sid, Op::Compress);
    let running = {
        // Another tool inventory: the state moves onto a new interpreter, unloading what it can first.
        let (repl, cell) = (repl.clone(), Run::new(&db, sid).cell("swap", "s.length", runtime(vec![ping()])));
        tokio::spawn(async move { repl.run(cell).await })
    };
    held.entered().await;
    db.immediate(|c| Ok(repl.release_from(c, sid, 0)?)).unwrap();
    held.release();
    let failed = result(&running.await.unwrap());
    assert!(failed["error"].as_str().is_some_and(|m| m.contains(RESET)), "{failed}");
    assert_eq!(result(&repl.run(Run::new(&db, sid).cell("after", "typeof s", runtime(Vec::new()))).await), ok(json!("undefined")));
    repl.forget(sid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_a_repl_row_that_replaced_an_unreadable_one_while_it_was_decompressing() {
    let db = setup();
    let (repl, _) = new_repl();
    let (sid, source) = ("ses_repl_replace_restore", "ses_repl_replace_source");
    insert_session(&db, sid);
    insert_session(&db, source);
    repl.run(Run::new(&db, sid).cell("seed", "const x = 1; x", runtime(Vec::new()))).await;
    repl.run(Run::new(&db, source).cell("seed", "const x = 2; x", runtime(Vec::new()))).await;
    repl.forget(sid);
    repl.forget(source);
    db.with(|c| c.execute("UPDATE codemode_repl_session SET root_blob = ? WHERE session_id = ?", rusqlite::params![b"not zstd".to_vec(), sid]))
        .unwrap();
    let mut held = zstd_hold::hold(sid, Op::Decompress);
    let running = {
        let (repl, cell) = (repl.clone(), Run::new(&db, sid).cell("cold", "x", runtime(Vec::new())));
        tokio::spawn(async move { repl.run(cell).await })
    };
    held.entered().await;
    db.immediate(|c| Ok(repl.fork(c, source, sid, Some(i64::MAX))?)).unwrap();
    held.release();
    let failed = result(&running.await.unwrap());
    assert!(failed["error"].as_str().is_some_and(|m| m.contains(RESET)), "{failed}");
    assert_eq!(result(&repl.run(Run::new(&db, sid).cell("after", "x", runtime(Vec::new()))).await), ok(json!(2)));
    repl.forget(sid);
}
