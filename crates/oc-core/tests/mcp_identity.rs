//! MCP identities (2.5.1, `packages/core/test/mcp/identity.test.ts`): a remote MCP server that names an identity
//! sends that identity's token instead of signing in to the server itself, and is never pooled. The MCP servers and
//! the identity provider are stand-ins on 127.0.0.1; command identities run throwaway scripts the test writes.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use indexmap::IndexMap;
use oc_ai::credentials::Integrations;
use oc_ai::credentials::integration::{AttemptStatus, OAuthConnect, OAuthMethod};
use oc_ai::credentials::store::MemoryCredentialStore;
use oc_config::schema::{Entry, Info};
use oc_core::identity::Identities;
use oc_mcp::config::ServerConfig;
use oc_mcp::{ClientInfo, ManagerOptions, McpManager, McpPool, Status};
use parking_lot::Mutex;
use serde_json::{Value, json};

// ---- a 2026-07-28 MCP server that records each request's authorization and may refuse it -----------------------

type Gate = Arc<dyn Fn(Option<&str>) -> bool + Send + Sync>;

struct Server {
    url: String,
    seen: Arc<Mutex<Vec<Option<String>>>>,
    discovers: Arc<Mutex<usize>>,
}

fn answer(message: &Value) -> Value {
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let ok = |mut result: Value| {
        result["resultType"] = json!("complete");
        result["_meta"] = json!({"io.modelcontextprotocol/serverInfo": {"name": "jira", "version": "1.0.0"}});
        json!({"jsonrpc": "2.0", "id": id, "result": result})
    };
    match message["method"].as_str().unwrap_or_default() {
        "server/discover" => ok(json!({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}, "ttlMs": 0, "cacheScope": "private"})),
        "tools/list" => ok(json!({"tools": [{"name": "search", "inputSchema": {"type": "object", "properties": {}}}]})),
        "ping" => ok(json!({})),
        _ => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}}),
    }
}

/// Serves MCP to requests `allow` lets through and answers the rest with 401.
async fn serve(allow: Gate) -> Server {
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let discovers: Arc<Mutex<usize>> = Arc::default();
    let (recorded, counted) = (seen.clone(), discovers.clone());
    let handler = move |headers: axum::http::HeaderMap, body: String| {
        let (seen, discovers, allow) = (recorded.clone(), counted.clone(), allow.clone());
        async move {
            let authorization = headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from);
            seen.lock().push(authorization.clone());
            if !allow(authorization.as_deref()) {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            let message: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            if message["method"] == "server/discover" {
                *discovers.lock() += 1;
            }
            if message.get("id").is_none() {
                return StatusCode::ACCEPTED.into_response();
            }
            ([("content-type", "application/json")], answer(&message).to_string()).into_response()
        }
    };
    let app = axum::Router::new().route("/mcp", axum::routing::post(handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}/mcp", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server { url, seen, discovers }
}

fn bearer(token: &'static str) -> Gate {
    let expected = format!("Bearer {token}");
    Arc::new(move |authorization| authorization == Some(expected.as_str()))
}

// ---- identities -------------------------------------------------------------------------------------------------

/// A throwaway program that prints `output` and exits with `code`: a shell script, or a batch file on Windows.
fn script(dir: &std::path::Path, name: &str, output: &str, code: i32) -> Vec<String> {
    #[cfg(windows)]
    {
        let path = dir.join(format!("{name}.cmd"));
        std::fs::write(&path, format!("@echo off\r\necho {output}\r\nexit /b {code}\r\n")).unwrap();
        vec![path.display().to_string()]
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(format!("{name}.sh"));
        std::fs::write(&path, format!("#!/bin/sh\nprintf '%s' '{output}'\nexit {code}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        vec![path.display().to_string()]
    }
}

fn entries(identities: Value) -> Vec<Entry> {
    let info = Info::from_value(&json!({"identities": identities})).expect("config document");
    vec![Entry::document(None, info)]
}

struct Place {
    manager: Arc<McpManager>,
    integrations: Arc<Integrations>,
    identities: Arc<Identities>,
    entries: Vec<Entry>,
}

struct Options {
    identities: Value,
    server: Value,
    pool: Option<McpPool>,
    saved: Option<Arc<dyn oc_mcp::resilience::SavedStore>>,
    integrations: Option<Arc<Integrations>>,
}

impl Options {
    fn new(identities: Value, server: Value) -> Self {
        Self { identities, server, pool: None, saved: None, integrations: None }
    }
}

fn remote(url: &str, identity: &str, extra: Value) -> Value {
    let mut config = json!({"type": "remote", "url": url, "identity": identity});
    for (k, v) in extra.as_object().unwrap() {
        config[k] = v.clone();
    }
    config
}

fn servers(server: &Value) -> IndexMap<String, ServerConfig> {
    IndexMap::from([("jira".to_string(), serde_json::from_value::<ServerConfig>(server.clone()).unwrap())])
}

async fn open(options: Options) -> Place {
    let integrations = options.integrations.unwrap_or_else(|| Integrations::new(MemoryCredentialStore::shared()));
    let identities = Identities::new(integrations.clone());
    let entries = entries(options.identities);
    identities.configure(&entries);
    let manager = Arc::new(McpManager::new(ManagerOptions {
        directory: std::env::temp_dir(),
        client_info: ClientInfo { name: "opencode".into(), version: "test".into() },
        pool: options.pool,
        saved: options.saved,
        identities: Some(identities.clone()),
        ..Default::default()
    }));
    manager.set_servers(servers(&options.server)).await;
    oc_core::mcp::register_integrations(&integrations, &manager, &identities);
    Place { manager, integrations, identities, entries }
}

impl Place {
    async fn settled(&self) -> Status {
        self.until(|status| !matches!(status, Status::Pending)).await
    }

    async fn until(&self, done: impl Fn(&Status) -> bool) -> Status {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let status = self.manager.status("jira").expect("the server");
            if done(&status) {
                return status;
            }
            assert!(tokio::time::Instant::now() < deadline, "timed out, last {status:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn integration_id(&self) -> Option<String> {
        self.manager.servers().into_iter().find(|s| s.name == "jira").and_then(|s| s.integration_id)
    }

    /// Applies new config, as a config change does: the identities first, then the servers.
    async fn configure(&mut self, identities: Value, server: &Value) {
        self.entries = entries(identities);
        self.identities.configure(&self.entries);
        self.manager.set_servers(servers(server)).await;
        oc_core::mcp::register_integrations(&self.integrations, &self.manager, &self.identities);
    }

    /// `credential.switched` for an integration the servers use, as the runner forwards it.
    async fn switched(&self, integration_id: &str) {
        if self.manager.uses_credentials_of(integration_id) {
            self.manager.credential_switched(integration_id).await;
        }
    }
}

fn mcp_integrations(integrations: &Integrations) -> Vec<String> {
    integrations.refs().into_iter().map(|r| r.id).filter(|id| id.starts_with("mcp_")).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sends_a_remote_server_its_identity_token_instead_of_signing_in_to_the_server_itself() {
    let dir = tempfile::tempdir().unwrap();
    let server = serve(bearer("t1")).await;
    let vault = json!({"vault": {"type": "command", "name": "Vault", "command": script(dir.path(), "t1", "t1", 0)}});
    let place = open(Options::new(vault, remote(&server.url, "vault", json!({})))).await;

    assert_eq!(place.settled().await, Status::Connected);
    let seen = server.seen.lock().clone();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|value| value.as_deref() == Some("Bearer t1")), "{seen:?}");
    // A command identity needs no sign-in, so the server registers none.
    assert!(mcp_integrations(&place.integrations).is_empty());
    assert_eq!(place.integration_id(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asks_to_sign_in_to_the_identity_when_it_has_no_token() {
    let server = serve(Arc::new(|_| true)).await;
    let acme = json!({"acme": {"type": "oidc", "name": "Acme SSO", "issuer": "https://sso.acme.test", "client_id": "opencode"}});
    let place = open(Options::new(acme, remote(&server.url, "acme", json!({})))).await;

    match place.settled().await {
        Status::NeedsAuth { error } => assert!(error.contains("Sign in to Acme SSO in /connect."), "{error}"),
        other => panic!("expected needs_auth, got {other:?}"),
    }
    assert!(server.seen.lock().is_empty());
}

/// 2.6.4 drops the `identities` flag (#70003): a Location whose config still says `experimental.identities: false`
/// sends the server its identity's token all the same (the key is dropped like any unknown one).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uses_the_identity_whatever_an_old_identities_flag_says() {
    let dir = tempfile::tempdir().unwrap();
    let server = serve(bearer("t1")).await;
    let vault = json!({"vault": {"type": "command", "name": "Vault", "command": script(dir.path(), "t1", "t1", 0)}});
    let info = Info::from_value(&json!({"experimental": {"identities": false}, "identities": vault})).expect("config document");
    let entries = vec![Entry::document(None, info)];
    let place = open(Options::new(vault, remote(&server.url, "vault", json!({})))).await;
    place.identities.configure(&entries);
    assert!(place.identities.get("vault").is_some());

    assert_eq!(place.settled().await, Status::Connected);
    assert!(mcp_integrations(&place.integrations).is_empty());
    assert!(server.seen.lock().iter().all(|value| value.as_deref() == Some("Bearer t1")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connects_each_location_with_its_own_identity_never_through_a_shared_connection() {
    let dir = tempfile::tempdir().unwrap();
    let server = serve(Arc::new(|a| matches!(a, Some("Bearer t1") | Some("Bearer t2")))).await;
    let pool = McpPool::new();
    // The same identity name stands for a different account in each Location.
    let open_with = |token: &'static str| {
        let vault = json!({"vault": {"type": "command", "name": "Vault", "command": script(dir.path(), token, token, 0)}});
        open(Options { pool: Some(pool.clone()), ..Options::new(vault, remote(&server.url, "vault", json!({"pool": true}))) })
    };
    let a = open_with("t1").await;
    let b = open_with("t2").await;
    assert_eq!(a.settled().await, Status::Connected);
    assert_eq!(b.settled().await, Status::Connected);
    let seen: std::collections::HashSet<Option<String>> = server.seen.lock().iter().cloned().collect();
    assert_eq!(seen, [Some("Bearer t1".to_string()), Some("Bearer t2".to_string())].into_iter().collect());
    assert!(*server.discovers.lock() >= 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keeps_no_tool_listing_for_a_server_that_uses_an_identity() {
    let dir = tempfile::tempdir().unwrap();
    let server = serve(bearer("t1")).await;
    let saved: Arc<dyn oc_mcp::resilience::SavedStore> = Arc::new(oc_mcp::resilience::MemorySavedStore::default());
    let configuration = |command: Vec<String>| Options {
        saved: Some(saved.clone()),
        ..Options::new(json!({"vault": {"type": "command", "name": "Vault", "command": command}}), remote(&server.url, "vault", json!({})))
    };
    let first = open(configuration(script(dir.path(), "t1", "t1", 0))).await;
    assert_eq!(first.settled().await, Status::Connected);
    assert!(!first.manager.tools().is_empty());
    first.manager.shutdown().await;

    // The next Location's identity has no token: it must not see the first account's tools meanwhile.
    let next = open(configuration(script(dir.path(), "none", "", 1))).await;
    assert!(next.manager.tools().is_empty());
    assert!(matches!(next.settled().await, Status::Failed { .. }));
    assert!(next.manager.tools().is_empty());
}

/// A server that stops naming its identity signs in with its own OAuth, and one that names it again goes back to the
/// identity's token (2.5.1 tested this by turning the `identities` flag off and on, which 2.6.4 removes).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn switches_a_server_sign_in_when_it_drops_its_identity_and_names_it_again() {
    let dir = tempfile::tempdir().unwrap();
    let server = serve(bearer("t1")).await;
    let vault = json!({"vault": {"type": "command", "name": "Vault", "command": script(dir.path(), "t1", "t1", 0)}});
    let config = remote(&server.url, "vault", json!({}));
    let mut place = open(Options::new(vault.clone(), config.clone())).await;
    assert_eq!(place.settled().await, Status::Connected);
    assert_eq!(place.integration_id(), None);
    assert!(mcp_integrations(&place.integrations).is_empty());

    // Without the identity: the server signs in with its own OAuth, which nobody has done.
    place.configure(vault.clone(), &json!({"type": "remote", "url": server.url})).await;
    place.until(|status| matches!(status, Status::NeedsAuth { .. })).await;
    assert!(place.integration_id().is_some_and(|id| id.starts_with("mcp_")));
    assert_eq!(mcp_integrations(&place.integrations).len(), 1);

    // Named again: back to the identity's token.
    place.configure(vault, &config).await;
    place.until(|status| *status == Status::Connected).await;
    assert_eq!(place.integration_id(), None);
}

// ---- the shared sign-in -----------------------------------------------------------------------------------------

fn b64(bytes: &[u8]) -> String {
    oc_ai::credentials::pkce::base64url(bytes)
}

/// A minimal identity provider: discovery, an authorize endpoint that redirects straight back with a code, and a
/// token endpoint that issues `access-N` with an ID token for alice@acme.test.
async fn identity_provider() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let issued: Arc<Mutex<u32>> = Arc::default();
    let base = origin.clone();
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let (origin, issued) = (base.clone(), issued.clone());
        async move {
            match request.uri().path() {
                "/.well-known/openid-configuration" => axum::Json(json!({
                    "issuer": origin,
                    "authorization_endpoint": format!("{origin}/authorize"),
                    "token_endpoint": format!("{origin}/token"),
                    "jwks_uri": format!("{origin}/jwks"),
                    "response_types_supported": ["code"],
                    "subject_types_supported": ["public"],
                    "id_token_signing_alg_values_supported": ["RS256"],
                    "code_challenge_methods_supported": ["S256"],
                }))
                .into_response(),
                "/authorize" => {
                    let params: HashMap<String, String> =
                        url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes()).into_owned().collect();
                    let mut back = url::Url::parse(&params["redirect_uri"]).unwrap();
                    back.query_pairs_mut().append_pair("code", "code-1").append_pair("state", &params["state"]);
                    axum::response::Redirect::to(back.as_str()).into_response()
                }
                "/token" => {
                    let n = {
                        let mut issued = issued.lock();
                        *issued += 1;
                        *issued
                    };
                    let exp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 3600;
                    let claims = json!({"sub": "user", "email": "alice@acme.test", "n": n, "exp": exp});
                    let id_token = format!("{}.{}.{}", b64(b"{}"), b64(claims.to_string().as_bytes()), b64(b"sig"));
                    axum::Json(json!({
                        "access_token": format!("access-{n}"),
                        "id_token": id_token,
                        "refresh_token": format!("refresh-{n}"),
                        "token_type": "Bearer",
                        "expires_in": 3600,
                    }))
                    .into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signs_in_through_the_identity_shared_sign_in_offered_alike_by_the_server_and_a_provider() {
    let issuer = identity_provider().await;
    let server = serve(Arc::new(|a| a.is_some_and(|a| a.starts_with("Bearer access-")))).await;
    let identity = json!({"type": "oidc", "name": "Acme SSO", "issuer": issuer, "client_id": "opencode"});
    let place = open(Options::new(json!({"acme": identity}), remote(&server.url, "acme", json!({})))).await;
    assert!(matches!(place.settled().await, Status::NeedsAuth { .. }));
    let jira = place.integration_id().expect("the server's integration");
    let method = json!({"id": "identity:acme", "type": "oauth", "label": "Sign in with Acme SSO"});
    let methods = |id: &str| place.integrations.methods(id).iter().map(|m| m.to_json()).collect::<Vec<_>>();
    assert_eq!(methods(&jira), vec![method.clone()]);

    // A provider that uses the same identity offers the same sign-in.
    let Some(oc_config::schema::Identity::Oidc(oidc)) = place.identities.get("acme") else { panic!("the identity") };
    let sign_in = oc_core::identity::SignIn::new("acme-ai", "acme", oidc);
    assert_eq!(sign_in.info().method().to_json(), method);
    place.integrations.register_oauth_with(Arc::new(sign_in), true);
    let attempt = place
        .integrations
        .connect_oauth(OAuthConnect { integration_id: "acme-ai".into(), method_id: "identity:acme".into(), answer: None, label: None })
        .await
        .unwrap();
    reqwest::Client::builder().no_proxy().build().unwrap().get(&attempt.url).send().await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while matches!(place.integrations.oauth_status("acme-ai", &attempt.attempt_id).unwrap(), AttemptStatus::Pending { .. }) {
        assert!(tokio::time::Instant::now() < deadline, "the sign-in never settled");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // One sign-in through the provider connects the server too.
    let shared = oc_core::identity::integration_id("acme");
    place.switched(&shared).await;
    assert_eq!(place.until(|status| *status == Status::Connected).await, Status::Connected);
    let connections = |id: String| {
        let integrations = place.integrations.clone();
        async move { integrations.get(&id).await.unwrap().map(|i| i.connections.iter().map(|c| c.to_json()).collect::<Vec<_>>()).unwrap_or_default() }
    };
    for id in [jira.clone(), "acme-ai".to_string()] {
        let listed = connections(id).await;
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0]["label"], "alice@acme.test · Acme SSO");
        assert_eq!(listed[0]["experimental"], json!({"identity": "Acme SSO"}));
    }

    // Signing out through the server signs the provider out as well.
    let connection = connections(jira.clone()).await.remove(0);
    place.integrations.remove_connection(connection["id"].as_str().unwrap()).await.unwrap();
    place.switched(&shared).await;
    match place.until(|status| matches!(status, Status::NeedsAuth { .. })).await {
        Status::NeedsAuth { error } => assert!(error.contains("Sign in to Acme SSO in /connect."), "{error}"),
        _ => unreachable!(),
    }
    assert!(connections("acme-ai".to_string()).await.is_empty());
}

/// 2.6.4 (#71235): an identity's definition isn't part of a server's config, but the sign-in the server offers follows
/// it; the connection stays up, as it reads the identity's token as it goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn follows_a_change_to_its_identity_definition_reconnecting_only_when_its_own_config_changes() {
    let dir = tempfile::tempdir().unwrap();
    let server = serve(bearer("t1")).await;
    let config = remote(&server.url, "vault", json!({}));
    let command = |name: &str| json!({"vault": {"type": "command", "name": name, "command": script(dir.path(), "t1", "t1", 0)}});
    let oidc = |name: &str| json!({"vault": {"type": "oidc", "name": name, "issuer": "https://sso.acme.test", "client_id": "opencode"}});
    let mut place = open(Options::new(command("Old"), config.clone())).await;
    assert_eq!(place.settled().await, Status::Connected);
    let discovers = *server.discovers.lock();
    let methods = |place: &Place| {
        let (integrations, id) = (place.integrations.clone(), place.integration_id());
        async move {
            let Some(id) = id else { return vec![] };
            integrations.get(&id).await.unwrap().map(|i| i.methods.iter().map(|m| m.to_json()["label"].as_str().unwrap_or_default().to_string()).collect()).unwrap_or_default()
        }
    };
    assert!(methods(&place).await.is_empty());

    // Becoming an `oidc` identity, it offers that identity's sign-in.
    place.configure(oidc("Old"), &config).await;
    assert_eq!(methods(&place).await, ["Sign in with Old"]);

    // Renamed, it offers the sign-in under the new name.
    place.configure(oidc("New"), &config).await;
    assert_eq!(methods(&place).await, ["Sign in with New"]);

    // Back to a command identity, it offers no sign-in at all.
    place.configure(command("New"), &config).await;
    assert!(methods(&place).await.is_empty());
    assert_eq!(place.integration_id(), None);

    // Its own config never changed, so it was never reconnected.
    assert_eq!(place.manager.status("jira"), Some(Status::Connected));
    assert_eq!(*server.discovers.lock(), discovers);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retries_a_server_waiting_for_sign_in_when_its_identity_changes() {
    let dir = tempfile::tempdir().unwrap();
    let server = serve(bearer("t1")).await;
    let config = remote(&server.url, "vault", json!({}));
    let oidc = |name: &str| json!({"vault": {"type": "oidc", "name": name, "issuer": "https://sso.acme.test", "client_id": "opencode"}});
    let mut place = open(Options::new(oidc("Old"), config.clone())).await;
    match place.settled().await {
        Status::NeedsAuth { error } => assert!(error.contains("Sign in to Old"), "{error}"),
        other => panic!("{other:?}"),
    }

    place.configure(oidc("New"), &config).await;
    match place.until(|status| matches!(status, Status::NeedsAuth { error } if error.contains("New"))).await {
        Status::NeedsAuth { error } => assert!(error.contains("Sign in to New"), "{error}"),
        _ => unreachable!(),
    }

    // A command identity needs no sign-in, so the server connects with its token.
    let command = json!({"vault": {"type": "command", "name": "New", "command": script(dir.path(), "t1", "t1", 0)}});
    place.configure(command, &config).await;
    assert_eq!(place.until(|status| *status == Status::Connected).await, Status::Connected);
}
