//! Non-interactive shell command processes (`core/src/shell.ts`).
//!
//! Each command runs once, its combined stdout+stderr in `<data>/shell/<projectID>/<id>.out`, and the last 25 exited
//! commands stay observable. A local command runs in the process daemon when one is attached and its binary is
//! available (see [`super::daemon`]), so it outlives a planned server restart; otherwise, and for remote workspaces,
//! this service spawns it itself.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use oc_schema::Metadata;
use oc_schema::message::{ShellInfo, ShellOutput, ShellStatus, ShellTime};
use parking_lot::Mutex;
use tokio::sync::watch;

use super::daemon::{CreateRun, Daemon, Placement, Run, ToolCall};
use super::result::{ShellResult, Store};

/// `Signal number → name`, as a process killed by it reports it.
pub fn signal_name(signal: i32) -> String {
    super::result::signal_name(signal)
}
use crate::host::ShellInvocation;

pub const EXITED_LIMIT: usize = 25;
pub const RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
pub const DIRECTORY: &str = "shell";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotFound {
    pub id: String,
}

/// The location a daemon command belongs to (its events carry it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellLocation {
    pub directory: String,
    pub workspace_id: Option<String>,
}

/// Why a command on a paired machine did not start: the driver's error, or this server's own output file.
#[derive(Debug, thiserror::Error)]
pub enum RemoteStartError {
    #[error("{0}")]
    Machine(oc_machine::driver::MachineError),
    #[error("{0}")]
    Local(String),
}

/// Bus events (`Shell.Event.*`). A daemon command's events name its location; a spawned command's leave it to the
/// sink (`None`).
#[derive(Debug, Clone, PartialEq)]
pub enum ShellEvent {
    Created { info: ShellInfo, location: Option<ShellLocation> },
    Exited { id: String, exit: Option<i64>, status: ShellStatus, location: Option<ShellLocation> },
    Deleted { id: String, location: Option<ShellLocation> },
}

pub type EventSink = Arc<dyn Fn(ShellEvent) + Send + Sync>;

type Done = Option<Result<ShellInfo, NotFound>>;

struct Active {
    info: Mutex<ShellInfo>,
    file: PathBuf,
    size: AtomicU64,
    newlines: AtomicU64,
    /// Held while `size` and `newlines` change together, so a capture reads a matching pair.
    counting: Mutex<()>,
    done: watch::Sender<Done>,
    deadline: watch::Sender<Option<tokio::time::Instant>>,
    /// A recorded stop (`Shell.stop`): the status the command ends with once it exits. Wakes the manager to kill it.
    stop: watch::Sender<Option<ShellStatus>>,
    /// How the command ended and when (`ended`): the process exit, the timeout and a stop race to record it, and the
    /// first wins. A stop is recorded when it is asked for, so the command reports it even if the process exits (or
    /// its exit is observed) before the kill.
    ended: Mutex<Option<(ShellStatus, u64)>>,
    pid: Option<u32>,
    /// The Job Object holding the command and everything it starts, which stops them all at once.
    #[cfg(windows)]
    job: Option<windows_job::Job>,
    /// A command on a paired machine (`machines` on): its worker writes the output to a file there, which `file`
    /// mirrors here.
    remote: Option<Remote>,
    /// `outputError`: why the output file stopped early.
    error: Mutex<Option<String>>,
    /// Why the command was killed when nothing of its own tells (its process was lost).
    killed: Mutex<Option<String>>,
}

/// A command on a paired machine: the process its worker runs, and the output file the worker writes there.
struct Remote {
    machine: crate::environment::MachineEnv,
    /// The output file on the machine.
    path: String,
    process: Arc<oc_machine::driver::Process>,
}

pub struct ShellService {
    data: PathBuf,
    commands: Mutex<HashMap<String, Arc<Active>>>,
    exit_order: Mutex<Vec<String>>,
    events: Option<EventSink>,
    /// The process daemon's commands, once a server attached the daemon.
    daemon: std::sync::OnceLock<Arc<Daemon>>,
}

/// A command this service knows: spawned here, or run by the daemon.
enum Command {
    Spawned(Arc<Active>),
    Daemon(Arc<super::daemon::Place>, Arc<Run>),
}

impl Active {
    /// Records how the command ended, unless something already did; returns whether this did (`end`).
    fn end(&self, status: ShellStatus) -> bool {
        let mut ended = self.ended.lock();
        if ended.is_some() {
            return false;
        }
        *ended = Some((status, crate::util::now_ms()));
        true
    }
}

#[cfg(unix)]
fn kill_group(pid: u32, signal: i32) {
    // SAFETY: plain libc call with a process-group id we spawned.
    unsafe {
        libc::kill(-(pid as i32), signal);
    }
}


/// Stops the command and what it started: SIGTERM to its process group, then SIGKILL after 3 s. Windows has no
/// signal to ask with, so the whole tree ends at once, as `taskkill /T /F` ends it upstream: through the command's
/// Job Object, which needs no helper process and also holds what the command was starting meanwhile, or with
/// `taskkill` when the command has none.
fn kill_tree(active: &Active) {
    // A machine's command is stopped through its worker: SIGTERM, then SIGKILL after the same grace.
    if let Some(remote) = &active.remote {
        let process = remote.process.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { process.kill(None, Some(Duration::from_secs(3))).await });
        }
        return;
    }
    #[cfg(windows)]
    if active.job.as_ref().is_some_and(|job| job.terminate()) {
        return;
    }
    let Some(pid) = active.pid else { return };
    #[cfg(unix)]
    {
        kill_group(pid, libc::SIGTERM);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            kill_group(pid, libc::SIGKILL);
        });
    }
    #[cfg(not(unix))]
    {
        let _ = std::process::Command::new("taskkill").args(["/pid", &pid.to_string(), "/T", "/F"]).output();
    }
}

#[cfg(windows)]
mod windows_job {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject};

    /// A Job Object holding one command's processes; processes they start join it too.
    pub struct Job(HANDLE);

    // SAFETY: a Job Object handle can be used and closed from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        /// A new Job Object holding `process` (a handle with PROCESS_SET_QUOTA and PROCESS_TERMINATE access, as
        /// the spawner's handle has).
        pub fn assign(process: HANDLE) -> Option<Job> {
            // SAFETY: plain Win32 calls; the job handle is owned by the returned `Job` (or closed here).
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return None;
                }
                if AssignProcessToJobObject(job, process) == 0 {
                    CloseHandle(job);
                    return None;
                }
                Some(Job(job))
            }
        }

        /// Ends every process in the job, with exit code 1 as `taskkill /F` gives them.
        pub fn terminate(&self) -> bool {
            // SAFETY: the handle is valid until drop.
            unsafe { TerminateJobObject(self.0, 1) != 0 }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: owned handle, closed once. Closing it leaves the processes running.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

impl ShellService {
    /// `data` = global data dir.
    pub fn new(data: PathBuf, events: Option<EventSink>) -> Arc<Self> {
        Arc::new(Self {
            data,
            commands: Mutex::new(HashMap::new()),
            exit_order: Mutex::new(Vec::new()),
            events,
            daemon: std::sync::OnceLock::new(),
        })
    }

    /// Runs local commands in the process daemon from now on (when its binary is available). Once per service.
    pub fn attach_daemon(&self, pty: oc_persistent_pty::PersistentPty) {
        let _ = self.daemon.set(Daemon::new(pty, self.data.clone(), self.events.clone()));
    }

    pub fn daemon(&self) -> Option<&Arc<Daemon>> {
        self.daemon.get()
    }

    /// `handoffPrepared`: whether the server is handing its daemon commands over to the next one, which takes them
    /// over; a command a call or job is dropped from must then keep running.
    pub fn handoff_prepared(&self) -> bool {
        self.daemon.get().is_some_and(|daemon| daemon.handoff_prepared())
    }

    /// Takes back the commands the daemon still runs for a location (once per server); a no-op without a daemon or
    /// for a remote workspace.
    pub async fn recover(&self, directory: &str, workspace_id: Option<&str>, project_id: &str) {
        if let Some(daemon) = self.daemon.get()
            && workspace_id.is_none()
        {
            daemon.at(directory, workspace_id, project_id).await;
        }
    }

    /// `byToolCall`: the daemon command a tool call started, while it is known here.
    pub fn by_tool_call(&self, call: &ToolCall) -> Option<ShellInfo> {
        self.daemon.get().and_then(|daemon| daemon.by_tool_call(call))
    }

    /// The location of a daemon command (spawned commands have none recorded here).
    pub fn location_of(&self, id: &str) -> Option<ShellLocation> {
        self.daemon.get().and_then(|daemon| daemon.find(id)).map(|(place, _)| place.location())
    }

    fn lookup(&self, id: &str) -> Option<Command> {
        if let Some(active) = self.commands.lock().get(id).cloned() {
            return Some(Command::Spawned(active));
        }
        let (place, run) = self.daemon.get()?.find(id)?;
        Some(Command::Daemon(place, run))
    }

    pub fn output_dir(&self, project_id: &str) -> PathBuf {
        self.data.join(DIRECTORY).join(project_id)
    }

    fn emit(&self, event: ShellEvent) {
        if let Some(sink) = &self.events {
            sink(event);
        }
    }

    fn require(&self, id: &str) -> Result<Arc<Active>, NotFound> {
        self.commands.lock().get(id).cloned().ok_or_else(|| NotFound { id: id.to_string() })
    }

    /// Forgets a command; `remove_file` deletes its output file too. Eviction keeps the file, since the model may still
    /// read the path it was given; the age sweep deletes it later (2.4.5, #67666).
    fn remove_command(&self, id: &str, remove_file: bool) {
        self.exit_order.lock().retain(|x| x != id);
        let Some(command) = self.commands.lock().remove(id) else { return };
        let _ = command.deadline.send(None);
        let running = command.info.lock().status == ShellStatus::Running;
        if running {
            kill_tree(&command);
        }
        // Every shell reports exactly one exit; removing a running one ends it as killed (ce15cd882).
        if running {
            self.emit(ShellEvent::Exited { id: id.to_string(), exit: None, status: ShellStatus::Killed, location: None });
        }
        command.done.send_if_modified(|done| {
            if done.is_none() {
                *done = Some(Err(NotFound { id: id.to_string() }));
                true
            } else {
                false
            }
        });
        if remove_file {
            let _ = std::fs::remove_file(&command.file);
            // Removing a machine's command deletes its output file there too.
            if let Some(remote) = &command.remote
                && let Ok(runtime) = tokio::runtime::Handle::try_current()
            {
                let (driver, path) = (remote.machine.driver.clone(), remote.path.clone());
                runtime.spawn(async move { driver.remove(&path).await });
            }
        }
        self.emit(ShellEvent::Deleted { id: id.to_string(), location: None });
    }

    /// Forgets a command and deletes its file; a running one is killed. A daemon command is forgotten in the
    /// daemon first (on a task of its own, so it completes whoever waits).
    pub fn remove(&self, id: &str) -> Result<(), NotFound> {
        match self.lookup(id).ok_or_else(|| NotFound { id: id.to_string() })? {
            Command::Spawned(_) => self.remove_command(id, true),
            Command::Daemon(place, _) => {
                let id = id.to_string();
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(async move { place.remove(&id).await });
                }
            }
        }
        Ok(())
    }

    /// Running commands only.
    pub fn list(&self) -> Vec<ShellInfo> {
        let mut list: Vec<ShellInfo> = self.commands.lock().values().map(|c| c.info.lock().clone()).collect();
        if let Some(daemon) = self.daemon.get() {
            for place in daemon.places() {
                list.extend(place.list().iter().map(|run| run.info()));
            }
        }
        list.retain(|i| i.status == ShellStatus::Running);
        list
    }

    pub fn get(&self, id: &str) -> Result<ShellInfo, NotFound> {
        match self.lookup(id).ok_or_else(|| NotFound { id: id.to_string() })? {
            Command::Spawned(active) => Ok(active.info.lock().clone()),
            Command::Daemon(_, run) => Ok(run.info()),
        }
    }

    pub async fn wait(&self, id: &str) -> Result<ShellInfo, NotFound> {
        let mut rx = match self.lookup(id).ok_or_else(|| NotFound { id: id.to_string() })? {
            Command::Spawned(active) => active.done.subscribe(),
            Command::Daemon(_, run) => run.done(),
        };
        loop {
            if let Some(done) = rx.borrow().clone() {
                return done;
            }
            if rx.changed().await.is_err() {
                return Err(NotFound { id: id.to_string() });
            }
        }
    }

    /// Replace the running command's timeout from now; zero clears it.
    pub fn timeout(&self, id: &str, duration_ms: u64) -> Result<ShellInfo, NotFound> {
        if let Some(Command::Daemon(place, run)) = self.lookup(id) {
            place.timeout(&run, duration_ms);
            return Ok(run.info());
        }
        let command = self.require(id)?;
        let info = command.info.lock().clone();
        if info.status != ShellStatus::Running {
            return Ok(info);
        }
        let _ = command
            .deadline
            .send((duration_ms > 0).then(|| tokio::time::Instant::now() + Duration::from_millis(duration_ms)));
        Ok(info)
    }

    /// Stops a running command gracefully (SIGTERM, then SIGKILL after 3 s) without forgetting it: it ends with the
    /// given status (`Killed`, or `Timeout`) and stays observable, file included, until retention evicts it. Returns
    /// at once; [`ShellService::wait`] observes the exit. Ignored once the command has ended or is already stopping
    /// (`Shell.stop`, 2.3.0).
    pub fn stop(&self, id: &str, reason: ShellStatus) -> Result<ShellInfo, NotFound> {
        if let Some(Command::Daemon(place, run)) = self.lookup(id) {
            place.stop(&run, reason);
            return Ok(run.info());
        }
        let command = self.require(id)?;
        let info = command.info.lock().clone();
        if info.status != ShellStatus::Running {
            return Ok(info);
        }
        if !command.end(reason) {
            return Ok(info);
        }
        command.stop.send_if_modified(|stop| {
            if stop.is_some() {
                return false;
            }
            *stop = Some(reason);
            true
        });
        Ok(info)
    }

    /// Output page by byte cursor. A page never splits a UTF-8 character: it starts after the rest of one the cursor
    /// cut, and ends before one the limit would cut, holding back a valid prefix at the end of a running command's
    /// output (#63984).
    pub fn output(&self, id: &str, cursor: Option<u64>, limit: Option<u64>) -> Result<ShellOutput, NotFound> {
        self.output_with(id, cursor, limit, None)
    }

    /// [`ShellService::output`] scrubbed by the location's secret redactor (`env_secrets`, 2.5.1 #68325): while the
    /// command runs, the page holds back the last bytes up to the longest secret's length, so half of a secret
    /// still being written is never returned; each page is scrubbed with the bytes around it, and the rest of a
    /// secret the previous page already redacted is dropped.
    pub fn output_with(&self, id: &str, cursor: Option<u64>, limit: Option<u64>, redactor: Option<&crate::redact::Redactor>) -> Result<ShellOutput, NotFound> {
        let (running, size, file) = match self.lookup(id).ok_or_else(|| NotFound { id: id.to_string() })? {
            Command::Spawned(command) => {
                (command.info.lock().status == ShellStatus::Running, command.size.load(Ordering::SeqCst), command.file.clone())
            }
            // A daemon command's file is the only record of its output, so its size is the file's; a missing file
            // is empty.
            Command::Daemon(_, run) => {
                let file = run.file();
                (run.info().status == ShellStatus::Running, file_size(&file), file)
            }
        };
        let cursor = cursor.unwrap_or(0);
        let limit = limit.unwrap_or(65536);
        if cursor >= size {
            return Ok(ShellOutput { output: String::new(), cursor: size, size, truncated: false });
        }
        let start = cursor;
        if limit == 0 {
            return Ok(ShellOutput { output: String::new(), cursor: start, size, truncated: false });
        }
        // A UTF-8 character can straddle either edge by up to three bytes.
        let offset = start.saturating_sub(3);
        let bytes = read_range(&file, offset, size.min(start.saturating_add(limit).saturating_add(3)) - offset).unwrap_or_default();
        let Some(redactor) = redactor.filter(|r| r.active()) else {
            let (output, cursor) = output_page(&bytes, offset, start, limit, running);
            return Ok(ShellOutput { output, cursor, size, truncated: false });
        };
        let (first, end) = page_bounds(&bytes, offset, start, limit, running);
        let overlap = redactor.max_needle_length() as i64;
        let safe_limit = if running { (start as i64).max(size as i64 - overlap) } else { size as i64 };
        let safe_end = (end as i64).min((first as i64).max(safe_limit - offset as i64)) as usize;
        let safe_cursor = offset + first.max(safe_end) as u64;
        let body = if safe_end > first { String::from_utf8_lossy(&bytes[first..safe_end]).into_owned() } else { String::new() };
        if body.is_empty() {
            return Ok(ShellOutput { output: String::new(), cursor: start, size, truncated: false });
        }
        let abs_start = offset + first as u64;
        let abs_end = offset + safe_end as u64;
        let prefix_start = abs_start.saturating_sub(overlap as u64);
        let suffix_end = size.min(abs_end + overlap as u64);
        let prefix = read_range(&file, prefix_start, abs_start - prefix_start).unwrap_or_default();
        let suffix = read_range(&file, abs_end, suffix_end - abs_end).unwrap_or_default();
        let output = redactor.window(&String::from_utf8_lossy(&prefix), &body, &String::from_utf8_lossy(&suffix), false);
        Ok(ShellOutput { output, cursor: safe_cursor, size, truncated: false })
    }

    /// Terminal state and bounded tail.
    pub async fn result(&self, started: &ShellInfo, max_lines: usize, max_bytes: usize) -> ShellResult {
        self.result_within(started, None, max_lines, max_bytes).await
    }

    /// [`ShellService::result`]; with `wait`, stops waiting for the exit after that long and returns the output so
    /// far, still running.
    pub async fn result_within(&self, started: &ShellInfo, wait: Option<Duration>, max_lines: usize, max_bytes: usize) -> ShellResult {
        self.result_with(started, wait, max_lines, max_bytes, None).await
    }

    /// [`ShellService::result_within`], its capture scrubbed by the location's secret redactor (`env_secrets`).
    pub async fn result_with(
        &self,
        started: &ShellInfo,
        wait: Option<Duration>,
        max_lines: usize,
        max_bytes: usize,
        redactor: Option<&crate::redact::Redactor>,
    ) -> ShellResult {
        let ended = match wait {
            None => Some(self.wait(&started.id).await),
            Some(limit) => tokio::time::timeout(limit, self.wait(&started.id)).await.ok(),
        };
        let ended = match ended {
            Some(ended) => ended,
            None => self.get(&started.id),
        };
        let info = match ended {
            Ok(info) => info,
            Err(_) => {
                let mut info = started.clone();
                info.status = ShellStatus::Killed;
                info.time.completed = Some(crate::util::now_ms());
                info
            }
        };
        let capture = match self.lookup(&info.id) {
            None => None,
            Some(Command::Spawned(command)) => {
                let (written, newlines) = {
                    let _counting = command.counting.lock();
                    (command.size.load(Ordering::SeqCst), command.newlines.load(Ordering::SeqCst))
                };
                let file = command.file.clone();
                let read = move |start: u64, length: u64| read_range(&file, start, length).unwrap_or_default();
                let running = command.info.lock().status == ShellStatus::Running;
                if command.remote.is_none() {
                    let store = Store { written, newlines: Some(newlines), error: None, running, read: &read, redactor };
                    Some(super::result::capture(&store, max_lines, max_bytes, &info.file))
                } else {
                    let error = command.error.lock().clone();
                    let store = Store { written, newlines: Some(newlines), error, running, read: &read, redactor };
                    let mut capture = super::result::capture(&store, max_lines, max_bytes, &info.file);
                    capture.killed = command.killed.lock().clone();
                    Some(capture)
                }
            }
            Some(Command::Daemon(_, run)) => Some(daemon_capture(&run, &info.file, max_lines, max_bytes, redactor)),
        };
        ShellResult { info, capture }
    }

    /// `create(input)`: runs a prepared invocation in the daemon when it is attached and available and the location
    /// has no workspace, else spawns it here. Only a daemon that could not be reached or started falls back to
    /// spawning; a request the daemon rejected (or whose reply was lost, so it may have run) fails.
    pub async fn create(self: &Arc<Self>, invocation: &ShellInvocation, metadata: Metadata, placement: &Placement) -> Result<ShellInfo, String> {
        let mut invocation = invocation.clone();
        // Absolute for local commands, so the command reports the same cwd wherever it runs.
        if placement.workspace_id.is_none() {
            invocation.cwd = resolve(&placement.directory, &invocation.cwd);
        }
        let daemon = self.daemon.get().filter(|daemon| placement.workspace_id.is_none() && daemon.available()).cloned();
        if let Some(daemon) = daemon {
            let place = daemon.at(&placement.directory, None, &placement.project_id).await;
            let id = oc_schema::id::shell();
            let dir = self.output_dir(&placement.project_id);
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let info = ShellInfo {
                id: id.clone(),
                status: ShellStatus::Running,
                command: invocation.command.clone(),
                cwd: invocation.cwd.clone(),
                shell: invocation.shell.clone(),
                file: dir.join(format!("{id}.out")).to_string_lossy().into_owned(),
                pid: None,
                exit: None,
                signal: None,
                metadata: metadata.clone(),
                time: ShellTime { started: crate::util::now_ms(), completed: None },
            };
            let created = place
                .create(CreateRun {
                    info,
                    args: super::select::args(&invocation.shell, &invocation.command),
                    // The daemon replaces the environment, so variables removed by hooks stay removed.
                    env: invocation.env.clone(),
                    timeout: invocation.timeout,
                    tool_call: placement.tool_call.clone(),
                    waited: placement.waited,
                })
                .await;
            match created {
                Ok(info) => return Ok(info),
                Err(oc_persistent_pty::PipeError::Unavailable(error)) => {
                    tracing::warn!(error = %error, "process daemon unavailable; spawning shell command instead");
                }
                // The daemon may have run it: never run it again here.
                Err(error) => return Err(error.to_string()),
            }
        }
        self.spawn(&invocation, metadata, &placement.project_id).await
    }

    /// Spawn a prepared invocation. Returns once the process is registered.
    pub async fn spawn(self: &Arc<Self>, invocation: &ShellInvocation, metadata: Metadata, project_id: &str) -> Result<ShellInfo, String> {
        self.spawn_in(invocation, metadata, project_id, None).await
    }

    /// [`ShellService::spawn`], its output path prefixed with this server's environment (`local:/…`), for a command
    /// started while the session's working directory is on a paired machine, so `read` finds the file here.
    pub async fn spawn_prefixed(self: &Arc<Self>, invocation: &ShellInvocation, metadata: Metadata, project_id: &str, environment: &str) -> Result<ShellInfo, String> {
        self.spawn_in(invocation, metadata, project_id, Some(environment)).await
    }

    async fn spawn_in(self: &Arc<Self>, invocation: &ShellInvocation, metadata: Metadata, project_id: &str, prefix: Option<&str>) -> Result<ShellInfo, String> {
        let id = oc_schema::id::shell();
        let dir = self.output_dir(project_id);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let file = dir.join(format!("{id}.out"));
        let args = super::select::args(&invocation.shell, &invocation.command);
        let mut command = tokio::process::Command::new(&invocation.shell);
        command
            .args(&args)
            .current_dir(&invocation.cwd)
            .env_clear()
            .envs(&invocation.env)
            .stdin(Stdio::null());
        // stdout and stderr share one pipe, so the output keeps the order the command wrote it in (two pipes read
        // by two tasks could swap chunks written back to back, like `echo out; echo err >&2`).
        let (reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
        let stderr_writer = writer.try_clone().map_err(|e| e.to_string())?;
        command.stdout(Stdio::from(writer)).stderr(Stdio::from(stderr_writer));
        #[cfg(unix)]
        command.process_group(0);
        let spawned = command.spawn();
        // Close this process's copies of the write end, so the reader sees the end once the command (and anything
        // it left running with the pipe) is gone.
        drop(command);
        let mut child = spawned.map_err(|e| e.to_string())?;
        let pid = child.id();
        #[cfg(windows)]
        let job = child.raw_handle().and_then(|process| windows_job::Job::assign(process as _));
        let info = ShellInfo {
            id: id.clone(),
            status: ShellStatus::Running,
            command: invocation.command.clone(),
            cwd: invocation.cwd.clone(),
            shell: invocation.shell.clone(),
            file: match prefix {
                Some(environment) => oc_machine::path::format(environment, &file.to_string_lossy()),
                None => file.to_string_lossy().into_owned(),
            },
            pid,
            exit: None,
            signal: None,
            metadata,
            time: ShellTime { started: crate::util::now_ms(), completed: None },
        };
        let (done, _) = watch::channel(None);
        let (deadline, mut deadline_rx) = watch::channel(None);
        let (stop, mut stop_rx) = watch::channel(None);
        let active = Arc::new(Active {
            info: Mutex::new(info.clone()),
            file: file.clone(),
            size: AtomicU64::new(0),
            newlines: AtomicU64::new(0),
            counting: Mutex::new(()),
            done,
            deadline,
            stop,
            ended: Mutex::new(None),
            pid,
            #[cfg(windows)]
            job,
            remote: None,
            error: Mutex::new(None),
            killed: Mutex::new(None),
        });
        self.commands.lock().insert(id.clone(), active.clone());
        if invocation.timeout > 0 {
            let _ = active.deadline.send(Some(tokio::time::Instant::now() + Duration::from_millis(invocation.timeout)));
        }

        let out = std::sync::Arc::new(Mutex::new(std::fs::File::create(&file).map_err(|e| e.to_string())?));
        let output_task = {
            let active = active.clone();
            let out = out.clone();
            tokio::task::spawn_blocking(move || {
                use std::io::{Read, Write};
                let mut reader = reader;
                let mut buffer = vec![0u8; 16 * 1024];
                loop {
                    match reader.read(&mut buffer) {
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let chunk = &buffer[..n];
                            let mut file = out.lock();
                            let _ = file.write_all(chunk);
                            let _counting = active.counting.lock();
                            let newlines = chunk.iter().filter(|b| **b == b'\n').count() as u64;
                            active.newlines.fetch_add(newlines, Ordering::SeqCst);
                            active.size.fetch_add(n as u64, Ordering::SeqCst);
                        }
                    }
                }
                let _ = out.lock().flush();
            })
        };

        let service = Arc::downgrade(self);
        let manager_active = active.clone();
        tokio::spawn(async move {
            let active = manager_active;
            // The process exit, the timeout and a stop race to record how the command ended (`Active::end`); the
            // first wins. A stop (a timeout is one) keeps its status but still records how the killed process exited.
            // The terminal status is applied only once captured output is complete (3bdab634e).
            let status = loop {
                let deadline = *deadline_rx.borrow();
                tokio::select! {
                    status = child.wait() => break status.ok(),
                    _ = async {
                        match deadline {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        // Timeout: record it (unless a stop already did), kill the process group, keep waiting for
                        // exit.
                        active.end(ShellStatus::Timeout);
                        kill_tree(&active);
                        let _ = active.deadline.send(None);
                        let status = child.wait().await.ok();
                        break status;
                    }
                    changed = stop_rx.changed() => {
                        let reason = *stop_rx.borrow();
                        // `stop` recorded it; a recorded stop always kills.
                        if let (Ok(()), Some(_)) = (changed, reason) {
                            kill_tree(&active);
                            let _ = active.deadline.send(None);
                            break child.wait().await.ok();
                        }
                    }
                    changed = deadline_rx.changed() => {
                        if changed.is_err() {
                            break child.wait().await.ok();
                        }
                    }
                }
            };
            active.end(ShellStatus::Exited);
            let _ = output_task.await;
            let snapshot = {
                let mut info = active.info.lock();
                if info.status == ShellStatus::Running {
                    // A timeout keeps its status and time but still records how the killed process exited.
                    let (ended, completed) = active.ended.lock().unwrap_or((ShellStatus::Exited, crate::util::now_ms()));
                    (info.status, info.time.completed) = (ended, Some(completed));
                    if let Some(status) = status {
                        match status.code() {
                            Some(code) => info.exit = Some(code as i64),
                            None => {
                                #[cfg(unix)]
                                {
                                    use std::os::unix::process::ExitStatusExt;
                                    info.signal = status.signal().map(signal_name);
                                }
                            }
                        }
                    }
                }
                info.clone()
            };
            if snapshot.status == ShellStatus::Running {
                return;
            }
            active.done.send_if_modified(|done| {
                if done.is_none() {
                    *done = Some(Ok(snapshot.clone()));
                    true
                } else {
                    false
                }
            });
            let Some(service) = service.upgrade() else { return };
            if !service.commands.lock().contains_key(&snapshot.id) {
                return;
            }
            service.emit(ShellEvent::Exited { id: snapshot.id.clone(), exit: snapshot.exit, status: snapshot.status, location: None });
            let evict: Vec<String> = {
                let mut order = service.exit_order.lock();
                order.push(snapshot.id.clone());
                let excess = order.len().saturating_sub(EXITED_LIMIT);
                order.iter().take(excess).cloned().collect()
            };
            for old in evict {
                service.remove_command(&old, false);
            }
        });
        self.emit(ShellEvent::Created { info: info.clone(), location: None });
        Ok(info)
    }

    /// Runs a prepared invocation on a paired machine (`machines` on): its worker writes the merged output to a file
    /// there (`spawnToFile`), which this server mirrors into its own output directory for reads. `info.file` names the
    /// machine's file, prefixed with the machine.
    pub async fn spawn_remote(
        self: &Arc<Self>,
        invocation: &ShellInvocation,
        metadata: Metadata,
        project_id: &str,
        machine: &crate::environment::MachineEnv,
    ) -> Result<ShellInfo, String> {
        self.start_remote(invocation, metadata, project_id, machine).await.map_err(|e| e.to_string())
    }

    /// [`ShellService::spawn_remote`], keeping the driver's error when the machine did not start the command, so the
    /// shell tool can tell an offline machine from a start the worker refused.
    pub async fn start_remote(
        self: &Arc<Self>,
        invocation: &ShellInvocation,
        metadata: Metadata,
        project_id: &str,
        machine: &crate::environment::MachineEnv,
    ) -> Result<ShellInfo, RemoteStartError> {
        let id = oc_schema::id::shell();
        let home = machine.home().ok();
        let storage = remote_storage_path(machine.rules().windows, home.as_deref(), &invocation.cwd, project_id, &id);
        let dir = self.output_dir(project_id);
        std::fs::create_dir_all(&dir).map_err(|e| RemoteStartError::Local(e.to_string()))?;
        let file = dir.join(format!("{id}.out"));
        let out = std::fs::File::create(&file).map_err(|e| RemoteStartError::Local(e.to_string()))?;
        let mut argv = vec![invocation.shell.clone()];
        argv.extend(super::select::args(&invocation.shell, &invocation.command));
        let mut env: Vec<(String, String)> = invocation.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        env.sort();
        let spawn = oc_machine::driver::Spawn {
            argv,
            cwd: invocation.cwd.clone(),
            env,
            stdin: false,
            kill_signal: None,
            output_file: Some(storage.clone()),
        };
        let process = Arc::new(machine.driver.spawn(spawn).await.map_err(RemoteStartError::Machine)?);
        self.sweep_remote(machine, &storage);
        let info = ShellInfo {
            id: id.clone(),
            status: ShellStatus::Running,
            command: invocation.command.clone(),
            cwd: invocation.cwd.clone(),
            shell: invocation.shell.clone(),
            file: oc_machine::path::format(&machine.id, &storage),
            pid: u32::try_from(process.pid).ok().filter(|pid| *pid > 0),
            exit: None,
            signal: None,
            metadata,
            time: ShellTime { started: crate::util::now_ms(), completed: None },
        };
        let (done, _) = watch::channel(None);
        let (deadline, mut deadline_rx) = watch::channel(None);
        let (stop, mut stop_rx) = watch::channel(None);
        let active = Arc::new(Active {
            info: Mutex::new(info.clone()),
            file: file.clone(),
            size: AtomicU64::new(0),
            newlines: AtomicU64::new(0),
            counting: Mutex::new(()),
            done,
            deadline,
            stop,
            ended: Mutex::new(None),
            pid: None,
            #[cfg(windows)]
            job: None,
            remote: Some(Remote { machine: machine.clone(), path: storage.clone(), process: process.clone() }),
            error: Mutex::new(None),
            killed: Mutex::new(None),
        });
        self.commands.lock().insert(id.clone(), active.clone());
        if invocation.timeout > 0 {
            let _ = active.deadline.send(Some(tokio::time::Instant::now() + Duration::from_millis(invocation.timeout)));
        }

        // Follows the machine's file into the local mirror while the command runs, then reads the rest once it exits.
        let (exited_tx, exited_rx) = watch::channel(None::<u64>);
        let mirror_task = {
            let active = active.clone();
            let machine = machine.clone();
            let storage = storage.clone();
            tokio::spawn(async move { mirror(active, machine, storage, out, exited_rx).await })
        };

        let service = Arc::downgrade(self);
        let manager_active = active.clone();
        tokio::spawn(async move {
            let active = manager_active;
            let exit = loop {
                let deadline = *deadline_rx.borrow();
                tokio::select! {
                    exit = process.exit() => break exit,
                    _ = async {
                        match deadline {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        active.end(ShellStatus::Timeout);
                        kill_tree(&active);
                        let _ = active.deadline.send(None);
                        break process.exit().await;
                    }
                    changed = stop_rx.changed() => {
                        let reason = *stop_rx.borrow();
                        if let (Ok(()), Some(_)) = (changed, reason) {
                            kill_tree(&active);
                            let _ = active.deadline.send(None);
                            break process.exit().await;
                        }
                    }
                    changed = deadline_rx.changed() => {
                        if changed.is_err() {
                            break process.exit().await;
                        }
                    }
                }
            };
            match &exit {
                Ok(exit) => {
                    active.end(ShellStatus::Exited);
                    if let Some(error) = exit.output_error.clone() {
                        *active.error.lock() = Some(error);
                    }
                    let _ = exited_tx.send(Some(exit.bytes));
                }
                Err(error) => {
                    // A process the machine lost ends killed, with what it wrote before.
                    tracing::warn!(id = %active.info.lock().id, error = %error, "lost a shell command's process");
                    active.end(ShellStatus::Killed);
                    *active.killed.lock() = Some("Command was killed".into());
                    let _ = exited_tx.send(Some(active.size.load(Ordering::SeqCst)));
                }
            }
            let _ = mirror_task.await;
            if let Ok(exit) = &exit
                && let Some(lines) = exit.lines
            {
                let _counting = active.counting.lock();
                active.newlines.store(lines, Ordering::SeqCst);
            }
            let snapshot = {
                let mut info = active.info.lock();
                if info.status == ShellStatus::Running {
                    let (ended, completed) = active.ended.lock().unwrap_or((ShellStatus::Exited, crate::util::now_ms()));
                    (info.status, info.time.completed) = (ended, Some(completed));
                    if let Ok(exit) = &exit {
                        info.exit = exit.code;
                        if exit.code.is_none() {
                            info.signal = exit.signal.clone();
                        }
                    }
                }
                info.clone()
            };
            if snapshot.status == ShellStatus::Running {
                return;
            }
            active.done.send_if_modified(|done| {
                if done.is_none() {
                    *done = Some(Ok(snapshot.clone()));
                    true
                } else {
                    false
                }
            });
            let Some(service) = service.upgrade() else { return };
            if !service.commands.lock().contains_key(&snapshot.id) {
                return;
            }
            service.emit(ShellEvent::Exited { id: snapshot.id.clone(), exit: snapshot.exit, status: snapshot.status, location: None });
            let evict: Vec<String> = {
                let mut order = service.exit_order.lock();
                order.push(snapshot.id.clone());
                let excess = order.len().saturating_sub(EXITED_LIMIT);
                order.iter().take(excess).cloned().collect()
            };
            for old in evict {
                service.remove_command(&old, false);
            }
        });
        self.emit(ShellEvent::Created { info: info.clone(), location: None });
        Ok(info)
    }

    /// `scheduleRemoteSweep`: at most hourly per machine directory, deletes the expired output files there, keeping
    /// the new command's and every known command's.
    fn sweep_remote(&self, machine: &crate::environment::MachineEnv, storage: &str) {
        let rules = machine.rules();
        let dir = rules.dirname(storage);
        let key = format!("{}\0{dir}", machine.id);
        let now = crate::util::now_ms();
        {
            let mut swept = REMOTE_SWEEPS.lock();
            if swept.get(&key).is_some_and(|at| now.saturating_sub(*at) < 3_600_000) {
                return;
            }
            swept.insert(key, now);
        }
        let mut keep: std::collections::HashSet<String> = self.commands.lock().keys().map(|id| format!("{id}.out")).collect();
        keep.insert(rules.basename(storage));
        let driver = machine.driver.clone();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        runtime.spawn(async move {
            let sweep = async {
                let Ok(entries) = driver.list(&dir).await else { return };
                let mut names: Vec<String> = entries
                    .into_iter()
                    .filter(|e| e.kind == oc_machine::wire::FileType::File && output_file_name(&e.name) && !keep.contains(&e.name))
                    .map(|e| e.name)
                    .collect();
                names.sort();
                names.truncate(250);
                let cutoff = crate::util::now_ms().saturating_sub(RETENTION.as_millis() as u64) as f64;
                for name in names {
                    let file = rules.join(&dir, &name);
                    let Ok(info) = driver.stat(&file).await else { continue };
                    if info.kind != oc_machine::wire::FileType::File || info.mtime_ms >= cutoff {
                        continue;
                    }
                    let _ = driver.remove(&file).await;
                }
            };
            let _ = tokio::time::timeout(Duration::from_secs(10), sweep).await;
        });
    }

    /// Hourly sweep of `<data>/shell/*/sh_*.out` files older than 7 days.
    pub fn cleanup(data: &Path) {
        crate::tool_output::retention_cleanup(&Self::output_files(data), RETENTION);
    }

    /// [`ShellService::cleanup`], keeping the files of commands the daemon still runs and forgetting finished
    /// daemon processes whose file is gone or that ended long ago (`Shell.cleanup`). Never starts the daemon.
    pub async fn cleanup_all(&self) {
        match self.daemon.get() {
            Some(daemon) => daemon.cleanup(RETENTION).await,
            None => {
                let data = self.data.clone();
                let _ = tokio::task::spawn_blocking(move || Self::cleanup(&data)).await;
            }
        }
    }

    /// Every `<data>/shell/*/sh_*.out` file.
    pub fn output_files(data: &Path) -> Vec<PathBuf> {
        let directory = data.join(DIRECTORY);
        let re = regex::Regex::new(r"^sh_[0-9a-f]{12}.*\.out$").unwrap();
        let mut files = Vec::new();
        if let Ok(projects) = std::fs::read_dir(&directory) {
            for project in projects.flatten().filter(|p| p.file_type().map(|t| t.is_dir()).unwrap_or(false)) {
                if let Ok(entries) = std::fs::read_dir(project.path()) {
                    for entry in entries.flatten() {
                        if entry.file_type().map(|t| t.is_file()).unwrap_or(false) && re.is_match(&entry.file_name().to_string_lossy()) {
                            files.push(entry.path());
                        }
                    }
                }
            }
        }
        files
    }
}

/// One page of output from `bytes`, the file's bytes from `offset` (up to three bytes before the cursor `start`) to at
/// most three bytes past `start + limit`: the decoded page and the cursor after it.
fn output_page(bytes: &[u8], offset: u64, start: u64, limit: u64, running: bool) -> (String, u64) {
    let (first, end) = page_bounds(bytes, offset, start, limit, running);
    let output = if end > first { String::from_utf8_lossy(&bytes[first..end]).into_owned() } else { String::new() };
    (output, offset + first.max(end) as u64)
}

/// Where a page of `bytes` (as for [`output_page`]) starts and ends, in `bytes`.
fn page_bounds(bytes: &[u8], offset: u64, start: u64, limit: u64, running: bool) -> (usize, usize) {
    let from = ((start - offset) as usize).min(bytes.len());
    let to = bytes.len().min(from.saturating_add(limit.min(usize::MAX as u64) as usize));
    let first = split_character(bytes, from, running).and_then(|split| split.end).unwrap_or(from);
    let last = split_character(bytes, to, running);
    // Keep the usual limit unless even the first complete character would not fit.
    let end = match last {
        Some(Split { start, end: Some(end) }) if start == first => end,
        Some(split) => split.start,
        None => to,
    };
    (first, end)
}

/// A UTF-8 character crossing a byte offset: where it starts, and where it ends (none for a valid prefix at a live
/// end of output).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Split {
    pub(super) start: usize,
    pub(super) end: Option<usize>,
}

/// `splitCharacter`: the character crossing `cut`, if a well-formed one does.
pub(super) fn split_character(bytes: &[u8], cut: usize, running: bool) -> Option<Split> {
    for start in (cut.saturating_sub(3)..cut).rev() {
        let lead = bytes[start];
        if lead & 0xc0 == 0x80 {
            continue;
        }
        if !(0xc2..=0xf4).contains(&lead) {
            return None;
        }
        let end = start + if lead < 0xe0 { 2 } else if lead < 0xf0 { 3 } else { 4 };
        if end <= cut {
            return None;
        }
        if end <= bytes.len() {
            return std::str::from_utf8(&bytes[start..end]).is_ok().then_some(Split { start, end: Some(end) });
        }
        // A valid prefix of a character: what a streaming decoder holds back without a replacement.
        let prefix = &bytes[start..];
        let valid = match std::str::from_utf8(prefix) {
            Ok(_) => true,
            Err(error) => error.valid_up_to() == 0 && error.error_len().is_none(),
        };
        return (running && valid).then_some(Split { start, end: None });
    }
    None
}

/// `path.resolve(directory, cwd)`: lexical, no symlinks resolved.
fn resolve(directory: &str, cwd: &str) -> String {
    let joined = Path::new(directory).join(cwd);
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::ParentDir => {
                if out.parent().is_some() {
                    out.pop();
                }
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out.to_string_lossy().into_owned()
}

/// When each machine's output directory was last swept, by `machine\0dir`.
static REMOTE_SWEEPS: std::sync::LazyLock<Mutex<HashMap<String, u64>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// `OUTPUT_FILE_PATTERN`: `sh_` and twelve hex digits, ending `.out`.
fn output_file_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("sh_") else { return false };
    rest.len() >= 12 + 4 && rest.as_bytes()[..12].iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) && name.ends_with(".out")
}

/// `ShellCapture.remoteStoragePath`: where a machine's command writes its output. Under the home's cache on POSIX
/// (project-scoped under `/tmp` without a home, or when it is `/`), the user's temp on Windows (the cwd's drive, or
/// `C:\`, without a home).
pub fn remote_storage_path(windows: bool, home: Option<&str>, cwd: &str, project_id: &str, id: &str) -> String {
    let rules = oc_machine::path::Rules { windows };
    let name = format!("{id}.out");
    if windows {
        if let Some(home) = home.filter(|h| !h.is_empty()) {
            return rules.join(&rules.join(&rules.join(&rules.join(&rules.join(home, "AppData"), "Local"), "Temp"), "opencode-shell"), &name);
        }
        let root = rules.root(cwd);
        let root = if root.len() > 2 { root } else { "C:\\".to_string() };
        return rules.join(&rules.join(&root, &format!("opencode-shell-{project_id}")), &name);
    }
    match home.filter(|h| !h.is_empty() && *h != "/") {
        Some(home) => rules.join(home, &format!(".cache/opencode/shell/{name}")),
        None => format!("/tmp/opencode-shell-{project_id}/{name}"),
    }
}

/// Copies a machine command's output file into its local mirror: new bytes as they appear while it runs, then all of
/// them up to the size its exit reports. A read that keeps failing after the exit is recorded as the output error.
async fn mirror(
    active: Arc<Active>,
    machine: crate::environment::MachineEnv,
    storage: String,
    out: std::fs::File,
    mut exited: watch::Receiver<Option<u64>>,
) {
    use std::io::Write;
    const CHUNK: u64 = 4 * 1024 * 1024;
    const RETRIES: [u64; 4] = [100, 200, 400, 800];
    let mut out = out;
    let mut offset = 0u64;
    let mut failures = 0usize;
    loop {
        let total = *exited.borrow();
        if total.is_some_and(|total| offset >= total) {
            break;
        }
        let length = total.map_or(CHUNK, |total| (total - offset).min(CHUNK));
        match machine.driver.read(&storage, Some((offset, length))).await {
            Ok((_, bytes)) if !bytes.is_empty() => {
                failures = 0;
                let _ = out.write_all(&bytes);
                let _ = out.flush();
                let _counting = active.counting.lock();
                active.newlines.fetch_add(bytes.iter().filter(|b| **b == b'\n').count() as u64, Ordering::SeqCst);
                active.size.fetch_add(bytes.len() as u64, Ordering::SeqCst);
                offset += bytes.len() as u64;
                continue;
            }
            Ok(_) => {
                // Nothing new although the exit counted more: the machine may not have the last bytes in the file yet,
                // so the read is tried again a few times before the file is taken as shorter than it said.
                if total.is_some() {
                    if failures < RETRIES.len() {
                        tokio::time::sleep(Duration::from_millis(RETRIES[failures])).await;
                        failures += 1;
                        continue;
                    }
                    break;
                }
            }
            Err(error) => {
                if total.is_some() {
                    let retry = error.is_transient() && failures < RETRIES.len();
                    if !retry {
                        let mut recorded = active.error.lock();
                        if recorded.is_none() {
                            *recorded = Some(match &error {
                                oc_machine::driver::FileError::NotFound { .. } => "output file not found".into(),
                                oc_machine::driver::FileError::WrongKind { .. } => "output path is not a file".into(),
                                oc_machine::driver::FileError::Failed { cause: Some(cause), .. } => cause.to_string(),
                                other => other.to_string(),
                            });
                        }
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(RETRIES[failures])).await;
                    failures += 1;
                    continue;
                }
            }
        }
        // Wait a little for more output, or for the exit.
        let _ = tokio::time::timeout(Duration::from_millis(150), exited.changed()).await;
    }
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// The capture of a daemon command's file: the daemon's line count when it reported one, the file's size, and why it
/// was killed when nothing of its own tells.
fn daemon_capture(run: &Run, file: &str, max_lines: usize, max_bytes: usize, redactor: Option<&crate::redact::Redactor>) -> super::result::Capture {
    let path = PathBuf::from(file);
    let written = file_size(&path);
    let read = move |start: u64, length: u64| read_range(&path, start, length).unwrap_or_default();
    let store = Store {
        written,
        newlines: run.output_lines(),
        error: run.output_error(),
        running: run.info().status == ShellStatus::Running,
        read: &read,
        redactor,
    };
    let mut capture = super::result::capture(&store, max_lines, max_bytes, file);
    capture.killed = run.killed();
    capture
}

fn read_range(path: &Path, start: u64, length: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut buffer = Vec::with_capacity(length as usize);
    file.take(length).read_to_end(&mut buffer)?;
    Ok(buffer)
}

/// shell-daemon.test.ts (2.3.1, #63984): pages keep UTF-8 characters whole on both edges.
#[cfg(test)]
mod page_tests {
    use super::output_page;

    /// `shell.output(id, {cursor, limit})` over a file holding `file`.
    fn page(file: &[u8], cursor: u64, limit: u64, running: bool) -> (String, u64) {
        let size = file.len() as u64;
        if cursor >= size {
            return (String::new(), size);
        }
        if limit == 0 {
            return (String::new(), cursor);
        }
        let offset = cursor.saturating_sub(3);
        let end = size.min(cursor + limit + 3);
        output_page(&file[offset as usize..end as usize], offset, cursor, limit, running)
    }

    #[test]
    fn pages_at_utf8_boundaries_with_byte_cursors() {
        let prefix = "a".repeat(65535);
        for c in ["é", "€", "😀"] {
            let text = format!("{prefix}{c}\u{FEFF}z");
            let bytes = text.as_bytes();
            let (first, cursor) = page(bytes, 0, 65536, true);
            assert_eq!(cursor, prefix.len() as u64);
            let (rest, end) = page(bytes, cursor, 65536, true);
            assert_eq!(format!("{first}{rest}"), text);
            assert_eq!(end, bytes.len() as u64);
            assert_eq!(page(bytes, cursor, 1, true), (c.to_string(), cursor + c.len() as u64));
            assert_eq!(page(bytes, cursor + 1, 65536, true), ("\u{FEFF}z".to_string(), bytes.len() as u64));
        }
        assert_eq!(page(&[b'a'; 65537], 65536, 0, true), (String::new(), 65536));
    }

    #[test]
    fn retries_an_incomplete_live_character_and_consumes_malformed_bytes_at_exit() {
        let start = [0xff, 0xf0, 0x9f];
        assert_eq!(page(&start, 0, 65536, true), ("\u{FFFD}".to_string(), 1));
        assert_eq!(page(&start, 1, 1, true), (String::new(), 1));
        let more = [0xff, 0xf0, 0x9f, 0x98, 0x80, 0xe0, 0x80, 0xe2];
        assert_eq!(page(&more, 1, 65536, true), ("😀\u{FFFD}\u{FFFD}".to_string(), 7));
        assert_eq!(page(&more, 7, 65536, false), ("\u{FFFD}".to_string(), 8));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// `remoteStoragePath`: under the machine's own home, else a folder named for the project.
    #[test]
    fn a_machine_command_writes_its_output_under_the_machine_home() {
        let id = "sh_0123456789ab";
        assert_eq!(remote_storage_path(false, Some("/home/me"), "/work", "prj", id), "/home/me/.cache/opencode/shell/sh_0123456789ab.out");
        assert_eq!(remote_storage_path(false, None, "/work", "prj", id), "/tmp/opencode-shell-prj/sh_0123456789ab.out");
        assert_eq!(remote_storage_path(false, Some("/"), "/work", "prj", id), "/tmp/opencode-shell-prj/sh_0123456789ab.out");
        assert_eq!(
            remote_storage_path(true, Some("C:\\Users\\me"), "D:\\work", "prj", id),
            "C:\\Users\\me\\AppData\\Local\\Temp\\opencode-shell\\sh_0123456789ab.out"
        );
        assert_eq!(remote_storage_path(true, None, "D:\\work", "prj", id), "D:\\opencode-shell-prj\\sh_0123456789ab.out");
        assert_eq!(remote_storage_path(true, None, "work", "prj", id), "C:\\opencode-shell-prj\\sh_0123456789ab.out");
    }

    fn invocation(command: &str, cwd: &Path, timeout: u64) -> ShellInvocation {
        ShellInvocation {
            command: command.into(),
            cwd: cwd.to_string_lossy().into_owned(),
            timeout,
            shell: "/bin/sh".into(),
            env: std::env::vars().collect(),
        }
    }

    #[tokio::test]
    async fn runs_and_captures() {
        let dir = tempfile::tempdir().unwrap();
        let service = ShellService::new(dir.path().to_path_buf(), None);
        let info = service.spawn(&invocation("echo hi; echo err 1>&2; exit 3", dir.path(), 0), Metadata::new(), "proj").await.unwrap();
        assert!(info.id.starts_with("sh_"));
        let result = service.result(&info, 2000, 51200).await;
        assert_eq!(result.info.status, ShellStatus::Exited);
        assert_eq!(result.info.exit, Some(3));
        let capture = result.capture.unwrap();
        assert_eq!(capture.output, "hi\nerr\n");
        assert!(!capture.truncated);
    }

    /// stdout and stderr written back to back keep their order (they share one pipe).
    #[tokio::test]
    async fn interleaved_stdout_and_stderr_keep_their_order() {
        let dir = tempfile::tempdir().unwrap();
        let service = ShellService::new(dir.path().to_path_buf(), None);
        let script = "i=0; while [ $i -lt 300 ]; do echo out$i; echo err$i 1>&2; i=$((i+1)); done";
        let info = service.spawn(&invocation(script, dir.path(), 0), Metadata::new(), "p").await.unwrap();
        let result = service.result(&info, 5000, 1 << 20).await;
        let expected: String = (0..300).map(|i| format!("out{i}\nerr{i}\n")).collect();
        assert_eq!(result.capture.unwrap().output, expected);
    }

    #[tokio::test]
    async fn times_out() {
        let dir = tempfile::tempdir().unwrap();
        let service = ShellService::new(dir.path().to_path_buf(), None);
        let info = service.spawn(&invocation("echo start; sleep 5", dir.path(), 200), Metadata::new(), "p").await.unwrap();
        let result = service.result(&info, 2000, 51200).await;
        assert_eq!(result.info.status, ShellStatus::Timeout);
        assert_eq!(result.capture.unwrap().output, "start\n");
        // #62141: a timeout still records how the killed process exited.
        assert_eq!((result.info.exit, result.info.signal.as_deref()), (None, Some("SIGTERM")));
    }

    /// tool-shell.test.ts truncation cases (#62141) through the real output file, stdout and stderr together.
    #[tokio::test]
    async fn truncated_capture_counts_whole_lines() {
        let dir = tempfile::tempdir().unwrap();
        let service = ShellService::new(dir.path().to_path_buf(), None);
        let lines: Vec<String> = (1..=10).map(|i| format!("{i}{}", "x".repeat(10 * 1024 - i.to_string().len()))).collect();
        std::fs::write(dir.path().join("long.txt"), lines.join("\n") + "\n").unwrap();
        std::fs::write(dir.path().join("line.txt"), format!("head\n{}", "x".repeat(200 * 1024))).unwrap();
        let info = service.spawn(&invocation("cat long.txt", dir.path(), 0), Metadata::new(), "p").await.unwrap();
        let capture = service.result(&info, 2000, 51200).await.capture.unwrap();
        // 2.4.5 (#67159): the start and the end, around a note on what was cut.
        assert!(capture.output.starts_with(&format!("{}\n{}\n\n[lines 3-8 of 10 cut (60 KB); full output saved to ", lines[0], lines[1])));
        assert!(capture.output.ends_with(&format!("]\n\n{}\n{}", lines[8], lines[9])));
        let info = service.spawn(&invocation("cat line.txt 1>&2", dir.path(), 0), Metadata::new(), "p").await.unwrap();
        let capture = service.result(&info, 2000, 51200).await.capture.unwrap();
        assert!(capture.output.starts_with(&format!("head\n{}\n\n[part of line 2 of 2 cut (150 KB); ", "x".repeat(51200 / 2 - 5))));
        assert!(capture.output.ends_with(&format!("]\n\n{}", "x".repeat(51200 / 2))));
        // An evicted command keeps its output file (2.4.5, #67666); an explicit remove deletes it.
        let first = service.spawn(&invocation("echo first", dir.path(), 0), Metadata::new(), "p").await.unwrap();
        service.wait(&first.id).await.unwrap();
        let mut last = first.clone();
        for index in 0..EXITED_LIMIT {
            let info = service.spawn(&invocation(&format!("echo {index}"), dir.path(), 0), Metadata::new(), "p").await.unwrap();
            service.wait(&info.id).await.unwrap();
            last = info;
        }
        for _ in 0..200 {
            if service.get(&first.id).is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(service.get(&first.id).is_err());
        assert!(Path::new(&first.file).exists());
        service.remove(&last.id).unwrap();
        assert!(!Path::new(&last.file).exists());
    }

    /// shell.test.ts "passes an unmatched zsh glob through to the command" (#62141).
    #[tokio::test]
    async fn zsh_passes_unmatched_globs_through() {
        let Some(zsh) = crate::util::which("zsh", None) else { return };
        let dir = tempfile::tempdir().unwrap();
        let service = ShellService::new(dir.path().to_path_buf(), None);
        let mut run = invocation("echo opencode-missing-*.nope; echo after", dir.path(), 0);
        run.shell = zsh.to_string_lossy().into_owned();
        let info = service.spawn(&run, Metadata::new(), "p").await.unwrap();
        let result = service.result(&info, 2000, 51200).await;
        assert_eq!((result.capture.unwrap().output.as_str(), result.info.exit), ("opencode-missing-*.nope\nafter\n", Some(0)));
    }

    #[tokio::test]
    async fn removal_reports_killed() {
        let dir = tempfile::tempdir().unwrap();
        let service = ShellService::new(dir.path().to_path_buf(), None);
        let info = service.spawn(&invocation("sleep 5", dir.path(), 0), Metadata::new(), "p").await.unwrap();
        let s2 = service.clone();
        let id = info.id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            s2.remove(&id).unwrap();
        });
        let result = service.result(&info, 2000, 51200).await;
        assert_eq!(result.info.status, ShellStatus::Killed);
        assert!(result.capture.is_none());
    }

    // ce15cd882: removing a running command publishes its exit as killed before the deletion; an exited one
    // only publishes the deletion.
    #[tokio::test]
    async fn removal_publishes_killed_before_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let events: Arc<Mutex<Vec<ShellEvent>>> = Arc::default();
        let sink = events.clone();
        let service = ShellService::new(dir.path().to_path_buf(), Some(Arc::new(move |e| sink.lock().push(e))));
        let running = service.spawn(&invocation("sleep 5", dir.path(), 0), Metadata::new(), "p").await.unwrap();
        service.remove(&running.id).unwrap();
        let done = service.spawn(&invocation("true", dir.path(), 0), Metadata::new(), "p").await.unwrap();
        service.wait(&done.id).await.unwrap();
        service.remove(&done.id).unwrap();
        let kinds: Vec<String> = events
            .lock()
            .iter()
            .map(|e| match e {
                ShellEvent::Created { info, .. } => format!("created {}", info.id == running.id),
                ShellEvent::Exited { id, status, .. } => format!("exited {} {status:?}", *id == running.id),
                ShellEvent::Deleted { id, .. } => format!("deleted {}", *id == running.id),
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["created true", "exited true Killed", "deleted true", "created false", "exited false Exited", "deleted false"]
        );
    }

    // 3bdab634e: a timed-out command reports its terminal status (and keeps the time it timed out) only once
    // output capture is complete, and retiming it after the end is ignored.
    #[tokio::test]
    async fn timeout_is_recorded_when_the_command_ends() {
        let dir = tempfile::tempdir().unwrap();
        let service = ShellService::new(dir.path().to_path_buf(), None);
        let info = service.spawn(&invocation("echo start; sleep 5", dir.path(), 100), Metadata::new(), "p").await.unwrap();
        let ended = service.wait(&info.id).await.unwrap();
        assert_eq!(ended.status, ShellStatus::Timeout);
        assert!(ended.time.completed.is_some());
        assert_eq!(service.timeout(&info.id, 60_000).unwrap().status, ShellStatus::Timeout);
        assert_eq!(service.get(&info.id).unwrap(), ended);
    }
}
