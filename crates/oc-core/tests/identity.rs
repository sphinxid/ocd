//! Identities (2.5.1; on in every build since 2.6.4 dropped the `identities` flag):
//! `packages/core/test/identity.test.ts` and the identity cases of `model-resolver.test.ts`. Every identity provider
//! and gateway here is a mock on 127.0.0.1, and every command identity is a throwaway script the test writes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap as HttpHeaders, StatusCode};
use axum::response::{IntoResponse, Response};
use oc_ai::credentials::integration::{AttemptStatus, ConnectionInfo, OAuthConnect};
use oc_ai::credentials::store::{CreateCredential, CredentialUpdate};
use oc_ai::credentials::{CredentialValue, Integrations, Method, OAuthValue};
use oc_config::schema::{Entry, Info};
use oc_core::models::Models;
use serde_json::{json, Value};

const KEY: &str = "/loc";
const ACME: &str = "identity:acme";

fn setup() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let home = tempfile::tempdir().unwrap().keep();
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe {
            std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
            // Google's default credentials, which an identity replaces, are never read from the real home.
            std::env::set_var("CLOUDSDK_CONFIG", home.join("gcloud"));
            std::env::set_var("OPENCODE_TEST_HOME", home);
        }
    });
}

fn models() -> Arc<Models> {
    setup();
    let db = oc_storage::Database::memory().unwrap();
    Arc::new(Models::new(db.clone(), oc_core::bus::Bus::new(db), "latest", "1.2.3"))
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn now_s() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
}

fn b64(bytes: &[u8]) -> String {
    oc_ai::credentials::pkce::base64url(bytes)
}

fn jwt(claims: Value) -> String {
    format!("{}.{}.{}", b64(b"{}"), b64(claims.to_string().as_bytes()), b64(b"sig"))
}

fn claims(token: &str) -> Value {
    let part = token.split('.').nth(1).unwrap();
    serde_json::from_slice(&oc_ai::credentials::pkce::base64url_decode(part).unwrap()).unwrap()
}

// ---- the identity provider (`fixture/oidc.ts`) ------------------------------------------------------------------

/// What the fake identity provider answers, and the token requests it got.
struct Idp {
    tokens: Vec<HashMap<String, String>>,
    reject_refresh: bool,
    /// The token response's `expires_in`; `None` leaves it out.
    expires_in: Option<i64>,
    /// When the ID token expires, in seconds from now.
    id_expires_in: i64,
    /// Whether a refresh returns a new ID token.
    id_on_refresh: bool,
    /// Issues a JWT access token that expires after this many seconds instead of an opaque one.
    access_jwt: Option<i64>,
    refresh_token: bool,
    issued: u32,
}

impl Default for Idp {
    fn default() -> Self {
        Self {
            tokens: vec![],
            reject_refresh: false,
            expires_in: Some(3600),
            id_expires_in: 3600,
            id_on_refresh: true,
            access_jwt: None,
            refresh_token: true,
            issued: 0,
        }
    }
}

type Shared = Arc<Mutex<Idp>>;

fn query(uri: &axum::http::Uri) -> HashMap<String, String> {
    url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()).into_owned().collect()
}

async fn idp_handler(State((state, origin)): State<(Shared, String)>, request: Request) -> Response {
    let path = request.uri().path().to_string();
    let method = request.method().clone();
    if path == "/.well-known/openid-configuration" {
        return axum::Json(json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "jwks_uri": format!("{origin}/jwks"),
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["RS256"],
            "code_challenge_methods_supported": ["S256"],
        }))
        .into_response();
    }
    if path == "/authorize" {
        let params = query(request.uri());
        let mut redirect = url::Url::parse(params.get("redirect_uri").map(String::as_str).unwrap_or("")).unwrap();
        redirect.query_pairs_mut().append_pair("code", "code-1").append_pair("state", params.get("state").map(String::as_str).unwrap_or(""));
        return Response::builder().status(302).header("location", redirect.to_string()).body(Body::empty()).unwrap();
    }
    if path == "/token" && method == axum::http::Method::POST {
        let bytes = axum::body::to_bytes(request.into_body(), usize::MAX).await.unwrap();
        let body: HashMap<String, String> = url::form_urlencoded::parse(&bytes).into_owned().collect();
        let mut state = state.lock().unwrap();
        let refreshing = body.get("grant_type").map(String::as_str) == Some("refresh_token");
        state.tokens.push(body);
        if refreshing && state.reject_refresh {
            return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "invalid_grant", "error_description": "Session not active"})))
                .into_response();
        }
        state.issued += 1;
        let n = state.issued;
        let mut out = serde_json::Map::new();
        out.insert(
            "access_token".into(),
            json!(match state.access_jwt {
                None => format!("access-{n}"),
                Some(seconds) => jwt(json!({"n": n, "exp": now_s() + seconds})),
            }),
        );
        if !(refreshing && !state.id_on_refresh) {
            out.insert(
                "id_token".into(),
                json!(jwt(json!({"sub": "user", "email": "alice@acme.test", "n": n, "exp": now_s() + state.id_expires_in}))),
            );
        }
        if state.refresh_token {
            out.insert("refresh_token".into(), json!(format!("refresh-{n}")));
        }
        out.insert("token_type".into(), json!("Bearer"));
        if let Some(expires_in) = state.expires_in {
            out.insert("expires_in".into(), json!(expires_in));
        }
        return axum::Json(Value::Object(out)).into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

async fn identity_provider() -> (Shared, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let state: Shared = Arc::new(Mutex::new(Idp::default()));
    let router = Router::new().fallback(idp_handler).with_state((state.clone(), origin.clone()));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (state, origin)
}

// ---- config ---------------------------------------------------------------------------------------------------

fn document(info: Value) -> Entry {
    Entry::document(None, Info::from_value(&info).expect("config document"))
}

fn oidc(issuer: &str, fields: Value) -> Value {
    let mut acme = json!({"type": "oidc", "name": "Acme SSO", "issuer": issuer, "client_id": "opencode", "scope": "openid offline_access"});
    for (k, v) in fields.as_object().unwrap() {
        acme[k] = v.clone();
    }
    json!({
        "identities": {"acme": acme},
        "providers": {"acme-ai": {"name": "Acme AI", "package": "@opencode/ai/providers/openai-compatible", "identity": "acme"}},
    })
}

/// Loads config documents and runs the catalog build, whose plugins register what they offer.
async fn configure(models: &Models, entries: &[Entry]) -> oc_ai::catalog::Catalog {
    let catalog = models.catalog_at(entries, Some(KEY)).await.unwrap();
    models.identities(Some(KEY)).configure(entries);
    catalog
}

fn integrations(models: &Models) -> Arc<Integrations> {
    models.integrations_for(Some(KEY))
}

async fn wait_for(integrations: &Arc<Integrations>, integration: &str, attempt: &str) -> AttemptStatus {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let status = integrations.oauth_status(integration, attempt).unwrap();
        if !matches!(status, AttemptStatus::Pending { .. }) || tokio::time::Instant::now() > deadline {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn connect(integration: &str) -> OAuthConnect {
    OAuthConnect { integration_id: integration.into(), method_id: "identity:acme".into(), answer: None, label: None }
}

/// Signs in to the identity through `integration`, as /connect does, with a browser that follows the redirects.
async fn sign_in(models: &Models, integration: &str) -> (oc_ai::credentials::integration::Attempt, String, AttemptStatus) {
    let integrations = integrations(models);
    let attempt = integrations.connect_oauth(connect(integration)).await.unwrap();
    let page = http().get(&attempt.url).send().await.unwrap().text().await.unwrap();
    let status = wait_for(&integrations, integration, &attempt.attempt_id).await;
    (attempt, page, status)
}

fn complete(status: &AttemptStatus) -> bool {
    matches!(status, AttemptStatus::Complete { .. })
}

/// The identity's selected credential.
async fn saved(models: &Models) -> (String, OAuthValue) {
    let credential = integrations(models).store().list(ACME).await.unwrap().pop().expect("a saved sign-in");
    (credential.id, credential.value.as_oauth().expect("an OAuth credential"))
}

/// Makes the selected credential due for renewal.
async fn expire(models: &Models) {
    let (id, mut value) = saved(models).await;
    value.expires = 1;
    integrations(models).store().update(&id, CredentialUpdate { label: None, value: Some(value.into_value()) }).await.unwrap();
}

async fn connections(models: &Models, id: &str) -> Vec<Value> {
    integrations(models).get(id).await.unwrap().map(|i| i.connections.iter().map(ConnectionInfo::to_json).collect()).unwrap_or_default()
}

async fn token(models: &Models, id: &str) -> Result<String, String> {
    models.identities(Some(KEY)).token(id).await.map_err(|e| e.to_string())
}

fn method_json(methods: &[Method]) -> Vec<Value> {
    methods.iter().map(Method::to_json).collect()
}

fn sign_in_method() -> Value {
    json!({"id": "identity:acme", "type": "oauth", "label": "Sign in with Acme SSO"})
}

// ---- Identity ---------------------------------------------------------------------------------------------------

#[test]
fn decodes_oidc_and_command_identities_and_the_providers_and_mcp_servers_that_name_them() {
    let info = Info::from_value(&json!({
        "identities": {
            "acme": {"type": "oidc", "name": "Acme SSO", "issuer": "https://sso.acme.test", "client_id": "abc", "token": "id"},
            "vault": {"type": "command", "name": "Vault", "command": ["vault", "token"]},
        },
        "providers": {"acme-ai": {"identity": "acme", "headers": {"x-key": "{identity:vault}"}}},
        "mcp": {"servers": {"jira": {"type": "remote", "url": "https://mcp.acme.test", "identity": "acme"}}},
    }))
    .unwrap();
    let encoded = info.to_value();
    assert_eq!(encoded["identities"]["acme"]["token"], "id");
    assert_eq!(encoded["identities"]["acme"]["client_id"], "abc");
    assert_eq!(encoded["identities"]["vault"]["type"], "command");
    assert_eq!(encoded["identities"]["vault"]["command"], json!(["vault", "token"]));
    assert_eq!(encoded["providers"]["acme-ai"]["identity"], "acme");
    assert_eq!(encoded["providers"]["acme-ai"]["headers"], json!({"x-key": "{identity:vault}"}));
    assert_eq!(encoded["mcp"]["servers"]["jira"]["identity"], "acme");
    assert!(Info::from_value(&json!({"identities": {"acme": {"type": "saml", "name": "Acme"}}})).is_none());
    assert!(Info::from_value(&json!({"identities": {"acme": {"type": "oidc", "name": "Acme", "issuer": "https://x"}}})).is_none());
}

/// A provider with an integration of its own (its key method stands for whatever it already offers).
async fn with_gateway(models: &Models, issuer: &str) -> oc_ai::catalog::Catalog {
    let integrations = integrations(models);
    integrations.update("gateway", |r| r.name = "Gateway".into());
    integrations.register_method("gateway", Method::Key { label: Some("API key".into()), form: None });
    let gateway = json!({"providers": {"gateway": {"package": "@opencode/ai/providers/openai-compatible", "identity": "acme"}}});
    configure(models, &[document(oidc(issuer, json!({}))), document(gateway)]).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offers_the_identity_sign_in_under_each_provider_that_uses_it_and_no_entry_of_its_own() {
    let (_idp, issuer) = identity_provider().await;
    let models = models();
    let catalog = with_gateway(&models, &issuer).await;
    let integrations = integrations(&models);
    assert!(integrations.get(ACME).await.unwrap().is_none());
    assert!(!integrations.list().await.unwrap().iter().any(|i| i.id == ACME));
    // A provider without an integration of its own gets one under its name, with just that method.
    let acme_ai = integrations.get("acme-ai").await.unwrap().unwrap();
    assert_eq!(acme_ai.name, "Acme AI");
    assert_eq!(method_json(&acme_ai.methods), vec![sign_in_method()]);
    // One with its own methods offers only the identity's: its token is what the provider sends.
    let gateway = integrations.get("gateway").await.unwrap().unwrap();
    assert_eq!(method_json(&gateway.methods), vec![sign_in_method()]);
    let provider = catalog.provider("acme-ai").unwrap();
    assert_eq!(provider.experimental.as_ref().and_then(|e| e.identity.as_deref()), Some("acme"));
    assert_eq!(provider.integration_id, None);
}

// ---- a gateway that records each request and refuses it --------------------------------------------------------

#[derive(Default)]
struct Captured {
    requests: Vec<(String, HttpHeaders)>,
}

async fn gateway() -> (Arc<Mutex<Captured>>, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let captured: Arc<Mutex<Captured>> = Arc::default();
    let state = captured.clone();
    let router = Router::new().fallback(move |request: Request| {
        let state = state.clone();
        async move {
            state.lock().unwrap().requests.push((request.uri().to_string(), request.headers().clone()));
            (StatusCode::BAD_REQUEST, axum::Json(json!({"error": {"message": "captured"}}))).into_response()
        }
    });
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (captured, origin)
}

/// Resolves `provider/model` as a session would and sends one prompt, which the gateway refuses.
async fn send(models: &Models, catalog: &oc_ai::catalog::Catalog, provider: &str, model: &str) -> Result<(), String> {
    let prepared = models.prepare(Some(KEY), catalog, provider, model, None).await.map_err(|e| e.to_string())?;
    let resolved = models.resolve_prepared(catalog, provider, model, None, &prepared).await.map_err(|e| e.to_string())?;
    let request = oc_ai::LLMRequest::new(resolved.language_model.clone()).prompt("Hello");
    let _ = oc_ai::client::Client::new().generate(request, oc_ai::CancellationToken::new()).await;
    Ok(())
}

fn header(headers: &HttpHeaders, name: &str) -> Option<String> {
    headers.get(name).map(|v| v.to_str().unwrap().to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sends_the_token_only_in_the_header_that_references_the_identity_the_provider_names() {
    let (_idp, issuer) = identity_provider().await;
    let (captured, origin) = gateway().await;
    let models = models();
    let config = document(json!({
        "identities": oidc(&issuer, json!({}))["identities"],
        "providers": {"portkey": {
            "package": "@opencode/ai/providers/openai-compatible",
            "settings": {"baseURL": format!("{origin}/v1")},
            "headers": {"x-portkey-api-key": "{identity:acme}"},
            "identity": "acme",
            "models": {"chat": {"name": "Chat"}},
        }},
    }));
    configure(&models, std::slice::from_ref(&config)).await;
    let portkey = integrations(&models).get("portkey").await.unwrap().unwrap();
    assert_eq!(method_json(&portkey.methods), vec![sign_in_method()]);
    assert!(complete(&sign_in(&models, "portkey").await.2));
    let metadata = saved(&models).await.1.metadata.unwrap();
    assert_eq!((metadata["issuer"].as_str(), metadata["client_id"].as_str()), (Some(issuer.as_str()), Some("opencode")));

    let catalog = configure(&models, &[config]).await;
    send(&models, &catalog, "portkey", "chat").await.unwrap();
    let requests = captured.lock().unwrap().requests.clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(header(&requests[0].1, "x-portkey-api-key").as_deref(), Some("access-1"));
    assert_eq!(header(&requests[0].1, "authorization"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connects_every_provider_that_uses_the_identity_with_one_sign_in_and_renews_its_token() {
    let (idp, issuer) = identity_provider().await;
    let models = models();
    with_gateway(&models, &issuer).await;
    assert!(token(&models, "acme").await.unwrap_err().contains("Sign in to Acme SSO in /connect."));

    idp.lock().unwrap().expires_in = Some(10);
    let (attempt, page, status) = sign_in(&models, "gateway").await;
    assert!(complete(&status), "{status:?}");
    assert!(page.contains("Acme SSO"));
    let authorize = url::Url::parse(&attempt.url).unwrap();
    let params: HashMap<String, String> = authorize.query_pairs().into_owned().collect();
    assert_eq!(params.get("scope").map(String::as_str), Some("openid offline_access"));
    assert_eq!(params.get("code_challenge_method").map(String::as_str), Some("S256"));
    assert!(!params.contains_key("resource"));
    assert!(idp.lock().unwrap().tokens[0].get("code_verifier").is_some_and(|v| !v.is_empty()));

    // Stored once, for the identity, bound to its issuer and client; both providers list it.
    let store = integrations(&models).store().clone();
    assert!(store.list("gateway").await.unwrap().is_empty());
    assert!(store.list("acme-ai").await.unwrap().is_empty());
    let metadata = saved(&models).await.1.metadata.unwrap();
    assert_eq!((metadata["issuer"].as_str(), metadata["client_id"].as_str()), (Some(issuer.as_str()), Some("opencode")));
    for id in ["gateway", "acme-ai"] {
        let listed = connections(&models, id).await;
        assert_eq!(listed.len(), 1, "{listed:?}");
        let mut shared = listed[0].clone();
        shared.as_object_mut().unwrap().remove("id");
        assert_eq!(
            shared,
            json!({"type": "credential", "label": "alice@acme.test · Acme SSO", "method": "oauth", "experimental": {"identity": "Acme SSO"}})
        );
    }

    // Ten seconds is inside the renewal window, so the first use already renews it.
    assert_eq!(token(&models, "acme").await.unwrap(), "access-2");
    {
        let idp = idp.lock().unwrap();
        let last = idp.tokens.last().unwrap();
        assert_eq!(last.get("grant_type").map(String::as_str), Some("refresh_token"));
        assert_eq!(last.get("refresh_token").map(String::as_str), Some("refresh-1"));
    }

    idp.lock().unwrap().expires_in = Some(3600);
    assert_eq!(token(&models, "acme").await.unwrap(), "access-3");
    assert_eq!(token(&models, "acme").await.unwrap(), "access-3");
    assert_eq!(idp.lock().unwrap().tokens.len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signs_every_provider_out_when_one_of_them_removes_the_identity_sign_in() {
    let (_idp, issuer) = identity_provider().await;
    let models = models();
    with_gateway(&models, &issuer).await;
    sign_in(&models, "acme-ai").await;
    assert_eq!(token(&models, "acme").await.unwrap(), "access-1");
    let listed = connections(&models, "gateway").await;
    let id = listed[0]["id"].as_str().unwrap().to_string();
    integrations(&models).remove_connection(&id).await.unwrap();

    assert!(connections(&models, "gateway").await.is_empty());
    assert!(connections(&models, "acme-ai").await.is_empty());
    assert!(token(&models, "acme").await.unwrap_err().contains("Sign in to Acme SSO in /connect."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uses_only_a_credential_issued_by_the_identity_issuer_for_its_client() {
    let (idp, issuer) = identity_provider().await;
    let models = models();
    configure(&models, &[document(oidc(&issuer, json!({})))]).await;
    let integrations = integrations(&models);
    let foreign = |integration: &str, metadata: Value| {
        let value = CredentialValue::Oauth {
            method_id: oc_core::identity::METHOD.into(),
            access: "foreign-access".into(),
            refresh: "foreign-refresh".into(),
            expires: 1,
            metadata: metadata.as_object().cloned(),
        };
        CreateCredential::new(integration, value)
    };

    // A provider integration that happens to share the identity's name is never read.
    integrations.store().create(foreign("acme", json!({"issuer": issuer, "client_id": "opencode"}))).await.unwrap();
    let refused = token(&models, "acme").await.unwrap_err();
    assert!(refused.contains("Sign in to Acme SSO in /connect."), "{refused}");

    // Credentials another definition of "acme" left behind: another issuer, or another client.
    for metadata in [json!({"issuer": "https://elsewhere.test", "client_id": "opencode"}), json!({"issuer": issuer, "client_id": "someone-else"})] {
        let credential = integrations.store().create(foreign(ACME, metadata)).await.unwrap();
        let refused = token(&models, "acme").await.unwrap_err();
        assert!(refused.contains("The saved sign-in is for a different identity provider. Sign in to Acme SSO in /connect."), "{refused}");
        // Neither through the identity nor through the integration's generic refresh is its refresh token sent.
        let connection = ConnectionInfo::Credential {
            id: credential.id.clone(),
            label: credential.label.clone(),
            method: "oauth".into(),
            status: None,
            experimental: None,
        };
        let resolved = integrations.resolve(&connection).await;
        let message = resolved.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(message.contains("wasn't issued by"), "{message}");
    }
    assert!(idp.lock().unwrap().tokens.is_empty());

    sign_in(&models, "acme-ai").await;
    assert_eq!(token(&models, "acme").await.unwrap(), "access-1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sends_the_id_token_only_while_it_is_valid() {
    let (idp, issuer) = identity_provider().await;
    let models = models();
    configure(&models, &[document(oidc(&issuer, json!({"token": "id"})))]).await;

    sign_in(&models, "acme-ai").await;
    let first = claims(&token(&models, "acme").await.unwrap());
    assert_eq!((first["sub"].as_str(), first["n"].as_u64()), (Some("user"), Some(1)));

    // A refresh without an ID token keeps the previous one while it is still valid.
    idp.lock().unwrap().id_on_refresh = false;
    expire(&models).await;
    assert_eq!(claims(&token(&models, "acme").await.unwrap())["n"], 1);
    assert_eq!(idp.lock().unwrap().tokens.last().unwrap().get("grant_type").map(String::as_str), Some("refresh_token"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asks_to_sign_in_again_when_a_refresh_brings_no_id_token_and_the_old_one_expired() {
    let (idp, issuer) = identity_provider().await;
    let models = models();
    configure(&models, &[document(oidc(&issuer, json!({"token": "id"})))]).await;
    {
        let mut idp = idp.lock().unwrap();
        idp.id_expires_in = -10;
        idp.id_on_refresh = false;
    }
    sign_in(&models, "acme-ai").await;
    let (selected, _) = saved(&models).await;
    let refused = token(&models, "acme").await.unwrap_err();
    assert!(refused.contains("The sign-in expired. Sign in to Acme SSO in /connect."), "{refused}");
    assert_eq!(idp.lock().unwrap().tokens.last().unwrap().get("grant_type").map(String::as_str), Some("refresh_token"));
    // The connection now needs a new sign-in, and the refresh token is not tried again.
    let listed = connections(&models, "acme-ai").await;
    assert_eq!((listed[0]["id"].as_str(), listed[0]["status"].clone()), (Some(selected.as_str()), json!({"status": "needs_auth", "message": "The sign-in expired"})));
    let tokens = idp.lock().unwrap().tokens.len();
    assert!(token(&models, "acme").await.unwrap_err().contains("The sign-in expired"));
    assert_eq!(idp.lock().unwrap().tokens.len(), tokens);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keeps_one_sign_in_per_identity_and_a_refused_one_stays_until_a_new_sign_in_replaces_it() {
    let (idp, issuer) = identity_provider().await;
    let models = models();
    configure(&models, &[document(oidc(&issuer, json!({})))]).await;
    let store = integrations(&models).store().clone();

    // Signing in again replaces the sign-in rather than adding an account.
    sign_in(&models, "acme-ai").await;
    sign_in(&models, "acme-ai").await;
    assert_eq!(store.list(ACME).await.unwrap().len(), 1);
    let (selected, _) = saved(&models).await;

    expire(&models).await;
    idp.lock().unwrap().reject_refresh = true;
    let refused = token(&models, "acme").await.unwrap_err();
    assert!(refused.contains("The sign-in expired. Sign in to Acme SSO in /connect."), "{refused}");
    // Only the refused version is invalidated, in place; providers show it as needing a new sign-in.
    let (after, value) = saved(&models).await;
    assert_eq!(after, selected);
    assert_eq!((value.access.as_str(), value.refresh.as_str()), ("", ""));
    assert_eq!(value.metadata.as_ref().unwrap()["rejected"], true);
    let listed = connections(&models, "acme-ai").await;
    assert_eq!(listed[0]["id"], selected.as_str());
    assert_eq!(listed[0]["status"], json!({"status": "needs_auth", "message": "The sign-in expired"}));
    let refreshes = |idp: &Shared| idp.lock().unwrap().tokens.iter().filter(|t| t.get("grant_type").map(String::as_str) == Some("refresh_token")).count();
    let before = refreshes(&idp);
    assert!(token(&models, "acme").await.unwrap_err().contains("The sign-in expired"));
    assert_eq!(refreshes(&idp), before);

    idp.lock().unwrap().reject_refresh = false;
    sign_in(&models, "acme-ai").await;
    assert_eq!(store.list(ACME).await.unwrap().len(), 1);
    assert_eq!(token(&models, "acme").await.unwrap(), "access-3");
    assert!(connections(&models, "acme-ai").await[0].get("status").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renews_a_token_without_a_lifetime_by_its_jwt_expiry_or_hourly_with_a_refresh_token() {
    let (idp, issuer) = identity_provider().await;
    let models = models();
    configure(&models, &[document(oidc(&issuer, json!({})))]).await;
    let hour = 60 * 60 * 1000;

    {
        let mut idp = idp.lock().unwrap();
        idp.expires_in = None;
        idp.access_jwt = Some(600);
    }
    sign_in(&models, "acme-ai").await;
    let (_, value) = saved(&models).await;
    assert_eq!(value.expires, claims(&value.access)["exp"].as_u64().unwrap() * 1000);
    assert!(value.expires >= (now_s() as u64 + 590) * 1000);

    idp.lock().unwrap().access_jwt = None;
    let before = oc_ai::credentials::now_ms();
    sign_in(&models, "acme-ai").await;
    let opaque = saved(&models).await.1.expires;
    assert!(opaque >= before + hour, "{opaque}");
    assert!(opaque <= oc_ai::credentials::now_ms() + hour, "{opaque}");

    // Without a refresh token, nothing could renew it: it is sent until the gateway refuses it.
    idp.lock().unwrap().refresh_token = false;
    sign_in(&models, "acme-ai").await;
    assert_eq!(saved(&models).await.1.expires, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ignores_a_callback_with_another_sign_in_state_and_completes_on_the_real_one() {
    let (idp, issuer) = identity_provider().await;
    let models = models();
    configure(&models, &[document(oidc(&issuer, json!({})))]).await;
    let integrations = integrations(&models);
    let attempt = integrations.connect_oauth(connect("acme-ai")).await.unwrap();
    let authorize: HashMap<String, String> = url::Url::parse(&attempt.url).unwrap().query_pairs().into_owned().collect();
    let mut callback = url::Url::parse(&authorize["redirect_uri"]).unwrap();
    callback.query_pairs_mut().append_pair("state", "forged").append_pair("code", "forged-code");
    let forged = http().get(callback).send().await.unwrap();
    assert_eq!(forged.status().as_u16(), 400);
    assert!(matches!(integrations.oauth_status("acme-ai", &attempt.attempt_id).unwrap(), AttemptStatus::Pending { .. }));
    assert!(idp.lock().unwrap().tokens.is_empty());

    http().get(&attempt.url).send().await.unwrap();
    assert!(complete(&wait_for(&integrations, "acme-ai", &attempt.attempt_id).await));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refuses_a_redirect_uri_that_would_not_reach_the_sign_in_listener() {
    let (_idp, issuer) = identity_provider().await;
    let models = models();
    let integrations = integrations(&models);
    for (fields, reason) in [
        (json!({"redirect_uri": "https://sso-callback.acme.test/callback"}), "isn't an http:// URL"),
        (json!({"redirect_uri": "http://sso-callback.acme.test:8080/callback"}), "isn't on 127.0.0.1 or localhost"),
        (json!({"redirect_uri": "http://127.0.0.1/callback"}), "names no port"),
        (json!({"redirect_uri": "http://127.0.0.1:19001/callback", "callback_port": 19002}), "doesn't use callback_port 19002"),
    ] {
        configure(&models, &[document(oidc(&issuer, fields))]).await;
        let error = integrations.connect_oauth(connect("acme-ai")).await.unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
    }
}

// ---- command identities ---------------------------------------------------------------------------------------

/// A throwaway program that appends a line to `runs`, prints `output` (and `stderr` to standard error) and exits
/// with `code`: a shell script, or a batch file on Windows.
fn script(dir: &std::path::Path, name: &str, runs: &std::path::Path, output: &str, stderr: Option<&str>, code: i32) -> Vec<String> {
    #[cfg(windows)]
    {
        let path = dir.join(format!("{name}.cmd"));
        let mut text = format!("@echo off\r\necho x>>\"{}\"\r\n", runs.display());
        if let Some(stderr) = stderr {
            text.push_str(&format!("echo {stderr} 1>&2\r\n"));
        }
        text.push_str(&format!("echo {output}\r\nexit /b {code}\r\n"));
        std::fs::write(&path, text).unwrap();
        vec![path.display().to_string()]
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(format!("{name}.sh"));
        let mut text = format!("#!/bin/sh\necho x >> '{}'\n", runs.display());
        if let Some(stderr) = stderr {
            text.push_str(&format!("echo '{stderr}' >&2\n"));
        }
        text.push_str(&format!("printf '%s\\n' '{output}'\nexit {code}\n"));
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        vec![path.display().to_string()]
    }
}

fn count(runs: &std::path::Path) -> usize {
    std::fs::read_to_string(runs).map(|t| t.lines().count()).unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runs_a_command_identity_and_keeps_its_token_until_it_expires() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    let later = now_s() + 3600;
    let soon = (chrono::Utc::now() + chrono::Duration::seconds(5)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let models = models();
    let config = document(json!({"identities": {
        "bare": {"type": "command", "name": "Bare", "command": script(dir.path(), "bare", &runs, "bare-token", None, 0)},
        "json": {"type": "command", "name": "Json", "command": script(dir.path(), "json", &runs, &format!(r#"{{"token":"json-token","expires_at":{later}}}"#), None, 0)},
        "due": {"type": "command", "name": "Due", "command": script(dir.path(), "due", &runs, &format!(r#"{{"token":"due-token","expires_at":"{soon}"}}"#), None, 0)},
        "broken": {"type": "command", "name": "Broken", "command": script(dir.path(), "broken", &runs, "", Some("no session"), 3)},
    }}));
    configure(&models, &[config]).await;

    assert_eq!(token(&models, "bare").await.unwrap(), "bare-token");
    assert_eq!(token(&models, "bare").await.unwrap(), "bare-token");
    assert_eq!(token(&models, "json").await.unwrap(), "json-token");
    assert_eq!(token(&models, "json").await.unwrap(), "json-token");
    assert_eq!(count(&runs), 2);
    // A token within 30 seconds of its expiry is not reused.
    assert_eq!(token(&models, "due").await.unwrap(), "due-token");
    assert_eq!(token(&models, "due").await.unwrap(), "due-token");
    assert_eq!(count(&runs), 4);
    let broken = token(&models, "broken").await.unwrap_err();
    assert!(broken.contains("Could not get a token for Broken: the command exited with status 3"), "{broken}");
    assert!(!broken.contains("no session"));
    assert!(token(&models, "missing").await.unwrap_err().contains("Identity \"missing\" isn't defined"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replaces_identity_placeholders_in_headers_with_the_identity_current_token() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    let models = models();
    let config = document(json!({"identities": {"vault": {"type": "command", "name": "Vault", "command": script(dir.path(), "vault", &runs, "t1", None, 0)}}}));
    configure(&models, &[config]).await;
    let headers: oc_ai::catalog::HeaderMap = [
        ("x-portkey-api-key".to_string(), "{identity:vault}".to_string()),
        ("other".into(), "Bearer {identity:vault}".into()),
        ("plain".into(), "x".into()),
    ]
    .into_iter()
    .collect();
    let replaced = models.identities(Some(KEY)).headers(Some(&headers)).await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(&replaced).unwrap(),
        json!({"x-portkey-api-key": "t1", "other": "Bearer t1", "plain": "x"})
    );
    let bearer = oc_core::identity::bearer(
        Some(&[("authorization".to_string(), "Bearer old".to_string()), ("accept".into(), "json".into())].into_iter().collect()),
        "t1",
    );
    assert_eq!(serde_json::to_value(&bearer).unwrap(), json!({"accept": "json", "Authorization": "Bearer t1"}));
}

/// 2.6.4 drops the `identities` flag (#70003): identities work in every build, and an `experimental.identities` left
/// in a config is dropped like any unknown key, so turning it off changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identities_need_no_flag_and_experimental_identities_false_changes_nothing() {
    let (_idp, issuer) = identity_provider().await;
    let models = models();
    let mut info = oidc(&issuer, json!({}));
    info["experimental"] = json!({"identities": false});
    let catalog = configure(&models, &[document(info)]).await;
    let identities = models.identities(Some(KEY));
    assert!(identities.get("acme").is_some());
    let methods = integrations(&models).get("acme-ai").await.unwrap().unwrap().methods;
    assert_eq!(method_json(&methods), vec![sign_in_method()]);
    let provider = catalog.provider("acme-ai").unwrap();
    assert_eq!(provider.experimental.as_ref().and_then(|e| e.identity.as_deref()), Some("acme"));
}

// ---- model resolution (`model-resolver.test.ts`, identities) ---------------------------------------------------

const PACKAGES: [&str; 3] = ["@opencode/ai/providers/openai-compatible", "@opencode/ai/providers/anthropic", "@opencode/ai/providers/google"];

fn short(package: &str) -> &str {
    package.rsplit('/').next().unwrap()
}

/// One provider per native package, each naming `identity` (or not), with a configured key and `headers`.
fn resolver_config(origin: &str, identity: Option<&str>, headers: Value, vault: &[String]) -> Entry {
    let mut providers = serde_json::Map::new();
    for package in PACKAGES {
        let mut provider = json!({
            "package": package,
            "settings": {"apiKey": "configured-key", "baseURL": format!("{origin}/{}", short(package))},
            "headers": headers,
            "models": {"m": {"name": "M"}},
        });
        if let Some(identity) = identity {
            provider["identity"] = json!(identity);
        }
        providers.insert(format!("acme-{}", short(package)), provider);
    }
    document(json!({
        "identities": {"acme": {"type": "command", "name": "Acme SSO", "command": vault}},
        "providers": providers,
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sends_a_provider_identity_token_as_its_bearer_token_in_place_of_any_configured_key() {
    let dir = tempfile::tempdir().unwrap();
    let vault = script(dir.path(), "acme", &dir.path().join("runs"), "token-1", None, 0);
    let (captured, origin) = gateway().await;
    let models = models();
    let config = resolver_config(&origin, Some("acme"), json!({"authorization": "Bearer stale", "x-gateway-key": "header"}), &vault);
    let catalog = configure(&models, &[config]).await;
    for package in PACKAGES {
        send(&models, &catalog, &format!("acme-{}", short(package)), "m").await.unwrap();
    }
    let requests = captured.lock().unwrap().requests.clone();
    assert_eq!(requests.len(), PACKAGES.len());
    for (uri, headers) in &requests {
        assert_eq!(header(headers, "authorization").as_deref(), Some("Bearer token-1"), "{uri}");
        assert_eq!(header(headers, "x-gateway-key").as_deref(), Some("header"), "{uri}");
        assert_eq!(header(headers, "x-api-key"), None, "{uri}");
        assert_eq!(header(headers, "x-goog-api-key"), None, "{uri}");
        assert!(!uri.contains("configured-key"), "{uri}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sends_the_token_only_in_a_header_that_references_the_provider_identity() {
    let dir = tempfile::tempdir().unwrap();
    let vault = script(dir.path(), "acme", &dir.path().join("runs"), "header-token", None, 0);
    let (captured, origin) = gateway().await;
    let models = models();
    let config = resolver_config(&origin, Some("acme"), json!({"x-gateway-key": "{identity:acme}"}), &vault);
    let catalog = configure(&models, &[config]).await;
    for package in PACKAGES {
        send(&models, &catalog, &format!("acme-{}", short(package)), "m").await.unwrap();
    }
    let requests = captured.lock().unwrap().requests.clone();
    assert_eq!(requests.len(), PACKAGES.len());
    for (uri, headers) in &requests {
        assert_eq!(header(headers, "x-gateway-key").as_deref(), Some("header-token"), "{uri}");
        assert_eq!(header(headers, "authorization"), None, "{uri}");
        assert_eq!(header(headers, "x-api-key"), None, "{uri}");
        assert_eq!(header(headers, "x-goog-api-key"), None, "{uri}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fails_with_the_identity_message_and_fails_closed_for_an_identity_no_config_defines() {
    let (_idp, issuer) = identity_provider().await;
    let models = models();
    let provider = json!({"providers": {"acme-ai": {
        "package": "@opencode/ai/providers/openai-compatible",
        "settings": {"baseURL": "http://127.0.0.1:9/v1"},
        "identity": "acme",
        "models": {"m": {"name": "M"}},
    }}});
    // Not signed in.
    let catalog = configure(&models, &[document(oidc(&issuer, json!({}))), document(provider.clone())]).await;
    let error = models.prepare(Some(KEY), &catalog, "acme-ai", "m", None).await.err().unwrap();
    assert!(matches!(error, oc_core::models::ModelError::Authorization(_)));
    assert_eq!(error.to_string(), "Sign in to Acme SSO in /connect.");
    let failed: anyhow::Error = error.into();
    assert_eq!(oc_core::models::ModelError::session_error_type(&failed), "provider.auth");
    // No identity of that name.
    let catalog = configure(&models, &[document(provider)]).await;
    let error = models.prepare(Some(KEY), &catalog, "acme-ai", "m", None).await.err().unwrap();
    assert_eq!(error.to_string(), "Identity \"acme\" isn't defined. Add it to \"identities\" in your config.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn never_sends_an_identity_token_for_a_provider_that_does_not_name_the_identity() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    let vault = script(dir.path(), "acme", &runs, "token-1", None, 0);
    let (captured, origin) = gateway().await;
    let models = models();
    let config = resolver_config(&origin, None, json!({}), &vault);
    let catalog = configure(&models, &[config]).await;
    send(&models, &catalog, "acme-openai-compatible", "m").await.unwrap();
    let requests = captured.lock().unwrap().requests.clone();
    // Its own key, never the identity's token.
    assert_eq!(header(&requests[0].1, "authorization").as_deref(), Some("Bearer configured-key"));
    assert_eq!(count(&runs), 0);
}

/// #70208: Azure and Google Vertex take `apiKey: false` as "the caller's `authorization` header is the credential", so
/// a provider that names an identity sends its token there instead of an Azure key or Google's default credentials.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sends_the_identitys_token_to_azure_and_google_vertex_instead_of_their_own_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    let (captured, origin) = gateway().await;
    let models = models();
    let chat = json!({"chat": {"name": "Chat"}});
    let azure = |package: &str| json!({"identity": "corp", "package": package, "settings": {"baseURL": format!("{origin}/azure")}, "models": chat});
    let vertex = |package: &str| json!({"identity": "corp", "package": package, "settings": {"project": "p", "baseURL": format!("{origin}/vertex")}, "models": chat});
    let mut in_header = vertex("@opencode/ai/providers/google-vertex");
    in_header["headers"] = json!({"authorization": "Bearer {identity:corp}"});
    let config = document(json!({
        "identities": {"corp": {"type": "command", "name": "Corp", "command": script(dir.path(), "corp", &runs, "corp-token", None, 0)}},
        "providers": {
            "azure-openai": azure("@opencode/ai/providers/azure"),
            "azure-claude": azure("@opencode/ai/providers/azure/messages"),
            "vertex-gemini": vertex("@opencode/ai/providers/google-vertex"),
            "vertex-claude": vertex("@opencode/ai/providers/google-vertex/messages"),
            "vertex-header": in_header,
        },
    }));
    let catalog = configure(&models, &[config]).await;
    for id in ["azure-openai", "azure-claude", "vertex-gemini", "vertex-claude", "vertex-header"] {
        send(&models, &catalog, id, "chat").await.unwrap();
    }
    let requests = captured.lock().unwrap().requests.clone();
    let paths: Vec<&str> = requests.iter().map(|(path, _)| path.split('/').nth(1).unwrap_or_default()).collect();
    assert_eq!(paths, ["azure", "azure", "vertex", "vertex", "vertex"]);
    for (path, headers) in &requests {
        assert_eq!(header(headers, "authorization").as_deref(), Some("Bearer corp-token"), "{path}");
        for name in ["api-key", "x-api-key", "x-goog-api-key"] {
            assert_eq!(header(headers, name), None, "{path} {name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keeps_connections_made_with_a_providers_own_methods_while_it_offers_only_the_identitys() {
    let (_idp, issuer) = identity_provider().await;
    let models = models();
    let value = CredentialValue::Key { key: "sk".into(), metadata: None };
    let input = CreateCredential { id: None, integration_id: "gateway".into(), value, label: Some("Old key".into()), activate: Some(true) };
    integrations(&models).store().create(input).await.unwrap();
    with_gateway(&models, &issuer).await;

    let gateway = integrations(&models).get("gateway").await.unwrap().unwrap();
    assert_eq!(method_json(&gateway.methods), vec![sign_in_method()]);
    let listed = connections(&models, "gateway").await;
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0]["type"].clone(), listed[0]["label"].clone(), listed[0]["method"].clone()), (json!("credential"), json!("Old key"), json!("key")));
}

/// #69657: a gateway's discovered models go with the sign-out, so the session's model asks for the sign-in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asks_to_sign_in_to_the_identity_when_the_selected_model_went_with_the_sign_out() {
    let (_idp, issuer) = identity_provider().await;
    let models = models();
    let catalog = with_gateway(&models, &issuer).await;
    let select = |provider: &'static str, catalog: oc_ai::catalog::Catalog| {
        let models = models.clone();
        async move {
            let model = oc_schema::types::ModelRef { id: "chat".into(), provider_id: provider.into(), variant: None };
            models
                .resolve_for_session(Some(KEY), &catalog, "ses_identity", Some(&model), None, oc_core::plugin_request::Kind::Primary, "build")
                .await
                .map(|_| ())
                .unwrap_err()
                .to_string()
        }
    };
    let asked = select("acme-ai", catalog.clone()).await;
    assert!(asked.contains("Sign in to Acme SSO in /connect."), "{asked}");
    let other = select("openai", catalog.clone()).await;
    assert!(other.contains("Model unavailable: openai/chat"), "{other}");
    assert!(complete(&sign_in(&models, "acme-ai").await.2));
    let signed = select("acme-ai", catalog).await;
    assert!(signed.contains("Model unavailable: acme-ai/chat"), "{signed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renews_an_id_token_that_expires_before_its_credential() {
    let (idp, issuer) = identity_provider().await;
    let models = models();
    configure(&models, &[document(oidc(&issuer, json!({"token": "id"})))]).await;

    // Saved while the identity sent the access token, the credential outlives its ID token.
    idp.lock().unwrap().id_expires_in = -10;
    sign_in(&models, "acme-ai").await;
    let (id, mut value) = saved(&models).await;
    value.expires = oc_ai::credentials::now_ms() + 3_600_000;
    integrations(&models).store().update(&id, CredentialUpdate { label: None, value: Some(value.into_value()) }).await.unwrap();

    idp.lock().unwrap().id_expires_in = 3600;
    assert_eq!(claims(&token(&models, "acme").await.unwrap())["n"], 2);
    assert_eq!(idp.lock().unwrap().tokens.last().unwrap().get("grant_type").map(String::as_str), Some("refresh_token"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shows_a_sign_in_without_an_id_token_as_needing_a_new_one() {
    let (_idp, issuer) = identity_provider().await;
    let models = models();
    configure(&models, &[document(oidc(&issuer, json!({"token": "id"})))]).await;

    // As an earlier release saved a refresh that brought no ID token.
    sign_in(&models, "acme-ai").await;
    let (id, mut value) = saved(&models).await;
    if let Some(metadata) = value.metadata.as_mut() {
        metadata.remove("idToken");
    }
    integrations(&models).store().update(&id, CredentialUpdate { label: None, value: Some(value.into_value()) }).await.unwrap();

    let listed = connections(&models, "acme-ai").await;
    assert_eq!((listed[0]["id"].as_str(), listed[0]["status"].clone()), (Some(id.as_str()), json!({"status": "needs_auth", "message": "The identity provider returned no ID token"})));
}

/// A command that prints `output` as is, with no trailing newline.
#[cfg(not(windows))]
fn printing(dir: &std::path::Path, name: &str, body: &str) -> Vec<String> {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(format!("{name}.sh"));
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    vec![path.display().to_string()]
}

#[cfg(not(windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refuses_a_commands_token_that_is_cut_off_already_expired_or_has_an_expiry_it_cant_read() {
    let dir = tempfile::tempdir().unwrap();
    let json_of = |name: &str, expires_at: Value| {
        let text = json!({"token": "t", "expires_at": expires_at}).to_string();
        printing(dir.path(), name, &format!("printf '%s' '{text}'"))
    };
    let models = models();
    configure(
        &models,
        &[document(json!({"identities": {
            "huge": {"type": "command", "name": "Huge", "command": printing(dir.path(), "huge", "head -c 1048577 /dev/zero | tr '\\0' x")},
            "expired": {"type": "command", "name": "Expired", "command": json_of("expired", json!(now_s() - 60))},
            "expiredISO": {"type": "command", "name": "ExpiredISO", "command": json_of("expired-iso", json!("2020-01-01T00:00:00Z"))},
            "unreadable": {"type": "command", "name": "Unreadable", "command": json_of("unreadable", json!("soon"))},
            "wrongType": {"type": "command", "name": "WrongType", "command": json_of("wrong-type", json!(true))},
        }}))],
    )
    .await;

    let huge = token(&models, "huge").await.unwrap_err();
    assert!(huge.contains("Could not get a token for Huge: the command printed more than 1 MiB"), "{huge}");
    for id in ["expired", "expiredISO"] {
        let error = token(&models, id).await.unwrap_err();
        assert!(error.contains("the command printed a token that has already expired"), "{id}: {error}");
    }
    for id in ["unreadable", "wrongType"] {
        let error = token(&models, id).await.unwrap_err();
        assert!(error.contains("the command printed an expires_at that is neither ISO 8601 nor Unix seconds"), "{id}: {error}");
    }
}

// ---- identity_status (2.6.4, #71027, off in a release) ----------------------------------------------------------

fn with_status(mut info: Value, enabled: bool) -> Value {
    info["experimental"] = json!({"identity_status": enabled});
    info
}

async fn required_status(models: &Models, id: &str) -> Option<Value> {
    let integration = integrations(models).get(id).await.unwrap().unwrap();
    integration.experimental.map(|e| serde_json::to_value(e).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asks_each_provider_that_uses_the_identity_for_a_sign_in_while_nobody_is_signed_in_to_it() {
    let (_idp, issuer) = identity_provider().await;
    let models = models();
    configure(&models, &[document(with_status(oidc(&issuer, json!({})), true))]).await;
    let required = json!({"status": {"status": "needs_auth", "message": "Sign in with Acme SSO"}});

    assert_eq!(required_status(&models, "acme-ai").await, Some(required.clone()));
    let listed = integrations(&models).list().await.unwrap();
    let acme_ai = listed.iter().find(|i| i.id == "acme-ai").unwrap();
    assert_eq!(serde_json::to_value(acme_ai).unwrap()["experimental"], required);
    let (_, _, status) = sign_in(&models, "acme-ai").await;
    assert!(complete(&status), "{status:?}");
    assert_eq!(required_status(&models, "acme-ai").await, None);

    let listed = connections(&models, "acme-ai").await;
    let id = listed[0]["id"].as_str().unwrap().to_string();
    integrations(&models).remove_connection(&id).await.unwrap();
    assert_eq!(required_status(&models, "acme-ai").await, Some(required));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asks_for_no_sign_in_while_its_flag_is_off() {
    let (_idp, issuer) = identity_provider().await;
    for config in [with_status(oidc(&issuer, json!({})), false), oidc(&issuer, json!({}))] {
        let models = models();
        configure(&models, &[document(config)]).await;
        assert_eq!(required_status(&models, "acme-ai").await, None);
        let listed = integrations(&models).list().await.unwrap();
        assert!(serde_json::to_value(listed.iter().find(|i| i.id == "acme-ai").unwrap()).unwrap().get("experimental").is_none());
    }
    // Config can turn it on later, and the next build reports it.
    let models = models();
    configure(&models, &[document(oidc(&issuer, json!({})))]).await;
    assert_eq!(required_status(&models, "acme-ai").await, None);
    configure(&models, &[document(with_status(oidc(&issuer, json!({})), true))]).await;
    assert!(required_status(&models, "acme-ai").await.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asks_for_no_sign_in_for_a_command_identity_which_needs_none() {
    let models = models();
    let integrations = integrations(&models);
    integrations.update("gateway", |r| r.name = "Gateway".into());
    integrations.register_method("gateway", Method::Key { label: Some("API key".into()), form: None });
    configure(
        &models,
        &[document(json!({
            "experimental": {"identity_status": true},
            "identities": {"acme": {"type": "command", "name": "Acme SSO", "command": ["acme-token"]}},
            "providers": {"gateway": {"package": "@opencode/ai/providers/openai-compatible", "identity": "acme"}},
        }))],
    )
    .await;

    // The command's token is what the provider sends, so a key entered in /connect would go unused.
    let gateway = integrations.get("gateway").await.unwrap().unwrap();
    assert!(gateway.methods.is_empty());
    assert_eq!(gateway.experimental, None);
}
