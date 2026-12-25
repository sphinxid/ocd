//! One MCP server connection (`packages/core/src/mcp/client.ts`): transport selection,
//! transient retries, timeouts, session-expiry detection, teardown and result mapping.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use url::Url;

use crate::config::{Protocol, ServerConfig, TimeoutConfig};
use crate::error::{McpError, SdkErrorCode};
use crate::oauth::ConnectAuth;
use crate::oauth::fetch::Fetcher;
use crate::protocol::{Client, ClientConfig, ElicitationHandler, RequestOptions};
use crate::transport::http::{HttpOptions, HttpTransport};
use crate::transport::stdio::{StdioOptions, StdioTransport};
use crate::transport::{Transport, TransportKind};
use crate::types::{CallToolResult, ClientInfo, to_call_tool_result};

const TERMINATE_TIMEOUT: Duration = Duration::from_millis(1_000);
/// The longest an `auto` probe waits for an answer (`PROBE_TIMEOUT`), when the startup timeout is longer.
const PROBE_TIMEOUT: Duration = Duration::from_millis(5_000);
/// SEP-2243 HeaderMismatch; the SDK does not export the constant.
const HEADER_MISMATCH: i64 = -32020;

/// Why connecting the same way again would fail the same way (`ConnectError.refusal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The server was reached but refused or broke the handshake, so only different connect options might succeed.
    Answered,
    /// The server isn't there: a local command or working directory that doesn't exist, or a URL that answers 404 or
    /// 410.
    Missing,
}

/// Why a connect failed (`MCP.NeedsAuthError` / `MCP.ConnectError`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectError {
    #[error("{message}")]
    NeedsAuth { server: String, message: String },
    #[error("{message}")]
    Connect { server: String, message: String, refusal: Option<Refusal> },
}

impl ConnectError {
    pub fn connect(server: &str, message: impl Into<String>) -> ConnectError {
        ConnectError::Connect { server: server.to_string(), message: message.into(), refusal: None }
    }

    pub fn refusal(&self) -> Option<Refusal> {
        match self {
            ConnectError::Connect { refusal, .. } => *refusal,
            ConnectError::NeedsAuth { .. } => None,
        }
    }
}

/// `McpClient.ConnectOptions`.
pub struct ConnectOptions<'a> {
    pub server: &'a str,
    pub config: &'a ServerConfig,
    /// Resolves a relative stdio `cwd` and is the default one, and is the root `roots/list` answers with.
    pub directory: &'a Path,
    /// Remote only.
    pub auth_provider: Option<Arc<ConnectAuth>>,
    pub elicitation: Option<Arc<dyn ElicitationHandler>>,
    pub client_info: &'a ClientInfo,
    /// False declares no roots and leaves `roots/list` unanswered, for a connection no one directory owns.
    pub roots: bool,
    /// Experimental: declares MCP Events, a beta extension, and exposes [`crate::events::Events`] for a 2026-07-28
    /// server that offers them.
    pub events: bool,
    /// Experimental: declares MCP Skills, a beta extension, for a server that offers them with resources.
    pub skills: bool,
    /// Experimental: declares MCP Apps, so servers attach their interactive views to the tools they list.
    pub apps: bool,
}

type Callback = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct SessionState {
    expired: Option<Callback>,
    reported: bool,
}

/// A connected MCP server. Dropping it does not close it; call [`Connection::close`].
pub struct Connection {
    server: String,
    client: Arc<Client>,
    last_error: Arc<Mutex<Option<String>>>,
    session: Arc<Mutex<SessionState>>,
    catalog: Duration,
    execution: Duration,
    closed: Mutex<bool>,
    /// MCP Events, when the connection declared them and negotiated 2026-07-28 with a server that offers them.
    events: Option<Arc<crate::events::EventsState>>,
    /// Holds the list-change listen stream of a 2026-07-28 connection open.
    listener: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// MCP Skills, when the connection declared them and the server offers them with resources.
    skills: bool,
    /// The bearer tokens of a remote connection; closing marks it first, so no request closing makes starts a refresh.
    auth: Option<Arc<crate::oauth::ConnectionAuth>>,
}

/// On a modern connection list changes arrive on the `subscriptions/listen` stream opened during connect, which the
/// client never reopens. Held for the connection's life like the event list listen: a listen the server ends or
/// drops, or that failed to open, is reopened after the same backoff (`reopen`), then each list is relisted to catch
/// changes missed while it was closed. A refusal is not retried.
fn hold_list_changes(server: &str, client: &Arc<Client>, timeout: Duration) -> Option<tokio::task::JoinHandle<()>> {
    if !client.is_modern() {
        return None;
    }
    let filter = client.list_changed_filter()?;
    let opened = client.take_auto_listen();
    let (weak, server) = (Arc::downgrade(client), server.to_string());
    Some(tokio::spawn(async move {
        let mut opened = opened;
        let mut attempt = 0;
        loop {
            let error = match opened.take() {
                Some(mut listen) => {
                    let _ = (&mut listen.closed).await;
                    McpError::other("the server closed the listen stream")
                }
                None => {
                    let Some(client) = weak.upgrade() else { return };
                    match client.listen(filter.clone(), timeout, None).await {
                        Ok(mut listen) => {
                            client.relist_all();
                            drop(client);
                            let _ = (&mut listen.closed).await;
                            McpError::other("the server closed the listen stream")
                        }
                        Err(error) => error,
                    }
                }
            };
            tracing::warn!(server = %server, error = %error.describe(), "MCP list change listener stopped");
            if matches!(error, McpError::Protocol { .. } | McpError::UnsupportedProtocolVersion { .. }) {
                return;
            }
            tokio::time::sleep(crate::events::reopen_delay(attempt)).await;
            attempt += 1;
        }
    }))
}

/// MCP Skills results on 2026-07-28 extend `CacheableResult`, so a page without `ttlMs` and `cacheScope` is invalid;
/// the 2025-11-25 backport has neither.
fn cache_fields(result: &Value, modern: bool) -> Result<(), McpError> {
    if !modern {
        return Ok(());
    }
    let ttl = result.get("ttlMs").and_then(Value::as_u64).is_some();
    let scope = matches!(result.get("cacheScope").and_then(Value::as_str), Some("public" | "private"));
    if ttl && scope {
        return Ok(());
    }
    Err(McpError::sdk(crate::error::SdkErrorCode::InvalidResult, "Invalid result: ttlMs and cacheScope are required"))
}

/// `file://` URL for a directory (`pathToFileURL(directory).href`).
pub fn file_url(directory: &Path) -> String {
    Url::from_file_path(directory).map(|u| u.to_string()).unwrap_or_else(|_| format!("file://{}", directory.display()))
}

/// The opencode host's home (`Global.Path.home`): `OPENCODE_TEST_HOME`, else `os.homedir()`.
fn host_home() -> PathBuf {
    std::env::var_os("OPENCODE_TEST_HOME").map(PathBuf::from).unwrap_or_else(oc_util::global::os_home)
}

/// `McpStdio.resolveCwd` (`FileAccess.resolvePath`): a local server's configured `cwd` against the workspace
/// directory, expanding `~` to the opencode host's home (environments do not expose their own home).
pub fn resolve_cwd(directory: &Path, cwd: Option<&str>) -> PathBuf {
    match cwd {
        None | Some("") => directory.to_path_buf(),
        Some(cwd) => resolve_with_home(directory, cwd, &host_home()),
    }
}

fn resolve_with_home(directory: &Path, cwd: &str, home: &Path) -> PathBuf {
    if cwd == "~" {
        return resolve(directory, &home.to_string_lossy());
    }
    let rest = cwd.strip_prefix("~/").or_else(|| if cfg!(windows) { cwd.strip_prefix("~\\") } else { None });
    match rest {
        Some(rest) => resolve(directory, &home.join(rest).to_string_lossy()),
        None => resolve(directory, cwd),
    }
}

fn resolve(directory: &Path, cwd: &str) -> PathBuf {
    let path = Path::new(cwd);
    let joined = if path.is_absolute() { path.to_path_buf() } else { directory.join(path) };
    // Normalize `.` and `..` like `path.resolve`.
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn explain(error: &McpError, last_error: &Mutex<Option<String>>) -> String {
    match (error.is_connection_closed(), last_error.lock().clone()) {
        (true, Some(last)) => format!("{}: {last}", error.describe()),
        _ => error.describe(),
    }
}

/// Retries transient failures twice (250 ms, then 1 s) while the deadline allows.
pub(crate) async fn retrying<T, F, Fut>(server: &str, what: &str, deadline: Option<Instant>, mut run: F) -> Result<T, McpError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, McpError>>,
{
    let delays = [Duration::from_millis(250), Duration::from_millis(1000)];
    let mut attempt = 0;
    loop {
        match run().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                if attempt >= delays.len() || !error.is_transient() {
                    return Err(error);
                }
                let delay = delays[attempt];
                if deadline.is_some_and(|d| Instant::now() + delay >= d) {
                    return Err(error);
                }
                tracing::warn!(server = %server, error = %error.describe(), "retrying {what}");
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
        }
    }
}

struct Opened {
    client: Arc<Client>,
}

/// `initialize(transport, protocol, startup)`: the handshake with `protocol`, waiting `startup` for it. An `auto`
/// probe waits at most five seconds, or the configured startup timeout when shorter, so a server that never answers
/// it falls back quickly (stdio in place, HTTP through [`Connection::open`]).
async fn initialize(
    options: &ConnectOptions<'_>,
    transport: Arc<dyn Transport>,
    events: mpsc::UnboundedReceiver<crate::transport::TransportEvent>,
    last_error: Arc<Mutex<Option<String>>>,
    protocol: Protocol,
    startup: Duration,
) -> Result<Opened, McpError> {
    let configured = Duration::from_millis(options.config.startup_timeout_ms());
    handshake(
        Handshake {
            server: options.server,
            directory: options.directory,
            elicitation: options.elicitation.clone(),
            client_info: options.client_info,
            roots: options.roots,
            events: options.events,
            skills: options.skills,
            apps: options.apps,
            negotiation: Some(protocol),
            probe: (protocol == Protocol::Auto).then(|| PROBE_TIMEOUT.min(configured)),
            startup,
        },
        transport,
        events,
        last_error,
    )
    .await
}

struct Handshake<'a> {
    server: &'a str,
    directory: &'a Path,
    elicitation: Option<Arc<dyn ElicitationHandler>>,
    client_info: &'a ClientInfo,
    roots: bool,
    events: bool,
    skills: bool,
    apps: bool,
    negotiation: Option<crate::config::Protocol>,
    /// How long the version probe waits, when shorter than `startup`.
    probe: Option<Duration>,
    startup: Duration,
}

async fn handshake(
    options: Handshake<'_>,
    transport: Arc<dyn Transport>,
    events: mpsc::UnboundedReceiver<crate::transport::TransportEvent>,
    last_error: Arc<Mutex<Option<String>>>,
) -> Result<Opened, McpError> {
    let server = options.server;
    let client = Client::new(
        transport.clone(),
        events,
        ClientConfig {
            server: server.to_string(),
            client_info: options.client_info.clone(),
            negotiation: options.negotiation,
            probe_timeout: options.probe,
            elicitation: options.elicitation.clone(),
            root_uri: file_url(options.directory),
            without_roots: !options.roots,
            events: options.events,
            skills: options.skills,
            apps: options.apps,
        },
    );
    let name = server.to_string();
    // Background work such as the standalone SSE stream reports failures only here.
    client.set_on_error(move |error| {
        if matches!(error, McpError::Aborted(_)) {
            return;
        }
        // A late reply to a request that was already cancelled or timed out isn't a transport failure (#72293).
        if let McpError::Other(message) = error
            && message.starts_with("Received a response for an unknown message ID:")
        {
            tracing::debug!(server = %name, "unmatched MCP response");
            return;
        }
        let described = error.describe();
        *last_error.lock() = Some(described.clone());
        tracing::warn!(server = %name, error = %described, "mcp transport error");
    });
    match client.connect(options.startup).await {
        Ok(()) => Ok(Opened { client }),
        Err(error) => {
            transport.close().await;
            Err(error)
        }
    }
}

/// `failure(error)`: maps a request failure, detecting legacy session expiry (reported once).
fn map_failure(
    client: &Client,
    server: &str,
    session: &Mutex<SessionState>,
    last_error: &Mutex<Option<String>>,
    error: McpError,
) -> McpError {
    // A tool call that relists first can fail with the list's already mapped expiry.
    if matches!(
        error,
        McpError::SessionExpired { .. }
            | McpError::RequestInterrupted { .. }
            | McpError::ReplyLost { .. }
            | McpError::NeedsAuth { .. }
    ) {
        return error;
    }
    // The server refused the credential even after a refresh, or there is none it would take: only a new login helps.
    // A 403 for more scope is left to fail the one request: servers ask for it per tool, and a new login asks for the
    // scope of the first challenge, so ending the connection would only take the server's other tools down with it.
    if matches!(
        error,
        McpError::Unauthorized(_) | McpError::Http { code: SdkErrorCode::ClientHttpAuthentication, .. }
    ) {
        return McpError::NeedsAuth { server: server.to_string(), message: error.describe() };
    }
    // Upstream's SDK patch fails a request whose response stream ended once nothing is left to resume it from.
    if error.sdk_code() == Some(SdkErrorCode::ResponseStreamEnded) {
        return McpError::ReplyLost { server: server.to_string() };
    }
    // Reconnecting after an expiry closes this client, aborting any other calls still in flight on it.
    if session.lock().reported && error.is_connection_closed() {
        return McpError::RequestInterrupted { server: server.to_string() };
    }
    let status = error.http_status();
    let Some(status) = status else { return McpError::other(explain(&error, last_error)) };
    if client.transport().session_id().is_none() || client.transport().kind() != TransportKind::Http {
        return McpError::other(explain(&error, last_error));
    }
    let text = match &error {
        McpError::Http { text, .. } => text.clone().unwrap_or_default(),
        _ => String::new(),
    };
    // Some servers answer a method they don't implement with a 404 that carries a JSON-RPC method-not-found error.
    let expired = (status == 404 && !method_not_found(&text))
        || (status == 400
            && (text.contains("Bad Request: Server not initialized") || text.contains("No valid session ID provided")));
    if !expired {
        return McpError::other(explain(&error, last_error));
    }
    let callback = {
        let mut session = session.lock();
        if session.reported {
            None
        } else {
            session.reported = true;
            session.expired.clone()
        }
    };
    if let Some(callback) = callback {
        callback();
    }
    McpError::SessionExpired { server: server.to_string() }
}

/// `decodeMethodNotFound`: a body of `{"error": {"code": -32601, ...}, ...}`.
fn method_not_found(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value.get("error")?.get("code")?.as_f64())
        .is_some_and(|code| code == crate::error::codes::METHOD_NOT_FOUND as f64)
}

/// The execution timeout of an attached client's tool calls (`ATTACHED_EXECUTION_TIMEOUT`).
pub const ATTACHED_EXECUTION_TIMEOUT: Duration = Duration::from_secs(10 * 60);

fn connect_error(server: &str, error: &McpError, last_error: &Mutex<Option<String>>) -> ConnectError {
    let cause = error.negotiated();
    // A server that refuses a token it just saw refreshed needs a new login; connecting again would refresh in a loop.
    match cause {
        McpError::Unauthorized(message) | McpError::InsufficientScope(message) => {
            return ConnectError::NeedsAuth { server: server.to_string(), message: message.clone() };
        }
        McpError::Http { code: SdkErrorCode::ClientHttpAuthentication, message, .. } => {
            return ConnectError::NeedsAuth { server: server.to_string(), message: message.clone() };
        }
        _ => {}
    }
    if let McpError::UnsupportedProtocolVersion { message, supported, .. } = error {
        return ConnectError::connect(
            server,
            format!(
                "{message}; the server supports {}. Set \"protocol\" for this server to one of those or to \"legacy\".",
                supported.join(", ")
            ),
        );
    }
    let refusal = if cause.missing() {
        Some(Refusal::Missing)
    } else if cause.repeats() {
        None
    } else {
        Some(Refusal::Answered)
    };
    ConnectError::Connect { server: server.to_string(), message: explain(error, last_error), refusal }
}

impl Connection {
    /// Connects a server that answers `roots/list` and does not declare MCP Events. `auth_provider` is used for
    /// remote servers only.
    pub async fn connect(
        server: &str,
        config: &ServerConfig,
        directory: &Path,
        auth_provider: Option<Arc<ConnectAuth>>,
        elicitation: Option<Arc<dyn ElicitationHandler>>,
        client_info: &ClientInfo,
    ) -> Result<Connection, ConnectError> {
        Self::open(ConnectOptions { server, config, directory, auth_provider, elicitation, client_info, roots: true, events: false, skills: false, apps: false })
            .await
    }

    /// `McpClient.connect`.
    pub async fn open(options: ConnectOptions<'_>) -> Result<Connection, ConnectError> {
        let (server, config, directory) = (options.server, options.config, options.directory);
        let last_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let session = Arc::new(Mutex::new(SessionState::default()));
        // One for the connection's every transport, so closing it reaches them all.
        let auth = options.auth_provider.clone().map(crate::oauth::ConnectionAuth::new);
        let opened: Result<Opened, McpError> = match config {
            ServerConfig::Local(local) => {
                let mut parts = local.command.iter();
                let command = parts.next().cloned().unwrap_or_default();
                let args: Vec<String> = parts.cloned().collect();
                let mut environment = IndexMap::new();
                if command == "opencode" {
                    environment.insert("BUN_BE_BUN".to_string(), "1".to_string());
                }
                for (k, v) in local.environment.iter().flatten() {
                    environment.insert(k.clone(), v.clone());
                }
                let cwd = resolve_cwd(directory, local.cwd.as_deref());
                let protocol = config.negotiation();
                let startup = Duration::from_millis(config.startup_timeout_ms());
                let spawn = |protocol: Protocol| {
                    let (tx, rx) = mpsc::unbounded_channel();
                    let transport: Arc<dyn Transport> = StdioTransport::new(
                        StdioOptions {
                            server: server.to_string(),
                            command: command.clone(),
                            args: args.clone(),
                            cwd: cwd.clone(),
                            environment: environment.clone(),
                        },
                        tx,
                    );
                    initialize(&options, transport, rx, last_error.clone(), protocol, startup)
                };
                // Some legacy servers exit on the auto probe's unknown request (Python SDK 1.3 does), so respawn for
                // initialize. A shared connection (no roots) can't be legacy, so the pool opens its own private one
                // instead.
                match spawn(protocol).await {
                    Err(error)
                        if protocol == Protocol::Auto
                            && options.roots
                            && matches!(
                                error.sdk_code(),
                                Some(SdkErrorCode::ConnectionClosed | SdkErrorCode::EraNegotiationFailed)
                            ) =>
                    {
                        spawn(Protocol::Legacy).await
                    }
                    other => other,
                }
            }
            ServerConfig::Remote(remote) => {
                let Ok(configured) = Url::parse(&remote.url) else {
                    return Err(ConnectError::connect(server, format!("Invalid MCP server URL: {}", remote.url)));
                };
                let fetch = Fetcher::new(server.to_string());
                // Servers that bundle their own Code Mode expose raw tools with ?codemode=false.
                let dialed = dial_url(&configured, remote.codemode);
                let added_codemode = dialed.is_some();
                let url = dialed.unwrap_or_else(|| configured.clone());
                // Every attempt opens a fresh transport; no retry starts once the startup timeout has passed.
                let startup = Duration::from_millis(config.startup_timeout_ms());
                let deadline = Instant::now() + startup;
                let protocol = config.negotiation();
                let open = |url: Url, protocol: Protocol, startup: Duration| {
                    let fetch = fetch.clone();
                    let auth_provider = auth.clone();
                    let last_error = last_error.clone();
                    let options = &options;
                    async move {
                        let (tx, rx) = mpsc::unbounded_channel();
                        let transport: Arc<dyn Transport> = HttpTransport::new(
                            HttpOptions { url, headers: remote.headers.clone(), auth_provider, fetch },
                            tx,
                        );
                        initialize(options, transport, rx, last_error, protocol, startup).await
                    }
                };
                // Over HTTP an unanswered auto probe looks like an outage and a 5xx answer like a failed connect, but
                // slow legacy servers may still initialize within what is left of the startup timeout, and many
                // (Spring AI among them) answer the unknown server/discover with a 500.
                let negotiate = |url: Url| {
                    let open = &open;
                    async move {
                        match open(url.clone(), protocol, startup).await {
                            Err(error)
                                if protocol == Protocol::Auto
                                    && (error.sdk_code() == Some(SdkErrorCode::RequestTimeout)
                                        || matches!(
                                            error,
                                            McpError::Http { code: SdkErrorCode::EraNegotiationFailed, .. }
                                        )) =>
                            {
                                let now = Instant::now();
                                if now < deadline { open(url, Protocol::Legacy, deadline - now).await } else { Err(error) }
                            }
                            other => other,
                        }
                    }
                };
                retrying(server, "MCP connect", Some(deadline), || {
                    let negotiate = &negotiate;
                    let url = url.clone();
                    let configured = configured.clone();
                    async move {
                        match negotiate(url).await {
                            Err(error)
                                if added_codemode && matches!(error.http_status(), Some(400) | Some(404)) =>
                            {
                                // Servers that reject unknown query params get one retry at the configured URL.
                                negotiate(configured).await
                            }
                            other => other,
                        }
                    }
                })
                .await
            }
        };
        let opened = opened.map_err(|error| connect_error(server, &error, &last_error))?;
        let catalog = Duration::from_millis(TimeoutConfig::catalog_ms(config.timeout()));
        // Events are defined for 2026-07-28 only.
        let events = (options.events && opened.client.offers_events()).then(|| {
            let (client, name, session, last_error) = (opened.client.clone(), server.to_string(), session.clone(), last_error.clone());
            let failure: crate::events::Failure =
                Arc::new(move |error| map_failure(&client, &name, &session, &last_error, error));
            crate::events::EventsState::start(server, opened.client.clone(), catalog, failure)
        });
        let listener = hold_list_changes(server, &opened.client, catalog);
        // MCP Skills (SEP-2640), a beta extension, serves skill files as resources.
        let skills = options.skills
            && opened.client.has_resources()
            && crate::skills::declared(opened.client.server_capabilities().as_ref());
        Ok(Connection {
            server: server.to_string(),
            client: opened.client,
            last_error,
            session,
            catalog,
            execution: Duration::from_millis(TimeoutConfig::execution_ms(config.timeout())),
            closed: Mutex::new(false),
            events,
            listener: Mutex::new(listener),
            skills,
            auth,
        })
    }

    /// `McpClient.connect` with an `attached` config: an MCP server a client hosts over a transport the client already
    /// opened, such as a socket (`mcp/socket-client.ts`). Attached clients run ordinary SDK servers over the legacy
    /// `initialize` handshake, with the default startup and catalog timeouts and a 10-minute execution timeout. The
    /// connection answers `roots/list` and does not declare MCP Events.
    pub async fn attach(
        server: &str,
        transport: Arc<dyn Transport>,
        events: mpsc::UnboundedReceiver<crate::transport::TransportEvent>,
        directory: &Path,
        elicitation: Option<Arc<dyn ElicitationHandler>>,
        client_info: &ClientInfo,
    ) -> Result<Connection, ConnectError> {
        let last_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let opened = handshake(
            Handshake {
                server,
                directory,
                elicitation,
                client_info,
                roots: true,
                events: false,
                skills: false,
                apps: false,
                negotiation: Some(crate::config::Protocol::Legacy),
                probe: None,
                startup: Duration::from_millis(TimeoutConfig::startup_ms(None)),
            },
            transport,
            events,
            last_error.clone(),
        )
        .await
        .map_err(|error| connect_error(server, &error, &last_error))?;
        Ok(Connection {
            server: server.to_string(),
            client: opened.client,
            last_error,
            session: Arc::new(Mutex::new(SessionState::default())),
            catalog: Duration::from_millis(TimeoutConfig::catalog_ms(None)),
            execution: ATTACHED_EXECUTION_TIMEOUT,
            closed: Mutex::new(false),
            events: None,
            listener: Mutex::new(None),
            skills: false,
            auth: None,
        })
    }

    pub fn client(&self) -> &Arc<Client> {
        &self.client
    }

    /// True when the connection negotiated revision 2026-07-28 or later.
    pub fn modern(&self) -> bool {
        self.client.is_modern()
    }

    /// The protocol revision the connection negotiated, such as "2025-11-25".
    pub fn protocol_version(&self) -> Option<String> {
        self.client.negotiated_protocol_version()
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    /// `client.getInstructions()?.trim() || undefined`.
    pub fn instructions(&self) -> Option<String> {
        self.client.instructions().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    pub fn session_id(&self) -> Option<String> {
        self.client.transport().session_id()
    }

    /// Maps a request failure, detecting legacy session expiry.
    fn failure(&self, error: McpError) -> McpError {
        map_failure(&self.client, &self.server, &self.session, &self.last_error, error)
    }

    /// The connection's MCP Events state, when it has events.
    pub(crate) fn events_state(&self) -> Option<Arc<crate::events::EventsState>> {
        self.events.clone()
    }

    async fn list<F, Fut>(&self, what: &str, run: F) -> Result<Vec<Value>, McpError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<Value>, McpError>>,
    {
        self.list_value(what, run).await
    }

    /// Catalog listings and resource reads are safe to retry after transient failures.
    pub(crate) async fn list_value<T, F, Fut>(&self, what: &str, run: F) -> Result<T, McpError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T, McpError>>,
    {
        let result = retrying(&self.server, what, None, run).await.map_err(|e| self.failure(e));
        if let Err(error) = &result {
            tracing::warn!(server = %self.server, error = %error, "failed to {what}");
        }
        result
    }

    /// `failure(error).message`.
    pub(crate) fn failure_message(&self, error: McpError) -> String {
        self.failure(error).to_string()
    }

    pub(crate) fn catalog_options(&self) -> RequestOptions {
        RequestOptions { timeout: Some(self.catalog), ..Default::default() }
    }

    pub async fn tools(&self) -> Result<Vec<Map<String, Value>>, McpError> {
        let options = self.catalog_options();
        let items = self.list("list MCP tools", || self.client.list_tools(&options)).await?;
        Ok(crate::tool_check::check_tools(&self.server, items))
    }

    pub async fn prompts(&self) -> Result<Vec<Map<String, Value>>, McpError> {
        let options = self.catalog_options();
        let items = self.list("list MCP prompts", || self.client.list_prompts(&options)).await?;
        Ok(items.into_iter().filter_map(|v| v.as_object().cloned()).collect())
    }

    pub async fn resources(&self) -> Result<Vec<Map<String, Value>>, McpError> {
        let options = self.catalog_options();
        let items = self.list("list MCP resources", || self.client.list_resources(&options)).await?;
        Ok(items.into_iter().filter_map(|v| v.as_object().cloned()).collect())
    }

    pub async fn resource_templates(&self) -> Result<Vec<Map<String, Value>>, McpError> {
        let options = self.catalog_options();
        let items = self
            .list("list MCP resource templates", || self.client.list_resource_templates(&options))
            .await?;
        Ok(items.into_iter().filter_map(|v| v.as_object().cloned()).collect())
    }

    async fn request(
        &self,
        what: &str,
        method: &str,
        params: Value,
        progress: bool,
        elicitation: Option<Arc<dyn ElicitationHandler>>,
    ) -> Result<Value, McpError> {
        let options = RequestOptions { timeout: Some(self.execution), progress, elicitation, ..Default::default() };
        let result = if method == "tools/call" {
            let result = self.client.call_tool(params.clone(), &options).await;
            match result {
                // A modern server rejects headers mirrored from a stale definition before running the tool, so
                // relist and retry once with the fresh definition.
                Err(McpError::Protocol { code: HEADER_MISMATCH, .. }) if self.modern() => match self.tools().await {
                    Ok(_) => self.client.call_tool(params, &options).await,
                    Err(error) => Err(error),
                },
                other => other,
            }
        } else {
            self.client.request(method, Some(params), &options).await
        };
        let result = result.map_err(|e| self.failure(e));
        if let Err(error) = &result {
            tracing::warn!(server = %self.server, error = %error, "failed to {what}");
        }
        result
    }

    /// `readResource`: `Ok(None)` when the server does not advertise resources.
    pub async fn read_resource(&self, uri: &str) -> Result<Option<Value>, McpError> {
        self.read_resource_for(uri, None).await
    }

    /// `readResource` whose elicitations go to `elicitation` (`PerRequest`).
    pub async fn read_resource_for(&self, uri: &str, elicitation: Option<Arc<dyn ElicitationHandler>>) -> Result<Option<Value>, McpError> {
        if !self.client.has_resources() {
            return Ok(None);
        }
        // Resource reads are read-only, so a transient failure is retried as a listing is (2.6.4 #71473).
        let what = "read MCP resource";
        let options = RequestOptions { timeout: Some(self.execution), elicitation, ..Default::default() };
        let params = json!({"uri": uri});
        let result = retrying(&self.server, what, None, || self.client.request("resources/read", Some(params.clone()), &options))
            .await
            .map_err(|e| self.failure(e));
        if let Err(error) = &result {
            tracing::warn!(server = %self.server, error = %error, "failed to {what}");
        }
        result.map(Some)
    }

    /// `prompts/get` with `arguments: args ?? {}`.
    pub async fn prompt(&self, name: &str, args: Option<&IndexMap<String, String>>) -> Result<Value, McpError> {
        self.prompt_for(name, args, None).await
    }

    /// `prompts/get` whose elicitations go to `elicitation` (`PerRequest`).
    pub async fn prompt_for(
        &self,
        name: &str,
        args: Option<&IndexMap<String, String>>,
        elicitation: Option<Arc<dyn ElicitationHandler>>,
    ) -> Result<Value, McpError> {
        let arguments = serde_json::to_value(args.cloned().unwrap_or_default()).unwrap_or(json!({}));
        self.request("get MCP prompt", "prompts/get", json!({"name": name, "arguments": arguments}), false, elicitation).await
    }

    /// `tools/call` with `arguments: args ?? {}` and `_meta["ai.opencode/sessionID"]` when known.
    /// MCP Skills, when the connection declared them and the server offers them with resources. Experimental: MCP
    /// Skills is a beta extension.
    pub fn offers_skills(&self) -> bool {
        self.skills
    }

    /// Every valid skill the server lists (`skills/list`, every page); invalid entries are logged and skipped. No file
    /// is read.
    pub async fn skills(&self) -> Result<Vec<crate::skills::SkillEntry>, McpError> {
        let options = self.catalog_options();
        let modern = self.modern();
        let items = self
            .list_value("list MCP skills", || {
                self.client.list_checked(crate::skills::SKILLS_LIST_METHOD, "skills", &options, |page| cache_fields(page, modern))
            })
            .await?;
        let (skills, invalid) = crate::skills::partition_entries(&items);
        for entry in invalid {
            tracing::warn!(server = %self.server, uri = ?entry.uri, reason = %entry.reason, "skipping invalid MCP skill");
        }
        Ok(skills)
    }

    /// One skill by its `SKILL.md` URI, listed or not (`skills/get`). No file is read.
    pub async fn get_skill(&self, uri: &str) -> Result<crate::skills::SkillEntry, McpError> {
        let result = self.request("get MCP skill", crate::skills::SKILLS_GET_METHOD, json!({"uri": uri}), false, None).await?;
        let invalid = |message: String| McpError::sdk(crate::error::SdkErrorCode::InvalidResult, message);
        cache_fields(&result, self.modern()).map_err(|e| self.failure(e))?;
        let entry = match crate::skills::check_entry(result.get("skill").unwrap_or(&Value::Null)) {
            Ok(entry) => entry,
            Err(problems) => return Err(invalid(format!("skills/get returned an invalid entry for {uri}: {}", problems.join("; ")))),
        };
        let listed = crate::skills::entry_uri(&entry);
        if crate::skills::uri::canonical_uri(listed) != crate::skills::uri::canonical_uri(uri) {
            return Err(invalid(format!("skills/get for {uri} returned {listed}")));
        }
        Ok(entry)
    }

    /// Reads one file of a listed skill, its `SKILL.md` when `reference` is `None`, and checks its size, digest and,
    /// for `SKILL.md`, frontmatter against the entry.
    pub async fn read_skill(&self, entry: &crate::skills::SkillEntry, reference: Option<&str>) -> Result<crate::skills::SkillFile, McpError> {
        use crate::skills::ReadFailure;
        let failure = |failure: ReadFailure| match failure {
            ReadFailure::Mismatch { check, uri, message } => McpError::SkillMismatch { uri, check: check.as_str().to_string(), message },
            ReadFailure::Invalid(message) => McpError::sdk(crate::error::SdkErrorCode::InvalidResult, message),
        };
        let result = async {
            if let Err(problems) = crate::skills::check_entry(&Value::Object(entry.clone())) {
                return Err(McpError::other(format!(
                    "{} is not a valid skill entry: {}",
                    crate::skills::entry_uri(entry),
                    problems.join("; ")
                )));
            }
            let target = crate::skills::resolve_target(entry, reference).map_err(failure)?;
            let read = self.request("read MCP resource", "resources/read", json!({"uri": target.uri}), false, None).await?;
            // On 2026-07-28 a read result is cacheable too.
            if cache_fields(&read, self.modern()).is_err() {
                return Err(McpError::sdk(
                    crate::error::SdkErrorCode::InvalidResult,
                    "Invalid result for resources/read: ttlMs and cacheScope are required",
                ));
            }
            crate::skills::verify(entry, &target, &read).map_err(failure)
        }
        .await;
        if let Err(error) = &result {
            tracing::warn!(server = %self.server, error = %error, "failed to read MCP skill file");
        }
        result
    }

    pub async fn call_tool(&self, name: &str, args: Option<Value>, session_id: Option<&str>) -> Result<CallToolResult, McpError> {
        self.call_tool_for(name, args, session_id, None).await
    }

    /// `tools/call` whose elicitations go to `elicitation` (`PerRequest`).
    pub async fn call_tool_for(
        &self,
        name: &str,
        args: Option<Value>,
        session_id: Option<&str>,
        elicitation: Option<Arc<dyn ElicitationHandler>>,
    ) -> Result<CallToolResult, McpError> {
        let mut params = json!({"name": name, "arguments": args.unwrap_or_else(|| json!({}))});
        if let Some(session_id) = session_id {
            params["_meta"] = json!({"ai.opencode/sessionID": session_id});
        }
        // Requesting progress keeps long calls alive; execution is the hard wall.
        let result = self.request("call MCP tool", "tools/call", params, true, elicitation).await?;
        Ok(to_call_tool_result(&result))
    }

    pub fn on_close(&self, callback: impl Fn(String) + Send + Sync + 'static) {
        let last_error = self.last_error.clone();
        self.client.set_on_close(move || {
            let reason = match last_error.lock().clone() {
                Some(last) => format!("Connection closed: {last}"),
                None => "Connection closed".to_string(),
            };
            callback(reason);
        });
    }

    pub fn on_session_expired(&self, callback: impl Fn() + Send + Sync + 'static) {
        self.session.lock().expired = Some(Arc::new(callback));
    }

    pub fn on_tools_changed(&self, callback: impl Fn() + Send + Sync + 'static) {
        self.client.set_on_tools_changed(callback);
    }

    pub fn on_prompts_changed(&self, callback: impl Fn() + Send + Sync + 'static) {
        self.client.set_on_prompts_changed(callback);
    }

    pub fn on_resources_changed(&self, callback: impl Fn() + Send + Sync + 'static) {
        self.client.set_on_resources_changed(callback);
    }

    /// Teardown: terminate the legacy HTTP session (1 s timeout) unless expiry was reported, then
    /// close the transport (killing a stdio process).
    pub async fn close(&self) {
        {
            let mut closed = self.closed.lock();
            if *closed {
                return;
            }
            *closed = true;
        }
        // First, so every request closing makes, listens included, reuses the token last sent (2.6.7 #71902).
        if let Some(auth) = &self.auth {
            auth.close();
        }
        self.client.clear_on_error();
        // On disconnect the client detaches the transport, then calls on_close before failing pending requests.
        // Their errors still need the cause, so clear it only when we initiate shutdown (2.6.4 #72293).
        if self.client.is_attached() {
            *self.last_error.lock() = None;
        }
        if let Some(events) = &self.events {
            events.stop();
        }
        if let Some(listener) = self.listener.lock().take() {
            listener.abort();
        }
        let transport = self.client.transport().clone();
        let reported = self.session.lock().reported;
        if transport.session_id().is_some() && !reported {
            let result = match tokio::time::timeout(TERMINATE_TIMEOUT, transport.terminate_session()).await {
                Ok(result) => result,
                Err(_) => Err(McpError::other(format!("Timed out after {}ms", TERMINATE_TIMEOUT.as_millis()))),
            };
            if let Err(error) = result {
                tracing::warn!(server = %self.server, error = %error, "failed to terminate MCP session");
            }
        }
        self.client.close().await;
    }
}

/// `dialUrl`: the URL a remote server is dialed at when it differs from the configured one. Servers that bundle their
/// own Code Mode expose raw tools with `?codemode=false`, so it is added unless the config turns Code Mode off, the URL
/// already names `codemode`, or the host rejects unknown query parameters.
pub fn dial_url(url: &Url, codemode: Option<bool>) -> Option<Url> {
    if codemode == Some(false) || url.query_pairs().any(|(k, _)| k == "codemode") || rejects_unknown_query(url) {
        return None;
    }
    let mut dialed = url.clone();
    let mut pairs: Vec<(String, String)> = url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    pairs.push(("codemode".into(), "false".into()));
    dialed.set_query(Some(&crate::oauth::fetch::encode_form(&pairs)));
    Some(dialed)
}

/// Hosts that reject any unknown query parameter and have no Code Mode of their own, so adding
/// `?codemode=false` only costs a failed request before the retry at the configured URL
/// (`rejectsUnknownQuery`).
pub fn rejects_unknown_query(url: &Url) -> bool {
    let host = match url.host() {
        Some(url::Host::Domain(domain)) => domain.to_string(),
        Some(url::Host::Ipv4(ip)) => ip.to_string(),
        Some(url::Host::Ipv6(ip)) => format!("[{ip}]"),
        None => String::new(),
    };
    // Google Workspace MCP (gmailmcp, drivemcp, calendarmcp, ...) returns 404.
    if host.ends_with(".googleapis.com") {
        return true;
    }
    // Zoho MCP gateways (zohomcp.com, zohomcp.eu, ...) return 400.
    static ZOHO: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(^|\.)zohomcp\.[a-z.]+$").unwrap());
    if ZOHO.is_match(&host) {
        return true;
    }
    // Dropbox MCP returns 429, which the configured-URL retry does not cover.
    if host == "mcp.dropbox.com" {
        return true;
    }
    // Wolfram AgentTools MCP treats any query string as a separate resource and returns 401.
    if host == "agenttools.wolfram.com" {
        return true;
    }
    // LaunchDarkly's hosted MCP rejects unknown query parameters with 400.
    if host == "mcp.launchdarkly.com" {
        return true;
    }
    // Loopback servers run on this machine (Figma Desktop's Dev Mode MCP returns 404), so they are not
    // hosted Code Mode servers.
    static LOOPBACK: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^127(\.\d+){3}$").unwrap());
    host == "localhost" || host == "[::1]" || LOOPBACK.is_match(&host)
}

#[cfg(test)]
mod query_tests {
    use super::*;

    #[test]
    fn stdio_cwd_expands_the_host_home() {
        let (dir, home) = (Path::new("/work/project"), Path::new("/home/me"));
        assert_eq!(resolve_with_home(dir, "~", home), PathBuf::from("/home/me"));
        assert_eq!(resolve_with_home(dir, "~/tools/../bin", home), PathBuf::from("/home/me/bin"));
        assert_eq!(resolve_with_home(dir, "sub/./x", home), PathBuf::from("/work/project/sub/x"));
        assert_eq!(resolve_with_home(dir, "../other", home), PathBuf::from("/work/other"));
        assert_eq!(resolve_with_home(dir, "/abs", home), PathBuf::from("/abs"));
        assert_eq!(resolve_with_home(dir, "~user/x", home), PathBuf::from("/work/project/~user/x"));
        assert_eq!(resolve_cwd(dir, None), PathBuf::from("/work/project"));
        assert_eq!(resolve_cwd(dir, Some("")), PathBuf::from("/work/project"));
    }

    #[test]
    fn hosts_that_reject_unknown_query_parameters() {
        for url in [
            "https://gmailmcp.googleapis.com/mcp/v1",
            "https://mcp.zohomcp.com/x",
            "https://zohomcp.eu/x",
            "https://mcp.dropbox.com/mcp",
            "https://agenttools.wolfram.com/mcp",
            "https://mcp.launchdarkly.com/mcp",
            "http://localhost:3845/mcp",
            "http://127.0.0.1:3845/mcp",
            "http://[::1]:3845/mcp",
        ] {
            assert!(rejects_unknown_query(&Url::parse(url).unwrap()), "{url}");
        }
        for url in ["https://mcp.example.com/mcp", "https://googleapis.com.evil.example/x", "http://10.0.0.1/mcp", "https://notzohomcp.com/x", "https://dropbox.com/mcp", "https://x.mcp.dropbox.com/mcp"] {
            assert!(!rejects_unknown_query(&Url::parse(url).unwrap()), "{url}");
        }
    }

    /// `MCP config boundary`: `dials %s with codemode %s at %s` (quirks.test.ts, 2.6.7 #74439). Only URLs are built;
    /// nothing is dialed.
    #[test]
    fn dials_the_url_with_codemode_false_unless_the_host_rejects_unknown_query_parameters() {
        let cases: [(&str, Option<bool>, Option<&str>); 14] = [
            ("https://mcp.example.com/mcp", None, Some("https://mcp.example.com/mcp?codemode=false")),
            ("https://mcp.example.com/mcp", Some(false), None),
            ("https://mcp.example.com/mcp?codemode=true", None, None),
            ("https://gmailmcp.googleapis.com/mcp", None, None),
            ("https://mcp.zohomcp.eu/mcp", None, None),
            ("https://mcp.dropbox.com/mcp", None, None),
            ("https://agenttools.wolfram.com/mcp", None, None),
            ("https://mcp.launchdarkly.com/mcp", None, None),
            ("https://agenttools.wolfram.com/mcp?team=1", None, None),
            ("https://mcp.launchdarkly.com/mcp?toolsets=core", None, None),
            ("https://wolfram.com/mcp", None, Some("https://wolfram.com/mcp?codemode=false")),
            ("https://launchdarkly.com/mcp", None, Some("https://launchdarkly.com/mcp?codemode=false")),
            ("https://mcp.example.com/mcp?team=1", None, Some("https://mcp.example.com/mcp?team=1&codemode=false")),
            ("http://127.0.0.1:3845/mcp", None, None),
        ];
        for (url, codemode, dialed) in cases {
            let got = dial_url(&Url::parse(url).unwrap(), codemode);
            assert_eq!(got.as_ref().map(Url::as_str), dialed, "{url} {codemode:?}");
        }
    }
}
