//! One machine reached through a worker that dials in (2.4.5 `machine/driver.ts`): its file calls, processes and
//! updates, sent on whichever connection is current. Each change to its state, with the messages it sends, is one step
//! under one lock, so a command is never reported unsent after it was sent.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::frames::{self, Outbox};
use crate::link::{self, Refusal};
use crate::wire::{self, DirEntry, Exit, FileCall, FileInfo, FileType, FromWorker, FsError, FsResult, Hello, UpdateReply, to_worker};

/// How long a start whose connection was lost waits for the worker to come back before it is reported unknown.
pub const START_GRACE: Duration = Duration::from_secs(15);
/// How long a link replaced by the same worker instance keeps draining the replies still owed on it (2.4.6).
pub const DRAIN_GRACE: Duration = Duration::from_secs(5);
/// How long an update waits for the worker's first answer.
pub const UPDATE_DEADLINE: Duration = Duration::from_secs(30);
/// The worker refuses a stdin write larger than 64 KiB.
pub const MAX_STDIN_CHUNK: usize = 64 * 1024;
/// How long a process released with its scope gets after its signal before it is killed (`RELEASE_FORCE_KILL_AFTER`).
pub const RELEASE_FORCE_KILL_AFTER: Duration = Duration::from_secs(3);

/// Why a machine has no connection to send on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Offline {
    Disconnected,
    Refused(Refusal),
}

/// Why the worker can no longer give a process back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LostReason {
    Restarted,
    Missing,
    Refused(String),
}

/// What waits on a machine can fail with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MachineError {
    /// `Machine.NotSent`.
    #[error("{}", not_sent_message(.machine, .offline))]
    NotSent { machine: String, offline: Offline },
    /// `Machine.Unknown`.
    #[error("Lost connection to {machine}. The command may or may not have started.")]
    Unknown { machine: String },
    /// `Machine.ProcessLost`.
    #[error("{}", lost_message(.machine, .reason))]
    ProcessLost { machine: String, reason: LostReason },
    /// `Machines.NotFound`: the machine was removed.
    #[error("No machine named {}.", serde_json::to_string(.machine).unwrap_or_default())]
    NotFound { machine: String },
    /// A start the worker refused, or one this home would not send.
    #[error("{0}")]
    Other(String),
}

fn not_sent_message(machine: &str, offline: &Offline) -> String {
    let message = format!("{machine} is offline, command not sent");
    match offline {
        Offline::Refused(reason) => format!("{message}: {}", reason.describe()),
        Offline::Disconnected => message,
    }
}

fn lost_message(machine: &str, reason: &LostReason) -> String {
    match reason {
        LostReason::Restarted => format!("{machine}'s worker restarted, the process was lost"),
        LostReason::Missing => format!("{machine}'s worker no longer has the process"),
        LostReason::Refused(detail) => format!("{machine}'s worker refused to resume the process: {detail}"),
    }
}

/// A file call's failure (`Environment.NotFound | WrongKind | Failed`).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum FileError {
    #[error("not found: {path}")]
    NotFound { path: String },
    #[error("wrong kind: {path} is a {}", .actual.as_str())]
    WrongKind { path: String, actual: FileType },
    /// `transient`: the link dropped, rather than the path failing. `cause` is `Some` for a machine-level cause.
    #[error("{message}")]
    Failed { path: String, message: String, cause: Option<MachineError>, transient: bool },
}

impl FileError {
    pub fn is_transient(&self) -> bool {
        matches!(self, FileError::Failed { transient: true, .. })
    }

    fn failed(path: &str, cause: MachineError, transient: bool) -> Self {
        FileError::Failed { path: path.to_string(), message: cause.to_string(), cause: Some(cause), transient }
    }
}

/// `Machine.UpdateFailed` and friends.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpdateError {
    #[error("{} is not a worker version. Use major.minor.patch, such as {}.", serde_json::to_string(.0).unwrap_or_default(), wire::WORKER_VERSION)]
    InvalidVersion(String),
    #[error("{machine}'s worker did not update: {}", .detail.as_deref().unwrap_or(.reason))]
    Failed { machine: String, reason: String, detail: Option<String> },
    #[error("{machine}'s worker did not answer the update within 30 seconds.")]
    Timeout { machine: String },
    #[error("{0}")]
    Machine(MachineError),
}

/// What a worker answered an update with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateResult {
    pub version: String,
    pub state: String,
    pub running_processes: Option<u64>,
    pub active_forwards: Option<u64>,
}

/// The path rules, shell and default case-sensitivity of a machine: Node names Windows `win32`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    pub windows: bool,
    pub shell: String,
    pub case_insensitive: bool,
}

pub fn rules(os: Option<&str>, shell: Option<&str>) -> Rules {
    Rules {
        windows: os == Some("win32"),
        shell: shell.unwrap_or("sh").to_string(),
        case_insensitive: matches!(os, Some("darwin" | "win32")),
    }
}

/// A machine's connection now.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Status {
    Offline(Offline),
    Connected { hello: Hello, connection: Option<Value> },
}

/// Where a connection's messages come from: a served link, or a channel in tests.
pub enum Inbound {
    Link(frames::Inbox),
    Channel(mpsc::UnboundedReceiver<Value>),
}

impl Inbound {
    /// The next valid message, or `None` once the connection is lost; an invalid one ends it.
    async fn next(&mut self) -> Option<FromWorker> {
        match self {
            Inbound::Link(inbox) => {
                let bytes = inbox.next().await?;
                let decoded = std::str::from_utf8(&bytes)
                    .map_err(|e| e.to_string())
                    .and_then(|t| serde_json::from_str::<Value>(t).map_err(|e| e.to_string()))
                    .and_then(|v| FromWorker::decode(&v).ok_or_else(|| "not a message from the worker".to_string()));
                match decoded {
                    Ok(message) => Some(message),
                    Err(error) => {
                        let error: String = error.chars().take(512).collect();
                        tracing::warn!(bytes = bytes.len(), error = %error, "Link frame decode failed");
                        inbox.end();
                        None
                    }
                }
            }
            Inbound::Channel(receiver) => FromWorker::decode(&receiver.recv().await?),
        }
    }
}

/// One connection from the worker, as the endpoint that accepted it hands it over.
pub struct Connection {
    pub hello: Hello,
    /// The worker key the link's handshake proved, base64url: the home refuses the connection once its machine wears
    /// another key.
    pub key: Option<String>,
    pub outbox: Outbox,
    pub inbound: Inbound,
    pub describe: Option<Value>,
}

impl Connection {
    pub fn from_served(served: crate::link::Served) -> (String, Connection) {
        let connection = Connection { hello: served.hello, key: served.key, outbox: served.outbox, inbound: Inbound::Link(served.inbox), describe: served.describe };
        (served.machine, connection)
    }
}

/// A one-shot value many can wait on.
pub struct Deferred<T> {
    value: Mutex<Option<T>>,
    notify: Notify,
}

impl<T: Clone> Deferred<T> {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { value: Mutex::new(None), notify: Notify::new() })
    }

    /// Settles it once: later calls change nothing.
    pub fn done(&self, value: T) -> bool {
        let mut slot = self.value.lock();
        if slot.is_some() {
            return false;
        }
        *slot = Some(value);
        drop(slot);
        self.notify.notify_waiters();
        true
    }

    pub fn is_done(&self) -> bool {
        self.value.lock().is_some()
    }

    pub fn get(&self) -> Option<T> {
        self.value.lock().clone()
    }

    pub async fn wait(&self) -> T {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(value) = self.value.lock().clone() {
                return value;
            }
            notified.await;
        }
    }
}

type Reply = FromWorker;

struct Pending {
    stdin_process: Option<String>,
    kind: &'static str,
    reply: oneshot::Sender<Result<Reply, MachineError>>,
}

struct LinkState {
    generation: u64,
    hello: Hello,
    outbox: Outbox,
    describe: Option<Value>,
    lost: CancellationToken,
    /// Cancelled once this link is no longer current: drained after a same-instance reconnect, or lost.
    detached: CancellationToken,
    pending: HashMap<u64, Pending>,
    links: HashSet<String>,
}

impl LinkState {
    fn send(&self, message: Value) {
        link::send_to_worker(&self.outbox, &message);
    }

    /// Whether `message` is the reply the pending request `req` waits for.
    fn awaits(&self, req: u64, message: &FromWorker) -> bool {
        let Some(pending) = self.pending.get(&req) else { return false };
        match message {
            FromWorker::Stdin { id, .. } => pending.kind == "stdin" && pending.stdin_process.as_ref() == Some(id),
            FromWorker::Fs { .. } => pending.kind == "fs",
            FromWorker::Peer { .. } => pending.kind == "peer",
            FromWorker::Update(_) => pending.kind == "update",
            _ => false,
        }
    }
}

/// Whether a worker's answer fits the call it answers, rather than another call's result decoded into it.
fn fits(call: &str, result: &FsResult) -> bool {
    match call {
        "stat" => matches!(result, FsResult::Info(_)),
        "list" => matches!(result, FsResult::List(_)),
        "read" => matches!(result, FsResult::Read(..)),
        _ => matches!(result, FsResult::None),
    }
}

/// Forgets a request whose waiter went away; a draining link owed nothing more is done.
struct Forget<'a> {
    machine: &'a Machine,
    req: u64,
}

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        let mut guard = self.machine.state.lock();
        let state = &mut *guard;
        let owed = state.link.iter_mut().chain(state.draining.iter_mut()).find_map(|l| l.pending.remove(&self.req).map(|_| l.generation));
        if let Some(generation) = owed {
            self.machine.settle_drained(state, generation);
        }
    }
}

/// Output from a process, in order: each chunk with the stream it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub stream: wire::Stream,
    pub data: Vec<u8>,
}

struct Proc {
    started: Arc<Deferred<Result<u64, MachineError>>>,
    exited: Arc<Deferred<Result<Exit, MachineError>>>,
    output: Option<mpsc::UnboundedSender<Result<Chunk, MachineError>>>,
    /// Bytes of output passed on so far, which is where an attach resumes.
    delivered: u64,
}

struct State {
    link: Option<LinkState>,
    /// Links replaced by a connection from the same worker instance, still owed replies, for up to `DRAIN_GRACE`.
    draining: Vec<LinkState>,
    offline: Offline,
    processes: HashMap<String, Proc>,
    /// The worker behind the newest connection. Every tracked process was started on it.
    instance: Option<String>,
    /// The newest hello, kept while the machine is offline.
    reported: Option<Hello>,
    req: u64,
    generation: u64,
    closed: bool,
}

/// A machine and its environment, the same handle for its whole life.
pub struct Machine {
    pub id: String,
    state: Mutex<State>,
    /// Woken on each new connection.
    next: Notify,
}

/// What a start needs: argv, cwd and env, run under the worker's own environment.
#[derive(Debug, Clone, Default)]
pub struct Spawn {
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub stdin: bool,
    pub kill_signal: Option<&'static str>,
    pub output_file: Option<String>,
}

/// A started process on a machine. Dropping it before its exit stops it, as a local process's scope does.
pub struct Process {
    machine: Arc<Machine>,
    pub id: String,
    pub pid: u64,
    output: Option<mpsc::UnboundedReceiver<Result<Chunk, MachineError>>>,
    exited: Arc<Deferred<Result<Exit, MachineError>>>,
    kill_signal: &'static str,
}

impl Machine {
    pub fn new(id: impl Into<String>) -> Arc<Machine> {
        Arc::new(Machine {
            id: id.into(),
            state: Mutex::new(State {
                link: None,
                draining: Vec::new(),
                offline: Offline::Disconnected,
                processes: HashMap::new(),
                instance: None,
                reported: None,
                req: 0,
                generation: 0,
                closed: false,
            }),
            next: Notify::new(),
        })
    }

    fn not_sent(&self, state: &State) -> MachineError {
        let offline = if state.link.is_some() { Offline::Disconnected } else { state.offline.clone() };
        MachineError::NotSent { machine: self.id.clone(), offline }
    }

    fn unknown(&self) -> MachineError {
        MachineError::Unknown { machine: self.id.clone() }
    }

    /// Loses the connection of `generation`, current or draining, failing what it still owed. Idempotent, so a
    /// replaced or draining connection ending later changes nothing on the current one.
    fn lose(&self, state: &mut State, generation: u64) {
        let link = if state.link.as_ref().is_some_and(|l| l.generation == generation) {
            state.offline = Offline::Disconnected;
            state.link.take()
        } else {
            state.draining.iter().position(|l| l.generation == generation).map(|i| state.draining.remove(i))
        };
        let Some(mut link) = link else { return };
        link.lost.cancel();
        link.detached.cancel();
        for (_, pending) in link.pending.drain() {
            let _ = pending.reply.send(Err(self.unknown()));
        }
    }

    /// Loses every link: the current one and those draining.
    fn lose_all(&self, state: &mut State) {
        let generations: Vec<u64> = state.link.iter().chain(state.draining.iter()).map(|l| l.generation).collect();
        for generation in generations {
            self.lose(state, generation);
        }
    }

    /// A draining link whose last reply landed is done.
    fn settle_drained(&self, state: &mut State, generation: u64) {
        if state.draining.iter().any(|l| l.generation == generation && l.pending.is_empty()) {
            self.lose(state, generation);
        }
    }

    /// Hands `message` to the request `req` waits on: on the link it came on, or, from the current link, on one still
    /// draining (request numbers are unique per machine). Gives the message back when nothing waits for it.
    fn deliver(&self, state: &mut State, generation: u64, active: bool, req: u64, message: FromWorker) -> Option<FromWorker> {
        let own = state.link.iter().chain(state.draining.iter()).find(|l| l.generation == generation);
        let target = match own {
            Some(link) if link.awaits(req, &message) => Some(generation),
            _ if active => state.draining.iter().find(|l| l.awaits(req, &message)).map(|l| l.generation),
            _ => None,
        };
        let Some(target) = target else { return Some(message) };
        let link = state.link.iter_mut().chain(state.draining.iter_mut()).find(|l| l.generation == target).expect("found");
        let pending = link.pending.remove(&req).expect("awaited");
        let _ = pending.reply.send(Ok(message));
        self.settle_drained(state, target);
        None
    }

    fn gone(proc: Proc, error: MachineError) {
        proc.started.done(Err(error.clone()));
        proc.exited.done(Err(error.clone()));
        if let Some(output) = proc.output {
            let _ = output.send(Err(error));
        }
    }

    /// Loses the current connection and any draining ones, and fails every process still tracked with `error`, so
    /// nothing waits on a worker that will not serve the machine again. The next connection serves it as usual.
    pub fn disconnect(&self, error: MachineError) {
        let mut state = self.state.lock();
        self.disconnect_locked(&mut state, error);
    }

    fn disconnect_locked(&self, state: &mut State, error: MachineError) {
        self.lose_all(state);
        for (_, proc) in state.processes.drain() {
            Self::gone(proc, error.clone());
        }
    }

    /// Ends the machine for good: `disconnect`, and no connection after it is served.
    pub fn close(&self, error: MachineError) {
        let mut state = self.state.lock();
        state.closed = true;
        self.disconnect_locked(&mut state, error);
    }

    /// Records why a connection was refused, for `NotSent` to say until the next connection is served.
    pub fn refuse(&self, reason: Refusal) {
        let mut state = self.state.lock();
        if state.link.is_none() {
            state.offline = Offline::Refused(reason);
        }
    }

    /// The hello of the connection being served, or `NotSent` saying why there is none.
    pub fn connected(&self) -> Result<Hello, MachineError> {
        let state = self.state.lock();
        match &state.link {
            Some(link) => Ok(link.hello.clone()),
            None => Err(self.not_sent(&state)),
        }
    }

    pub fn status(&self) -> Status {
        let state = self.state.lock();
        match &state.link {
            Some(link) => Status::Connected { hello: link.hello.clone(), connection: link.describe.clone() },
            None => Status::Offline(state.offline.clone()),
        }
    }

    /// The path rules and shell of the newest hello; a POSIX machine running `sh` before any.
    pub fn rules(&self) -> Rules {
        let state = self.state.lock();
        let reported = state.reported.as_ref();
        rules(reported.map(|h| h.os.as_str()), reported.and_then(|h| h.shell.as_deref()))
    }

    /// Whether file paths ignore case by default, from the newest hello; `None` before any hello.
    pub fn case_insensitive(&self) -> Option<bool> {
        let state = self.state.lock();
        state.reported.as_ref().map(|h| rules(Some(&h.os), None).case_insensitive)
    }

    /// The worker's home directory, while connected.
    pub fn home(&self) -> Result<String, MachineError> {
        self.connected().map(|h| h.home)
    }

    /// Whether the machine has work in flight: a process, a request not yet answered, a link still draining.
    pub fn busy(&self) -> bool {
        let state = self.state.lock();
        !state.processes.is_empty()
            || !state.draining.is_empty()
            || state.link.as_ref().is_some_and(|l| !l.pending.is_empty() || !l.links.is_empty())
    }

    /// Serves one connection until it is lost. A newer connection replaces it for new calls at once. When it comes
    /// from the same worker instance while the previous link still owes replies, that link keeps draining them for up
    /// to `DRAIN_GRACE`; a restarted instance fails the previous link at once. Nothing is served after `close`.
    pub async fn connect(self: &Arc<Self>, connection: Connection) {
        let Connection { hello, outbox, mut inbound, describe, key: _ } = connection;
        let (generation, lost, detached) = {
            let mut state = self.state.lock();
            if state.closed {
                return;
            }
            let restarted = state.instance.as_deref() != Some(hello.instance.as_str());
            if restarted {
                self.lose_all(&mut state);
            } else if let Some(previous) = state.link.as_ref().map(|l| (l.generation, l.pending.is_empty())) {
                match previous {
                    (generation, true) => self.lose(&mut state, generation),
                    (_, false) => {
                        let previous = state.link.take().expect("current link");
                        previous.detached.cancel();
                        state.draining.push(previous);
                    }
                }
            }
            state.generation += 1;
            let generation = state.generation;
            let link = LinkState {
                generation,
                hello: hello.clone(),
                outbox: outbox.clone(),
                describe,
                lost: CancellationToken::new(),
                detached: CancellationToken::new(),
                pending: HashMap::new(),
                links: hello.links.iter().cloned().collect(),
            };
            state.instance = Some(hello.instance.clone());
            state.reported = Some(hello.clone());
            // A process this home does not know is stopped and forgotten.
            for entry in &hello.processes {
                if state.processes.contains_key(&entry.id) {
                    continue;
                }
                if entry.running {
                    link.send(to_worker::kill(&entry.id, "SIGKILL"));
                }
                link.send(to_worker::release(&entry.id));
            }
            let listed: HashMap<&str, &wire::Listed> = hello.processes.iter().map(|e| (e.id.as_str(), e)).collect();
            let mut lost = Vec::new();
            let ids: Vec<String> = state.processes.keys().cloned().collect();
            for id in ids {
                let entry = listed.get(id.as_str());
                if let (Some(entry), false) = (entry, restarted) {
                    let proc = state.processes.get(&id).expect("tracked");
                    // Settles a start whose reply was lost with the last connection.
                    proc.started.done(Ok(entry.pid));
                    link.send(to_worker::attach(&id, proc.delivered));
                    continue;
                }
                let proc = state.processes.remove(&id).expect("tracked");
                let error = if proc.started.is_done() {
                    MachineError::ProcessLost { machine: self.id.clone(), reason: if restarted { LostReason::Restarted } else { LostReason::Missing } }
                } else if restarted {
                    self.unknown()
                } else {
                    MachineError::NotSent { machine: self.id.clone(), offline: Offline::Disconnected }
                };
                lost.push((proc, error));
            }
            let tokens = (link.lost.clone(), link.detached.clone());
            state.link = Some(link);
            drop(state);
            for (proc, error) in lost {
                Self::gone(proc, error);
            }
            self.next.notify_waiters();
            (generation, tokens.0, tokens.1)
        };
        let ended = outbox.ended();
        // Set once a newer connection from the same instance replaced this one: it drains until then at the latest.
        let mut drain_until: Option<tokio::time::Instant> = None;
        loop {
            let message = tokio::select! {
                biased;
                _ = lost.cancelled() => break,
                _ = ended.cancelled() => break,
                _ = detached.cancelled(), if drain_until.is_none() => {
                    drain_until = Some(tokio::time::Instant::now() + DRAIN_GRACE);
                    continue;
                }
                _ = tokio::time::sleep_until(drain_until.unwrap_or_else(tokio::time::Instant::now)), if drain_until.is_some() => break,
                message = inbound.next() => match message { Some(m) => m, None => break },
            };
            self.receive(generation, message);
        }
        let mut state = self.state.lock();
        self.lose(&mut state, generation);
    }

    fn receive(&self, generation: u64, message: FromWorker) {
        let mut guard = self.state.lock();
        let active = guard.link.as_ref().is_some_and(|l| l.generation == generation);
        if !active && !guard.draining.iter().any(|l| l.generation == generation) {
            return;
        }
        // Replies land on whichever link they come on; everything else counts only on the current one.
        let message = match message {
            FromWorker::Stdin { req, .. } | FromWorker::Fs { req, .. } | FromWorker::Peer { req, .. } => {
                let _ = self.deliver(&mut guard, generation, active, req, message);
                return;
            }
            FromWorker::Update(ref reply) if reply.req.is_some() => {
                let req = reply.req.expect("checked");
                match self.deliver(&mut guard, generation, active, req, message) {
                    None => return,
                    Some(message) => message,
                }
            }
            message => message,
        };
        if !active {
            return;
        }
        let State { link, processes, .. } = &mut *guard;
        let link = link.as_mut().expect("active");
        match message {
            FromWorker::Stdin { .. } | FromWorker::Fs { .. } | FromWorker::Peer { .. } => {}
            FromWorker::PeerClosed { link: peer } => {
                link.links.remove(&peer);
            }
            FromWorker::Update(reply) => {
                if !reply.ok {
                    tracing::warn!("{}'s worker update failed: {}", self.id, reply.message.or(reply.reason).unwrap_or_else(|| "no reason given".into()));
                } else {
                    tracing::info!("{}'s worker update is {}", self.id, reply.state.unwrap_or_else(|| "under way".into()));
                }
            }
            FromWorker::Started { id, pid } => {
                if let Some(proc) = processes.get(&id) {
                    proc.started.done(Ok(pid));
                }
            }
            FromWorker::Failed { id, request, message } => {
                if !processes.contains_key(&id) {
                    return;
                }
                // A refused start never ran. A refused attach can leave the process running on the worker, so it is
                // killed and released. A refused kill means the worker has no running process by that ID, and its
                // exit may never have reached this connection: attaching again brings the exit, or a refused attach.
                if request == "start" {
                    let proc = processes.remove(&id).expect("tracked");
                    Self::gone(proc, MachineError::Other(message));
                } else if request == "kill" {
                    let from = processes.get(&id).expect("tracked").delivered;
                    link.send(to_worker::attach(&id, from));
                } else if request == "attach" {
                    link.send(to_worker::kill(&id, "SIGKILL"));
                    link.send(to_worker::release(&id));
                    let proc = processes.remove(&id).expect("tracked");
                    Self::gone(proc, MachineError::ProcessLost { machine: self.id.clone(), reason: LostReason::Refused(message) });
                }
            }
            FromWorker::Output { id, offset, stream, data } => {
                let Some(proc) = processes.get_mut(&id) else { return };
                let Some(output) = proc.output.as_ref() else { return };
                // A chunk past what was delivered follows a lost one; the exit's byte count attaches again.
                if offset > proc.delivered {
                    return;
                }
                let skip = (proc.delivered - offset) as usize;
                if skip >= data.len() {
                    return;
                }
                let fresh = data[skip..].to_vec();
                proc.delivered += fresh.len() as u64;
                let _ = output.send(Ok(Chunk { stream, data: fresh }));
            }
            FromWorker::Exit(exit) => {
                let Some(proc) = processes.get(&exit.id) else { return };
                if proc.output.is_some() && exit.bytes > proc.delivered {
                    let from = proc.delivered;
                    link.send(to_worker::attach(&exit.id, from));
                    return;
                }
                link.send(to_worker::release(&exit.id));
                let proc = processes.remove(&exit.id).expect("tracked");
                proc.exited.done(Ok(exit));
            }
        }
    }

    /// Sends one request on the current connection and waits for its reply. A request given up on (its future
    /// dropped) is forgotten, so it no longer counts as owed.
    async fn request(&self, message: impl FnOnce(u64) -> Value, kind: &'static str, stdin_process: Option<String>) -> Result<Reply, MachineError> {
        let (req, receiver) = {
            let mut state = self.state.lock();
            if state.link.is_none() {
                return Err(self.not_sent(&state));
            }
            state.req += 1;
            let req = state.req;
            let link = state.link.as_mut().expect("current link");
            let (reply, receiver) = oneshot::channel();
            link.pending.insert(req, Pending { stdin_process, kind, reply });
            link.send(message(req));
            (req, receiver)
        };
        let _forget = Forget { machine: self, req };
        receiver.await.unwrap_or_else(|_| Err(self.unknown()))
    }

    /// One file call, keeping the `Files` contract.
    async fn call(&self, path: &str, call: FileCall) -> Result<FsResult, FileError> {
        {
            let state = self.state.lock();
            if state.link.is_none() {
                let cause = self.not_sent(&state);
                let transient = matches!(cause, MachineError::NotSent { offline: Offline::Disconnected, .. });
                return Err(FileError::failed(path, cause, transient));
            }
            if call.encoded_len(state.req + 1) > frames::MAX_MESSAGE {
                let message = format!("File {} exceeds maximum message size ({} bytes)", call.name(), frames::MAX_MESSAGE);
                return Err(FileError::Failed { path: path.into(), message, cause: None, transient: false });
            }
        }
        let reply = self.request(|req| call.encode(req), "fs", None).await.map_err(|cause| FileError::failed(path, cause, true))?;
        let FromWorker::Fs { result, .. } = reply else { unreachable!("matched as fs") };
        let name = call.name();
        let failed = |message: String| FileError::Failed { path: path.into(), message, cause: None, transient: false };
        // Only the refusals the call's `Files` contract allows are reported as themselves; any other is `Failed`.
        let (not_found, wrong_kind) = match name {
            "stat" | "move" => (true, false),
            "list" | "read" => (true, true),
            _ => (false, false),
        };
        match result {
            Ok(result) if fits(name, &result) => Ok(result),
            // Another call's result decoded into this one's answer.
            Ok(_) => Err(Self::unexpected(path, name)),
            Err(FsError::NotFound(_)) if not_found => Err(FileError::NotFound { path: path.into() }),
            Err(FsError::WrongKind(_, actual)) if wrong_kind => Err(FileError::WrongKind { path: path.into(), actual }),
            Err(FsError::NotFound(message) | FsError::WrongKind(message, _) | FsError::Failed(message)) => Err(failed(message)),
        }
    }

    fn unexpected(path: &str, call: &str) -> FileError {
        FileError::Failed { path: path.into(), message: format!("Worker answered {call} with an unexpected result"), cause: None, transient: false }
    }

    pub async fn stat(&self, path: &str) -> Result<FileInfo, FileError> {
        match self.call(path, FileCall::Stat(path.into())).await? {
            FsResult::Info(info) => Ok(info),
            _ => Err(Self::unexpected(path, "stat")),
        }
    }

    pub async fn list(&self, path: &str) -> Result<Vec<DirEntry>, FileError> {
        match self.call(path, FileCall::List(path.into())).await? {
            FsResult::List(entries) => Ok(entries),
            _ => Err(Self::unexpected(path, "list")),
        }
    }

    pub async fn read(&self, path: &str, range: Option<(u64, u64)>) -> Result<(FileInfo, Vec<u8>), FileError> {
        match self.call(path, FileCall::Read(path.into(), range)).await? {
            FsResult::Read(info, bytes) => Ok((info, bytes)),
            _ => Err(Self::unexpected(path, "read")),
        }
    }

    pub async fn write(&self, path: &str, bytes: Vec<u8>) -> Result<(), FileError> {
        self.call(path, FileCall::Write(path.into(), bytes)).await.map(drop)
    }

    pub async fn append(&self, path: &str, bytes: Vec<u8>) -> Result<(), FileError> {
        self.call(path, FileCall::Append(path.into(), bytes)).await.map(drop)
    }

    pub async fn remove(&self, path: &str) -> Result<(), FileError> {
        self.call(path, FileCall::Remove(path.into())).await.map(drop)
    }

    pub async fn mkdir(&self, path: &str) -> Result<(), FileError> {
        self.call(path, FileCall::Mkdir(path.into())).await.map(drop)
    }

    pub async fn rename(&self, from: &str, to: &str) -> Result<(), FileError> {
        self.call(from, FileCall::Move(from.into(), to.into())).await.map(drop)
    }

    /// Waits for the next connection, or returns the current one's token cancelled once it is no longer current.
    async fn online(&self) -> CancellationToken {
        loop {
            let notified = self.next.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(link) = self.state.lock().link.as_ref() {
                return link.detached.clone();
            }
            notified.await;
        }
    }

    /// Sends `signal` on each connection as it becomes current, until the process exits.
    async fn terminate(self: &Arc<Self>, id: &str, exited: &Arc<Deferred<Result<Exit, MachineError>>>, signal: &str) {
        loop {
            if exited.is_done() {
                return;
            }
            let detached = tokio::select! {
                _ = exited.wait() => return,
                detached = self.online() => detached,
            };
            if let Some(link) = self.state.lock().link.as_ref() {
                link.send(to_worker::kill(id, signal));
            }
            // Sent again on the next connection, even while this one still drains.
            tokio::select! {
                _ = exited.wait() => return,
                _ = detached.cancelled() => {}
            }
        }
    }

    /// Starts a process on the current connection and waits for the worker to start it. A start whose connection is
    /// lost waits `START_GRACE` for the worker to come back before it is reported unknown.
    pub async fn spawn(self: &Arc<Self>, spawn: Spawn) -> Result<Process, MachineError> {
        let id = uuid::Uuid::new_v4().to_string();
        let started = Deferred::new();
        let exited = Deferred::new();
        let (output, receiver) = if spawn.output_file.is_none() {
            let (tx, rx) = mpsc::unbounded_channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let lost = {
            let mut state = self.state.lock();
            let Some(link) = state.link.as_ref() else { return Err(self.not_sent(&state)) };
            if spawn.output_file.is_some() && !link.hello.supports(wire::OUTPUT_FILE) {
                return Err(MachineError::Other(format!("{}'s worker does not support output-file; update opencode-worker on that machine", self.id)));
            }
            link.send(to_worker::start(&id, &spawn.argv, &spawn.cwd, &spawn.env, spawn.stdin, spawn.output_file.as_deref()));
            let lost = link.lost.clone();
            state.processes.insert(id.clone(), Proc { started: started.clone(), exited: exited.clone(), output, delivered: 0 });
            lost
        };
        let kill_signal = spawn.kill_signal.unwrap_or("SIGTERM");
        let mut process = Process { machine: self.clone(), id: id.clone(), pid: 0, output: receiver, exited: exited.clone(), kill_signal };
        let pid = tokio::select! {
            pid = started.wait() => pid,
            _ = async { lost.cancelled().await; tokio::time::sleep(START_GRACE).await } => Err(self.unknown()),
        };
        match pid {
            Ok(pid) => {
                process.pid = pid;
                Ok(process)
            }
            Err(error) => {
                if let Some(proc) = self.state.lock().processes.remove(&id) {
                    Self::gone(proc, error.clone());
                }
                // Already settled: nothing to stop.
                exited.done(Err(error.clone()));
                Err(error)
            }
        }
    }

    /// Asks the worker on the current connection to update itself, and waits for its first answer.
    pub async fn update(&self, version: Option<&str>, mode: Option<&str>) -> Result<UpdateResult, UpdateError> {
        let target = version.unwrap_or(wire::WORKER_VERSION).to_string();
        if !wire::is_version(&target) {
            return Err(UpdateError::InvalidVersion(target));
        }
        let hello = self.connected().map_err(UpdateError::Machine)?;
        let Some(current) = hello.version else {
            return Err(UpdateError::Failed {
                machine: self.id.clone(),
                reason: "unsupported".into(),
                detail: Some("worker predates remote updates; update opencode-worker on that machine manually once".into()),
            });
        };
        if version.is_none() && wire::at_least(&current, wire::WORKER_VERSION) {
            return Ok(UpdateResult { version: current, state: "up-to-date".into(), running_processes: None, active_forwards: None });
        }
        let mode = mode.unwrap_or("drain").to_string();
        let answer = tokio::time::timeout(UPDATE_DEADLINE, self.request(|req| to_worker::update(req, &target, &mode), "update", None))
            .await
            .map_err(|_| UpdateError::Timeout { machine: self.id.clone() })?
            .map_err(UpdateError::Machine)?;
        let FromWorker::Update(UpdateReply { ok, state, running_processes, active_forwards, reason, message, .. }) = answer else {
            unreachable!("matched as update")
        };
        if !ok {
            return Err(UpdateError::Failed { machine: self.id.clone(), reason: reason.unwrap_or_else(|| "refused".into()), detail: message });
        }
        // Every update the worker takes on starts by fetching the new version.
        Ok(UpdateResult { version: target, state: state.unwrap_or_else(|| "downloading".into()), running_processes, active_forwards })
    }
}

impl Process {
    /// The next chunk of output, `None` once all of it was delivered (or for a process writing to a file).
    pub async fn output(&mut self) -> Option<Result<Chunk, MachineError>> {
        self.output.as_mut()?.recv().await
    }

    /// The exit, once every byte of output was delivered.
    pub async fn exit(&self) -> Result<Exit, MachineError> {
        self.exited.wait().await
    }

    pub fn is_running(&self) -> bool {
        !self.exited.is_done()
    }

    /// Sends `signal` (`SIGTERM`, `SIGKILL` or `SIGINT`) until the process exits; with `force_after`, `SIGKILL` then.
    pub async fn kill(&self, signal: Option<&str>, force_after: Option<Duration>) {
        let signal = signal.unwrap_or(self.kill_signal);
        let terminate = self.machine.terminate(&self.id, &self.exited, signal);
        match force_after {
            None => terminate.await,
            Some(after) => {
                if tokio::time::timeout(after, terminate).await.is_err() {
                    self.machine.terminate(&self.id, &self.exited, "SIGKILL").await;
                }
            }
        }
    }

    /// Writes to the process's stdin (`None` closes it), in chunks the worker takes, each acknowledged.
    pub async fn write_stdin(&self, data: Option<&[u8]>) -> Result<(), String> {
        let chunks: Vec<Option<&[u8]>> = match data {
            None => vec![None],
            Some(data) => data.chunks(MAX_STDIN_CHUNK).map(Some).collect(),
        };
        for chunk in chunks {
            // A write still owed on a draining link blocks a new one as one on the current link does.
            let pending = {
                let state = self.machine.state.lock();
                state.link.iter().chain(state.draining.iter()).any(|l| l.pending.values().any(|p| p.stdin_process.as_deref() == Some(&self.id)))
            };
            if pending && self.machine.state.lock().link.is_some() {
                return Err("stdin write already pending".into());
            }
            let reply = self.machine.request(|req| to_worker::stdin(&self.id, req, chunk), "stdin", Some(self.id.clone())).await;
            match reply {
                Ok(FromWorker::Stdin { result: Ok(()), .. }) => {}
                Ok(FromWorker::Stdin { result: Err(message), .. }) => return Err(message),
                Ok(_) => return Err("unexpected reply".into()),
                Err(MachineError::Unknown { .. }) => return Err(format!("Lost connection to {}. The stdin operation's outcome is unknown.", self.machine.id)),
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(())
    }

    /// Pipes a producer into the process's stdin, each chunk acknowledged (`spawn`'s `stdin` stream). Stdin is closed
    /// when the producer ends, and also when it fails before its end so the child does not hang, unless `end_on_done`
    /// is false.
    pub async fn pipe_stdin<S, E>(&self, input: S, end_on_done: bool) -> Result<(), String>
    where
        S: futures::Stream<Item = Result<Vec<u8>, E>>,
        E: std::fmt::Display,
    {
        use futures::StreamExt;
        futures::pin_mut!(input);
        while let Some(chunk) = input.next().await {
            match chunk {
                Ok(bytes) => self.write_stdin(Some(&bytes)).await?,
                Err(error) => {
                    if end_on_done {
                        let _ = self.write_stdin(None).await;
                    }
                    return Err(error.to_string());
                }
            }
        }
        if end_on_done {
            self.write_stdin(None).await?;
        }
        Ok(())
    }
}

impl Drop for Process {
    /// Stopped like a local process when its scope closes, never waiting for a machine that is away: a process still
    /// there is forgotten, and stopped when the machine's next hello lists it.
    fn drop(&mut self) {
        if self.exited.is_done() {
            return;
        }
        let machine = self.machine.clone();
        let id = self.id.clone();
        let exited = self.exited.clone();
        let signal = self.kill_signal;
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        handle.spawn(async move {
            let lost = match machine.state.lock().link.as_ref() {
                Some(link) => link.lost.clone(),
                None => {
                    machine.state.lock().processes.remove(&id);
                    return;
                }
            };
            let stop = async {
                if tokio::time::timeout(RELEASE_FORCE_KILL_AFTER, machine.terminate(&id, &exited, signal)).await.is_err() {
                    machine.terminate(&id, &exited, "SIGKILL").await;
                }
            };
            tokio::select! {
                _ = stop => {}
                _ = lost.cancelled() => {}
            }
            machine.state.lock().processes.remove(&id);
        });
    }
}
