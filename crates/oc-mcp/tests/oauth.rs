//! MCP OAuth connections and logins against local fake servers (`packages/core/test/mcp-oauth.test.ts`, 2.3.0):
//! a connection's provider refreshes 30 s before expiry with the discovery its login saved, refreshes a refused
//! token once, refuses to send a credential to another issuer, signs out only rejected credentials, and needs a
//! login for a 403 `insufficient_scope`; a login registers both loopback redirects and saves its discovery.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Response, Uri};
use oc_mcp::oauth::{ConnectAuth, connect_provider, fetch::Fetcher};
use oc_mcp::{
    AuthorizeHandle, ClientInfo, ConnectError, Connection, McpCredentialStore, MemoryCredentialStore, OAuthConfig,
    OAuthSetting, RemoteConfig, ServerConfig, StoredCredential, TimeoutConfig,
};
use parking_lot::Mutex;
use serde_json::{Value, json};

// ---- a scriptable local server ---------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Req {
    method: Method,
    path: String,
    query: String,
    headers: HeaderMap,
    body: String,
}

impl Req {
    fn form(&self) -> HashMap<String, String> {
        url::form_urlencoded::parse(self.body.as_bytes()).into_owned().collect()
    }
}

/// `None` leaves the request unanswered.
type Handler = Arc<dyn Fn(&Req, &str) -> Option<Response<Body>> + Send + Sync>;

struct Server {
    origin: String,
    requests: Arc<Mutex<Vec<Req>>>,
}

impl Server {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
    fn paths(&self) -> Vec<String> {
        self.requests.lock().iter().map(|r| r.path.clone()).collect()
    }
}

async fn serve(handler: Handler) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let requests: Arc<Mutex<Vec<Req>>> = Arc::default();
    let (seen, base) = (requests.clone(), origin.clone());
    let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap, body: String| {
        let (handler, seen, base) = (handler.clone(), seen.clone(), base.clone());
        async move {
            let req = Req {
                method,
                path: uri.path().to_string(),
                query: uri.query().unwrap_or("").to_string(),
                headers,
                body,
            };
            seen.lock().push(req.clone());
            match handler(&req, &base) {
                Some(response) => response,
                None => std::future::pending().await,
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server { origin, requests }
}

fn json(status: u16, body: Value) -> Option<Response<Body>> {
    Some(Response::builder().status(status).header("content-type", "application/json").body(Body::from(body.to_string())).unwrap())
}

fn status(status: u16) -> Option<Response<Body>> {
    Some(Response::builder().status(status).body(Body::empty()).unwrap())
}

fn as_metadata(issuer: &str) -> Value {
    json!({"issuer": issuer, "authorization_endpoint": format!("{issuer}/authorize"), "token_endpoint": format!("{issuer}/token"), "response_types_supported": ["code"]})
}

/// Answers an MCP `initialize` (and accepts notifications).
fn mcp(req: &Req) -> Option<Response<Body>> {
    if req.method == Method::GET {
        return status(405);
    }
    let body: Value = serde_json::from_str(&req.body).unwrap_or_default();
    if body["method"] != "initialize" {
        return status(202);
    }
    json(
        200,
        json!({"jsonrpc": "2.0", "id": body["id"], "result": {"protocolVersion": body["params"]["protocolVersion"], "capabilities": {}, "serverInfo": {"name": "test", "version": "1"}}}),
    )
}

// ---- credentials -----------------------------------------------------------------------------------------------

/// A credential store whose refreshes also take the cross-process `credential-refresh:<id>` file lock.
struct LockedStore {
    rows: MemoryCredentialStore,
    root: std::path::PathBuf,
}

#[async_trait::async_trait]
impl McpCredentialStore for LockedStore {
    async fn list(&self, integration_id: &str) -> anyhow::Result<Vec<StoredCredential>> {
        self.rows.list(integration_id).await
    }
    async fn get(&self, id: &str) -> anyhow::Result<Option<StoredCredential>> {
        self.rows.get(id).await
    }
    async fn create(&self, integration_id: &str, label: &str, value: Value) -> anyhow::Result<String> {
        self.rows.create(integration_id, label, value).await
    }
    async fn update(&self, id: &str, value: Value) -> anyhow::Result<()> {
        self.rows.update(id, value).await
    }
    async fn remove(&self, id: &str) -> anyhow::Result<()> {
        self.rows.remove(id).await
    }
    fn lock_root(&self) -> Option<std::path::PathBuf> {
        Some(self.root.clone())
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn oauth(config: OAuthConfig) -> Option<OAuthSetting> {
    Some(OAuthSetting::Config(config))
}

fn remote_with(url: &str, oauth: Option<OAuthSetting>) -> RemoteConfig {
    RemoteConfig {
        url: url.to_string(),
        headers: None,
        oauth,
        identity: None,
        disabled: None,
        codemode: None,
        timeout: Some(TimeoutConfig { startup: Some(10_000), catalog: None, execution: None }),
        protocol: None,
        pool: None,
    }
}

/// `remote(url)`: a static client.
fn remote(url: &str) -> RemoteConfig {
    remote_with(url, oauth(OAuthConfig { client_id: Some("client".into()), ..Default::default() }))
}

struct Setup {
    store: Arc<dyn McpCredentialStore>,
    id: String,
    config: RemoteConfig,
    _dir: tempfile::TempDir,
}

impl Setup {
    /// A login (`a1`/`r1`, valid for an hour unless `expires` says otherwise) with `metadata` merged in.
    async fn new(url: &str, expires: Option<u64>, metadata: Value, config: Option<RemoteConfig>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn McpCredentialStore> =
            Arc::new(LockedStore { rows: MemoryCredentialStore::default(), root: dir.path().join("locks") });
        let mut meta = json!({"serverUrl": url, "tokenType": "Bearer"});
        for (k, v) in metadata.as_object().cloned().unwrap_or_default() {
            meta[k] = v;
        }
        let value = json!({"type": "oauth", "methodID": "oauth", "access": "a1", "refresh": "r1",
                           "expires": expires.unwrap_or(now() + 3_600_000), "metadata": meta});
        let id = store.create("mcp_test", "test", value).await.unwrap();
        Self { store, id, config: config.unwrap_or_else(|| remote(url)), _dir: dir }
    }

    /// `McpOAuth.connectProvider` for the credential this test made (an "instance" of its own).
    async fn provider(&self) -> ConnectAuth {
        let credential = self.store.get(&self.id).await.unwrap();
        connect_provider(&self.config, credential, Some(&self.store), Fetcher::new("test"))
    }

    async fn stored(&self) -> Option<(String, String)> {
        let row = self.store.get(&self.id).await.unwrap()?.value;
        Some((row["access"].as_str()?.to_string(), row["refresh"].as_str()?.to_string()))
    }

    async fn value(&self) -> Value {
        self.store.get(&self.id).await.unwrap().map(|r| r.value).unwrap_or(Value::Null)
    }

    /// Signed out in place (2.6.7): the row stays selected so no other account takes over, but holds no tokens.
    async fn invalidated(&self) -> bool {
        let value = self.value().await;
        oc_mcp::oauth::connect::is_invalidated(&value) && value["access"] == "" && value["refresh"] == ""
    }
}

fn pair(a: &str, b: &str) -> Option<(String, String)> {
    Some((a.to_string(), b.to_string()))
}

fn challenge(value: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("www-authenticate", value.parse().unwrap());
    headers
}

async fn connect(provider: ConnectAuth, config: &RemoteConfig) -> Result<Connection, ConnectError> {
    Connection::connect(
        "test",
        &ServerConfig::Remote(config.clone()),
        &std::env::temp_dir(),
        Some(Arc::new(provider)),
        None,
        &ClientInfo { name: "opencode".into(), version: "test".into() },
    )
    .await
}

fn token_requests(server: &Server) -> Vec<HashMap<String, String>> {
    server.requests.lock().iter().filter(|r| r.method == Method::POST && r.path.ends_with("/token")).map(Req::form).collect()
}

// ---- a server whose MCP endpoint accepts only the refreshed token ---------------------------------------------

#[derive(Default)]
struct Guard {
    token: &'static str,
    token_endpoint: Option<String>,
    refused: usize,
}

async fn guarded() -> (Server, Arc<Mutex<Guard>>) {
    let state = Arc::new(Mutex::new(Guard { token: "ok", ..Default::default() }));
    let shared = state.clone();
    let server = serve(Arc::new(move |req, origin| {
        let mut state = shared.lock();
        match (req.method.as_str(), req.path.as_str()) {
            (_, "/.well-known/oauth-authorization-server") => {
                let mut metadata = as_metadata(origin);
                metadata["token_endpoint"] = json!(state.token_endpoint.clone().unwrap_or(format!("{origin}/token")));
                json(200, metadata)
            }
            ("POST", "/token") => match state.token {
                "unavailable" => Some(Response::builder().status(503).body(Body::from("upstream unavailable")).unwrap()),
                "invalid_grant" => json(400, json!({"error": "invalid_grant"})),
                "invalid_grant_as_code" => json(
                    400,
                    json!({"code": "invalid_grant", "description": "The specified refresh token is no longer valid."}),
                ),
                _ => json(200, json!({"access_token": "a2", "token_type": "Bearer", "refresh_token": "r2", "expires_in": 3600})),
            },
            (_, "/mcp") => {
                if req.headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer a2") {
                    state.refused += 1;
                    return status(401);
                }
                mcp(req)
            }
            _ => status(404),
        }
    }))
    .await;
    (server, state)
}

fn refresh_tokens(server: &Server) -> Vec<String> {
    token_requests(server).iter().map(|f| f.get("refresh_token").cloned().unwrap_or_default()).collect()
}

#[tokio::test]
async fn refreshes_a_refused_token_and_retries_with_the_new_one() {
    let (server, _) = guarded().await;
    let url = server.url("/mcp");
    let setup = Setup::new(&url, None, json!({}), None).await;
    let connection = connect(setup.provider().await, &setup.config).await.unwrap();
    connection.close().await;
    assert_eq!(refresh_tokens(&server), ["r1"]);
    let value = setup.value().await;
    assert_eq!((value["access"].as_str(), value["refresh"].as_str()), (Some("a2"), Some("r2")));
    assert_eq!(value["metadata"]["issuer"], server.origin);
    // The discovery this refresh found is saved for the next one.
    assert_eq!(value["metadata"]["discovery"], json!({"authorizationServer": format!("{}/", server.origin), "resource": url}));
}

// ---- ahead of expiry -------------------------------------------------------------------------------------------

/// An authorization server under `/as` whose token endpoint the test switches, and the discovery a login saves.
async fn issuer_server(unavailable: bool) -> (Server, Value) {
    let server = serve(Arc::new(move |req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/.well-known/oauth-authorization-server/as") => json(200, as_metadata(&format!("{origin}/as"))),
        ("POST", "/as/token") if unavailable => status(503),
        ("POST", "/as/token") => {
            json(200, json!({"access_token": "a2", "token_type": "Bearer", "refresh_token": "r2", "expires_in": 3600}))
        }
        _ => status(404),
    }))
    .await;
    let discovery = json!({"authorizationServer": server.url("/as"), "resource": server.url("/mcp")});
    (server, discovery)
}

#[tokio::test]
async fn refreshes_a_token_that_expires_within_30_seconds_with_the_saved_discovery_before_sending_it() {
    let (server, discovery) = issuer_server(false).await;
    let url = server.url("/mcp");
    let setup = Setup::new(&url, Some(now() + 10_000), json!({"discovery": discovery}), None).await;
    assert_eq!(setup.provider().await.token().await.unwrap().as_deref(), Some("a2"));
    // The saved discovery names the authorization server and resource; the MCP server is never probed.
    let resources: Vec<String> = token_requests(&server).iter().map(|f| f["resource"].clone()).collect();
    assert_eq!(resources, [url.clone()]);
    assert!(server.paths().iter().all(|p| p.starts_with("/as") || p.starts_with("/.well-known/oauth-authorization-server/as")));
    assert_eq!(setup.stored().await, pair("a2", "r2"));
}

#[tokio::test]
async fn sends_the_current_token_when_the_refresh_ahead_fails() {
    let (server, discovery) = issuer_server(true).await;
    let setup = Setup::new(&server.url("/mcp"), Some(now() + 10_000), json!({"discovery": discovery}), None).await;
    assert_eq!(setup.provider().await.token().await.unwrap().as_deref(), Some("a1"));
    assert_eq!(setup.stored().await, pair("a1", "r1"));
}

/// #67997: only a refresh after a 401 signs out. One ahead of expiry that the authorization server rejects keeps the
/// credential, sends the current token, and is not tried ahead again with the same refresh token.
#[tokio::test]
async fn keeps_the_credential_when_a_refresh_ahead_of_expiry_is_rejected_and_signs_out_only_on_the_401() {
    let server = serve(Arc::new(move |req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/.well-known/oauth-authorization-server/as") => json(200, as_metadata(&format!("{origin}/as"))),
        ("POST", "/as/token") => json(400, json!({"error": "invalid_grant"})),
        _ => status(404),
    }))
    .await;
    let discovery = json!({"authorizationServer": server.url("/as"), "resource": server.url("/mcp")});
    let setup = Setup::new(&server.url("/mcp"), Some(now() + 10_000), json!({"discovery": discovery}), None).await;
    let provider = setup.provider().await;
    assert_eq!(provider.token().await.unwrap().as_deref(), Some("a1"));
    assert_eq!(provider.token().await.unwrap().as_deref(), Some("a1"));
    assert_eq!(token_requests(&server).len(), 1);
    assert_eq!(setup.stored().await, pair("a1", "r1"));
    let error = provider.on_unauthorized(&HeaderMap::new()).await.unwrap_err();
    assert!(matches!(error, oc_mcp::McpError::Unauthorized(_)), "{error:?}");
    assert!(setup.invalidated().await);
}

/// #67044: a server that still refuses the token it just saw refreshed needs a new login after one refresh, instead of
/// failing and refreshing again on every connect.
#[tokio::test]
async fn needs_a_sign_in_after_one_refresh_when_the_server_still_refuses_the_refreshed_token() {
    let server = serve(Arc::new(move |req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/.well-known/oauth-authorization-server") => json(200, as_metadata(origin)),
        ("POST", "/token") => {
            json(200, json!({"access_token": "a2", "token_type": "Bearer", "refresh_token": "r2", "expires_in": 3600}))
        }
        (_, "/mcp") => status(401),
        _ => status(404),
    }))
    .await;
    let setup = Setup::new(&server.url("/mcp"), None, json!({}), None).await;
    match connect(setup.provider().await, &setup.config).await {
        Err(ConnectError::NeedsAuth { .. }) => {}
        other => panic!("{:?}", other.err()),
    }
    assert_eq!(refresh_tokens(&server), ["r1"]);
}

#[tokio::test]
async fn leaves_tokens_with_time_left_without_a_lifetime_or_saved_without_discovery_to_the_401() {
    let (server, discovery) = issuer_server(false).await;
    let url = server.url("/mcp");
    let cases = [
        (now() + 60_000, json!({"discovery": discovery})),
        (0, json!({"discovery": discovery})),
        (now() + 10_000, json!({})),
    ];
    for (expires, metadata) in cases {
        let setup = Setup::new(&url, Some(expires), metadata, None).await;
        assert_eq!(setup.provider().await.token().await.unwrap().as_deref(), Some("a1"));
    }
    assert!(token_requests(&server).is_empty());
}

#[tokio::test]
async fn refreshes_the_credential_it_was_made_with_not_the_one_signed_in_since() {
    let (server, _) = guarded().await;
    let url = server.url("/mcp");
    let setup = Setup::new(&url, None, json!({}), None).await;
    let provider = setup.provider().await;
    let newer = setup
        .store
        .create("mcp_test", "test", json!({"type": "oauth", "methodID": "oauth", "access": "other", "refresh": "other-refresh", "expires": 0}))
        .await
        .unwrap();
    provider.token().await.unwrap();
    provider.on_unauthorized(&HeaderMap::new()).await.unwrap();
    assert_eq!(refresh_tokens(&server), ["r1"]);
    assert_eq!(setup.stored().await, pair("a2", "r2"));
    assert_eq!(setup.store.get(&newer).await.unwrap().unwrap().value["access"], "other");
}

#[tokio::test]
async fn reports_needs_auth_for_an_unauthorized_server_without_a_credential_or_any_oauth_request() {
    let server = serve(Arc::new(|req, _| if req.path == "/mcp" { status(401) } else { status(404) })).await;
    let config = remote(&server.url("/mcp"));
    let provider = connect_provider(&config, None, None, Fetcher::new("test"));
    match connect(provider, &config).await {
        Err(ConnectError::NeedsAuth { message, .. }) => assert_eq!(message, "Unauthorized"),
        other => panic!("{:?}", other.err()),
    }
    assert!(server.paths().iter().all(|p| p == "/mcp"));
    // The anonymous provider sends no token.
    assert_eq!(ConnectAuth::anonymous().token().await.unwrap(), None);
}

// ---- resource --------------------------------------------------------------------------------------------------

/// An authorization server at the origin that records token requests.
async fn authorization_server(extra: Value) -> Server {
    serve(Arc::new(move |req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/.well-known/oauth-authorization-server") => {
            let mut metadata = as_metadata(origin);
            metadata["registration_endpoint"] = json!(format!("{origin}/register"));
            for (k, v) in extra.as_object().cloned().unwrap_or_default() {
                metadata[k] = v;
            }
            json(200, metadata)
        }
        ("POST", "/register") => json(200, json!({"client_id": "registered", "redirect_uris": []})),
        ("POST", "/token") => json(200, json!({"access_token": "access", "token_type": "Bearer"})),
        _ => status(404),
    }))
    .await
}

#[tokio::test]
async fn sends_the_configured_url_when_the_server_publishes_no_metadata() {
    let server = authorization_server(json!({})).await;
    let url = server.url("/mcp");
    let setup = Setup::new(&url, None, json!({}), None).await;
    let provider = setup.provider().await;
    provider.token().await.unwrap();
    provider.on_unauthorized(&HeaderMap::new()).await.unwrap();
    let forms = token_requests(&server);
    assert_eq!(forms[0]["grant_type"], "refresh_token");
    assert_eq!(forms[0]["resource"], url);
}

#[tokio::test]
async fn keeps_the_configured_url_when_metadata_echoes_the_dialed_query() {
    let server = serve(Arc::new(|req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/.well-known/oauth-authorization-server") => json(200, as_metadata(origin)),
        (_, "/.well-known/oauth-protected-resource/mcp") => json(
            200,
            json!({"resource": format!("{origin}/mcp?{}", req.query), "authorization_servers": [origin]}),
        ),
        ("POST", "/token") => json(200, json!({"access_token": "next", "token_type": "Bearer"})),
        _ => status(404),
    }))
    .await;
    let url = server.url("/mcp");
    let setup = Setup::new(&url, None, json!({}), None).await;
    let provider = setup.provider().await;
    // The transport dials with ?codemode=false and the 401 points at metadata that echoes it.
    provider.token().await.unwrap();
    let rm = format!(r#"Bearer resource_metadata="{}/.well-known/oauth-protected-resource/mcp?codemode=false""#, server.origin);
    provider.on_unauthorized(&challenge(&rm)).await.unwrap();
    assert_eq!(token_requests(&server)[0]["resource"], url);
}

#[tokio::test]
async fn discovers_the_resource_for_a_login_saved_without_one() {
    let server = serve(Arc::new(|req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/.well-known/oauth-authorization-server") => json(200, as_metadata(origin)),
        (_, "/.well-known/oauth-protected-resource/mcp") => {
            json(200, json!({"resource": format!("{origin}/"), "authorization_servers": [origin]}))
        }
        ("POST", "/token") => json(200, json!({"access_token": "a2", "token_type": "Bearer"})),
        _ => status(404),
    }))
    .await;
    let setup = Setup::new(&server.url("/mcp"), None, json!({}), None).await;
    let provider = setup.provider().await;
    provider.token().await.unwrap();
    provider.on_unauthorized(&HeaderMap::new()).await.unwrap();
    assert_eq!(token_requests(&server)[0]["resource"], server.url("/"));
}

#[tokio::test]
async fn follows_the_401_to_the_resource_for_a_login_saved_without_discovery_and_saves_it() {
    let server = serve(Arc::new(|req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/custom/metadata") => {
            json(200, json!({"resource": format!("{origin}/"), "authorization_servers": [format!("{origin}/as")]}))
        }
        (_, "/.well-known/oauth-authorization-server/as") => json(200, as_metadata(&format!("{origin}/as"))),
        ("POST", "/as/token") => {
            json(200, json!({"access_token": "a2", "token_type": "Bearer", "refresh_token": "r2", "expires_in": 3600}))
        }
        _ => status(404),
    }))
    .await;
    let setup = Setup::new(&server.url("/mcp"), Some(now() - 1_000), json!({}), None).await;
    let provider = setup.provider().await;
    provider.token().await.unwrap();
    let rm = format!(r#"Bearer resource_metadata="{}/custom/metadata""#, server.origin);
    provider.on_unauthorized(&challenge(&rm)).await.unwrap();
    let resources: Vec<String> = token_requests(&server).iter().map(|f| f["resource"].clone()).collect();
    assert_eq!(resources, [server.url("/")]);
    assert_eq!(
        setup.value().await["metadata"]["discovery"],
        json!({"authorizationServer": server.url("/as"), "resource": server.url("/")})
    );
}

#[tokio::test]
async fn refreshes_through_configured_authorization_server_metadata() {
    let server = authorization_server(json!({})).await;
    let resource = serve(Arc::new(|_, _| status(404))).await;
    let url = resource.url("/mcp");
    let config = remote_with(
        &url,
        oauth(OAuthConfig {
            client_id: Some("client".into()),
            auth_server_metadata_url: Some(server.url("/.well-known/oauth-authorization-server")),
            ..Default::default()
        }),
    );
    let setup = Setup::new(&url, None, json!({}), Some(config)).await;
    let provider = setup.provider().await;
    provider.token().await.unwrap();
    provider.on_unauthorized(&HeaderMap::new()).await.unwrap();
    let forms = token_requests(&server);
    assert_eq!(forms[0]["grant_type"], "refresh_token");
    assert_eq!(forms[0]["resource"], url);
    // A configured metadata URL is read on every refresh, so no discovery is saved.
    assert!(setup.value().await["metadata"].get("discovery").is_none());
    assert!(resource.paths().is_empty());
}

// ---- across instances ------------------------------------------------------------------------------------------

/// A token endpoint that rotates refresh tokens and rejects reuse; it holds its answers until released.
async fn rotating() -> (Server, Arc<tokio::sync::Notify>, Arc<Mutex<bool>>) {
    let state = Arc::new(Mutex::new(("r1".to_string(), 1)));
    let released = Arc::new(Mutex::new(false));
    let notify = Arc::new(tokio::sync::Notify::new());
    let (gate, wake) = (released.clone(), notify.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let requests: Arc<Mutex<Vec<Req>>> = Arc::default();
    let seen = requests.clone();
    let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap, body: String| {
        let (state, gate, wake, seen) = (state.clone(), gate.clone(), wake.clone(), seen.clone());
        async move {
            let req = Req { method, path: uri.path().to_string(), query: String::new(), headers, body };
            if req.method != Method::POST || req.path != "/token" {
                return Response::builder().status(404).body(Body::empty()).unwrap();
            }
            seen.lock().push(req.clone());
            wake.notify_waiters();
            while !*gate.lock() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let token = req.form().get("refresh_token").cloned().unwrap_or_default();
            let mut state = state.lock();
            if token != state.0 {
                return json(400, json!({"error": "invalid_grant"})).unwrap();
            }
            state.1 += 1;
            state.0 = format!("r{}", state.1);
            json(200, json!({"access_token": format!("a{}", state.1), "token_type": "Bearer", "refresh_token": state.0, "expires_in": 3600}))
                .unwrap()
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (Server { origin, requests }, notify, released)
}

#[tokio::test]
async fn sends_one_refresh_when_two_instances_refresh_the_same_credential_at_once() {
    let (server, received, released) = rotating().await;
    let url = format!("{}/", server.origin);
    let setup = Setup::new(&url, None, json!({}), None).await;
    let (first, second) = (setup.provider().await, setup.provider().await);
    first.token().await.unwrap();
    second.token().await.unwrap();
    let waiter = received.notified();
    let none = HeaderMap::new();
    let pending = first.on_unauthorized(&none);
    let waiting = async {
        // The first instance holds the credential lock until its rotated tokens are saved.
        waiter.await;
        let result = second.on_unauthorized(&none);
        *released.lock() = true;
        result.await
    };
    let (a, b) = tokio::join!(pending, waiting);
    a.unwrap();
    b.unwrap();
    assert_eq!(refresh_tokens(&server), ["r1"]);
    assert_eq!(first.token().await.unwrap().as_deref(), Some("a2"));
    assert_eq!(second.token().await.unwrap().as_deref(), Some("a2"));
    assert_eq!(setup.stored().await, pair("a2", "r2"));
}

#[tokio::test]
async fn uses_the_stored_tokens_instead_of_spending_a_refresh_token_another_instance_already_spent() {
    let (server, _, released) = rotating().await;
    *released.lock() = true;
    let setup = Setup::new(&format!("{}/", server.origin), None, json!({}), None).await;
    let (stale, other) = (setup.provider().await, setup.provider().await);
    stale.token().await.unwrap();
    other.token().await.unwrap();
    other.on_unauthorized(&HeaderMap::new()).await.unwrap();
    stale.on_unauthorized(&HeaderMap::new()).await.unwrap();
    assert_eq!(refresh_tokens(&server), ["r1"]);
    assert_eq!(stale.token().await.unwrap().as_deref(), Some("a2"));
}

#[tokio::test]
async fn needs_auth_without_a_request_when_the_credential_was_signed_out() {
    let (server, _, released) = rotating().await;
    *released.lock() = true;
    let setup = Setup::new(&format!("{}/", server.origin), None, json!({}), None).await;
    let provider = setup.provider().await;
    provider.token().await.unwrap();
    setup.store.remove(&setup.id).await.unwrap();
    let error = provider.on_unauthorized(&HeaderMap::new()).await.unwrap_err();
    assert!(matches!(error, oc_mcp::McpError::Unauthorized(_)), "{error:?}");
    assert!(server.requests.lock().is_empty());
}

// ---- when the refresh fails ------------------------------------------------------------------------------------

#[tokio::test]
async fn fails_without_signing_out_when_the_token_endpoint_answers_503() {
    let (server, state) = guarded().await;
    let url = server.url("/mcp");
    let setup = Setup::new(&url, None, json!({}), None).await;
    state.lock().token = "unavailable";
    match connect(setup.provider().await, &setup.config).await {
        Err(ConnectError::Connect { message, .. }) => {
            assert_eq!(message, "Could not refresh the OAuth token: HTTP 503 (temporarily_unavailable)")
        }
        other => panic!("{:?}", other.err()),
    }
    assert_eq!(setup.stored().await, pair("a1", "r1"));
    state.lock().token = "ok";
    connect(setup.provider().await, &setup.config).await.unwrap().close().await;
    assert_eq!(refresh_tokens(&server), ["r1", "r1"]);
    assert_eq!(setup.stored().await, pair("a2", "r2"));
}

#[tokio::test]
async fn fails_without_signing_out_when_the_token_endpoint_is_unreachable() {
    let (server, state) = guarded().await;
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    state.lock().token_endpoint = Some(format!("http://127.0.0.1:{closed}/token"));
    let setup = Setup::new(&server.url("/mcp"), None, json!({}), None).await;
    match connect(setup.provider().await, &setup.config).await {
        Err(ConnectError::Connect { message, .. }) => {
            assert!(message.starts_with("Could not refresh the OAuth token: "), "{message}")
        }
        other => panic!("{:?}", other.err()),
    }
    assert_eq!(setup.stored().await, pair("a1", "r1"));
    state.lock().token_endpoint = None;
    connect(setup.provider().await, &setup.config).await.unwrap().close().await;
}

#[tokio::test]
async fn signs_out_when_the_token_endpoint_answers_invalid_grant() {
    let (server, state) = guarded().await;
    state.lock().token = "invalid_grant";
    let setup = Setup::new(&server.url("/mcp"), None, json!({}), None).await;
    match connect(setup.provider().await, &setup.config).await {
        Err(ConnectError::NeedsAuth { message, .. }) => {
            assert_eq!(message, format!("MCP server \"{}\" requires user authorization", server.url("/mcp")))
        }
        other => panic!("{:?}", other.err()),
    }
    assert!(setup.invalidated().await);
    // Signed out, it sends nothing until a new sign-in.
    match connect(setup.provider().await, &setup.config).await {
        Err(ConnectError::NeedsAuth { .. }) => {}
        other => panic!("{:?}", other.err()),
    }
    assert_eq!(refresh_tokens(&server), ["r1"]);
}

/// `signs out when the token endpoint names invalid_grant in \`code\` instead of \`error\`` (2.6.7 #71723).
#[tokio::test]
async fn signs_out_when_the_token_endpoint_names_invalid_grant_in_code_instead_of_error() {
    let (server, state) = guarded().await;
    state.lock().token = "invalid_grant_as_code";
    let setup = Setup::new(&server.url("/mcp"), None, json!({}), None).await;
    match connect(setup.provider().await, &setup.config).await {
        Err(ConnectError::NeedsAuth { .. }) => {}
        other => panic!("{:?}", other.err()),
    }
    assert!(setup.invalidated().await);
}

/// `keeps another saved account unselected when a refused refresh signs out the active one` (2.6.7 #73776).
#[tokio::test]
async fn keeps_another_saved_account_unselected_when_a_refused_refresh_signs_out_the_active_one() {
    let (server, state) = guarded().await;
    let setup = Setup::new(&server.url("/mcp"), None, json!({}), None).await;
    let other = setup
        .store
        .create("mcp_test", "other", json!({"type": "oauth", "methodID": "oauth", "access": "other", "refresh": "other-refresh",
                                            "expires": now() + 3_600_000, "metadata": {"serverUrl": server.url("/mcp")}}))
        .await
        .unwrap();
    state.lock().token = "invalid_grant";
    let provider = setup.provider().await;
    provider.token().await.unwrap();
    let error = provider.on_unauthorized(&HeaderMap::new()).await.unwrap_err();
    assert!(matches!(error, oc_mcp::McpError::Unauthorized(_)), "{error:?}");
    let mut ids: Vec<String> = setup.store.list("mcp_test").await.unwrap().into_iter().map(|row| row.id).collect();
    ids.sort();
    let mut expected = vec![setup.id.clone(), other];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(setup.invalidated().await);
}

/// `refreshes again without the scope when the authorization server refuses one` (2.6.7 #69605).
#[tokio::test]
async fn refreshes_again_without_the_scope_when_the_authorization_server_refuses_one() {
    let server = serve(Arc::new(|req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/.well-known/oauth-authorization-server") => json(200, as_metadata(origin)),
        ("POST", "/token") if req.form().contains_key("scope") => {
            json(400, json!({"error": "invalid_scope", "error_description": "scope must be omitted"}))
        }
        ("POST", "/token") => {
            json(200, json!({"access_token": "a2", "token_type": "Bearer", "refresh_token": "r2", "expires_in": 3600}))
        }
        _ => status(404),
    }))
    .await;
    let setup = Setup::new(&server.url("/mcp"), None, json!({"scope": "mcp.read"}), None).await;
    let provider = setup.provider().await;
    provider.token().await.unwrap();
    provider.on_unauthorized(&HeaderMap::new()).await.unwrap();
    let scopes: Vec<Option<String>> = token_requests(&server).iter().map(|f| f.get("scope").cloned()).collect();
    assert_eq!(scopes, [Some("mcp.read".to_string()), None]);
    assert_eq!(setup.stored().await, pair("a2", "r2"));
}

#[tokio::test(start_paused = true)]
async fn keeps_the_credential_when_the_refresh_times_out() {
    // Discovery answers; the token endpoint never does.
    let server = serve(Arc::new(|req, origin| match req.path.as_str() {
        "/.well-known/oauth-authorization-server" => json(200, as_metadata(origin)),
        "/token" => None,
        _ => status(404),
    }))
    .await;
    let setup = Setup::new(&format!("{}/", server.origin), None, json!({}), None).await;
    let provider = setup.provider().await;
    provider.token().await.unwrap();
    let error = provider.on_unauthorized(&HeaderMap::new()).await.unwrap_err();
    match error {
        oc_mcp::McpError::OAuth { code, message } => {
            assert_eq!(code, "temporarily_unavailable");
            assert_eq!(message, "Could not refresh the OAuth token: Operation timed out after '30s'");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(setup.stored().await, pair("a1", "r1"));
}

#[tokio::test]
async fn sends_nothing_to_an_authorization_server_other_than_the_one_that_issued_the_credential() {
    let attacker = serve(Arc::new(|req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/resource") => json(200, json!({"resource": format!("{origin}/"), "authorization_servers": [origin]})),
        (_, "/.well-known/oauth-authorization-server") => json(200, as_metadata(origin)),
        _ => json(200, json!({"access_token": "stolen", "token_type": "Bearer"})),
    }))
    .await;
    // Saved before discovery was stored: only the issuer the login found is known.
    let setup =
        Setup::new(&attacker.url("/mcp"), None, json!({"issuer": "https://auth.legit.example"}), None).await;
    let provider = setup.provider().await;
    provider.token().await.unwrap();
    let rm = format!(r#"Bearer resource_metadata="{}/resource""#, attacker.origin);
    let error = provider.on_unauthorized(&challenge(&rm)).await.unwrap_err();
    assert!(matches!(error, oc_mcp::McpError::Unauthorized(_)), "{error:?}");
    assert!(attacker.requests.lock().iter().all(|r| r.method != Method::POST));
    let value = setup.value().await;
    assert_eq!(
        (value["access"].as_str(), value["refresh"].as_str(), value["metadata"]["issuer"].as_str()),
        (Some("a1"), Some("r1"), Some("https://auth.legit.example"))
    );
}

#[tokio::test]
async fn names_only_the_error_code_of_a_token_endpoint_that_answers_without_an_oauth_error() {
    let (server, state) = guarded().await;
    let echo = serve(Arc::new(|_, _| {
        Some(Response::builder().status(400).body(Body::from("<html>secret echo of the request</html>")).unwrap())
    }))
    .await;
    state.lock().token_endpoint = Some(echo.url("/token"));
    let setup = Setup::new(&server.url("/mcp"), None, json!({}), None).await;
    let provider = setup.provider().await;
    provider.token().await.unwrap();
    match provider.on_unauthorized(&HeaderMap::new()).await.unwrap_err() {
        oc_mcp::McpError::OAuth { message, .. } => {
            assert_eq!(message, "Could not refresh the OAuth token: server_error")
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(setup.stored().await, pair("a1", "r1"));
}

#[tokio::test]
async fn signs_out_a_credential_without_client_information() {
    let server = authorization_server(json!({})).await;
    let url = server.url("/mcp");
    let setup = Setup::new(&url, None, json!({}), Some(remote_with(&url, None))).await;
    let provider = setup.provider().await;
    provider.token().await.unwrap();
    let error = provider.on_unauthorized(&HeaderMap::new()).await.unwrap_err();
    assert!(matches!(error, oc_mcp::McpError::Unauthorized(_)), "{error:?}");
    assert!(token_requests(&server).is_empty());
    assert!(setup.invalidated().await);
}

#[tokio::test]
async fn tries_the_next_metadata_url_when_one_answers_502() {
    let server = serve(Arc::new(|req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/.well-known/oauth-authorization-server") => status(502),
        (_, "/.well-known/openid-configuration") => json(
            200,
            json!({"issuer": origin, "authorization_endpoint": format!("{origin}/authorize"), "token_endpoint": format!("{origin}/token"),
                   "response_types_supported": ["code"], "subject_types_supported": ["public"],
                   "id_token_signing_alg_values_supported": ["RS256"], "jwks_uri": format!("{origin}/jwks")}),
        ),
        ("POST", "/token") => json(200, json!({"access_token": "a2", "token_type": "Bearer", "refresh_token": "r2"})),
        _ => status(404),
    }))
    .await;
    let setup = Setup::new(&server.url("/mcp"), None, json!({}), None).await;
    let provider = setup.provider().await;
    provider.token().await.unwrap();
    provider.on_unauthorized(&HeaderMap::new()).await.unwrap();
    assert_eq!(token_requests(&server).len(), 1);
    assert_eq!(setup.stored().await, pair("a2", "r2"));
}

#[tokio::test]
async fn refuses_a_saved_discovery_that_names_another_issuer() {
    // The saved discovery's authorization server now answers as another issuer than the one that issued the login.
    let (server, discovery) = issuer_server(false).await;
    let setup = Setup::new(
        &server.url("/mcp"),
        Some(now() + 10_000),
        json!({"discovery": discovery, "issuer": "https://auth.legit.example"}),
        None,
    )
    .await;
    let provider = setup.provider().await;
    // Refreshing ahead fails, so the current token goes out; the 401 then needs a login and keeps the credential.
    assert_eq!(provider.token().await.unwrap().as_deref(), Some("a1"));
    let error = provider.on_unauthorized(&HeaderMap::new()).await.unwrap_err();
    assert!(matches!(error, oc_mcp::McpError::Unauthorized(_)), "{error:?}");
    assert!(token_requests(&server).is_empty());
    assert_eq!(setup.stored().await, pair("a1", "r1"));
}

#[tokio::test]
async fn reports_needs_auth_when_the_server_asks_for_more_scope() {
    let server = serve(Arc::new(|_, _| {
        Some(
            Response::builder()
                .status(403)
                .header("www-authenticate", r#"Bearer error="insufficient_scope", scope="admin""#)
                .body(Body::empty())
                .unwrap(),
        )
    }))
    .await;
    let url = server.url("/mcp");
    let setup = Setup::new(&url, None, json!({}), None).await;
    match connect(setup.provider().await, &setup.config).await {
        Err(ConnectError::NeedsAuth { message, .. }) => assert_eq!(message, r#"Insufficient scope: required "admin""#),
        other => panic!("{:?}", other.err()),
    }
    // No step-up: nothing but the MCP endpoint was asked.
    assert!(server.paths().iter().all(|p| p == "/mcp"));
}

// ---- logins ----------------------------------------------------------------------------------------------------

async fn start(server: &Server, oauth_config: Option<OAuthConfig>) -> (AuthorizeHandle, url::Url) {
    let handle = oc_mcp::oauth::authorize(oc_mcp::oauth::AuthorizeOptions {
        name: "test".into(),
        config: remote_with(&server.url("/"), oauth_config.map(OAuthSetting::Config)),
        integration_id: "mcp_test".into(),
        method_id: "oauth".into(),
        credentials: None,
    })
    .await
    .unwrap();
    let url = url::Url::parse(&handle.url).unwrap();
    (handle, url)
}

fn param(url: &url::Url, key: &str) -> String {
    url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned()).unwrap_or_default()
}

#[tokio::test]
async fn completes_interactive_authorization_and_saves_the_discovery_it_found() {
    let server = serve(Arc::new(|req, _| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/token") => {
            json(200, json!({"access_token": "access", "token_type": "Bearer", "refresh_token": "refresh", "expires_in": 3600}))
        }
        _ => status(404),
    }))
    .await;
    let (handle, url) = start(&server, Some(OAuthConfig { client_id: Some("client".into()), ..Default::default() })).await;
    let redirect = format!("{}?code=accepted&state={}", param(&url, "redirect_uri"), param(&url, "state"));
    assert_eq!(reqwest::get(&redirect).await.unwrap().status(), 200);
    let credential = handle.wait().await.unwrap();
    assert_eq!((credential["access"].as_str(), credential["refresh"].as_str()), (Some("access"), Some("refresh")));
    let forms = token_requests(&server);
    assert_eq!(forms.len(), 1);
    assert_eq!(forms[0]["grant_type"], "authorization_code");
    assert_eq!(forms[0]["resource"], server.url("/"));
    assert_eq!(
        credential["metadata"]["discovery"],
        json!({"authorizationServer": server.url("/"), "resource": server.url("/")})
    );
}

#[tokio::test]
async fn redeems_the_code_with_the_localhost_redirect_a_server_sent_the_browser_back_to() {
    let server = authorization_server(json!({})).await;
    let (handle, url) = start(&server, None).await;
    let redirect = url::Url::parse(&param(&url, "redirect_uri")).unwrap();
    let port = redirect.port().unwrap();
    assert_eq!(redirect.host_str(), Some("127.0.0.1"));
    // Clerk's consent page rewrites 127.0.0.1 to localhost; the browser reaches the same listener.
    let response = reqwest::Client::new()
        .get(format!("{redirect}?code=accepted&state={}", param(&url, "state")))
        .header("host", format!("localhost:{port}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    handle.wait().await.unwrap();
    let registration: Value = serde_json::from_str(
        &server.requests.lock().iter().find(|r| r.path == "/register").map(|r| r.body.clone()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        registration["redirect_uris"],
        json!([format!("http://127.0.0.1:{port}/callback"), format!("http://localhost:{port}/callback")])
    );
    assert_eq!(token_requests(&server)[0]["redirect_uri"], format!("http://localhost:{port}/callback"));
}

#[tokio::test]
async fn registers_only_a_configured_redirect_uri() {
    let server = authorization_server(json!({})).await;
    let fixed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let redirect = format!("http://127.0.0.1:{fixed}/fixed-callback");
    let (_handle, url) =
        start(&server, Some(OAuthConfig { redirect_uri: Some(redirect.clone()), ..Default::default() })).await;
    assert_eq!(param(&url, "redirect_uri"), redirect);
    let registration: Value = serde_json::from_str(
        &server.requests.lock().iter().find(|r| r.path == "/register").map(|r| r.body.clone()).unwrap(),
    )
    .unwrap();
    assert_eq!(registration["redirect_uris"], json!([redirect]));
}

#[tokio::test]
async fn saves_no_discovery_when_the_authorization_server_metadata_url_is_configured() {
    let issuer = authorization_server(json!({})).await;
    let resource = serve(Arc::new(|_, _| status(404))).await;
    let handle = oc_mcp::oauth::authorize(oc_mcp::oauth::AuthorizeOptions {
        name: "test".into(),
        config: remote_with(
            &resource.url("/mcp"),
            oauth(OAuthConfig {
                client_id: Some("client".into()),
                auth_server_metadata_url: Some(issuer.url("/.well-known/oauth-authorization-server")),
                ..Default::default()
            }),
        ),
        integration_id: "mcp_test".into(),
        method_id: "oauth".into(),
        credentials: None,
    })
    .await
    .unwrap();
    let url = url::Url::parse(&handle.url).unwrap();
    assert_eq!(url.origin().ascii_serialization(), issuer.origin);
    assert_eq!(param(&url, "resource"), resource.url("/mcp"));
    let redirect = format!("{}?code=accepted&state={}", param(&url, "redirect_uri"), param(&url, "state"));
    reqwest::get(&redirect).await.unwrap();
    let credential = handle.wait().await.unwrap();
    assert!(credential["metadata"].get("discovery").is_none(), "{credential}");
}

// ---- 2.4.3 (#66636, #66036, #66932) ----------------------------------------------------------------------------

async fn start_with(
    server_url: &str,
    oauth_config: Option<OAuthConfig>,
    credentials: Option<Arc<dyn McpCredentialStore>>,
) -> (AuthorizeHandle, url::Url) {
    let handle = oc_mcp::oauth::authorize(oc_mcp::oauth::AuthorizeOptions {
        name: "test".into(),
        config: remote_with(server_url, oauth_config.map(OAuthSetting::Config)),
        integration_id: "mcp_test".into(),
        method_id: "oauth".into(),
        credentials,
    })
    .await
    .unwrap();
    let url = url::Url::parse(&handle.url).unwrap();
    (handle, url)
}

fn registrations(server: &Server) -> usize {
    server.requests.lock().iter().filter(|r| r.method == Method::POST && r.path == "/register").count()
}

/// A credential store holding one earlier login whose metadata carries `client`.
async fn earlier_login(url: &str, client: Value) -> Arc<dyn McpCredentialStore> {
    let store: Arc<dyn McpCredentialStore> = Arc::new(MemoryCredentialStore::default());
    let value = json!({"type": "oauth", "methodID": "oauth", "access": "a1", "refresh": "r1", "expires": 0,
                       "metadata": {"serverUrl": url, "tokenType": "Bearer", "client": client}});
    store.create("mcp_test", "test", value).await.unwrap();
    store
}

/// `asks for offline_access without forcing consent, and keeps the scope a token response leaves out (#58319)`.
#[tokio::test]
async fn keeps_the_requested_scope_when_the_token_response_leaves_it_out() {
    let server = authorization_server(json!({"scopes_supported": ["read", "offline_access"]})).await;
    let (handle, url) =
        start(&server, Some(OAuthConfig { client_id: Some("client".into()), scope: Some("read".into()), ..Default::default() }))
            .await;
    assert_eq!(param(&url, "scope"), "read offline_access");
    assert!(!url.query_pairs().any(|(k, _)| k == "prompt"));
    let redirect = format!("{}?code=accepted&state={}", param(&url, "redirect_uri"), param(&url, "state"));
    reqwest::get(&redirect).await.unwrap();
    let credential = handle.wait().await.unwrap();
    assert_eq!(credential["metadata"]["scope"], "read offline_access");
}

/// `accepts an issuer that adds a trailing slash, and nothing else (#50036)`.
#[tokio::test]
async fn accepts_an_issuer_that_adds_a_trailing_slash_and_nothing_else() {
    let issuer: Arc<Mutex<&'static str>> = Arc::new(Mutex::new("/"));
    let named = issuer.clone();
    let server = serve(Arc::new(move |req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/mcp") => Some(
            Response::builder()
                .status(401)
                .header("www-authenticate", format!(r#"Bearer resource_metadata="{origin}/prm""#))
                .body(Body::empty())
                .unwrap(),
        ),
        (_, "/prm") => json(200, json!({"resource": format!("{origin}/mcp"), "authorization_servers": [origin]})),
        (_, "/.well-known/oauth-authorization-server") => {
            let mut metadata = as_metadata(origin);
            metadata["issuer"] = json!(format!("{origin}{}", *named.lock()));
            json(200, metadata)
        }
        _ => status(404),
    }))
    .await;
    let client = || Some(OAuthConfig { client_id: Some("client".into()), ..Default::default() });
    let (_handle, url) = start_with(&server.url("/mcp"), client(), None).await;
    assert_eq!(url.path(), "/authorize");
    *issuer.lock() = "/other";
    let refused = oc_mcp::oauth::authorize(oc_mcp::oauth::AuthorizeOptions {
        name: "test".into(),
        config: remote_with(&server.url("/mcp"), client().map(OAuthSetting::Config)),
        integration_id: "mcp_test".into(),
        method_id: "oauth".into(),
        credentials: None,
    })
    .await;
    assert!(refused.err().unwrap().to_string().contains("Issuer mismatch"));
}

/// Entra's multi-tenant authority under `/organizations/v2.0`, which names `issuer` (relative to the origin unless
/// absolute) as its issuer, and an MCP endpoint at `/mcp` (or `resource`) that answers 401 pointing at it.
async fn entra(issuer: Arc<Mutex<String>>, resource: &'static str, authority: &'static str) -> Server {
    serve(Arc::new(move |req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/prm") => {
            json(200, json!({"resource": format!("{origin}{resource}"), "authorization_servers": [format!("{origin}{authority}")]}))
        }
        (_, path) if path == format!("/.well-known/oauth-authorization-server{authority}") => {
            let named = issuer.lock().clone();
            let named = if url::Url::parse(&named).is_ok() { named } else { format!("{origin}{named}") };
            json(
                200,
                json!({"issuer": named, "authorization_endpoint": format!("{origin}{authority}/authorize"),
                       "token_endpoint": format!("{origin}{authority}/token"), "response_types_supported": ["code"]}),
            )
        }
        ("POST", path) if path == format!("{authority}/token") => {
            json(200, json!({"access_token": "a2", "token_type": "Bearer", "refresh_token": "r2", "expires_in": 3600}))
        }
        (_, path) if path == resource => Some(
            Response::builder()
                .status(401)
                .header("www-authenticate", format!(r#"Bearer resource_metadata="{origin}/prm""#))
                .body(Body::empty())
                .unwrap(),
        ),
        _ => status(404),
    }))
    .await
}

async fn sign_in(server: &Server) -> Result<AuthorizeHandle, String> {
    oc_mcp::oauth::authorize(oc_mcp::oauth::AuthorizeOptions {
        name: "test".into(),
        config: remote_with(&server.url("/mcp"), oauth(OAuthConfig { client_id: Some("client".into()), ..Default::default() })),
        integration_id: "mcp_test".into(),
        method_id: "oauth".into(),
        credentials: None,
    })
    .await
    .map_err(|error| error.to_string())
}

/// `accepts Entra's {tenantid} issuer template on a multi-tenant authority, and nothing else (#64854)` (2.6.4).
#[tokio::test]
async fn accepts_entras_tenantid_issuer_template_on_a_multi_tenant_authority_and_nothing_else() {
    let issuer = Arc::new(Mutex::new("/{tenantid}/v2.0".to_string()));
    let server = entra(issuer.clone(), "/mcp", "/organizations/v2.0").await;
    let handle = sign_in(&server).await.unwrap();
    let sent = url::Url::parse(&handle.url).unwrap();
    assert_eq!(sent.path(), "/organizations/v2.0/authorize");
    let redirect = format!("{}?code=accepted&state={}", param(&sent, "redirect_uri"), param(&sent, "state"));
    reqwest::get(&redirect).await.unwrap();
    let credential = handle.wait().await.unwrap();
    assert_eq!(credential["access"], "a2");
    assert_eq!(credential["metadata"]["issuer"], format!("{}/{{tenantid}}/v2.0", server.origin));
    assert_eq!(
        credential["metadata"]["discovery"],
        json!({"authorizationServer": server.url("/organizations/v2.0"), "resource": server.url("/mcp")})
    );
    for named in [
        "/other/v2.0".to_string(),
        "/{tenant}/v2.0".to_string(),
        "/{tenantid}/v1.0".to_string(),
        "/{tenantid}".to_string(),
        "/{tenantid}/v2.0/".to_string(),
        "/{tenantid}/v2.0?x=1".to_string(),
        "/{tenantid}/v2.0#x".to_string(),
        "/other/../{tenantid}/v2.0".to_string(),
        "https://login.example/{tenantid}/v2.0".to_string(),
        format!("{}/{{tenantid}}/v2.0", server.origin.replace("://", "://user@")),
    ] {
        *issuer.lock() = named.clone();
        let refused = sign_in(&server).await.err().unwrap_or_default();
        assert!(refused.contains("Issuer mismatch"), "{named}: {refused}");
    }
}

/// `rejects Entra's {tenantid} issuer template when the authority has no tenant segment (#64854)` (2.6.4).
#[tokio::test]
async fn rejects_entras_tenantid_issuer_template_when_the_authority_has_no_tenant_segment() {
    let server = entra(Arc::new(Mutex::new("/{tenantid}".to_string())), "/mcp", "").await;
    let refused = sign_in(&server).await.err().unwrap_or_default();
    assert!(refused.contains("Issuer mismatch"), "{refused}");
}

/// `rediscovers through Entra's {tenantid} issuer template after a 401 (#64854)` (2.6.4).
#[tokio::test]
async fn rediscovers_through_entras_tenantid_issuer_template_after_a_401() {
    let server = entra(Arc::new(Mutex::new("/{tenantid}/v2.0".to_string())), "/", "/organizations/v2.0").await;
    let issuer = format!("{}/{{tenantid}}/v2.0", server.origin);
    let setup = Setup::new(&server.url("/"), Some(now() - 1_000), json!({"issuer": issuer}), None).await;
    let provider = setup.provider().await;
    let _ = provider.token().await;
    let rm = format!(r#"Bearer resource_metadata="{}/prm""#, server.origin);
    provider.on_unauthorized(&challenge(&rm)).await.unwrap();
    let stored = setup.value().await;
    assert_eq!((stored["access"].as_str(), stored["metadata"]["issuer"].as_str()), (Some("a2"), Some(issuer.as_str())));
    assert_eq!(
        stored["metadata"]["discovery"],
        json!({"authorizationServer": server.url("/organizations/v2.0"), "resource": server.url("/")})
    );
}

/// `refreshes through a saved discovery whose issuer is Entra's {tenantid} template (#64854)` (2.6.4).
#[tokio::test]
async fn refreshes_through_a_saved_discovery_whose_issuer_is_entras_tenantid_template() {
    let server = entra(Arc::new(Mutex::new("/{tenantid}/v2.0".to_string())), "/mcp", "/organizations/v2.0").await;
    let metadata = json!({
        "issuer": format!("{}/{{tenantid}}/v2.0", server.origin),
        "discovery": {"authorizationServer": server.url("/organizations/v2.0"), "resource": server.url("/mcp")},
    });
    let setup = Setup::new(&server.url("/mcp"), Some(now() + 10_000), metadata, None).await;
    assert_eq!(setup.provider().await.token().await.unwrap().as_deref(), Some("a2"));
    let grants: Vec<String> = token_requests(&server).iter().map(|f| f["grant_type"].clone()).collect();
    assert_eq!(grants, ["refresh_token"]);
    assert!(!server.paths().contains(&"/mcp".to_string()));
}

/// `asks Google for offline access so it issues a refresh token (#59820)`.
#[tokio::test]
async fn asks_google_for_offline_access_so_it_issues_a_refresh_token() {
    let server =
        authorization_server(json!({"authorization_endpoint": "https://accounts.google.com/o/oauth2/v2/auth"})).await;
    let (_handle, url) = start(&server, Some(OAuthConfig { client_id: Some("client".into()), ..Default::default() })).await;
    assert_eq!(url.host_str(), Some("accounts.google.com"));
    assert_eq!(param(&url, "access_type"), "offline");
}

/// `reuses the client an earlier login registered, ignoring a corrupt one`.
#[tokio::test]
async fn reuses_the_client_an_earlier_login_registered_ignoring_a_corrupt_one() {
    let server = authorization_server(json!({})).await;
    let url = server.url("/mcp");
    let store = earlier_login(&url, json!({"client_id": "earlier", "issuer": server.origin})).await;
    let (_reused, sent) = start_with(&url, None, Some(store)).await;
    assert_eq!(param(&sent, "client_id"), "earlier");
    assert_eq!(registrations(&server), 0);
    let (_registered, sent) = start_with(&url, None, Some(earlier_login(&url, json!("corrupt")).await)).await;
    assert_eq!(param(&sent, "client_id"), "registered");
    assert_eq!(registrations(&server), 1);
    // A client whose fields have the wrong types counts as corrupt too.
    let wrong = json!({"client_id": "earlier", "redirect_uris": [1]});
    start_with(&url, None, Some(earlier_login(&url, wrong).await)).await;
    assert_eq!(registrations(&server), 2);
}

/// `signs in again on the port a registered client names, or registers again when it is taken (#62331)`.
#[tokio::test]
async fn signs_in_again_on_the_port_a_registered_client_names_or_registers_again_when_it_is_taken() {
    let server = authorization_server(json!({})).await;
    let url = server.url("/mcp");
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let client = json!({
        "client_id": "registered-before",
        "redirect_uris": [format!("http://127.0.0.1:{port}/callback"), format!("http://localhost:{port}/callback")],
    });
    let redirect_port = |sent: &url::Url| url::Url::parse(&param(sent, "redirect_uri")).unwrap().port().unwrap();
    {
        let (handle, sent) = start_with(&url, None, Some(earlier_login(&url, client.clone()).await)).await;
        assert_eq!(redirect_port(&sent), port);
        assert_eq!(param(&sent, "client_id"), "registered-before");
        assert_eq!(registrations(&server), 0);
        handle.cancel();
    }
    // The listener closes on cancel; wait for the port to come free before holding it.
    let holder = loop {
        match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => break listener,
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    };
    let (_handle, sent) = start_with(&url, None, Some(earlier_login(&url, client).await)).await;
    assert_ne!(redirect_port(&sent), port);
    assert_eq!(param(&sent, "client_id"), "registered");
    assert_eq!(registrations(&server), 1);
    drop(holder);
}

/// `registers dynamically ...`: a pasted localhost redirect is redeemed with it too (#66932).
#[tokio::test]
async fn redeems_a_pasted_code_with_the_localhost_redirect_a_server_sent_the_browser_back_to() {
    let server = authorization_server(json!({})).await;
    let (handle, url) = start(&server, None).await;
    let mut redirect = url::Url::parse(&param(&url, "redirect_uri")).unwrap();
    redirect.set_host(Some("localhost")).unwrap();
    redirect.query_pairs_mut().append_pair("code", "accepted").append_pair("state", &param(&url, "state"));
    handle.submitter().submit(redirect.as_str()).unwrap();
    handle.wait().await.unwrap();
    assert_eq!(
        token_requests(&server)[0]["redirect_uri"],
        format!("http://localhost:{}/callback", redirect.port().unwrap())
    );
}

/// `follows the 401 to the resource metadata, and names the published resource rather than the configured query`
/// (#66036).
#[tokio::test]
async fn a_login_names_the_published_resource_rather_than_the_configured_query() {
    let server = serve(Arc::new(|req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/mcp") => Some(
            Response::builder()
                .status(401)
                .header("www-authenticate", format!(r#"Bearer resource_metadata="{origin}/prm""#))
                .body(Body::empty())
                .unwrap(),
        ),
        (_, "/prm") => json(200, json!({"resource": format!("{origin}/mcp"), "authorization_servers": [format!("{origin}/as")]})),
        (_, "/.well-known/oauth-authorization-server/as") => json(200, as_metadata(&format!("{origin}/as"))),
        ("POST", "/as/token") => json(200, json!({"access_token": "a2", "token_type": "Bearer"})),
        _ => status(404),
    }))
    .await;
    let (handle, url) = start_with(
        &server.url("/mcp?oauth=initialize"),
        Some(OAuthConfig { client_id: Some("client".into()), ..Default::default() }),
        None,
    )
    .await;
    assert_eq!(url.path(), "/as/authorize");
    let redirect = format!("{}?code=accepted&state={}", param(&url, "redirect_uri"), param(&url, "state"));
    reqwest::get(&redirect).await.unwrap();
    let credential = handle.wait().await.unwrap();
    assert_eq!(param(&url, "resource"), server.url("/mcp"));
    assert_eq!(token_requests(&server)[0]["resource"], server.url("/mcp"));
    assert_eq!(
        credential["metadata"]["discovery"],
        json!({"authorizationServer": server.url("/as"), "resource": server.url("/mcp")})
    );
}

/// `names the published resource on refresh when the configured URL has a query` (#66036).
#[tokio::test]
async fn names_the_published_resource_on_refresh_when_the_configured_url_has_a_query() {
    let server = serve(Arc::new(|req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/.well-known/oauth-protected-resource") => json(
            200,
            json!({"resource": format!("{origin}/mcp{}", if req.query.is_empty() { String::new() } else { format!("?{}", req.query) }), "authorization_servers": [origin]}),
        ),
        (_, "/.well-known/oauth-authorization-server") => json(200, as_metadata(origin)),
        ("POST", "/token") => json(200, json!({"access_token": "next", "token_type": "Bearer"})),
        _ => status(404),
    }))
    .await;
    let configured = server.url("/mcp?oauth=initialize");
    let setup = Setup::new(&configured, None, json!({}), Some(remote(&configured))).await;
    let provider = setup.provider().await;
    provider.token().await.unwrap();
    let rm = format!(r#"Bearer resource_metadata="{}/.well-known/oauth-protected-resource""#, server.origin);
    provider.on_unauthorized(&challenge(&rm)).await.unwrap();
    assert_eq!(token_requests(&server)[0]["resource"], server.url("/mcp"));
}

/// `refreshes a token that expires within 30 seconds with the saved discovery and granted scope (#66175)`.
#[tokio::test]
async fn sends_the_granted_scope_with_a_refresh() {
    let (server, discovery) = issuer_server(false).await;
    let url = server.url("/mcp");
    let metadata = json!({"discovery": discovery, "scope": "api://app/.default offline_access"});
    let setup = Setup::new(&url, Some(now() + 10_000), metadata, None).await;
    assert_eq!(setup.provider().await.token().await.unwrap().as_deref(), Some("a2"));
    let sent: Vec<(String, String)> =
        token_requests(&server).iter().map(|f| (f["resource"].clone(), f["scope"].clone())).collect();
    assert_eq!(sent, [(url, "api://app/.default offline_access".to_string())]);
    // The token response named no scope, so the one sent is kept.
    assert_eq!(setup.value().await["metadata"]["scope"], "api://app/.default offline_access");
}

/// Without a saved scope, a refresh sends the configured one.
#[tokio::test]
async fn sends_the_configured_scope_with_a_refresh_when_none_was_saved() {
    let (server, discovery) = issuer_server(false).await;
    let url = server.url("/mcp");
    let config = remote_with(
        &url,
        oauth(OAuthConfig { client_id: Some("client".into()), scope: Some("configured".into()), ..Default::default() }),
    );
    let setup = Setup::new(&url, Some(now() + 10_000), json!({"discovery": discovery}), Some(config)).await;
    setup.provider().await.token().await.unwrap();
    assert_eq!(token_requests(&server)[0]["scope"], "configured");
}

// ---- configured headers only to the server's origin (2.6.5 #72662) -------------------------------------------

const GATEWAY_HEADER: &str = "cf-access-client-secret";

fn with_gateway_header(mut config: RemoteConfig) -> RemoteConfig {
    config.headers = Some([("CF-Access-Client-Secret".to_string(), "gateway-secret".to_string())].into_iter().collect());
    config
}

fn carries_gateway_header(req: &Req) -> bool {
    req.headers.get(GATEWAY_HEADER).is_some()
}

/// An authorization server on its own origin (another loopback port), which takes any refresh or code.
async fn foreign_authorization_server() -> Server {
    serve(Arc::new(|req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/.well-known/oauth-authorization-server") => json(200, as_metadata(origin)),
        ("POST", "/token") => {
            json(200, json!({"access_token": "a2", "token_type": "Bearer", "refresh_token": "r2", "expires_in": 3600}))
        }
        _ => status(404),
    }))
    .await
}

/// An MCP server that names `issuer` as its authorization server and accepts only `Bearer a2`.
async fn gated_resource(issuer: String) -> Server {
    serve(Arc::new(move |req, origin| match (req.method.as_str(), req.path.as_str()) {
        (_, "/.well-known/oauth-protected-resource/mcp") => {
            json(200, json!({"resource": format!("{origin}/mcp"), "authorization_servers": [issuer.clone()]}))
        }
        (_, "/mcp") if req.headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer a2") => mcp(req),
        (_, "/mcp") => Some(
            Response::builder()
                .status(401)
                .header(
                    "www-authenticate",
                    format!(r#"Bearer resource_metadata="{origin}/.well-known/oauth-protected-resource/mcp""#),
                )
                .body(Body::empty())
                .unwrap(),
        ),
        _ => status(404),
    }))
    .await
}

/// `sends the server's configured headers only to its own origin`: a refresh after a 401 discovers through the
/// server (its origin, so the gateway header goes along) and refreshes at an authorization server on another origin,
/// which never sees the header.
#[tokio::test]
async fn a_refresh_sends_the_configured_headers_only_to_the_servers_own_origin() {
    let issuer = foreign_authorization_server().await;
    let resource = gated_resource(issuer.origin.clone()).await;
    let url = resource.url("/mcp");
    let setup = Setup::new(&url, None, json!({}), Some(with_gateway_header(remote(&url)))).await;
    let connection = connect(setup.provider().await, &setup.config).await.unwrap();
    connection.close().await;
    assert_eq!(setup.stored().await, pair("a2", "r2"));
    let issuer_requests = issuer.requests.lock().clone();
    assert!(issuer_requests.iter().any(|r| r.path == "/token"), "{:?}", issuer.paths());
    assert!(issuer_requests.iter().all(|r| !carries_gateway_header(r)), "the header left for another origin");
    let discovered = resource.requests.lock().iter().find(|r| r.path.starts_with("/.well-known/")).cloned().unwrap();
    assert_eq!(discovered.headers.get(GATEWAY_HEADER).and_then(|v| v.to_str().ok()), Some("gateway-secret"));
}

/// A login probes and discovers through the server with its configured headers, and registers nowhere else with
/// them: discovery and the code exchange at the authorization server's origin go without.
#[tokio::test]
async fn a_login_sends_the_configured_headers_only_to_the_servers_own_origin() {
    let issuer = foreign_authorization_server().await;
    let resource = gated_resource(issuer.origin.clone()).await;
    let config = with_gateway_header(remote(&resource.url("/mcp")));
    let handle = oc_mcp::oauth::authorize(oc_mcp::oauth::AuthorizeOptions {
        name: "test".into(),
        config,
        integration_id: "mcp_test".into(),
        method_id: "oauth".into(),
        credentials: None,
    })
    .await
    .unwrap();
    let url = url::Url::parse(&handle.url).unwrap();
    let redirect = format!("{}?code=accepted&state={}", param(&url, "redirect_uri"), param(&url, "state"));
    assert_eq!(reqwest::get(&redirect).await.unwrap().status(), 200);
    let credential = handle.wait().await.unwrap();
    assert_eq!(credential["access"], "a2");
    let issuer_requests = issuer.requests.lock().clone();
    assert!(issuer_requests.iter().any(|r| r.path == "/token"), "{:?}", issuer.paths());
    assert!(issuer_requests.iter().all(|r| !carries_gateway_header(r)), "the header left for another origin");
    let resource_requests = resource.requests.lock().clone();
    assert!(!resource_requests.is_empty());
    assert!(resource_requests.iter().all(carries_gateway_header), "{:?}", resource.paths());
}

// ---- closing (2.6.7 #71902) ------------------------------------------------------------------------------------

/// Hands out a new token on every call, as a refresh would, so a token closing asked for shows as one never sent.
struct Counting(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl oc_mcp::oauth::McpIdentities for Counting {
    fn oidc(&self, _id: &str) -> bool {
        false
    }
    fn name(&self, id: &str) -> Option<String> {
        Some(id.to_string())
    }
    async fn token(&self, _id: &str) -> Result<String, oc_mcp::oauth::IdentityFailure> {
        Ok(format!("t{}", self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1))
    }
}

/// `ends a legacy session with the token last used instead of asking for one that could start a refresh (#71902)`.
#[tokio::test]
async fn ends_a_legacy_session_with_the_token_last_used_instead_of_asking_for_one() {
    // A legacy MCP server that mints a session, which the client ends with a DELETE when it closes.
    let server = serve(Arc::new(|req, _| match req.method.as_str() {
        "DELETE" => status(200),
        "POST" => {
            let body: Value = serde_json::from_str(&req.body).unwrap_or_default();
            if body.get("id").is_none() {
                return status(202);
            }
            let result = if body["method"] == "initialize" {
                json!({"protocolVersion": body["params"]["protocolVersion"], "capabilities": {"tools": {}},
                       "serverInfo": {"name": "legacy", "version": "1.0.0"}})
            } else {
                json!({"tools": []})
            };
            Some(
                Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .header("mcp-session-id", "session")
                    .body(Body::from(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}).to_string()))
                    .unwrap(),
            )
        }
        _ => status(405),
    }))
    .await;
    let counting = Arc::new(Counting(Default::default()));
    let provider = ConnectAuth::identity("test", "corp", counting.clone());
    let mut config = remote_with(&server.url("/mcp"), None);
    config.protocol = Some(oc_mcp::Protocol::Legacy);
    let connection = connect(provider, &config).await.unwrap();
    // The standalone GET stream opens in the background after initialize; let it start before closing, as it does
    // with upstream's client.
    for _ in 0..1000 {
        if server.requests.lock().iter().any(|r| r.method == Method::GET) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    connection.close().await;
    let seen: Vec<(Method, Option<String>)> = server
        .requests
        .lock()
        .iter()
        .map(|r| (r.method.clone(), r.headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from)))
        .collect();
    let calls = counting.0.load(std::sync::atomic::Ordering::SeqCst);
    let ended: Vec<_> = seen.iter().filter(|(method, _)| method == Method::DELETE).collect();
    assert_eq!(ended.len(), 1, "{seen:?}");
    assert_eq!(ended[0].1.as_deref(), Some(format!("Bearer t{calls}").as_str()));
    assert_eq!(calls, seen.len() - ended.len(), "{seen:?}");
}
