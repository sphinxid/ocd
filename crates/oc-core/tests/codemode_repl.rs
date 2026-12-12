//! The Code Mode REPL host (`codemode_repl`), ported from upstream 2.4.6 `test/codemode/repl.test.ts`. Its suspend
//! and resume cases (a cell suspended across a handoff, multi-cell siblings dropped on resume, `globalThis` across a
//! suspend) belong to resume by replay: ocd refuses every suspend (see `oc_core::codemode_runs`).

use std::sync::Arc;

use futures::future::BoxFuture;
use oc_codemode::codemode::{ExecResult, ExecutionLimits};
use oc_codemode::host::{Host, Json, ToolCallError};
use oc_codemode::tool_runtime::{ToolDef, ToolEntry};
use oc_codemode::tool_schema::ToolSchema;
use oc_core::codemode_repl::{self as repl_mod, Cell, ManualClock, Repl, Runtime, UNLOAD_AFTER_CELLS, UNLOAD_IMMEDIATE_SIZE_HINT};
use oc_storage::Database;
use serde_json::{json, Value};

const NOW: i64 = 1_796_731_200_000;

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

    // Past UNLOAD_AFTER_CELLS, `old` and `fn` spill into codemode_repl_blob.
    for i in 2..=UNLOAD_AFTER_CELLS + 2 {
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
async fn spills_oversized_bindings_at_once_and_keeps_small_ones_until_unload_after_cells() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_repl_immediate_spill";
    insert_session(&db, sid);
    insert_message(&db, sid, "msg_spill_1", 1);
    let mut at = Run::new(&db, sid);
    at.message = Some("msg_spill_1");
    let size = UNLOAD_IMMEDIATE_SIZE_HINT as usize;
    let rt = || runtime(Vec::new());

    // The saved snapshot's bindings, read back without touching the store.
    let saved = |db: &Database| {
        let row = row(db, sid).expect("a saved row");
        let raw = zstd::stream::decode_all(&row.root_blob[..]).unwrap();
        let restored = oc_codemode::codemode::CodeMode::new(Vec::new(), Arc::new(Tools { gate: None }), Vec::new(), ExecutionLimits::default())
            .unwrap()
            .restore_session(&raw, Default::default())
            .unwrap();
        let bindings: std::collections::HashMap<String, oc_codemode::session::BindingInfo> =
            restored.bindings().into_iter().map(|b| (b.name.clone(), b)).collect();
        (row, bindings)
    };

    let c1 = repl
        .run(at.cell("r1", &format!("const big = \"a\" + \"x\".repeat({}) + \"z\"; const small = \"warm\"; big.length", size - 2), rt()))
        .await;
    assert_eq!(result(&c1), ok(json!(size)));
    let (row1, after1) = saved(&db);
    assert!(!after1["big"].loaded);
    assert!(after1["big"].store_key.is_some());
    assert!(after1["small"].loaded);
    assert!((row1.bytes as usize) < size);
    assert_eq!(count(&db, "SELECT count(*) FROM codemode_repl_blob"), 1);
    assert_eq!(refs(&db, sid), vec![after1["big"].store_key.clone().unwrap()]);

    // Cell 2 loads the spilled binding back with its exact value; spilling it again shares the blob.
    let c2 = repl.run(at.cell("r2", &format!("big === (\"a\" + \"x\".repeat({}) + \"z\")", size - 2), rt())).await;
    assert_eq!(result(&c2), ok(json!(true)));
    let (_, after2) = saved(&db);
    assert!(!after2["big"].loaded);
    assert_eq!(after2["big"].store_key, after1["big"].store_key);
    assert!(after2["small"].loaded);
    assert_eq!(count(&db, "SELECT count(*) FROM codemode_repl_blob"), 1);

    // The small binding stays loaded through cell UNLOAD_AFTER_CELLS, then spills on the next.
    for i in 3..=UNLOAD_AFTER_CELLS {
        let res = repl.run(at.cell(&format!("r{i}"), &format!("const v{i} = {i}; v{i}"), rt())).await;
        assert_eq!(result(&res), ok(json!(i)));
    }
    assert!(saved(&db).1["small"].loaded);
    let spill = UNLOAD_AFTER_CELLS + 1;
    let res = repl.run(at.cell(&format!("r{spill}"), &format!("const v{spill} = {spill}; v{spill}"), rt())).await;
    assert_eq!(result(&res), ok(json!(spill)));
    assert!(!saved(&db).1["small"].loaded);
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

    // Each session has its own, and it doesn't leak bare identifiers.
    assert_eq!(run(a, "a2", "Object.keys(globalThis)").await, ok(json!([])));
    assert_eq!(
        run(b, "b2", "[globalThis.x, globalThis.fn(21), Object.keys(globalThis), typeof x]").await,
        ok(json!([42, 42, ["x", "fn"], "undefined"]))
    );

    // Evicted and restored from SQLite, it keeps its data and its closures.
    repl.forget(b);
    assert!(!repl.is_warm(b));
    assert!(!repl.is_empty(&db, b, "full:plain"));
    assert_eq!(run(b, "b3", "[globalThis.x, globalThis.fn(10), Object.keys(globalThis)]").await, ok(json!([42, 20, ["x", "fn"]])));

    // Left untouched for UNLOAD_AFTER_CELLS cells it spills to a blob, and loads back.
    let cells: Vec<(String, String)> = (1..=UNLOAD_AFTER_CELLS + 1).map(|i| (format!("b_idle_{i}"), format!("const k{i} = {i}; k{i}"))).collect();
    for (i, (id, code)) in cells.iter().enumerate() {
        let outcome = repl.run(Run::new(&db, b).cell(id, code, runtime(Vec::new()))).await;
        assert_eq!(result(&outcome), ok(json!(i + 1)));
    }
    assert!(!refs(&db, b).is_empty());
    repl.forget(b);
    assert_eq!(run(b, "b_fault", "[globalThis.x, globalThis.fn(5)]").await, ok(json!([42, 10])));
    for id in [a, b, empty] {
        repl.forget(id);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seeds_global_this_when_restoring_a_snapshot_saved_without_it() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_gt_legacy";
    insert_session(&db, sid);
    let legacy = oc_codemode::codemode::CodeMode::new(Vec::new(), Arc::new(Tools { gate: None }), Vec::new(), ExecutionLimits::default())
        .unwrap()
        .session(Default::default());
    legacy.eval("const prior = 9", Default::default()).await;
    let raw = legacy.save(None).await.unwrap();
    let compressed = zstd::bulk::compress(&raw, 1).unwrap();
    db.with(|c| {
        c.execute(
            "INSERT INTO codemode_repl_session (session_id, visible_seq, root_blob, bytes, metadata, time_updated) VALUES (?, 1, ?, ?, ?, ?)",
            rusqlite::params![sid, compressed, raw.len() as i64, oc_storage::codemode_repl::metadata_json("full:plain", repl_mod::build_id()), NOW],
        )
    })
    .unwrap();
    let outcome = repl
        .run(Run::new(&db, sid).cell("legacy_1", "globalThis.added = prior + 1; [prior, globalThis.added, Object.keys(globalThis)]", runtime(Vec::new())))
        .await;
    assert_eq!(result(&outcome), ok(json!([9, 10, ["added"]])));
    repl.forget(sid);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_blob_resets_the_repl() {
    let db = setup();
    let (repl, _) = new_repl();
    let sid = "ses_missing_blob";
    insert_session(&db, sid);
    let size = UNLOAD_IMMEDIATE_SIZE_HINT as usize;
    let code = format!("const big = 'y'.repeat({size}); const small = 1; small");
    repl.run(Run::new(&db, sid).cell("m1", &code, runtime(Vec::new()))).await;
    assert_eq!(count(&db, "SELECT count(*) FROM codemode_repl_blob"), 1);
    db.with(|c| c.execute("DELETE FROM codemode_repl_blob", [])).unwrap();
    repl.forget(sid);
    let failed = repl.run(Run::new(&db, sid).cell("m2", "big.length", runtime(Vec::new()))).await;
    let hash = &refs(&db, sid);
    assert!(hash.is_empty(), "the saved state is dropped");
    let message = result(&failed)["error"].as_str().unwrap().to_string();
    assert!(message.starts_with("Missing REPL blob "), "{message}");
    assert!(row(&db, sid).is_none());
    // The next cell starts afresh.
    let next = repl.run(Run::new(&db, sid).cell("m3", "typeof small", runtime(Vec::new()))).await;
    assert_eq!(result(&next), ok(json!("undefined")));
    repl.forget(sid);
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
