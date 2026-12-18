//! A stand-in worker for tests (feature `worker`): upstream ships none, so the tests dial the link with this over
//! a loopback WebSocket or an in-memory carrier. It answers file calls from the local file system and runs processes
//! locally. Never part of a build.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::frames::{self, Carrier, Closed, Inbox, Outbox};
use crate::identity::Key;
use crate::link::{self, Fixed, Refused};

/// One end of an in-memory carrier pair, recording what it sent.
pub struct MemoryCarrier {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    pub sent: Mutex<Vec<Vec<u8>>>,
}

pub fn memory_pair() -> (Arc<MemoryCarrier>, Arc<MemoryCarrier>) {
    let (a_tx, a_rx) = mpsc::unbounded_channel();
    let (b_tx, b_rx) = mpsc::unbounded_channel();
    (
        Arc::new(MemoryCarrier { tx: a_tx, rx: tokio::sync::Mutex::new(b_rx), sent: Mutex::new(Vec::new()) }),
        Arc::new(MemoryCarrier { tx: b_tx, rx: tokio::sync::Mutex::new(a_rx), sent: Mutex::new(Vec::new()) }),
    )
}

#[async_trait]
impl Carrier for MemoryCarrier {
    async fn send(&self, message: Vec<u8>) {
        self.sent.lock().push(message.clone());
        let _ = self.tx.send(message);
    }

    async fn receive(&self) -> Result<Vec<u8>, Closed> {
        self.rx.lock().await.recv().await.ok_or(Closed)
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A WebSocket client as the carrier.
pub struct WsCarrier {
    sink: tokio::sync::Mutex<futures::stream::SplitSink<Ws, tokio_tungstenite::tungstenite::Message>>,
    stream: tokio::sync::Mutex<futures::stream::SplitStream<Ws>>,
}

impl WsCarrier {
    /// Opens `url` (`ws://127.0.0.1:<port>/api/experimental/machine/link`).
    pub async fn connect(url: &str) -> anyhow::Result<Arc<WsCarrier>> {
        let (ws, _) = tokio_tungstenite::connect_async(url).await?;
        let (sink, stream) = ws.split();
        Ok(Arc::new(WsCarrier { sink: tokio::sync::Mutex::new(sink), stream: tokio::sync::Mutex::new(stream) }))
    }

    pub async fn close(&self) {
        let _ = self.sink.lock().await.close().await;
    }
}

#[async_trait]
impl Carrier for WsCarrier {
    async fn send(&self, message: Vec<u8>) {
        let _ = self.sink.lock().await.send(tokio_tungstenite::tungstenite::Message::Binary(message.into())).await;
    }

    async fn receive(&self) -> Result<Vec<u8>, Closed> {
        let mut stream = self.stream.lock().await;
        loop {
            match stream.next().await {
                Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(data))) => return Ok(data.to_vec()),
                Some(Ok(tokio_tungstenite::tungstenite::Message::Ping(_) | tokio_tungstenite::tungstenite::Message::Pong(_))) => continue,
                _ => return Err(Closed),
            }
        }
    }
}

/// The worker's side of a link once welcomed: `send` for messages to the home, `next` for messages from it.
pub struct WorkerLink {
    pub machine: String,
    pub outbox: Outbox,
    pub inbox: Inbox,
}

impl WorkerLink {
    pub fn send(&self, message: &Value) {
        self.outbox.send(message.to_string().into_bytes());
    }

    pub async fn next(&mut self) -> Option<Value> {
        let bytes = self.inbox.next().await?;
        serde_json::from_slice(&bytes).ok()
    }
}

/// `Link.connect`: the handshake, then frames.
pub async fn connect(carrier: Arc<dyn Carrier>, home: &[u8; 32], key: &Key, secret: Option<&[u8; 32]>, fixed: &Fixed) -> Result<WorkerLink, Refused> {
    let dialed = link::dial(carrier.as_ref(), home, key, secret, fixed).await?;
    let opened = frames::open(carrier, dialed.send, dialed.receive);
    Ok(WorkerLink { machine: dialed.machine, outbox: opened.outbox, inbox: opened.inbox })
}

/// A hello for this host, protocol 3, with `version` and the `output-file` capability.
pub fn hello(home: &str, instance: &str) -> Value {
    json!({
        "type": "hello",
        "protocol": 3,
        "os": std::env::consts::OS.replace("windows", "win32").replace("macos", "darwin"),
        "arch": std::env::consts::ARCH,
        "home": home,
        "instance": instance,
        "processes": [],
        "version": "0.2.0",
        "capabilities": ["output-file"],
    })
}

/// How the stand-in answers an update.
#[derive(Clone, Default)]
pub enum UpdateAnswer {
    #[default]
    Downloading,
    Refuse(String),
    Silent,
}

#[derive(Default)]
struct Proc {
    output: Vec<u8>,
    exit: Option<Value>,
    stdin: Option<tokio::process::ChildStdin>,
    pid: u64,
    attached: bool,
}

/// Serves the home's messages with this host's files and processes until the link ends. Sends `hello` first.
pub async fn serve(link: WorkerLink, hello: Value, update: UpdateAnswer) {
    serve_recording(link, hello, update, Arc::default()).await
}

/// [`serve`], keeping every message the home sent in `received`, in order.
pub async fn serve_recording(mut link: WorkerLink, hello: Value, update: UpdateAnswer, received: Arc<Mutex<Vec<Value>>>) {
    link.send(&hello);
    let outbox = link.outbox.clone();
    let send = move |message: Value| outbox.send(message.to_string().into_bytes());
    let procs: Arc<Mutex<HashMap<String, Proc>>> = Arc::default();
    let children: Arc<Mutex<HashMap<String, u32>>> = Arc::default();
    while let Some(message) = link.next().await {
        received.lock().push(message.clone());
        let kind = message["type"].as_str().unwrap_or_default().to_string();
        match kind.as_str() {
            "fs" => send(fs(&message).await),
            "update" => match &update {
                UpdateAnswer::Downloading => send(json!({ "type": "update", "req": message["req"], "ok": true, "state": "downloading", "runningProcesses": 0 })),
                UpdateAnswer::Refuse(reason) => send(json!({ "type": "update", "req": message["req"], "ok": false, "reason": reason, "message": format!("refused: {reason}") })),
                UpdateAnswer::Silent => {}
            },
            "start" => start(&message, procs.clone(), children.clone(), send.clone()).await,
            "stdin" => {
                let id = message["id"].as_str().unwrap_or_default().to_string();
                let data = message["data"].as_str().map(|d| STANDARD.decode(d).unwrap_or_default());
                let stdin = procs.lock().get_mut(&id).and_then(|p| p.stdin.take());
                let result = match (stdin, data) {
                    (Some(mut stdin), Some(data)) => {
                        let ok = stdin.write_all(&data).await.is_ok();
                        if let Some(p) = procs.lock().get_mut(&id) {
                            p.stdin = Some(stdin);
                        }
                        ok
                    }
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                send(if result { json!({ "type": "stdin", "id": id, "req": message["req"], "ok": true }) } else { json!({ "type": "stdin", "id": id, "req": message["req"], "ok": false, "message": "stdin closed" }) });
            }
            "kill" => {
                let id = message["id"].as_str().unwrap_or_default();
                if let Some(pid) = children.lock().get(id) {
                    kill(*pid);
                }
            }
            "attach" => {
                let id = message["id"].as_str().unwrap_or_default().to_string();
                let from = message["from"].as_u64().unwrap_or(0) as usize;
                let mut procs = procs.lock();
                match procs.get_mut(&id) {
                    Some(p) => {
                        p.attached = true;
                        if from < p.output.len() {
                            send(json!({ "type": "output", "id": id, "offset": from, "stream": "stdout", "data": STANDARD.encode(&p.output[from..]) }));
                        }
                        if let Some(exit) = &p.exit {
                            send(exit.clone());
                        }
                    }
                    None => send(json!({ "type": "failed", "id": id, "request": "attach", "message": "no such process" })),
                }
            }
            "release" => {
                procs.lock().remove(message["id"].as_str().unwrap_or_default());
            }
            _ => {}
        }
    }
    for pid in children.lock().values() {
        kill(*pid);
    }
}

#[cfg(unix)]
fn kill(pid: u32) {
    let _ = std::process::Command::new("kill").arg("-9").arg(pid.to_string()).status();
}

#[cfg(not(unix))]
fn kill(pid: u32) {
    let _ = std::process::Command::new("taskkill").args(["/F", "/T", "/PID", &pid.to_string()]).status();
}

async fn start(
    message: &Value,
    procs: Arc<Mutex<HashMap<String, Proc>>>,
    children: Arc<Mutex<HashMap<String, u32>>>,
    send: impl Fn(Value) + Clone + Send + Sync + 'static,
) {
    let id = message["id"].as_str().unwrap_or_default().to_string();
    let argv: Vec<String> = message["argv"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    // The worker checks the working directory as it starts a command (upstream's fixture with `validateCwd`).
    let cwd = message["cwd"].as_str().unwrap_or(".");
    if !std::path::Path::new(cwd).is_dir() {
        return send(json!({ "type": "failed", "id": id, "request": "start", "message": format!("invalid cwd: {cwd}") }));
    }
    let mut command = tokio::process::Command::new(&argv[0]);
    command.args(&argv[1..]).current_dir(cwd);
    if let Some(env) = message["env"].as_object() {
        for (k, v) in env {
            command.env(k, v.as_str().unwrap_or_default());
        }
    }
    let to_file = message["outputFile"].as_str().map(String::from);
    command.stdin(if message["stdin"].as_bool() == Some(true) { std::process::Stdio::piped() } else { std::process::Stdio::null() });
    command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return send(json!({ "type": "failed", "id": id, "request": "start", "message": e.to_string() })),
    };
    let pid = child.id().unwrap_or(0);
    children.lock().insert(id.clone(), pid);
    procs.lock().insert(id.clone(), Proc { stdin: child.stdin.take(), pid: pid as u64, attached: true, ..Default::default() });
    send(json!({ "type": "started", "id": id, "pid": pid }));
    let mut stdout = child.stdout.take().expect("stdout");
    let mut stderr = child.stderr.take().expect("stderr");
    tokio::spawn(async move {
        let (tx, mut rx) = mpsc::unbounded_channel::<(&'static str, Vec<u8>)>();
        let tx2 = tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            while let Ok(n) = stdout.read(&mut buf).await {
                if n == 0 || tx.send(("stdout", buf[..n].to_vec())).is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            while let Ok(n) = stderr.read(&mut buf).await {
                if n == 0 || tx2.send(("stderr", buf[..n].to_vec())).is_err() {
                    break;
                }
            }
        });
        // As the worker's `spawnToFile`: the file's directory is made first.
        let mut file = match &to_file {
            Some(path) => {
                if let Some(parent) = std::path::Path::new(path).parent() {
                    let _ = tokio::fs::create_dir_all(parent).await;
                }
                tokio::fs::File::create(path).await.ok()
            }
            None => None,
        };
        let mut lines = 0u64;
        let mut total = 0u64;
        while let Some((stream, data)) = rx.recv().await {
            lines += data.iter().filter(|b| **b == b'\n').count() as u64;
            match file.as_mut() {
                Some(f) => {
                    let _ = f.write_all(&data).await;
                    total += data.len() as u64;
                }
                None => {
                    let mut procs = procs.lock();
                    let Some(p) = procs.get_mut(&id) else { continue };
                    let offset = p.output.len();
                    p.output.extend_from_slice(&data);
                    total = p.output.len() as u64;
                    send(json!({ "type": "output", "id": id, "offset": offset, "stream": stream, "data": STANDARD.encode(&data) }));
                }
            }
        }
        // As the real worker, the exit reports a file that holds every byte it counts: a tokio file's write is still
        // in flight when `write_all` returns, so it is flushed (and closed) first.
        if let Some(mut f) = file.take() {
            let _ = f.flush().await;
            let _ = f.sync_all().await;
        }
        let status = child.wait().await.ok();
        children.lock().remove(&id);
        let mut exit = json!({ "type": "exit", "id": id, "bytes": total });
        match status.and_then(|s| s.code()) {
            Some(code) => exit["code"] = json!(code),
            None => {
                exit["code"] = Value::Null;
                exit["signal"] = json!("SIGKILL");
            }
        }
        if to_file.is_some() {
            exit["lines"] = json!(lines);
        }
        if let Some(p) = procs.lock().get_mut(&id) {
            p.exit = Some(exit.clone());
            let _ = p.pid;
        }
        send(exit);
    });
}

fn info(meta: &std::fs::Metadata) -> Value {
    let kind = if meta.is_dir() {
        "directory"
    } else if meta.is_file() {
        "file"
    } else if meta.file_type().is_symlink() {
        "symlink"
    } else {
        "other"
    };
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as f64).unwrap_or(0.0);
    json!({ "type": kind, "size": meta.len(), "mtimeMs": mtime })
}

async fn fs(message: &Value) -> Value {
    let req = message["req"].clone();
    let path = message["path"].as_str().unwrap_or_default().to_string();
    let fail = |kind: &str, message: String| json!({ "type": "fs", "req": req, "ok": false, "error": { "kind": kind, "message": message } });
    let io = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::NotFound { fail("not_found", e.to_string()) } else { fail("failed", e.to_string()) }
    };
    let ok = |result: Value| json!({ "type": "fs", "req": req, "ok": true, "result": result });
    match message["call"].as_str().unwrap_or_default() {
        "stat" => match std::fs::symlink_metadata(&path) {
            Ok(meta) => ok(info(&meta)),
            Err(e) => io(e),
        },
        "list" => match std::fs::read_dir(&path) {
            Ok(entries) => {
                let items: Vec<Value> = entries
                    .flatten()
                    .map(|e| {
                        let meta = std::fs::symlink_metadata(e.path());
                        let kind = meta.map(|m| info(&m)["type"].clone()).unwrap_or(json!("other"));
                        json!({ "name": e.file_name().to_string_lossy(), "type": kind })
                    })
                    .collect();
                ok(json!(items))
            }
            Err(e) if std::path::Path::new(&path).is_file() => {
                let _ = e;
                json!({ "type": "fs", "req": req, "ok": false, "error": { "kind": "wrong_kind", "message": "not a directory", "actual": "file" } })
            }
            Err(e) => io(e),
        },
        "read" => {
            let meta = match std::fs::metadata(&path) {
                Ok(meta) => meta,
                Err(e) => return io(e),
            };
            if meta.is_dir() {
                return json!({ "type": "fs", "req": req, "ok": false, "error": { "kind": "wrong_kind", "message": "is a directory", "actual": "directory" } });
            }
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) => return io(e),
            };
            let bytes = match message.get("range") {
                Some(range) => {
                    let offset = (range["offset"].as_u64().unwrap_or(0) as usize).min(bytes.len());
                    let end = (offset + range["length"].as_u64().unwrap_or(0) as usize).min(bytes.len());
                    bytes[offset..end].to_vec()
                }
                None => bytes,
            };
            ok(json!({ "info": info(&meta), "bytes": STANDARD.encode(bytes) }))
        }
        "write" | "append" => {
            let bytes = STANDARD.decode(message["bytes"].as_str().unwrap_or_default()).unwrap_or_default();
            if let Some(parent) = std::path::Path::new(&path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let result = if message["call"] == "write" {
                std::fs::write(&path, bytes)
            } else {
                std::fs::OpenOptions::new().append(true).create(true).open(&path).and_then(|mut f| std::io::Write::write_all(&mut f, &bytes))
            };
            match result {
                Ok(()) => ok(Value::Null),
                Err(e) => fail("failed", e.to_string()),
            }
        }
        "remove" => {
            let p = std::path::Path::new(&path);
            let result = if p.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
            match result {
                Ok(()) => ok(Value::Null),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => ok(Value::Null),
                Err(e) => fail("failed", e.to_string()),
            }
        }
        "mkdir" => match std::fs::create_dir_all(&path) {
            Ok(()) => ok(Value::Null),
            Err(e) => fail("failed", e.to_string()),
        },
        "move" => match std::fs::rename(message["from"].as_str().unwrap_or_default(), message["to"].as_str().unwrap_or_default()) {
            Ok(()) => ok(Value::Null),
            Err(e) => io(e),
        },
        _ => fail("failed", "unknown call".into()),
    }
}
