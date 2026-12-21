//! The background service: CLI-owned service config (`cli/src/services/service-config.ts`), the
//! client-side discovery contract (`client/src/effect/service.ts`, `service-probe.ts`,
//! `service-contender.ts`, `pty-handoff.ts`) and termination.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use oc_server::service::{Registration, read_registration};
use oc_util::Global;
use oc_util::version::{CHANNEL, VERSION};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::client::{Client, Endpoint, Req};

// ---------------------------------------------------------------------------------------------
// timing (`service-timing.ts`)

pub const POLL: Duration = Duration::from_millis(25);
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(2_000);
/// The handoff saves running Code Mode scripts before it answers, so it gets a little longer than a regular request
/// (2.4.6 `HANDOFF_TIMEOUT`, at least this).
pub const HANDOFF_TIMEOUT: Duration = Duration::from_millis(3_000);
pub const SPAWN_DELAY: Duration = Duration::from_millis(5_000);
pub const MAX_SPAWN_DELAY: Duration = Duration::from_millis(30_000);
pub const ENSURE_LIMIT: Duration = Duration::from_millis(120_000);
pub const STOP_POLL: Duration = Duration::from_millis(50);
/// After SIGTERM, a service has this long to tear down before it reports what is stuck and exits
/// (`shutdownDeadline`, the same as [`crate::shutdown::DEADLINE`]).
pub const SHUTDOWN_DEADLINE: Duration = Duration::from_millis(10_000);
/// How long a service then takes to flush its logs before it exits (`shutdownLogFlush`).
pub const SHUTDOWN_LOG_FLUSH: Duration = Duration::from_millis(1_500);
/// Give a stopping service its whole shutdown deadline before SIGKILL cuts its teardown short (2.6.4, #69720).
pub const STOP_ATTEMPTS: usize = ((SHUTDOWN_DEADLINE.as_millis() + SHUTDOWN_LOG_FLUSH.as_millis()).div_ceil(STOP_POLL.as_millis())) as usize;

// ---------------------------------------------------------------------------------------------
// service config

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Remote {
    pub route: String,
}

/// `ServiceConfig.Info` (keys serialized in schema order).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServiceInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<Remote>,
    /// Set once remote access was accepted or had been on, so turning it on again doesn't ask twice.
    #[serde(default, rename = "remoteAccepted", skip_serializing_if = "Option::is_none")]
    pub remote_accepted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cors: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<IndexMap<String, String>>,
}

/// A path into the config as Effect Schema prints it: `["remote"]["route"]`, `["cors"][0]`.
fn issue_at(message: &str, path: &[Value]) -> String {
    let at: String = path.iter().map(|p| format!("[{p}]")).collect();
    format!("{message}\n  at {at}")
}

/// `Schema.decodeUnknownResult(Info, { errors: "all" })`: every issue in the schema's field order, each with its
/// path, the way Effect Schema formats them (`<message>\n  at ["key"]`, one after another).
fn info_issues(v: &Value) -> Vec<String> {
    let Some(o) = v.as_object() else { return vec!["Expected object".into()] };
    let key = |k: &str| Value::String(k.into());
    let mut issues = Vec::new();
    for name in ["disabled", "remote", "remoteAccepted", "hostname", "port", "password", "cors", "env"] {
        let Some(x) = o.get(name) else { continue };
        let at = [key(name)];
        let expected = match name {
            "disabled" if !x.is_boolean() => "boolean",
            "remote" | "env" if !x.is_object() => "object",
            "remoteAccepted" if *x != Value::Bool(true) => "true",
            "hostname" | "password" if !x.is_string() => "string",
            "port" if !x.is_number() => "number",
            "cors" if !x.is_array() => "array",
            _ => "",
        };
        if !expected.is_empty() {
            issues.push(issue_at(&format!("Expected {expected} | undefined"), &at));
            continue;
        }
        match name {
            "remote" => match x.get("route") {
                None => issues.push(issue_at("Missing key", &[key("remote"), key("route")])),
                Some(route) if !route.is_string() => issues.push(issue_at("Expected string", &[key("remote"), key("route")])),
                _ => {}
            },
            "port" => {
                let p = x.as_f64().unwrap_or_default();
                if p.fract() != 0.0 {
                    issues.push(issue_at("Expected an integer", &at));
                }
                if p < 1.0 {
                    issues.push(issue_at("Expected a value greater than or equal to 1", &at));
                }
                if p > 65_535.0 {
                    issues.push(issue_at("Expected a value less than or equal to 65535", &at));
                }
            }
            "cors" => {
                for (i, _) in x.as_array().into_iter().flatten().enumerate().filter(|(_, item)| !item.is_string()) {
                    issues.push(issue_at("Expected string", &[key("cors"), Value::from(i)]));
                }
            }
            "env" => {
                for (k, _) in x.as_object().into_iter().flatten().filter(|(_, value)| !value.is_string()) {
                    issues.push(issue_at("Expected string", &[key("env"), key(k)]));
                }
            }
            _ => {}
        }
    }
    issues
}

/// Decode `ServiceConfig.Info` from the file's text, or say what is wrong with it.
fn decode_info(text: &str) -> Result<ServiceInfo, String> {
    let mut v: Value = serde_json::from_str(text).map_err(|_| "Expected a valid JSON string".to_string())?;
    let issues = info_issues(&v);
    if !issues.is_empty() {
        return Err(issues.join("\n"));
    }
    // A whole number written with an exponent (`1e3`) is still an integer port.
    if let Some(p) = v.get("port").and_then(Value::as_f64) {
        v["port"] = Value::from(p as i64);
    }
    serde_json::from_value(v).map_err(|e| e.to_string())
}

/// The legacy form with `"remote": true|false`.
fn decode_legacy(text: &str) -> Option<(ServiceInfo, bool)> {
    let mut v: Value = serde_json::from_str(text).ok()?;
    let remote = v.as_object_mut()?.remove("remote")?.as_bool()?;
    let info = decode_info(&v.to_string()).ok()?;
    Some((info, remote))
}

/// `ServiceConfig.InvalidError`: a config file that is not a valid service config. Nothing reads past it or writes
/// over it; the command fails with it, printed the way Bun inspects the error (without its stack frames).
pub fn invalid_config(path: &Path, issue: &str) -> anyhow::Error {
    anyhow::Error::new(crate::remote_tunnel::Inspected(format!(
        "ServiceConfig.InvalidError: Invalid service config at {}: {issue}",
        path.display()
    )))
}

pub fn filename(channel: &str) -> String {
    oc_server::service::service_file_name(channel)
}

/// `ServiceConfig.storageKey` (2.6.4, #70890): the TUI keeps an explicit `--server`'s tabs and terminal selections
/// apart, keyed by the SHA-256 of its origin and path. Explicit connections to the registered service share the
/// managed TUI's layout (no key).
pub fn storage_key(state: &Path, server: &str, channel: &str) -> anyhow::Result<Option<String>> {
    let url = url::Url::parse(server).map_err(|_| anyhow::anyhow!("TypeError: Invalid URL: {server}"))?;
    let address = format!("{}{}", url.origin().ascii_serialization(), url.path().trim_end_matches('/'));
    let registration = oc_server::service::read_registration(&state.join(filename(channel)));
    if registration.is_some_and(|r| r.url.trim_end_matches('/') == address) {
        return Ok(None);
    }
    Ok(Some(oc_util::hash::sha256(&address)))
}

pub fn default_port(channel: &str) -> u16 {
    oc_server::service::default_service_port(channel)
}

fn legacy_filename(channel: &str) -> Option<String> {
    if channel == "latest" || channel == "local" {
        return None;
    }
    Some(format!("service-{}.json", oc_util::hash::fast(channel)))
}

/// `versionBelongsToChannel`
pub fn version_belongs_to_channel(version: Option<&str>, channel: &str, installed: &str) -> bool {
    let Some(version) = version else { return false };
    if version == installed {
        return true;
    }
    let prefix = format!("0.0.0-{channel}-");
    let Some(rest) = version.strip_prefix(&prefix) else { return false };
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^\d+(?:\.\d+)?$").unwrap());
    RE.is_match(rest)
}

fn write_private_new(path: &Path, text: &str) {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    if let Ok(mut f) = o.open(path) {
        use std::io::Write;
        let _ = f.write_all(text.as_bytes());
    }
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    use std::io::Write;
    o.open(path)?.write_all(text.as_bytes())
}

fn random_route() -> String {
    let mut b = [0u8; 8];
    rand::fill(&mut b);
    hex::encode(b)
}

/// CLI binding of the service operations (`ServiceConfig.options()` + paths).
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    pub global: Global,
    pub channel: String,
}

/// `Service.EnsureOptions`
#[derive(Debug, Clone, Default)]
pub struct EnsureOptions {
    pub file: PathBuf,
    pub version: Option<String>,
    pub env: IndexMap<String, String>,
    pub command: Vec<String>,
}

impl ServiceConfig {
    pub fn new(global: &Global) -> Self {
        ServiceConfig { global: global.clone(), channel: CHANNEL.to_string() }
    }

    pub fn config_file(&self) -> PathBuf {
        self.global.config.join(filename(&self.channel))
    }

    pub fn registration_file(&self) -> PathBuf {
        self.global.state.join(filename(&self.channel))
    }

    /// `registrationFile()`: the registration file, after the legacy registrations migrate. It never reads the
    /// service config, so `service status`, `service stop` and `debug heap-dump` work whatever that holds.
    pub fn registration_file_migrated(&self) -> PathBuf {
        let file = self.registration_file();
        let name = filename(&self.channel);
        let mut legacy = vec![];
        if let Some(l) = legacy_filename(&self.channel) {
            legacy.push(self.global.state.join(l));
        }
        if name != "service.json" && self.channel != "local" {
            legacy.push(self.global.state.join("service.json"));
        }
        for l in legacy {
            if let Ok(text) = std::fs::read_to_string(&l)
                && let Some(reg) = read_registration_text(&text)
                && version_belongs_to_channel(reg.version.as_deref(), &self.channel, VERSION)
            {
                write_private_new(&file, &text);
            }
        }
        file
    }

    /// `options({checkVersion})`, running the registration migrations. Fails on an invalid service config.
    pub fn options(&self, check_version: bool) -> anyhow::Result<EnsureOptions> {
        Ok(EnsureOptions {
            file: self.registration_file_migrated(),
            version: check_version.then(|| VERSION.to_string()),
            env: process_env(self.read()?.env.unwrap_or_default()),
            command: vec![self_exe(), "serve".into(), "--service".into()],
        })
    }

    /// `ServiceConfig.read()`: a missing file is an empty config; one that does not decode (and is not the legacy
    /// boolean `remote`, which is repaired in place) fails with `ServiceConfig.InvalidError` (2.4.3), so nothing
    /// writes over it.
    pub fn read(&self) -> anyhow::Result<ServiceInfo> {
        let file = self.config_file();
        if let Some(l) = legacy_filename(&self.channel) {
            let legacy = self.global.config.join(l);
            if let Ok(text) = std::fs::read_to_string(&legacy)
                && decode_info(&text).is_ok()
            {
                write_private_new(&file, &text);
            }
        }
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ServiceInfo::default()),
            Err(e) => return Err(anyhow::anyhow!("{e}: {}", file.display())),
        };
        let issue = match decode_info(&text) {
            Ok(info) => return Ok(info),
            Err(issue) => issue,
        };
        let Some((mut info, enabled)) = decode_legacy(&text) else { return Err(invalid_config(&file, &issue)) };
        info.remote = enabled.then(|| Remote { route: random_route() });
        self.write(&info)?;
        Ok(info)
    }

    /// `write(value)`: `<file>.<pid>.tmp` (0600) + rename, retried 20 times 10 ms apart for processes that
    /// update it at the same time; `JSON.stringify(value, null, 2) + "\n"`.
    pub fn write(&self, info: &ServiceInfo) -> std::io::Result<()> {
        let file = self.config_file();
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = PathBuf::from(format!("{}.{}.tmp", file.display(), std::process::id()));
        write_private(&tmp, &(serde_json::to_string_pretty(info).unwrap_or_default() + "\n"))?;
        retry_rename(&tmp, &file)
    }

    /// `ServiceConfig.password(value?)`
    pub fn password(&self, value: Option<&str>) -> anyhow::Result<String> {
        let mut existing = self.read()?;
        if value.is_none()
            && let Some(p) = existing.password.as_ref().filter(|p| !p.is_empty())
        {
            return Ok(p.clone());
        }
        let next = value.map(String::from).unwrap_or_else(oc_server::service::generate_password);
        existing.password = Some(next.clone());
        self.write(&existing)?;
        Ok(next)
    }

    /// `ServiceConfig.remote()`: turns remote access on and returns its route, created once and kept so the remote
    /// URL survives restarts.
    pub fn remote(&self) -> anyhow::Result<String> {
        let mut existing = self.read()?;
        if let Some(r) = &existing.remote {
            return Ok(r.route.clone());
        }
        let next = random_route();
        existing.remote = Some(Remote { route: next.clone() });
        self.write(&existing)?;
        Ok(next)
    }
}

pub fn self_exe() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| crate::cli::spec::CLI_NAME.into())
}

fn read_registration_text(text: &str) -> Option<Registration> {
    let r: Registration = serde_json::from_str(text).ok()?;
    (r.pid > 0).then_some(r)
}

// ---------------------------------------------------------------------------------------------
// probe (`service-probe.ts`)

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum State {
    Ready,
    Waiting,
    Failed,
}

#[derive(Debug, Clone)]
pub struct LocalService {
    pub info: Registration,
    pub endpoint: Endpoint,
    pub version: Option<String>,
    pub state: State,
    pub compatible: bool,
}

pub struct ProbeResult {
    pub service: Option<LocalService>,
    pub timed_out: bool,
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap_or_default()
}

/// `probeResult(info, timeout)`
pub async fn probe(info: &Registration, timeout: Duration) -> ProbeResult {
    let endpoint = Endpoint { url: info.url.clone(), password: info.password.clone() };
    let Ok(url) = url::Url::parse(&info.url).and_then(|u| u.join("/api/info")) else {
        return ProbeResult { service: None, timed_out: false };
    };
    let mut req = http().get(url).timeout(timeout);
    if let Some(a) = endpoint.authorization() {
        req = req.header("authorization", a);
    }
    let response = match req.send().await {
        Ok(r) => r,
        Err(e) => return ProbeResult { service: None, timed_out: e.is_timeout() },
    };
    let status = response.status().as_u16();
    if status == 404 {
        return ProbeResult {
            service: Some(LocalService {
                info: info.clone(),
                endpoint,
                version: info.version.clone(),
                state: State::Ready,
                compatible: false,
            }),
            timed_out: false,
        };
    }
    let body: Option<Value> = match response.bytes().await {
        Ok(b) => serde_json::from_slice(&b).ok(),
        Err(e) => return ProbeResult { service: None, timed_out: e.is_timeout() },
    };
    let Some(body) = body else { return ProbeResult { service: None, timed_out: false } };
    let (Some(version), Some(pid)) = (body.get("version").and_then(Value::as_str), body.get("pid").and_then(Value::as_u64)) else {
        return ProbeResult { service: None, timed_out: false };
    };
    if pid != info.pid as u64 {
        return ProbeResult { service: None, timed_out: false };
    }
    if let Some(v) = &info.version
        && v != version
    {
        return ProbeResult { service: None, timed_out: false };
    }
    let state = if (200..300).contains(&status) {
        State::Ready
    } else if status == 500 {
        State::Failed
    } else {
        State::Waiting
    };
    ProbeResult {
        service: Some(LocalService { info: info.clone(), endpoint, version: Some(version.into()), state, compatible: true }),
        timed_out: false,
    }
}

fn matches_version(version: Option<&str>, required: Option<&str>) -> bool {
    match required {
        None => true,
        Some(r) => version == Some(r),
    }
}

struct Registered {
    info: Option<Registration>,
    service: Option<LocalService>,
    timed_out: bool,
}

async fn registered(file: &Path, timeout: Duration) -> Registered {
    let Some(info) = read_registration(file) else { return Registered { info: None, service: None, timed_out: false } };
    let r = probe(&info, timeout).await;
    Registered { info: Some(info), service: r.service, timed_out: r.timed_out }
}

/// `Service.discover(options)`: a ready, compatible, version-matching service.
pub async fn discover(file: &Path, version: Option<&str>) -> Option<Endpoint> {
    let found = registered(file, PROBE_TIMEOUT).await.service?;
    if found.state != State::Ready || !found.compatible || !matches_version(found.version.as_deref(), version) {
        return None;
    }
    Some(found.endpoint)
}

/// `Service.incumbent({file, url})`: an authenticated compatible owner at `url` in any state.
pub async fn incumbent(file: &Path, url: &str, timeout: Duration) -> Option<(Endpoint, State)> {
    let mut info = read_registration(file)?;
    info.url = url.to_string();
    let found = probe(&info, timeout).await.service?;
    if !found.compatible {
        return None;
    }
    Some((found.endpoint, found.state))
}

// ---------------------------------------------------------------------------------------------
// contenders (`service-contender.ts`)

const STDERR_LIMIT: usize = 8 * 1024;

/// Windows hands every inheritable handle to a new process, so the long-lived server would also keep this command's
/// own stdin, stdout and stderr open (on Unix only the descriptors it is given survive `exec`): a caller reading this
/// command's output to its end, such as a pipe or a script, would wait for the server to exit. Children that are to
/// share them still get them: `Stdio::inherit` hands over inheritable duplicates.
#[cfg(windows)]
fn keep_std_handles_from_children() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: only clears the inherit flag of this process's own standard handles.
        unsafe {
            let handle = GetStdHandle(id);
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

struct Contender {
    child: std::process::Child,
    stderr: Arc<Mutex<Vec<u8>>>,
    /// The reader reached the end of stderr.
    closed: Arc<std::sync::atomic::AtomicBool>,
    /// When the process was seen to exit, and how, until its stderr closes or drains.
    exited: Option<(Instant, std::process::ExitStatus)>,
    exit: Option<std::process::ExitStatus>,
    error: Option<String>,
}

/// Set by the AppImage runtime for Desktop itself; a tool that inherits them can mistake Desktop's AppImage for its
/// own, so the service never gets them (2.4.5, #67594).
const APPIMAGE_ENV: [&str; 4] = ["APPIMAGE", "APPDIR", "ARGV0", "OWD"];
/// A process the server started can inherit its stderr and keep it open after the server exits, so stderr may never
/// close: the last output is waited for this long after the exit (2.4.5, #68281).
const STDERR_DRAIN: Duration = Duration::from_millis(100);

impl Contender {
    fn spawn(command: &[String], env: &IndexMap<String, Option<String>>) -> Result<Contender, String> {
        let (exe, args) = command.split_first().ok_or("Missing service command")?;
        let mut cmd = std::process::Command::new(exe);
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        for k in APPIMAGE_ENV {
            cmd.env_remove(k);
        }
        for (k, v) in env {
            match v {
                Some(v) => cmd.env(k, v),
                None => cmd.env_remove(k),
            };
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }
        // Node's `detached: true, windowsHide: true`: its own process group, no console window.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
            keep_std_handles_from_children();
        }
        let mut child = cmd.spawn().map_err(|_| "Failed to start server".to_string())?;
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(child.stderr.is_none()));
        if let Some(mut pipe) = child.stderr.take() {
            let buf = stderr.clone();
            let closed = closed.clone();
            std::thread::spawn(move || {
                let mut chunk = [0u8; 4096];
                while let Ok(n) = pipe.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    let mut b = buf.lock().unwrap();
                    b.extend_from_slice(&chunk[..n]);
                    if b.len() > STDERR_LIMIT {
                        let cut = b.len() - STDERR_LIMIT;
                        b.drain(..cut);
                    }
                }
                closed.store(true, std::sync::atomic::Ordering::SeqCst);
            });
        }
        Ok(Contender { child, stderr, closed, exited: None, exit: None, error: None })
    }

    /// Whether the contender is done: it failed to start, or it exited and its stderr closed or had
    /// [`STDERR_DRAIN`] to deliver its last output.
    fn finished(&mut self) -> bool {
        if self.error.is_some() || self.exit.is_some() {
            return true;
        }
        if self.exited.is_none() {
            match self.child.try_wait() {
                Ok(Some(s)) => self.exited = Some((Instant::now(), s)),
                Ok(None) => return false,
                Err(e) => {
                    self.error = Some(format!("Failed to start server: {e}"));
                    return true;
                }
            }
        }
        let Some((at, status)) = self.exited else { return false };
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) || at.elapsed() >= STDERR_DRAIN {
            self.exit = Some(status);
            return true;
        }
        false
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr.lock().unwrap()).trim().to_string()
    }

    fn failure(&self) -> Option<String> {
        if let Some(e) = &self.error {
            return Some(e.clone());
        }
        let status = self.exit?;
        let with = |m: String| {
            let s = self.stderr_text();
            if s.is_empty() { m } else { format!("{m}\n{s}") }
        };
        if let Some(code) = status.code() {
            if code != 0 {
                let hint = if code as u32 == WINDOWS_ILLEGAL_INSTRUCTION { UNSUPPORTED_CPU_HINT } else { "" };
                return Some(with(format!("Server process exited with code {}{hint}", if hint.is_empty() { code as i64 } else { code as u32 as i64 })));
            }
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(sig) = status.signal() {
                let name = signal_name(sig);
                let hint = if name == "SIGILL" { UNSUPPORTED_CPU_HINT } else { "" };
                return Some(with(format!("Server process terminated by {name}{hint}")));
            }
        }
        None
    }
}

/// STATUS_ILLEGAL_INSTRUCTION: how Windows reports what Unix reports as SIGILL.
const WINDOWS_ILLEGAL_INSTRUCTION: u32 = 0xC000_001D;
/// An illegal instruction at startup almost always means the CPU lacks instructions the build needs (2.6.4, #70027).
const UNSUPPORTED_CPU_HINT: &str = ". If this happens on every start, this CPU may be too old for OpenCode: https://opencode.ai/docs/troubleshooting#illegal-instruction-at-startup";

#[cfg(unix)]
pub fn signal_name(sig: i32) -> String {
    match sig {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        6 => "SIGABRT",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        _ => return format!("SIG{sig}"),
    }
    .to_string()
}

struct Pool {
    contenders: Vec<Contender>,
    failure: Option<String>,
    spawn_delay: Duration,
    last_spawn: Option<Instant>,
}

impl Pool {
    fn new() -> Pool {
        Pool { contenders: vec![], failure: None, spawn_delay: SPAWN_DELAY, last_spawn: None }
    }
    fn service_answered(&mut self) {
        self.spawn_delay = SPAWN_DELAY;
    }
    fn evict(&mut self, pid: u32) {
        self.contenders.retain_mut(|c| !(c.child.id() == pid || c.finished()));
        self.failure = None;
        self.last_spawn = None;
    }
    fn recruit_now(&mut self) {
        self.last_spawn = Instant::now().checked_sub(self.spawn_delay);
    }
    fn reap(&mut self) -> Option<String> {
        let mut clean_exit = false;
        let mut keep = vec![];
        for mut c in std::mem::take(&mut self.contenders) {
            if c.finished() {
                if self.failure.is_none() {
                    self.failure = c.failure();
                }
                if c.exit.and_then(|s| s.code()) == Some(0) {
                    clean_exit = true;
                }
            } else {
                keep.push(c);
            }
        }
        self.contenders = keep;
        if clean_exit {
            self.spawn_delay = (self.spawn_delay * 2).min(MAX_SPAWN_DELAY);
        }
        if self.contenders.is_empty() { self.failure.clone() } else { None }
    }
    fn should_recruit(&mut self, registered: bool) -> bool {
        if self.last_spawn.is_none() && registered {
            self.last_spawn = Some(Instant::now());
        }
        let elapsed = self.last_spawn.map_or(Duration::MAX, |t| t.elapsed());
        self.failure.is_none() && self.contenders.len() < 2 && elapsed >= self.spawn_delay
    }
    fn add(&mut self, c: Contender) {
        self.contenders.push(c);
        self.last_spawn = Some(Instant::now());
    }
}

/// Why `ensure` starts a service (`onStart(reason, previousVersion)`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StartReason {
    Missing,
    VersionMismatch,
}

impl StartReason {
    pub fn as_str(self) -> &'static str {
        match self {
            StartReason::Missing => "missing",
            StartReason::VersionMismatch => "version-mismatch",
        }
    }
}

pub type OnStart<'a> = Option<&'a (dyn Fn(StartReason, Option<&str>) + Send + Sync)>;

/// `Service.ensure(options)`
pub async fn ensure(options: &EnsureOptions, on_start: OnStart<'_>) -> anyhow::Result<Endpoint> {
    let started = Instant::now();
    let mut pool = Pool::new();
    let mut timeouts: Option<(Registration, usize)> = None;
    let mut announced = false;
    let mut announce = |reason: StartReason, previous: Option<&str>| {
        if announced {
            return;
        }
        announced = true;
        if let Some(f) = on_start {
            f(reason, previous);
        }
    };
    loop {
        let registration = registered(&options.file, PROBE_TIMEOUT).await;
        if registration.timed_out
            && let Some(info) = &registration.info
        {
            let count = match &timeouts {
                Some((prev, n)) if prev.same_instance(info) => n + 1,
                _ => 1,
            };
            timeouts = Some((info.clone(), count));
            if count >= 3 {
                announce(StartReason::Missing, None);
                tracing::warn!("Background service is unresponsive; recovery cannot preserve persistent terminals");
                pty_clear(&options.file);
                terminate(info, &options.file).await;
                pool.evict(info.pid);
                pool.recruit_now();
                timeouts = None;
            }
        } else {
            timeouts = None;
        }
        if let Some(service) = registration.service {
            pool.service_answered();
            if !matches_version(service.version.as_deref(), options.version.as_deref()) {
                announce(StartReason::VersionMismatch, service.version.as_deref());
                if service.state != State::Ready {
                    tracing::warn!("Background service is not ready; replacement cannot preserve persistent terminals");
                }
                let _ = stop(&options.file, if service.state == State::Ready { Pty::Handoff } else { Pty::Clear }).await;
                pool.evict(service.info.pid);
            } else if !service.compatible {
                anyhow::bail!(
                    "Background service uses an incompatible health protocol. Update this client or explicitly restart the service."
                );
            } else if service.state == State::Ready {
                pty_complete(&options.file, &service.info);
                return Ok(service.endpoint);
            } else if service.state == State::Failed {
                anyhow::bail!("Background service failed to start");
            }
        } else {
            if let Some(failed) = pool.reap() {
                anyhow::bail!(failed);
            }
            if pool.should_recruit(registration.info.is_some()) {
                announce(StartReason::Missing, None);
                let mut env: IndexMap<String, Option<String>> = options.env.iter().map(|(k, v)| (k.clone(), Some(v.clone()))).collect();
                env.insert("OPENCODE_PTY_HANDOFF".into(), pty_environment(&options.file));
                match Contender::spawn(&options.command, &env) {
                    Ok(c) => pool.add(c),
                    Err(e) => anyhow::bail!(e),
                }
            }
        }
        if started.elapsed() >= ENSURE_LIMIT {
            break;
        }
        tokio::time::sleep(POLL).await;
    }
    anyhow::bail!(pool.failure.unwrap_or_else(|| "Timed out waiting for the background service to start".into()))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pty {
    Handoff,
    Clear,
}

/// `Service.stop({file, pty})`
pub async fn stop(file: &Path, pty: Pty) -> anyhow::Result<()> {
    let info = read_registration(file);
    match (&info, pty) {
        (Some(info), Pty::Handoff) => pty_prepare(file, info).await,
        _ => pty_clear(file),
    }
    if let Some(info) = info {
        terminate(&info, file).await;
    }
    Ok(())
}

fn alive(pid: u32) -> bool {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, 0) == 0
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn signal(pid: u32, sig: i32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, sig);
    }
    #[cfg(not(unix))]
    let _ = (pid, sig);
}

async fn wait_stopped(pid: u32) -> bool {
    for _ in 0..=STOP_ATTEMPTS {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(STOP_POLL).await;
    }
    !alive(pid)
}

/// `terminate(info)`: SIGTERM, wait out the service's shutdown deadline and log flush (11.5 s), SIGKILL, then drop the
/// registration if unchanged.
pub async fn terminate(info: &Registration, file: &Path) {
    match read_registration(file) {
        Some(current) if current.same_instance(info) => {}
        _ => return,
    }
    signal(info.pid, 15);
    if !wait_stopped(info.pid).await {
        signal(info.pid, 9);
        if !wait_stopped(info.pid).await {
            tracing::warn!("Server process {} is still running", info.pid);
        }
    }
    if let Some(latest) = read_registration(file)
        && latest.same_instance(info)
    {
        let _ = std::fs::remove_file(file);
    }
}

// ---------------------------------------------------------------------------------------------
// PTY handoff sidecar (`pty-handoff.ts`)

fn sidecar(file: &Path) -> PathBuf {
    PathBuf::from(format!("{}.pty-handoff", file.display()))
}

#[derive(Debug, Clone)]
struct Sidecar {
    source_id: Option<String>,
    source_pid: u64,
    source_url: String,
    handoff: Value,
    expires_at: f64,
}

fn is_handoff(v: &Value) -> bool {
    v.get("directory").is_some_and(Value::is_string)
        && v.get("instanceID").is_some_and(Value::is_string)
        && v.get("ticket").is_some_and(Value::is_string)
        && v.get("expiresAt").and_then(Value::as_f64).is_some_and(f64::is_finite)
}

fn read_sidecar(file: &Path) -> Option<Sidecar> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(sidecar(file)).ok()?).ok()?;
    let source = v.get("source")?.as_object()?;
    let handoff = v.get("handoff")?.clone();
    if !handoff.is_null() && !is_handoff(&handoff) {
        return None;
    }
    if source.get("id").is_some_and(|i| !i.is_string()) {
        return None;
    }
    Some(Sidecar {
        source_id: source.get("id").and_then(Value::as_str).map(String::from),
        source_pid: source.get("pid")?.as_f64()? as u64,
        source_url: source.get("url")?.as_str()?.to_string(),
        handoff,
        expires_at: v.get("expiresAt")?.as_f64().filter(|f| f.is_finite())?,
    })
}

fn sidecar_same(s: &Sidecar, info: &Registration) -> bool {
    s.source_id == info.id && s.source_pid == info.pid as u64 && s.source_url == info.url
}

fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

pub fn pty_clear(file: &Path) {
    let _ = std::fs::remove_file(sidecar(file));
}

fn pty_complete(file: &Path, info: &Registration) {
    if let Some(s) = read_sidecar(file)
        && !sidecar_same(&s, info)
    {
        pty_clear(file);
    }
}

/// `PtyHandoff.environment(file)` → the `OPENCODE_PTY_HANDOFF` value (None removes it).
fn pty_environment(file: &Path) -> Option<String> {
    let record = read_sidecar(file)?;
    let current = read_registration(file);
    let valid = record.expires_at > now_ms() && current.as_ref().is_none_or(|c| sidecar_same(&record, c));
    if !valid || record.handoff.is_null() {
        return None;
    }
    Some(record.handoff.to_string())
}

async fn pty_prepare(file: &Path, info: &Registration) {
    if let Some(existing) = read_sidecar(file)
        && existing.expires_at > now_ms()
        && sidecar_same(&existing, info)
    {
        return;
    }
    let client = Client::new(&Endpoint { url: info.url.clone(), password: info.password.clone() });
    let handoff = match client.call("experimental.persistentPty.handoff", Req::new().timeout(PROBE_TIMEOUT.max(HANDOFF_TIMEOUT))).await {
        Ok(body) => match body.get("handoff") {
            Some(Value::Null) => Some(Value::Null),
            Some(h) if is_handoff(h) && h.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0) > now_ms() => Some(h.clone()),
            _ => None,
        },
        Err(_) => None,
    };
    let handoff = match handoff {
        Some(h) => h,
        None => {
            if let Some(c) = read_sidecar(file)
                && c.expires_at > now_ms()
                && sidecar_same(&c, info)
            {
                return;
            }
            tracing::warn!("Background service cannot hand off persistent terminals; shutting them down before replacement");
            let _ = client.call("experimental.persistentPty.shutdown", Req::new().timeout(PROBE_TIMEOUT)).await;
            Value::Null
        }
    };
    let expires = handoff.get("expiresAt").and_then(Value::as_f64).unwrap_or(now_ms() + 30_000.0);
    let record = serde_json::json!({
        "source": {"id": info.id, "pid": info.pid, "url": info.url},
        "handoff": handoff,
        "expiresAt": expires,
    });
    let tmp = PathBuf::from(format!("{}.pty-handoff.{}.tmp", file.display(), uuid::Uuid::new_v4()));
    write_private_new(&tmp, &record.to_string());
    if std::fs::rename(&tmp, sidecar(file)).is_err() {
        tracing::warn!("Failed to publish persistent terminal handoff");
    }
    let _ = std::fs::remove_file(&tmp);
}

/// `shutdownPersistentPty(options)`: best-effort, against the discovered service.
pub async fn shutdown_persistent_pty(file: &Path) {
    if let Some(endpoint) = discover(file, None).await {
        let _ = Client::new(&endpoint).call("experimental.persistentPty.shutdown", Req::new()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2.4.5 (#68281): a process the server started keeps its stderr open after the server exits; the failure is
    // still reported, with the output written before the exit.
    #[cfg(unix)]
    #[test]
    fn a_contender_whose_stderr_stays_open_finishes_after_it_exits() {
        let command = ["sh", "-c", "sleep 60 & echo \"pid $!\" >&2; echo boom >&2; exit 17"].map(String::from);
        let mut c = Contender::spawn(&command, &IndexMap::new()).unwrap();
        let start = Instant::now();
        while !c.finished() {
            assert!(start.elapsed() < Duration::from_secs(30), "the contender never finished");
            std::thread::sleep(Duration::from_millis(10));
        }
        let text = c.stderr_text();
        if let Some(pid) = text.lines().find_map(|l| l.strip_prefix("pid ")).and_then(|p| p.trim().parse::<i32>().ok()) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(start.elapsed() < Duration::from_secs(30));
        assert_eq!(c.exit.and_then(|s| s.code()), Some(17));
        let failure = c.failure().unwrap();
        assert!(failure.contains("boom"), "{failure}");
    }

    #[test]
    fn version_channel() {
        assert!(version_belongs_to_channel(Some("2.0.0"), "beta", "2.0.0"));
        assert!(version_belongs_to_channel(Some("0.0.0-beta-12"), "beta", "x"));
        assert!(version_belongs_to_channel(Some("0.0.0-beta-12.3"), "beta", "x"));
        assert!(!version_belongs_to_channel(Some("0.0.0-beta-x"), "beta", "x"));
        assert!(!version_belongs_to_channel(None, "beta", "x"));
    }

    #[test]
    fn config_key_order_and_legacy() {
        let info = decode_info(r#"{"env":{"A":"1"},"port":5,"disabled":true}"#).unwrap();
        assert_eq!(serde_json::to_string(&info).unwrap(), r#"{"disabled":true,"port":5,"env":{"A":"1"}}"#);
        assert!(decode_info(r#"{"port":0}"#).is_err());
        let (info, remote) = decode_legacy(r#"{"remote":true,"hostname":"h"}"#).unwrap();
        assert!(remote);
        assert_eq!(info.hostname.as_deref(), Some("h"));
    }

    fn temp_config(dir: &Path) -> ServiceConfig {
        let mut global = Global::resolve();
        global.config = dir.join("config");
        global.state = dir.join("state");
        ServiceConfig { global, channel: "latest".into() }
    }

    /// The issues 2.4.3 prints for an invalid config (Effect Schema's messages, checked against the release).
    #[test]
    fn invalid_config_issues_read_like_effect_schema() {
        let issue = |text: &str| decode_info(text).unwrap_err();
        assert_eq!(issue(r#"{"port": 4096,"#), "Expected a valid JSON string");
        assert_eq!(issue(""), "Expected a valid JSON string");
        for text in ["[]", "null", "5", r#""str""#] {
            assert_eq!(issue(text), "Expected object", "{text}");
        }
        assert_eq!(issue(r#"{"port":"4096"}"#), "Expected number | undefined\n  at [\"port\"]");
        assert_eq!(issue(r#"{"port":99999}"#), "Expected a value less than or equal to 65535\n  at [\"port\"]");
        assert_eq!(issue(r#"{"port":0}"#), "Expected a value greater than or equal to 1\n  at [\"port\"]");
        assert_eq!(
            issue(r#"{"port":0.5}"#),
            "Expected an integer\n  at [\"port\"]\nExpected a value greater than or equal to 1\n  at [\"port\"]"
        );
        assert_eq!(issue(r#"{"remoteAccepted":false}"#), "Expected true | undefined\n  at [\"remoteAccepted\"]");
        assert_eq!(issue(r#"{"remote":{}}"#), "Missing key\n  at [\"remote\"][\"route\"]");
        assert_eq!(issue(r#"{"remote":{"route":5}}"#), "Expected string\n  at [\"remote\"][\"route\"]");
        assert_eq!(issue(r#"{"remote":null}"#), "Expected object | undefined\n  at [\"remote\"]");
        assert_eq!(issue(r#"{"cors":[1,"a",2]}"#), "Expected string\n  at [\"cors\"][0]\nExpected string\n  at [\"cors\"][2]");
        assert_eq!(issue(r#"{"env":{"A":"1","B":null}}"#), "Expected string\n  at [\"env\"][\"B\"]");
        // Every issue, in the schema's field order whatever the file's order.
        assert_eq!(
            issue(r#"{"port":"x","hostname":5}"#),
            "Expected string | undefined\n  at [\"hostname\"]\nExpected number | undefined\n  at [\"port\"]"
        );
        let all = r#"{"disabled":1,"remote":5,"remoteAccepted":1,"hostname":1,"port":"1","password":1,"cors":1,"env":1}"#;
        let expected: Vec<String> = [
            ("boolean", "disabled"),
            ("object", "remote"),
            ("true", "remoteAccepted"),
            ("string", "hostname"),
            ("number", "port"),
            ("string", "password"),
            ("array", "cors"),
            ("object", "env"),
        ]
        .iter()
        .map(|(t, k)| format!("Expected {t} | undefined\n  at [\"{k}\"]"))
        .collect();
        assert_eq!(issue(all), expected.join("\n"));
        // Unknown keys are ignored, and a whole number with an exponent is an integer.
        assert_eq!(decode_info(r#"{"foo":1,"port":1e3}"#).unwrap().port, Some(1000));
    }

    /// service-config.test.ts: "keeps the managed service's tab layout and separates remote base paths" (2.6.4).
    #[test]
    fn storage_key_keeps_the_managed_layout_and_separates_remote_paths() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let local = "http://127.0.0.1:49374";
        std::fs::write(state.join(filename("dev")), format!(r#"{{"url":"{local}","pid":1}}"#)).unwrap();
        assert_eq!(storage_key(state, &format!("{local}/"), "dev").unwrap(), None);
        let first = storage_key(state, "https://EXAMPLE.com:443/first/", "dev").unwrap();
        assert!(first.is_some());
        assert_eq!(storage_key(state, "https://example.com/first", "dev").unwrap(), first);
        assert_ne!(storage_key(state, "https://example.com/second", "dev").unwrap(), first);
        assert!(storage_key(state, "http://127.0.0.1:5000", "dev").unwrap().is_some());
        // `Hash.sha256` of the origin and path.
        assert_eq!(first.unwrap(), oc_util::hash::sha256("https://example.com/first"));
    }

    /// service-config.test.ts: "missing service.json returns an empty config and initializes cleanly on first write".
    #[test]
    fn a_missing_config_is_empty_and_initializes_on_first_write() {
        let dir = tempfile::tempdir().unwrap();
        let config = temp_config(dir.path());
        assert_eq!(config.read().unwrap(), ServiceInfo::default());
        let created = config.password(None).unwrap();
        let mut info = config.read().unwrap();
        info.port = Some(4321);
        config.write(&info).unwrap();
        assert_eq!(config.read().unwrap(), ServiceInfo { password: Some(created), port: Some(4321), ..Default::default() });
    }

    /// service-config.test.ts: "corrupt or unreadable service.json fails cleanly and is never overwritten" (the
    /// writes that go through `set`/`unset` are covered end to end in tests/e2e.rs).
    #[test]
    fn a_corrupt_config_fails_and_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let config = temp_config(dir.path());
        std::fs::create_dir_all(&config.global.config).unwrap();
        std::fs::create_dir_all(&config.global.state).unwrap();
        let file = config.config_file();
        let registration = config.registration_file();
        let registered = r#"{"id":"keep-running","url":"http://127.0.0.1:9","pid":2147483647}"#;
        std::fs::write(&registration, registered).unwrap();
        for raw in [
            "{\"hostname\":\"0.0.0.0\",\"port\":\"4096\",\"password\":\"keep-me\",\"env\":{\"KEEP\":\"1\"}}\n",
            "{\"port\": 4096,",
            // The legacy boolean `remote` is repaired only when the rest is valid.
            "{\"remote\":true,\"port\":\"4096\",\"password\":\"keep-me\"}",
        ] {
            std::fs::write(&file, raw).unwrap();
            let error = config.read().unwrap_err().to_string();
            assert!(error.starts_with(&format!("ServiceConfig.InvalidError: Invalid service config at {}: ", file.display())), "{error}");
            assert!(config.password(None).is_err());
            assert!(config.remote().is_err());
            assert!(config.options(false).is_err());
            assert_eq!(std::fs::read_to_string(&file).unwrap(), raw);
            assert_eq!(std::fs::read_to_string(&registration).unwrap(), registered);
            // The registration file alone is still there to find and stop the service.
            assert_eq!(config.registration_file_migrated(), registration);
        }
        // An unreadable config (a directory) fails too and stays as it is.
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(config.read().is_err());
        assert!(config.password(Some("x")).is_err());
        assert!(file.is_dir());
    }

    #[test]
    fn the_legacy_boolean_remote_is_still_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let config = temp_config(dir.path());
        std::fs::create_dir_all(&config.global.config).unwrap();
        std::fs::write(config.config_file(), r#"{"remote":true,"port":4096}"#).unwrap();
        let info = config.read().unwrap();
        assert_eq!(info.port, Some(4096));
        let route = info.remote.unwrap().route;
        assert_eq!(route.len(), 16);
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap();
        assert_eq!(saved["remote"]["route"], route.as_str());
        std::fs::write(config.config_file(), r#"{"remote":false,"disabled":true}"#).unwrap();
        assert_eq!(config.read().unwrap(), ServiceInfo { disabled: Some(true), ..Default::default() });
    }

    /// `service.test.ts` "points an illegal instruction at the CPU requirements" (2.6.4, #70027): a shell, since it
    /// kills itself with SIGILL.
    #[cfg(unix)]
    #[test]
    fn an_illegal_instruction_points_at_the_cpu_requirements() {
        let mut contender = Contender::spawn(&["sh".into(), "-c".into(), "kill -ILL $$".into()], &IndexMap::new()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !contender.finished() {
            assert!(Instant::now() < deadline, "the contender never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
        let failure = contender.failure().unwrap();
        assert!(failure.starts_with("Server process terminated by SIGILL. If this happens on every start"), "{failure}");
        assert!(failure.contains("#illegal-instruction-at-startup"), "{failure}");
    }

    /// Stopping waits the service's 10 s shutdown deadline plus its 1.5 s log flush before SIGKILL (2.6.4, #69720).
    #[test]
    fn stop_waits_out_the_shutdown_deadline() {
        assert_eq!(STOP_ATTEMPTS, 230);
        assert_eq!(STOP_POLL * STOP_ATTEMPTS as u32, SHUTDOWN_DEADLINE + SHUTDOWN_LOG_FLUSH);
        assert_eq!(SHUTDOWN_DEADLINE, crate::shutdown::DEADLINE);
    }

    #[test]
    fn remote_accepted_is_kept_in_schema_order() {
        let info = decode_info(r#"{"hostname":"h","remoteAccepted":true,"disabled":false}"#).unwrap();
        assert_eq!(serde_json::to_string(&info).unwrap(), r#"{"disabled":false,"remoteAccepted":true,"hostname":"h"}"#);
        assert!(decode_info(r#"{"remoteAccepted":false}"#).is_err());
    }
}

/// `fs.rename(...).pipe(Effect.retry({ times: 20, schedule: Schedule.spaced("10 millis") }))`.
pub fn retry_rename(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if attempt >= 20 => return Err(e),
            Err(_) => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

/// `ServiceConfig.processEnv`: the saved environment minus `XDG_STATE_HOME`. Clients find the service at its
/// registration under the state directory, so the service keeps the one it was launched with.
pub fn process_env<V>(mut env: indexmap::IndexMap<String, V>) -> indexmap::IndexMap<String, V> {
    env.shift_remove("XDG_STATE_HOME");
    env
}
