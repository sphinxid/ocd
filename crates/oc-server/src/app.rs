//! Shared server state, readiness and the dispatch gate (readiness + process-level auth).

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::LazyLock;

use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use regex::Regex;
use serde_json::json;

use crate::auth::{Auth, Pairing, Tickets, unauthorized_response};
use crate::context::{LocationRef, ServerMeta};
use crate::error::{ApiError, json_response};
use crate::generated::Backend;
use crate::router::parse_query;
use crate::webui::WebUi;

/// Lifecycle state of the server process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Starting = 0,
    Ready = 1,
    Failed = 2,
    Stopping = 3,
}

impl Status {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Status::Ready,
            2 => Status::Failed,
            3 => Status::Stopping,
            _ => Status::Starting,
        }
    }
}

pub(crate) struct App {
    pub backend: Arc<dyn Backend>,
    pub meta: Arc<ServerMeta>,
    pub auth: Auth,
    pub pairing: Pairing,
    pub tickets: Tickets,
    pub cors: Vec<String>,
    pub web_ui: Option<Arc<WebUi>>,
    status: AtomicU8,
}

impl App {
    pub fn new(
        backend: Arc<dyn Backend>,
        meta: Arc<ServerMeta>,
        auth: Auth,
        cors: Vec<String>,
        web_ui: Option<Arc<WebUi>>,
    ) -> Self {
        Self {
            backend,
            meta,
            auth,
            pairing: Pairing::new(),
            tickets: Tickets::new(),
            cors,
            web_ui,
            status: AtomicU8::new(Status::Starting as u8),
        }
    }

    pub fn status(&self) -> Status {
        Status::from_u8(self.status.load(Ordering::SeqCst))
    }

    pub fn set_status(&self, s: Status) {
        self.status.store(s as u8, Ordering::SeqCst);
    }

    /// L-scope check: the directory must exist (`LocationNotFoundError` otherwise).
    pub fn check_location(&self, location: &LocationRef) -> Result<(), ApiError> {
        if std::path::Path::new(&location.directory).is_dir() {
            Ok(())
        } else {
            Err(ApiError::location_not_found(&location.directory))
        }
    }
}

/// `MCP_CLIENT_PATH`.
pub(crate) const MCP_CLIENT_PATH: &str = "/api/experimental/client-mcp";

static PAIRING_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/auth/connect/[^/]+$").expect("regex"));
static PTY_CONNECT_PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/api/pty/[^/]+/connect$").expect("regex"));
static PERSISTENT_CONNECT_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/experimental/persistent-pty/[^/]+/connect$").expect("regex"));

pub(crate) fn is_pairing_connect(path: &str) -> bool {
    PAIRING_PATH.is_match(path)
}

/// `MACHINE_FILE_READ_PATH` (2.4.5).
pub(crate) const MACHINE_FILE_READ_PATH: &str = "/api/experimental/machine/file/read";

/// `singleSearchParam`: the value of a query key given exactly once and not empty.
pub(crate) fn single_search_param<'a>(query: &'a [(String, String)], key: &str) -> Option<&'a str> {
    let mut values = query.iter().filter(|(k, _)| k == key);
    let (_, value) = values.next()?;
    (values.next().is_none() && !value.is_empty()).then_some(value.as_str())
}

/// `rawRequestURL` (2.4.5, #68279): a request target that may take a ticket bypass. Parsing before the router must
/// not normalize `..` or `//host`, nor allow `;`, `#` or `\` in the path, where the router splits differently from a
/// WHATWG URL; such a target never skips the credential check.
pub(crate) fn raw_request_url_ok(target: &str) -> bool {
    if !target.starts_with('/') || target.starts_with("//") {
        return false;
    }
    let pathname = target.split_once('?').map_or(target, |(p, _)| p);
    if pathname.contains([';', '#', '\\']) {
        return false;
    }
    !pathname.split('/').any(|segment| {
        let lower = segment.to_ascii_lowercase();
        matches!(lower.as_str(), "." | ".." | "%2e" | "%2e%2e" | ".%2e" | "%2e.")
    })
}

/// A ticketed PTY or client MCP connect (`hasPtyConnectTicketURL`, `hasPersistentPtyConnectTicketURL`,
/// `hasMcpClientTicketURL`): browsers cannot set headers on WebSocket upgrades, so these skip the credential check and
/// their handlers consume and validate the ticket. 2.4.5: only a GET carrying exactly one non-empty `ticket`.
pub(crate) fn has_pty_ticket(method: &Method, path: &str, query: &[(String, String)]) -> bool {
    method == Method::GET
        && (PTY_CONNECT_PATH.is_match(path) || PERSISTENT_CONNECT_PATH.is_match(path) || path == MCP_CLIENT_PATH)
        && single_search_param(query, "ticket").is_some()
}

/// A machine file read whose signed ticket verifies for its exact `path` (2.4.5): media elements cannot send
/// credentials. With `machines` off no ticket is ever issued.
pub(crate) fn has_machine_file_ticket(app: &App, method: &Method, path: &str, query: &[(String, String)]) -> bool {
    if !(method == Method::GET || method == Method::HEAD) || path != MACHINE_FILE_READ_PATH {
        return false;
    }
    match (single_search_param(query, "ticket"), single_search_param(query, "path")) {
        (Some(ticket), Some(file)) => app.auth.verify_file_ticket(ticket, file),
        _ => false,
    }
}

fn unavailable(status: Status) -> Response {
    if status == Status::Failed {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({
                "code": "service_failed",
                "message": "The background service could not start.",
                "action": "Run `opencode service restart` after checking the service logs.",
            }),
        );
    }
    let code = if status == Status::Stopping { "service_stopping" } else { "service_starting" };
    let mut res = json_response(StatusCode::SERVICE_UNAVAILABLE, &json!({ "code": code }));
    res.headers_mut().insert("retry-after", HeaderValue::from_static("1"));
    res
}

fn info_response(app: &App, status: Status) -> Response {
    let info = app.meta.info(None);
    let code = match status {
        Status::Ready => StatusCode::OK,
        Status::Failed => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    let mut res = json_response(code, &serde_json::to_value(&info).unwrap_or_default());
    if matches!(status, Status::Starting | Status::Stopping) {
        res.headers_mut().insert("retry-after", HeaderValue::from_static("1"));
    }
    res
}

/// `dispatch` (upstream process.ts): `/api/info` before ready, process-level auth (also for
/// unknown routes and `/openapi.json`), readiness 503s.
pub(crate) async fn gate(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let query = parse_query(req.uri().query());
    let status = app.status();
    let ready = status == Status::Ready;
    if req.method() == Method::GET && path == "/api/info" && !ready {
        if !app.auth.authorized_request(&query, req.headers()) {
            return unauthorized_response(req.headers());
        }
        return info_response(&app, status);
    }
    let target = if req.uri().scheme().is_some() { "" } else { req.uri().path_and_query().map_or("", |p| p.as_str()) };
    let ticket = raw_request_url_ok(target)
        && (has_pty_ticket(req.method(), &path, &query) || has_machine_file_ticket(&app, req.method(), &path, &query));
    // `isMachineLinkUpgrade` (2.4.5): the raw path up to its query, compared as sent. With machines off the link's path
    // is an unknown route, and gets the 401 like one.
    let raw_path = target.split('?').next().unwrap_or("");
    let link = raw_path == crate::machine_link::PATH
        && crate::browser_tunnel::is_websocket_upgrade(req.method(), req.headers())
        && ready
        && !ticket
        && !app.auth.authorized_request(&query, req.headers())
        && app.backend.machines_enabled().await;
    if !is_pairing_connect(&path)
        && (!ready || (!ticket && !link && !crate::browser_tunnel::has_upgrade(&path, req.method(), req.headers())))
        && !app.auth.authorized_request(&query, req.headers())
    {
        return unauthorized_response(req.headers());
    }
    if ready {
        return next.run(req).await;
    }
    unavailable(status).into_response()
}

/// `remotePeer` (2.4.6): a request from another machine. Requests without a socket (embedded routes) have no peer
/// address and never count; an IPv4-mapped loopback address is loopback.
pub(crate) fn remote_peer(address: Option<std::net::IpAddr>) -> bool {
    static LOOPBACK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(127\.|::1$|::ffff:127\.)").expect("regex"));
    address.is_some_and(|ip| !LOOPBACK.is_match(&ip.to_string()))
}

/// `RemoteAccess.layer` (2.4.6, #68919): while managed policy denies `experimental.server.pair`, requests from other
/// machines and from paired devices are refused. Tunnel traffic arrives over loopback, so a device on the tunnel is
/// stopped by its paired session, and the tunnel itself does not start. Runs after the process-level gate, around
/// every route.
pub(crate) async fn remote_access(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let peer = req.extensions().get::<axum::extract::ConnectInfo<std::net::SocketAddr>>().map(|c| c.0.ip());
    if !remote_peer(peer) && !app.auth.paired_request(&parse_query(req.uri().query()), req.headers()) {
        return next.run(req).await;
    }
    match app.backend.remote_access_denied().await {
        None => next.run(req).await,
        Some(message) => json_response(StatusCode::FORBIDDEN, &json!({ "_tag": "ForbiddenError", "message": message })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// `rawRequestURL` (2.4.5): targets that never get a ticket bypass.
    #[test]
    fn raw_request_urls_that_may_take_a_ticket() {
        assert!(raw_request_url_ok("/api/pty/pty_1/connect?ticket=t"));
        assert!(raw_request_url_ok("/api/pty/pty_1/connect?ticket=a;b#c"));
        for bad in [
            "http://host/api/pty/pty_1/connect?ticket=t",
            "//host/api/pty/pty_1/connect",
            "/api/pty/pty_1/connect;x?ticket=t",
            "/api/pty/pty_1/connect#x",
            "/api/pty\\pty_1/connect",
            "/api/x/../pty/pty_1/connect",
            "/api/./pty/pty_1/connect",
            "/api/%2E%2e/pty/pty_1/connect",
            "/api/.%2e/pty",
            "/api/%2e/pty",
        ] {
            assert!(!raw_request_url_ok(bad), "{bad}");
        }
    }

    /// The PTY and client MCP bypass needs a GET with exactly one non-empty `ticket` (#68279).
    #[test]
    fn pty_tickets_need_get_and_one_ticket() {
        let path = "/api/pty/pty_1/connect";
        assert!(has_pty_ticket(&Method::GET, path, &q(&[("ticket", "t")])));
        assert!(has_pty_ticket(&Method::GET, MCP_CLIENT_PATH, &q(&[("name", "x"), ("ticket", "t")])));
        assert!(!has_pty_ticket(&Method::POST, path, &q(&[("ticket", "t")])));
        assert!(!has_pty_ticket(&Method::HEAD, path, &q(&[("ticket", "t")])));
        assert!(!has_pty_ticket(&Method::GET, path, &q(&[("ticket", "t"), ("ticket", "u")])));
        assert!(!has_pty_ticket(&Method::GET, path, &q(&[("ticket", "")])));
        assert!(!has_pty_ticket(&Method::GET, "/api/pty/pty_1", &q(&[("ticket", "t")])));
    }

    /// `remotePeer`: loopback peers, mapped or not, are local; a missing peer (no socket) is never remote.
    #[test]
    fn remote_peers() {
        let ip = |s: &str| Some(s.parse::<std::net::IpAddr>().unwrap());
        assert!(!remote_peer(None));
        assert!(!remote_peer(ip("127.0.0.1")));
        assert!(!remote_peer(ip("127.8.9.10")));
        assert!(!remote_peer(ip("::1")));
        assert!(!remote_peer(ip("::ffff:127.0.0.1")));
        assert!(remote_peer(ip("192.168.1.20")));
        assert!(remote_peer(ip("::ffff:192.168.1.20")));
        assert!(remote_peer(ip("fe80::1")));
        assert!(remote_peer(ip("10.0.0.1")));
    }
}
