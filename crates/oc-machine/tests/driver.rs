//! The machine driver (2.4.6 `core/test/machine.test.ts`), with a scripted worker on a channel connection.

use std::sync::Arc;
use std::time::Duration;

use oc_machine::driver::{Connection, FileError, Inbound, LostReason, Machine, MachineError, Offline, Spawn, Status, UpdateError};
use oc_machine::frames::Outbox;
use oc_machine::link::Refusal;
use oc_machine::wire::Hello;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct Worker {
    to_home: mpsc::UnboundedSender<Value>,
    from_home: mpsc::UnboundedReceiver<Vec<u8>>,
    ended: CancellationToken,
    /// The home serving this connection, done once it stops.
    served: tokio::task::JoinHandle<()>,
}

impl Worker {
    async fn next(&mut self) -> Value {
        let bytes = tokio::time::timeout(Duration::from_secs(10), self.from_home.recv()).await.expect("a message").expect("open");
        serde_json::from_slice(&bytes).unwrap()
    }

    fn send(&self, message: Value) {
        self.to_home.send(message).unwrap();
    }

    /// Loses the connection.
    fn lose(&self) {
        self.ended.cancel();
    }

    /// Nothing more was sent to this worker.
    fn quiet(&mut self) -> bool {
        self.from_home.try_recv().is_err()
    }
}

fn hello(instance: &str, processes: Value, extra: Value) -> Value {
    let mut hello = json!({ "type": "hello", "protocol": 3, "os": "linux", "arch": "x64", "home": "/home/w", "instance": instance, "processes": processes });
    for (k, v) in extra.as_object().unwrap() {
        hello[k] = v.clone();
    }
    hello
}

fn connect(machine: &Arc<Machine>, hello: Value) -> Worker {
    let (to_home, inbound) = mpsc::unbounded_channel();
    let (out_tx, from_home) = mpsc::unbounded_channel();
    let ended = CancellationToken::new();
    let connection = Connection {
        hello: Hello::decode(&hello).expect("hello"),
        key: None,
        outbox: Outbox::channel(out_tx, ended.clone()),
        inbound: Inbound::Channel(inbound),
        describe: None,
    };
    let m = machine.clone();
    let served = tokio::spawn(async move { m.connect(connection).await });
    Worker { to_home, from_home, ended, served }
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(20)).await;
}

fn echo() -> Spawn {
    Spawn { argv: vec!["echo".into(), "hi".into()], cwd: "/".into(), ..Default::default() }
}

#[tokio::test]
async fn runs_a_command_and_reports_its_output_and_exit_code_then_releases_it() {
    let machine = Machine::new("gpu");
    let mut worker = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let spawn = tokio::spawn({
        let machine = machine.clone();
        async move { machine.spawn(echo()).await }
    });
    let start = worker.next().await;
    assert_eq!(start["type"], "start");
    assert_eq!(start["argv"], json!(["echo", "hi"]));
    let id = start["id"].as_str().unwrap().to_string();
    // The schema's key order, as the worker reads it.
    let keys: Vec<&String> = start.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["type", "id", "argv", "cwd", "env", "stdin"]);
    worker.send(json!({ "type": "started", "id": id, "pid": 42 }));
    let mut process = spawn.await.unwrap().unwrap();
    assert_eq!(process.pid, 42);
    worker.send(json!({ "type": "output", "id": id, "offset": 0, "stream": "stdout", "data": "aGkK" }));
    worker.send(json!({ "type": "exit", "id": id, "bytes": 3, "code": 0 }));
    assert_eq!(process.output().await.unwrap().unwrap().data, b"hi\n");
    assert_eq!(process.exit().await.unwrap().code, Some(0));
    assert_eq!(worker.next().await, json!({ "type": "release", "id": id }));
    assert!(!machine.busy());
}

#[tokio::test]
async fn resumes_output_after_a_lost_connection_with_no_gap_and_no_repeat() {
    let machine = Machine::new("gpu");
    let mut worker = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let spawn = tokio::spawn({
        let machine = machine.clone();
        async move { machine.spawn(echo()).await }
    });
    let id = worker.next().await["id"].as_str().unwrap().to_string();
    worker.send(json!({ "type": "started", "id": id, "pid": 1 }));
    let mut process = spawn.await.unwrap().unwrap();
    worker.send(json!({ "type": "output", "id": id, "offset": 0, "stream": "stdout", "data": "YWI=" }));
    assert_eq!(process.output().await.unwrap().unwrap().data, b"ab");
    worker.lose();
    settle().await;
    let mut worker = connect(&machine, hello("one", json!([{ "id": id, "pid": 1, "bytes": 4, "state": "running" }]), json!({})));
    assert_eq!(worker.next().await, json!({ "type": "attach", "id": id, "from": 2 }));
    // Overlapping replay: only the new bytes are delivered.
    worker.send(json!({ "type": "output", "id": id, "offset": 1, "stream": "stdout", "data": "YmNk" }));
    assert_eq!(process.output().await.unwrap().unwrap().data, b"cd");
    // An exit counting bytes that never arrived attaches again from the gap.
    worker.send(json!({ "type": "exit", "id": id, "bytes": 6, "code": 0 }));
    assert_eq!(worker.next().await, json!({ "type": "attach", "id": id, "from": 4 }));
    worker.send(json!({ "type": "output", "id": id, "offset": 4, "stream": "stderr", "data": "ZWY=" }));
    worker.send(json!({ "type": "exit", "id": id, "bytes": 6, "code": 3 }));
    let chunk = process.output().await.unwrap().unwrap();
    assert_eq!((chunk.stream, chunk.data), (oc_machine::wire::Stream::Stderr, b"ef".to_vec()));
    assert_eq!(process.exit().await.unwrap().code, Some(3));
}

#[tokio::test]
async fn fails_at_once_with_not_sent_when_there_is_no_connection() {
    let machine = Machine::new("gpu");
    let error = machine.spawn(echo()).await.err().unwrap();
    assert_eq!(error, MachineError::NotSent { machine: "gpu".into(), offline: Offline::Disconnected });
    assert_eq!(error.to_string(), "gpu is offline, command not sent");
    machine.refuse(Refusal::ProtocolMismatch { worker: 2, server: 3 });
    assert_eq!(
        machine.spawn(echo()).await.err().unwrap().to_string(),
        "gpu is offline, command not sent: worker speaks protocol 2, this server needs 3; update opencode-worker on that machine"
    );
}

#[tokio::test]
async fn fails_a_running_process_as_lost_when_the_worker_restarts_and_stops_unknown_ones() {
    let machine = Machine::new("gpu");
    let mut worker = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let spawn = tokio::spawn({
        let machine = machine.clone();
        async move { machine.spawn(echo()).await }
    });
    let id = worker.next().await["id"].as_str().unwrap().to_string();
    worker.send(json!({ "type": "started", "id": id, "pid": 1 }));
    let process = spawn.await.unwrap().unwrap();
    worker.lose();
    settle().await;
    let mut worker = connect(&machine, hello("two", json!([{ "id": "stray", "pid": 9, "bytes": 0, "state": "running" }]), json!({})));
    assert_eq!(worker.next().await, json!({ "type": "kill", "id": "stray", "signal": "SIGKILL" }));
    assert_eq!(worker.next().await, json!({ "type": "release", "id": "stray" }));
    let error = process.exit().await.unwrap_err();
    assert_eq!(error, MachineError::ProcessLost { machine: "gpu".into(), reason: LostReason::Restarted });
    assert_eq!(error.to_string(), "gpu's worker restarted, the process was lost");
}

#[tokio::test]
async fn fails_a_process_at_once_when_the_worker_refuses_to_attach_to_it() {
    let machine = Machine::new("gpu");
    let mut worker = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let spawn = tokio::spawn({
        let machine = machine.clone();
        async move { machine.spawn(echo()).await }
    });
    let id = worker.next().await["id"].as_str().unwrap().to_string();
    worker.send(json!({ "type": "started", "id": id, "pid": 1 }));
    let process = spawn.await.unwrap().unwrap();
    worker.lose();
    settle().await;
    let mut worker = connect(&machine, hello("one", json!([{ "id": id, "pid": 1, "bytes": 0, "state": "running" }]), json!({})));
    assert_eq!(worker.next().await["type"], "attach");
    worker.send(json!({ "type": "failed", "id": id, "request": "attach", "message": "output buffer overflowed" }));
    assert_eq!(worker.next().await, json!({ "type": "kill", "id": id, "signal": "SIGKILL" }));
    assert_eq!(worker.next().await, json!({ "type": "release", "id": id }));
    assert_eq!(process.exit().await.unwrap_err().to_string(), "gpu's worker refused to resume the process: output buffer overflowed");
}

#[tokio::test]
async fn kills_a_running_process_and_sends_a_lost_kill_again_on_the_next_connection() {
    let machine = Machine::new("gpu");
    let mut worker = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let spawn = tokio::spawn({
        let machine = machine.clone();
        async move { machine.spawn(echo()).await }
    });
    let id = worker.next().await["id"].as_str().unwrap().to_string();
    worker.send(json!({ "type": "started", "id": id, "pid": 1 }));
    let process = Arc::new(spawn.await.unwrap().unwrap());
    let killing = tokio::spawn({
        let process = process.clone();
        async move { process.kill(Some("SIGINT"), None).await }
    });
    assert_eq!(worker.next().await, json!({ "type": "kill", "id": id, "signal": "SIGINT" }));
    worker.lose();
    settle().await;
    let mut worker = connect(&machine, hello("one", json!([{ "id": id, "pid": 1, "bytes": 0, "state": "running" }]), json!({})));
    let mut seen = vec![worker.next().await, worker.next().await];
    seen.sort_by_key(|m| m["type"].as_str().unwrap().to_string());
    assert_eq!(seen, [json!({ "type": "attach", "id": id, "from": 0 }), json!({ "type": "kill", "id": id, "signal": "SIGINT" })]);
    worker.send(json!({ "type": "exit", "id": id, "bytes": 0, "code": null, "signal": "SIGINT" }));
    killing.await.unwrap();
    assert_eq!(process.exit().await.unwrap().signal.as_deref(), Some("SIGINT"));
}

// 2.5.1 (#69021): a refused kill means the worker has no running process by that ID; the exit it sent may have been
// lost, so the home attaches again from what it delivered and the exit arrives on the same connection.
#[tokio::test]
async fn attaches_again_when_a_kill_is_refused_for_a_process_whose_exit_was_lost() {
    let machine = Machine::new("gpu");
    let mut worker = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let spawn = tokio::spawn({
        let machine = machine.clone();
        async move { machine.spawn(echo()).await }
    });
    let id = worker.next().await["id"].as_str().unwrap().to_string();
    worker.send(json!({ "type": "started", "id": id, "pid": 1 }));
    let mut process = spawn.await.unwrap().unwrap();
    worker.send(json!({ "type": "output", "id": id, "offset": 0, "stream": "stdout", "data": "aGkK" }));
    assert_eq!(process.output().await.unwrap().unwrap().data, b"hi\n");
    // The process exits with 3 on the worker, and that exit never reaches the home.
    let process = Arc::new(process);
    let killing = tokio::spawn({
        let process = process.clone();
        async move { process.kill(None, None).await }
    });
    assert_eq!(worker.next().await["type"], "kill");
    worker.send(json!({ "type": "failed", "id": id, "request": "kill", "message": "unknown process" }));
    // The exit arrives on the same connection, without waiting for a reconnect.
    assert_eq!(worker.next().await, json!({ "type": "attach", "id": id, "from": 3 }));
    worker.send(json!({ "type": "exit", "id": id, "bytes": 3, "code": 3 }));
    assert_eq!(process.exit().await.unwrap().code, Some(3));
    tokio::time::timeout(Duration::from_secs(10), killing).await.expect("the kill finishes").unwrap();
    assert_eq!(worker.next().await, json!({ "type": "release", "id": id }));
    assert!(worker.quiet());
    assert_eq!(process.exit().await.unwrap().code, Some(3));
}

#[tokio::test]
async fn round_trips_the_file_operations_and_fails_a_waiting_call_when_the_link_is_lost() {
    let machine = Machine::new("gpu");
    let mut worker = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let read = tokio::spawn({
        let machine = machine.clone();
        async move { machine.read("/etc/hostname", Some((0, 4))).await }
    });
    let call = worker.next().await;
    assert_eq!(call, json!({ "type": "fs", "req": 1, "call": "read", "path": "/etc/hostname", "range": { "offset": 0, "length": 4 } }));
    worker.send(json!({ "type": "fs", "req": 1, "ok": true, "result": { "info": { "type": "file", "size": 4, "mtimeMs": 5 }, "bytes": "Z3B1Cg==" } }));
    let (info, bytes) = read.await.unwrap().unwrap();
    assert_eq!((info.size, bytes), (4, b"gpu\n".to_vec()));
    let list = tokio::spawn({
        let machine = machine.clone();
        async move { machine.list("/nope").await }
    });
    let call = worker.next().await;
    worker.send(json!({ "type": "fs", "req": call["req"], "ok": false, "error": { "kind": "not_found", "message": "ENOENT" } }));
    assert!(matches!(list.await.unwrap(), Err(oc_machine::driver::FileError::NotFound { .. })));
    let write = tokio::spawn({
        let machine = machine.clone();
        async move { machine.write("/a", b"x".to_vec()).await }
    });
    assert_eq!(worker.next().await, json!({ "type": "fs", "req": 3, "call": "write", "path": "/a", "bytes": "eA==" }));
    worker.lose();
    let error = write.await.unwrap().unwrap_err();
    assert!(error.is_transient());
    assert_eq!(error.to_string(), "Lost connection to gpu. The command may or may not have started.");
    // Offline: failed at once, transient.
    settle().await;
    assert!(machine.stat("/a").await.unwrap_err().is_transient());
}

#[tokio::test]
async fn output_file_needs_the_capability_and_no_start_is_sent_without_it() {
    let machine = Machine::new("gpu");
    let worker = connect(&machine, hello("one", json!([]), json!({ "version": "0.1.0" })));
    settle().await;
    let spawn = Spawn { output_file: Some("/tmp/out".into()), ..echo() };
    assert_eq!(
        machine.spawn(spawn.clone()).await.err().unwrap().to_string(),
        "gpu's worker does not support output-file; update opencode-worker on that machine"
    );
    worker.lose();
    settle().await;
    let mut worker = connect(&machine, hello("one", json!([]), json!({ "capabilities": ["output-file"] })));
    settle().await;
    let spawned = tokio::spawn({
        let machine = machine.clone();
        async move { machine.spawn(spawn).await }
    });
    let start = worker.next().await;
    assert_eq!(start["outputFile"], "/tmp/out");
    let id = start["id"].as_str().unwrap().to_string();
    worker.send(json!({ "type": "started", "id": id, "pid": 3 }));
    let process = spawned.await.unwrap().unwrap();
    worker.send(json!({ "type": "exit", "id": id, "bytes": 10, "code": 0, "lines": 2 }));
    let exit = process.exit().await.unwrap();
    assert_eq!((exit.bytes, exit.lines), (10, Some(2)));
}

#[tokio::test]
async fn writes_stdin_in_acknowledged_chunks_and_closes_it() {
    let machine = Machine::new("gpu");
    let mut worker = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let spawn = tokio::spawn({
        let machine = machine.clone();
        async move { machine.spawn(Spawn { stdin: true, ..echo() }).await }
    });
    let id = worker.next().await["id"].as_str().unwrap().to_string();
    worker.send(json!({ "type": "started", "id": id, "pid": 1 }));
    let process = Arc::new(spawn.await.unwrap().unwrap());
    let writing = tokio::spawn({
        let process = process.clone();
        async move {
            process.write_stdin(Some(&vec![b'a'; 64 * 1024 + 1])).await?;
            process.write_stdin(None).await
        }
    });
    for expected in [64 * 1024, 1] {
        let message = worker.next().await;
        use base64::Engine;
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(message["data"].as_str().unwrap()).unwrap().len(), expected);
        worker.send(json!({ "type": "stdin", "id": id, "req": message["req"], "ok": true }));
    }
    let close = worker.next().await;
    assert_eq!(close["data"], Value::Null);
    worker.send(json!({ "type": "stdin", "id": id, "req": close["req"], "ok": true }));
    writing.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn updates_send_the_version_and_mode_and_fail_as_upstream_words_it() {
    let machine = Machine::new("gpu");
    assert!(matches!(machine.update(None, None).await, Err(UpdateError::Machine(MachineError::NotSent { .. }))));
    assert_eq!(machine.update(Some("1.02.0"), None).await.unwrap_err().to_string(), "\"1.02.0\" is not a worker version. Use major.minor.patch, such as 0.2.0.");
    let worker = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    assert_eq!(
        machine.update(None, None).await.unwrap_err().to_string(),
        "gpu's worker did not update: worker predates remote updates; update opencode-worker on that machine manually once"
    );
    worker.lose();
    settle().await;
    let mut worker = connect(&machine, hello("one", json!([]), json!({ "version": "0.2.0" })));
    settle().await;
    // Already on the recommended version: nothing is sent.
    assert_eq!(machine.update(None, None).await.unwrap().state, "up-to-date");
    let updating = tokio::spawn({
        let machine = machine.clone();
        async move { machine.update(Some("0.3.0"), Some("force")).await }
    });
    let ask = worker.next().await;
    assert_eq!(ask, json!({ "type": "update", "req": 1, "version": "0.3.0", "mode": "force" }));
    assert!(machine.busy());
    worker.send(json!({ "type": "update", "req": 1, "ok": true, "state": "draining", "runningProcesses": 2 }));
    let result = updating.await.unwrap().unwrap();
    assert_eq!((result.version.as_str(), result.state.as_str(), result.running_processes), ("0.3.0", "draining", Some(2)));
    let refused = tokio::spawn({
        let machine = machine.clone();
        async move { machine.update(Some("0.3.0"), None).await }
    });
    let ask = worker.next().await;
    worker.send(json!({ "type": "update", "req": ask["req"], "ok": false, "reason": "busy" }));
    assert_eq!(refused.await.unwrap().unwrap_err().to_string(), "gpu's worker did not update: busy");
    let silent = tokio::spawn({
        let machine = machine.clone();
        async move { machine.update(Some("0.3.0"), None).await }
    });
    worker.next().await;
    assert_eq!(silent.await.unwrap().unwrap_err().to_string(), "gpu's worker did not answer the update within 30 seconds.");
}

#[tokio::test]
async fn takes_its_path_rules_and_shell_from_each_hello_and_keeps_them_while_offline() {
    let machine = Machine::new("win");
    assert!(!machine.rules().windows);
    assert_eq!(machine.rules().shell, "sh");
    assert_eq!(machine.case_insensitive(), None);
    let worker = connect(&machine, hello("one", json!([]), json!({ "os": "win32", "home": "C:\\Users\\kit", "shell": "pwsh" })));
    settle().await;
    worker.lose();
    settle().await;
    let rules = machine.rules();
    assert!(rules.windows && rules.case_insensitive);
    assert_eq!(rules.shell, "pwsh");
}

#[test]
fn matches_the_shared_v3_messages_byte_for_byte() {
    use oc_machine::wire::{FromWorker, to_worker};
    let fixture: Value = serde_json::from_str(include_str!("fixtures/machine-v3.json")).expect("fixture");
    let to: Vec<String> = fixture["to_worker"].as_array().unwrap().iter().map(|m| m.to_string()).collect();
    // The messages this home sends (peer requests need iroh and are never sent).
    assert_eq!(to_worker::start("p1", &["cat".into()], "/", &[], true, None).to_string(), to[0]);
    assert_eq!(to_worker::start("p2", &["true".into()], "/", &[], false, None).to_string(), to[1]);
    assert_eq!(to_worker::stdin("p1", 1, Some(b"hi")).to_string(), to[2]);
    assert_eq!(to_worker::stdin("p1", 2, None).to_string(), to[3]);
    assert_eq!(to_worker::attach("p1", 1).to_string(), to[4]);
    for message in fixture["from_worker"].as_array().unwrap() {
        if message["type"] == "hello" {
            assert!(Hello::decode(message).is_some());
        } else {
            assert!(FromWorker::decode(message).is_some(), "{message}");
        }
    }
    // A second hello is not a message the link accepts after the first.
    assert!(FromWorker::decode(&json!({ "type": "hello" })).is_none());
    assert_eq!(
        to_worker::hello_refused(2, 3).to_string(),
        r#"{"type":"hello-refused","reason":"protocol-mismatch","minProtocol":3,"maxProtocol":3,"recommendedVersion":"0.2.0"}"#
    );
    assert_eq!(to_worker::update(1, "0.2.0", "drain").to_string(), r#"{"type":"update","req":1,"version":"0.2.0","mode":"drain"}"#);
}

fn stat(machine: &Arc<Machine>, path: &str) -> tokio::task::JoinHandle<Result<oc_machine::wire::FileInfo, FileError>> {
    let machine = machine.clone();
    let path = path.to_string();
    tokio::spawn(async move { machine.stat(&path).await })
}

fn file(size: u64) -> Value {
    json!({ "type": "file", "size": size, "mtimeMs": 1 })
}

/// A started process on the worker's connection, with its id.
async fn started(machine: &Arc<Machine>, worker: &mut Worker, spawn: Spawn) -> (Arc<oc_machine::driver::Process>, String) {
    let spawning = tokio::spawn({
        let machine = machine.clone();
        async move { machine.spawn(spawn).await }
    });
    let start = worker.next().await;
    assert_eq!(start["type"], "start");
    let id = start["id"].as_str().unwrap().to_string();
    worker.send(json!({ "type": "started", "id": id, "pid": 100 }));
    (Arc::new(spawning.await.unwrap().unwrap()), id)
}

fn unknown(error: &FileError) -> bool {
    matches!(error, FileError::Failed { cause: Some(MachineError::Unknown { .. }), transient: true, .. })
}

#[tokio::test]
async fn serves_no_connection_that_arrives_after_the_machine_is_closed() {
    let machine = Machine::new("gpu");
    let worker = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    machine.close(MachineError::Other("gone".into()));
    let mut again = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    assert_eq!(machine.status(), Status::Offline(Offline::Disconnected));
    assert!(matches!(machine.connected(), Err(MachineError::NotSent { .. })));
    assert!(matches!(machine.stat("/work").await, Err(FileError::Failed { .. })));
    // Nothing the dropped connection could answer was asked of it.
    assert!(again.quiet());
    assert!(again.served.is_finished());
    drop(worker);
}

#[tokio::test]
async fn fails_a_call_whose_answer_carries_another_calls_result_and_keeps_serving() {
    let machine = Machine::new("gpu");
    let mut worker = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let first = stat(&machine, "/work");
    assert_eq!(worker.next().await, json!({ "type": "fs", "req": 1, "call": "stat", "path": "/work" }));
    worker.send(json!({ "type": "fs", "req": 1, "ok": true, "result": null }));
    let error = first.await.unwrap().unwrap_err();
    assert!(matches!(&error, FileError::Failed { transient: false, .. }));
    assert_eq!(error.to_string(), "Worker answered stat with an unexpected result");
    // One bad answer fails its own call, not the link.
    let next = stat(&machine, "/work");
    worker.next().await;
    worker.send(json!({ "type": "fs", "req": 2, "ok": true, "result": { "type": "directory", "size": 0, "mtimeMs": 0 } }));
    assert_eq!(next.await.unwrap().unwrap().kind, oc_machine::wire::FileType::Directory);
    // A write is answered with `null` and nothing else.
    let write = tokio::spawn({
        let machine = machine.clone();
        async move { machine.write("/work/a", b"x".to_vec()).await }
    });
    worker.next().await;
    worker.send(json!({ "type": "fs", "req": 3, "ok": true, "result": file(1) }));
    assert_eq!(write.await.unwrap().unwrap_err().to_string(), "Worker answered write with an unexpected result");
    let list = tokio::spawn({
        let machine = machine.clone();
        async move { machine.list("/work").await }
    });
    worker.next().await;
    worker.send(json!({ "type": "fs", "req": 4, "ok": true, "result": { "info": file(1), "bytes": "eA==" } }));
    assert_eq!(list.await.unwrap().unwrap_err().to_string(), "Worker answered list with an unexpected result");
}

#[tokio::test]
async fn reports_a_refusal_the_call_cannot_express_as_failed_and_the_ones_it_can_as_themselves() {
    let machine = Machine::new("gpu");
    let mut worker = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let write = tokio::spawn({
        let machine = machine.clone();
        async move { machine.write("/work/a", b"x".to_vec()).await }
    });
    let req = worker.next().await["req"].clone();
    worker.send(json!({ "type": "fs", "req": req, "ok": false, "error": { "kind": "not_found", "message": "gone" } }));
    let refused = write.await.unwrap().unwrap_err();
    assert!(matches!(&refused, FileError::Failed { transient: false, .. }));
    assert_eq!(refused.to_string(), "gone");

    let stated = stat(&machine, "/work");
    let req = worker.next().await["req"].clone();
    worker.send(json!({ "type": "fs", "req": req, "ok": false, "error": { "kind": "not_found", "message": "gone" } }));
    assert!(matches!(stated.await.unwrap(), Err(FileError::NotFound { .. })));

    let stated = stat(&machine, "/work");
    let req = worker.next().await["req"].clone();
    worker.send(json!({ "type": "fs", "req": req, "ok": false, "error": { "kind": "wrong_kind", "message": "a file", "actual": "file" } }));
    assert_eq!(stated.await.unwrap().unwrap_err().to_string(), "a file");

    let list = tokio::spawn({
        let machine = machine.clone();
        async move { machine.list("/work").await }
    });
    let req = worker.next().await["req"].clone();
    worker.send(json!({ "type": "fs", "req": req, "ok": false, "error": { "kind": "wrong_kind", "message": "a file", "actual": "file" } }));
    assert!(matches!(list.await.unwrap(), Err(FileError::WrongKind { actual: oc_machine::wire::FileType::File, .. })));

    let moved = tokio::spawn({
        let machine = machine.clone();
        async move { machine.rename("/a", "/b").await }
    });
    let req = worker.next().await["req"].clone();
    worker.send(json!({ "type": "fs", "req": req, "ok": false, "error": { "kind": "not_found", "message": "gone" } }));
    assert!(matches!(moved.await.unwrap(), Err(FileError::NotFound { .. })));
}

#[tokio::test]
async fn closes_remote_stdin_when_the_piped_input_fails_unless_told_not_to_end_it() {
    for end_on_done in [true, false] {
        let machine = Machine::new("gpu");
        let mut worker = connect(&machine, hello("one", json!([]), json!({})));
        settle().await;
        let (process, id) = started(&machine, &mut worker, Spawn { stdin: true, ..echo() }).await;
        let failing = futures::stream::iter(vec![Ok(b"head".to_vec()), Err("boom")]);
        let piping = tokio::spawn({
            let process = process.clone();
            async move { process.pipe_stdin(failing, end_on_done).await }
        });
        let head = worker.next().await;
        assert_eq!((head["type"].as_str(), head["data"].as_str()), (Some("stdin"), Some("aGVhZA==")));
        worker.send(json!({ "type": "stdin", "id": id, "req": head["req"], "ok": true }));
        if end_on_done {
            let close = worker.next().await;
            assert_eq!((close["type"].as_str(), &close["data"]), (Some("stdin"), &Value::Null));
            worker.send(json!({ "type": "stdin", "id": id, "req": close["req"], "ok": true }));
        }
        assert_eq!(piping.await.unwrap(), Err("boom".into()));
        settle().await;
        assert!(worker.quiet());
        worker.send(json!({ "type": "exit", "id": id, "bytes": 0, "code": 0 }));
        assert_eq!(process.exit().await.unwrap().code, Some(0));
    }
}

#[tokio::test]
async fn drains_replies_owed_on_a_link_the_same_instance_replaced_while_new_calls_go_to_the_new_one() {
    let machine = Machine::new("gpu");
    let mut first = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let old = stat(&machine, "/old");
    let old_req = first.next().await["req"].clone();
    // The same worker instance switches transport while /old is still in flight on `first`.
    let mut second = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    assert!(machine.busy());
    assert!(!old.is_finished());
    assert!(!first.served.is_finished());
    // New calls go to `second` at once.
    let new = stat(&machine, "/new");
    let call = second.next().await;
    assert_eq!(call["path"], "/new");
    second.send(json!({ "type": "fs", "req": call["req"], "ok": true, "result": file(7) }));
    assert_eq!(new.await.unwrap().unwrap().size, 7);
    // The reply for /old arrives on `first`: it settles, `first` ends, and `second` stays connected.
    first.send(json!({ "type": "fs", "req": old_req, "ok": true, "result": file(42) }));
    assert_eq!(old.await.unwrap().unwrap().size, 42);
    assert!(!machine.busy());
    first.served.await.unwrap();
    assert!(!second.served.is_finished());
    assert!(matches!(machine.status(), Status::Connected { .. }));
}

#[tokio::test]
async fn settles_a_call_owed_on_a_draining_link_from_a_reply_on_the_current_one() {
    let machine = Machine::new("gpu");
    let mut first = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let old = stat(&machine, "/old");
    let old_req = first.next().await["req"].clone();
    let second = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    second.send(json!({ "type": "fs", "req": old_req, "ok": true, "result": file(3) }));
    assert_eq!(old.await.unwrap().unwrap().size, 3);
    first.served.await.unwrap();
    assert!(!second.served.is_finished());
}

#[tokio::test]
async fn fails_a_call_owed_on_a_draining_link_once_that_link_is_lost() {
    let machine = Machine::new("gpu");
    let mut first = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let old = stat(&machine, "/old");
    first.next().await;
    let mut second = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let write = tokio::spawn({
        let machine = machine.clone();
        async move { machine.write("/work/on-new.txt", b"new".to_vec()).await }
    });
    let call = second.next().await;
    second.send(json!({ "type": "fs", "req": call["req"], "ok": true, "result": null }));
    write.await.unwrap().unwrap();
    assert!(!old.is_finished());
    first.lose();
    assert!(unknown(&old.await.unwrap().unwrap_err()));
    assert!(matches!(machine.status(), Status::Connected { .. }));
}

#[tokio::test(start_paused = true)]
async fn fails_unanswered_calls_on_a_draining_link_after_five_seconds_without_disconnecting_the_current_one() {
    let machine = Machine::new("gpu");
    let mut first = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let old = stat(&machine, "/stuck");
    first.next().await;
    let mut second = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    tokio::time::sleep(Duration::from_millis(4_900)).await;
    assert!(!old.is_finished());
    assert!(!first.served.is_finished());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(unknown(&old.await.unwrap().unwrap_err()));
    first.served.await.unwrap();
    assert!(!second.served.is_finished());
    assert!(matches!(machine.status(), Status::Connected { .. }));
    // `second` goes on serving calls after `first` timed out.
    let probe = stat(&machine, "/after");
    let call = second.next().await;
    second.send(json!({ "type": "fs", "req": call["req"], "ok": true, "result": file(1) }));
    assert_eq!(probe.await.unwrap().unwrap().size, 1);
}

#[tokio::test]
async fn fails_the_previous_links_calls_at_once_when_a_restarted_instance_connects() {
    let machine = Machine::new("gpu");
    let mut first = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let old = stat(&machine, "/old");
    first.next().await;
    let second = connect(&machine, hello("restarted", json!([]), json!({})));
    assert!(unknown(&old.await.unwrap().unwrap_err()));
    first.served.await.unwrap();
    settle().await;
    assert!(!second.served.is_finished());
    assert!(!machine.busy());
}

#[tokio::test]
async fn fails_a_process_the_same_instance_no_longer_lists_while_its_old_link_drains() {
    let machine = Machine::new("gpu");
    let mut first = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let (process, _) = started(&machine, &mut first, echo()).await;
    let old = stat(&machine, "/old");
    let old_req = first.next().await["req"].clone();
    // A same-instance reconnect that does not list the running process: it is lost while `first` drains.
    let _second = connect(&machine, hello("one", json!([]), json!({})));
    let error = process.exit().await.unwrap_err();
    assert_eq!(error, MachineError::ProcessLost { machine: "gpu".into(), reason: LostReason::Missing });
    assert!(machine.busy());
    first.send(json!({ "type": "fs", "req": old_req, "ok": true, "result": file(9) }));
    assert_eq!(old.await.unwrap().unwrap().size, 9);
    first.served.await.unwrap();
    assert!(!machine.busy());
}

#[tokio::test]
async fn sends_a_kill_again_on_the_new_connection_while_the_old_one_drains() {
    let machine = Machine::new("gpu");
    let mut first = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let (process, id) = started(&machine, &mut first, echo()).await;
    let _old = stat(&machine, "/old");
    first.next().await;
    let killing = tokio::spawn({
        let process = process.clone();
        async move { process.kill(Some("SIGINT"), None).await }
    });
    assert_eq!(first.next().await, json!({ "type": "kill", "id": id, "signal": "SIGINT" }));
    let mut second = connect(&machine, hello("one", json!([{ "id": id, "pid": 100, "bytes": 0, "state": "running" }]), json!({})));
    let mut seen = vec![second.next().await, second.next().await];
    seen.sort_by_key(|m| m["type"].as_str().unwrap().to_string());
    assert_eq!(seen, [json!({ "type": "attach", "id": id, "from": 0 }), json!({ "type": "kill", "id": id, "signal": "SIGINT" })]);
    assert!(!first.served.is_finished());
    second.send(json!({ "type": "exit", "id": id, "bytes": 0, "code": null, "signal": "SIGINT" }));
    killing.await.unwrap();
}

#[tokio::test]
async fn a_stdin_write_owed_on_a_draining_link_blocks_a_new_one() {
    let machine = Machine::new("gpu");
    let mut first = connect(&machine, hello("one", json!([]), json!({})));
    settle().await;
    let (process, id) = started(&machine, &mut first, Spawn { stdin: true, ..echo() }).await;
    let writing = tokio::spawn({
        let process = process.clone();
        async move { process.write_stdin(Some(b"a")).await }
    });
    let write = first.next().await;
    assert_eq!(write["type"], "stdin");
    let mut second = connect(&machine, hello("one", json!([{ "id": id, "pid": 100, "bytes": 0, "state": "running" }]), json!({})));
    assert_eq!(second.next().await["type"], "attach");
    assert_eq!(process.write_stdin(Some(b"b")).await, Err("stdin write already pending".into()));
    first.send(json!({ "type": "stdin", "id": id, "req": write["req"], "ok": true }));
    writing.await.unwrap().unwrap();
    first.served.await.unwrap();
    // Nothing owed any more: the next write goes out on `second`.
    let next = tokio::spawn({
        let process = process.clone();
        async move { process.write_stdin(Some(b"c")).await }
    });
    let write = second.next().await;
    assert_eq!(write["data"], "Yw==");
    second.send(json!({ "type": "stdin", "id": id, "req": write["req"], "ok": true }));
    next.await.unwrap().unwrap();
}
