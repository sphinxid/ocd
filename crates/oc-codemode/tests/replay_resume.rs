//! Resume by replay (ocd's stand-in for 2.4.6's interpreter snapshots): a run records its draws and the order it took
//! host settlements in, and a replay of the same program with the host answering from its journal reaches the same
//! state, whatever order the journal's answers arrive in, then goes on live.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use oc_codemode::codemode::{CodeMode, ExecResult, ExecutionLimits};
use oc_codemode::host::{Host, Json, ToolCallError};
use oc_codemode::replay::{Recorder, Trace};
use oc_codemode::tool_runtime::{ToolDef, ToolEntry};
use oc_codemode::session::{CellOptions, SessionOptions};
use serde_json::json;

/// A host whose tools answer after a delay of their own (`slow` 120 ms, `fast` at once), journaling every outcome by
/// the order its call was made; replaying, it answers journaled calls from the journal at once.
#[derive(Default)]
struct Journal {
    calls: Mutex<Vec<(String, Option<Json>)>>,
    outcomes: Arc<Mutex<HashMap<usize, Option<Json>>>>,
    replay: Mutex<Option<HashMap<usize, Option<Json>>>>,
    live: Mutex<Vec<String>>,
}

impl Host for Journal {
    fn call(&self, path: &str, input: Option<Json>) -> BoxFuture<'static, Result<Option<Json>, ToolCallError>> {
        let index = {
            let mut calls = self.calls.lock().unwrap();
            calls.push((path.to_string(), input.clone()));
            calls.len() - 1
        };
        if let Some(answer) = self.replay.lock().unwrap().as_ref().and_then(|r| r.get(&index).cloned()) {
            self.outcomes.lock().unwrap().insert(index, answer.clone());
            return Box::pin(async move { Ok(answer) });
        }
        self.live.lock().unwrap().push(path.to_string());
        let delay = if path == "slow" { 120 } else { 5 };
        let value = Some(json!(format!("{path}#{index}")));
        let outcomes = self.outcomes.clone();
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            outcomes.lock().unwrap().insert(index, value.clone());
            Ok(value)
        })
    }
}

fn tools() -> Vec<ToolEntry> {
    ["slow", "fast", "after"].into_iter().map(|name| ToolEntry::Tool(ToolDef::new(name, name, json!({})).with_output(json!({})))).collect()
}

fn value(result: &ExecResult) -> Json {
    match result {
        ExecResult::Success { value, .. } => value.clone(),
        ExecResult::Failure { error, .. } => panic!("{error:?}"),
    }
}

// Which call wins the race decides which tool runs next, and the draws feed the result.
const PROGRAM: &str = r#"
const first = await Promise.race([tools.slow(), tools.fast()])
const next = first.startsWith("fast") ? await tools.after() : "none"
return [first, next, Date.now(), Math.random(), crypto.randomUUID().length]
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_takes_settlements_in_the_recorded_order() {
    let host = Arc::new(Journal::default());
    let recorder = Recorder::new();
    let runtime = CodeMode::new(tools(), host.clone(), Vec::new(), ExecutionLimits::default()).unwrap().with_recorder(recorder.clone());
    let first = value(&runtime.execute(PROGRAM).await);
    let trace = recorder.freeze();
    assert_eq!(first[0], json!("fast#1"));
    assert_eq!(trace.draws.len(), 3);
    assert_eq!(trace.order, vec![1, 2], "fast settled first, then after; slow never before the end");

    // Replayed with every answer at once, slow's (issued first) would win the race; the recorded order keeps fast's.
    let mut answers = host.outcomes.lock().unwrap().clone();
    answers.insert(0, Some(json!("slow#0")));
    let replay = Arc::new(Journal { replay: Mutex::new(Some(answers)), ..Default::default() });
    let recorder = Recorder::replaying(trace.clone());
    let runtime = CodeMode::new(tools(), replay.clone(), Vec::new(), ExecutionLimits::default()).unwrap().with_recorder(recorder.clone());
    let again = value(&runtime.execute(PROGRAM).await);
    assert_eq!(again, first);
    assert!(replay.live.lock().unwrap().is_empty(), "nothing ran live: {:?}", replay.live.lock().unwrap());
    assert!(recorder.diverged().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_goes_on_live_after_its_recording() {
    // The recording stops after the first call (a run saved while `after` was running): the replay answers `fast`
    // from the journal and runs the rest live.
    let trace = Trace { draws: Vec::new(), order: vec![0] };
    let answers = HashMap::from([(0, Some(json!("fast#0")))]);
    let host = Arc::new(Journal { replay: Mutex::new(Some(answers)), ..Default::default() });
    let recorder = Recorder::replaying(trace);
    let runtime = CodeMode::new(tools(), host.clone(), Vec::new(), ExecutionLimits::default()).unwrap().with_recorder(recorder.clone());
    let result = value(&runtime.execute("const a = await tools.fast()\nconst b = await tools.after()\nreturn [a, b]").await);
    assert_eq!(result, json!(["fast#0", "after#1"]));
    assert_eq!(*host.live.lock().unwrap(), vec!["after".to_string()]);
    assert_eq!(recorder.trace().order, vec![0, 1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replay_that_cannot_follow_its_recording_diverges() {
    // The recording took host work 3 first, which this program never starts.
    let trace = Trace { draws: Vec::new(), order: vec![3] };
    let host = Arc::new(Journal { replay: Mutex::new(Some(HashMap::new())), ..Default::default() });
    let recorder = Recorder::replaying(trace);
    let runtime = CodeMode::new(tools(), host, Vec::new(), ExecutionLimits::default()).unwrap().with_recorder(recorder.clone());
    match runtime.execute("return await tools.fast()").await {
        ExecResult::Failure { error, .. } => {
            assert!(error.message.contains("The resumed script went another way than before the restart"), "{}", error.message)
        }
        other => panic!("{other:?}"),
    }
    assert!(recorder.diverged().is_some());

    // A draw of another kind diverges too.
    let trace = Trace { draws: vec![oc_codemode::replay::Draw::Random { value: 0.5 }], order: Vec::new() };
    let recorder = Recorder::replaying(trace);
    let runtime = CodeMode::new(tools(), Arc::new(Journal::default()), Vec::new(), ExecutionLimits::default()).unwrap().with_recorder(recorder.clone());
    let _ = runtime.execute("return Date.now()").await;
    assert_eq!(recorder.diverged().as_deref(), Some("the program drew clock where its recording has random"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_cell_records_and_replays_on_its_own() {
    let host = Arc::new(Journal::default());
    let codemode = CodeMode::new(tools(), host.clone(), Vec::new(), ExecutionLimits::default()).unwrap();
    let session = codemode.session(SessionOptions::default());
    session.eval("let base = 40", CellOptions::default()).await;
    let recorder = Recorder::new();
    let cell = "const first = await Promise.race([tools.slow(), tools.fast()])\nreturn [first, base + 2, Math.random()]";
    let options = CellOptions { run_id: Some("cmr_a".into()), recorder: Some(recorder.clone()), ..Default::default() };
    let first = value(&session.eval(cell, options).await);
    let trace = recorder.freeze();
    assert_eq!(trace.order, vec![1]);
    assert_eq!(trace.draws.len(), 1);

    let mut answers = host.outcomes.lock().unwrap().clone();
    answers.insert(0, Some(json!("slow#0")));
    let replay = Arc::new(Journal { replay: Mutex::new(Some(answers)), ..Default::default() });
    let codemode = CodeMode::new(tools(), replay.clone(), Vec::new(), ExecutionLimits::default()).unwrap();
    let session = codemode.session(SessionOptions::default());
    session.eval("let base = 40", CellOptions::default()).await;
    let recorder = Recorder::replaying(trace);
    let options = CellOptions { run_id: Some("cmr_a".into()), recorder: Some(recorder.clone()), ..Default::default() };
    assert_eq!(value(&session.eval(cell, options).await), first);
    assert!(recorder.diverged().is_none());
}
