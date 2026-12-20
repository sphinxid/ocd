//! opencode 2.4.6 remote access policy (#68919): while `experimental.server.pair` is denied for `*`, pairing, paired
//! devices and other machines are refused with `403 ForbiddenError`; clients on the same machine still sign in with
//! the password. Ported from `packages/server/test/remote-access.test.ts`; the bodies were checked against the 2.4.6
//! binary.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use base64::Engine as _;
use serde_json::{Value, json};
use tower::ServiceExt;

const MESSAGE: &str = "Blocked by configuration policy: remote access is turned off";

struct Server {
    router: axum::Router,
    engine: Arc<oc_backend::Engine>,
    token: String,
    _root: tempfile::TempDir,
}

/// The routes with password `secret` and `content` as the server's global config.
fn server(content: Value) -> Server {
    // SAFETY: tests only ever set this to the same value.
    unsafe { std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1") };
    let root = tempfile::tempdir().unwrap();
    let root_path = oc_util::fs::canonicalize(root.path()).unwrap();
    let cwd = root_path.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let global = common::global(&root_path);
    std::fs::write(global.config.join("opencode.json"), content.to_string()).unwrap();
    let app = oc_core::app::App::new(global, oc_storage::Database::memory().unwrap(), "1.2.3");
    let opts = oc_server::ServerOptions {
        cwd: Some(cwd.display().to_string()),
        version: "1.2.3".into(),
        ready: true,
        password: Some("secret".into()),
        ..Default::default()
    };
    let engine = oc_backend::Engine::new(app);
    let (router, handle) = oc_server::router(engine.clone() as Arc<dyn oc_server::Backend>, &opts).unwrap();
    let token = handle.issue_session().unwrap();
    Server { router, engine, token, _root: root }
}

#[derive(Default)]
struct Init<'a> {
    method: Option<&'a str>,
    authorization: Option<String>,
    cookie: Option<String>,
    peer: Option<&'a str>,
}

fn basic(password: &str) -> String {
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}")))
}

impl Server {
    /// A session cookie 2.5.1 issued (2.6.4 accepts none).
    fn legacy_cookie(&self) -> String {
        format!("opencode_session_4096={}", self.token)
    }

    /// A request as the socket server sees it: with a peer address (loopback unless given).
    async fn request(&self, path: &str, init: Init<'_>) -> (u16, Value) {
        let mut b = Request::builder().method(init.method.unwrap_or("GET")).uri(path).header("host", "127.0.0.1:4096");
        if let Some(a) = &init.authorization {
            b = b.header("authorization", a);
        }
        if let Some(c) = &init.cookie {
            b = b.header("cookie", c);
        }
        let mut req = b.body(Body::empty()).unwrap();
        let ip: std::net::IpAddr = init.peer.unwrap_or("127.0.0.1").parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(ip, 50_000)));
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }
}

fn deny() -> Value {
    json!({ "policies": [{ "action": "experimental.server.pair", "resource": "*", "effect": "deny" }] })
}

#[tokio::test]
async fn experimental_server_pair_deny_refuses_pairing_paired_devices_and_other_machines() {
    let s = server(deny());
    let forbidden = (403, json!({ "_tag": "ForbiddenError", "message": MESSAGE }));
    let password = || Some(basic("secret"));
    assert_eq!(s.request("/api/pair", Init { method: Some("POST"), authorization: password(), ..Default::default() }).await, forbidden);
    assert_eq!(s.request("/auth/connect/code", Init::default()).await, forbidden);
    assert_eq!(s.request("/api/info", Init { authorization: Some(basic(&s.token)), ..Default::default() }).await, forbidden);
    // Legacy pairing cookies are rejected as unauthenticated rather than trusted.
    assert_eq!(s.request("/api/info", Init { cookie: Some(s.legacy_cookie()), ..Default::default() }).await.0, 401);
    assert_eq!(
        s.request("/api/info", Init { authorization: password(), peer: Some("192.168.1.20"), ..Default::default() }).await,
        forbidden
    );
    // Clients on the same machine sign in with the password.
    assert_eq!(s.request("/api/info", Init { authorization: password(), ..Default::default() }).await.0, 200);
    assert_eq!(
        s.request("/api/info", Init { authorization: password(), peer: Some("::ffff:127.0.0.1"), ..Default::default() }).await.0,
        200
    );
    // A leftover cookie does not interfere with explicit Basic password auth.
    assert_eq!(s.request("/api/info", Init { authorization: password(), cookie: Some(s.legacy_cookie()), ..Default::default() }).await.0, 200);
    // Another machine without credentials still gets the 401 of the gate first, as the process dispatch answers
    // before the routes.
    assert_eq!(s.request("/api/info", Init { peer: Some("192.168.1.20"), ..Default::default() }).await.0, 401);
}

#[tokio::test]
async fn remote_access_works_without_the_policy() {
    let s = server(json!({}));
    let password = || Some(basic("secret"));
    assert_eq!(s.request("/api/pair", Init { method: Some("POST"), authorization: password(), ..Default::default() }).await.0, 200);
    assert_eq!(s.request("/api/info", Init { authorization: Some(basic(&s.token)), ..Default::default() }).await.0, 200);
    assert_eq!(
        s.request("/api/info", Init { authorization: password(), peer: Some("192.168.1.20"), ..Default::default() }).await.0,
        200
    );
}

/// What the service reads to skip the remote access tunnel; an allow statement after the deny turns it back on, and
/// a project policy does not count.
#[tokio::test]
async fn the_engine_reports_the_policy_for_the_tunnel() {
    let s = server(deny());
    assert_eq!(s.engine.remote_access_denied_message().await.as_deref(), Some(MESSAGE));
    let s = server(json!({ "policies": [
        { "action": "experimental.server.pair", "resource": "*", "effect": "deny" },
        { "action": "experimental.server.pair", "resource": "*", "effect": "allow" },
    ]}));
    assert_eq!(s.engine.remote_access_denied_message().await, None);
    let s = server(json!({}));
    assert_eq!(s.engine.remote_access_denied_message().await, None);
}
