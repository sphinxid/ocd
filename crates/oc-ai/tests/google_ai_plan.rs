//! The Google AI plan sign-in (`packages/core/test/plugin/provider-google-ai-plan.test.ts`): Google's token and revoke
//! endpoints are a mock on 127.0.0.1, and every DPoP key is a throwaway one made by the test or the flow.

use oc_ai::credentials::callback::{self, Request, Response, sync_handler};
use oc_ai::credentials::dpop;
use oc_ai::credentials::flows::google_ai_plan::{
    self, CLIENT_ID, GoogleAiPlan, INTEGRATION_ID, LABEL, METHOD_ID, NAME, QUOTA_SCOPE, RECONSENT_KEY,
};
use oc_ai::credentials::http::FlowContext;
use oc_ai::credentials::integration::{AttemptStatus, OAuthConnect, OAuthMethod};
use oc_ai::credentials::kv::{KvStore, MemoryKv};
use oc_ai::credentials::pkce;
use oc_ai::credentials::{CreateCredential, CredentialStore, CredentialValue, Integrations, MemoryCredentialStore, OAuthValue};
use oc_ai::route::transport::WireResponse;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::sync::Arc;
use tokio_util::sync::{CancellationToken, DropGuard};

/// Google's token and revoke endpoints: answers queued replies in order and records every request.
struct Google {
    base: String,
    requests: Arc<Mutex<Vec<Request>>>,
    replies: Arc<Mutex<VecDeque<Response>>>,
    _guard: DropGuard,
}

impl Google {
    async fn start() -> Self {
        let requests = Arc::new(Mutex::new(Vec::<Request>::new()));
        let replies = Arc::new(Mutex::new(VecDeque::<Response>::new()));
        let (recorded, queued) = (requests.clone(), replies.clone());
        let handler = sync_handler(move |request| {
            recorded.lock().push(request.clone());
            queued.lock().pop_front().unwrap_or_else(|| Response::new(500, format!("Unexpected request: {}", request.path)))
        });
        let bound = callback::bind("127.0.0.1", 0).await.unwrap();
        let base = format!("http://127.0.0.1:{}", bound.port);
        let scope = CancellationToken::new();
        bound.serve(handler, scope.clone());
        Google { base, requests, replies, _guard: scope.drop_guard() }
    }

    fn reply(&self, responses: impl IntoIterator<Item = Response>) {
        self.replies.lock().extend(responses);
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().clone()
    }

    fn flow(&self, storage: Arc<dyn KvStore>) -> GoogleAiPlan {
        let ctx = FlowContext::with_client(reqwest::Client::builder().no_proxy().build().unwrap(), "opencode/test/1.0.0/cli");
        let mut flow = GoogleAiPlan::new(ctx, storage);
        flow.token_url = format!("{}/token", self.base);
        flow.revoke_url = format!("{}/revoke", self.base);
        flow
    }
}

fn json_reply(status: u16, value: Value) -> Response {
    Response::json(status, value.to_string())
}

fn id_token(claims: Value) -> String {
    format!("header.{}.signature", pkce::base64url(claims.to_string().as_bytes()))
}

fn form(request: &Request) -> Map<String, Value> {
    url::form_urlencoded::parse(&request.body).map(|(k, v)| (k.into_owned(), Value::String(v.into_owned()))).collect()
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

/// Checks a DPoP proof's signature against the public key in its own header and returns the key and the claims.
fn verify(request: &Request) -> (Value, Value) {
    let (jwk, claims) = dpop::verify(header(request, "dpop").expect("a DPoP proof")).unwrap();
    let mut members: Vec<&String> = jwk.as_object().unwrap().keys().collect();
    members.sort();
    assert_eq!(members, ["crv", "kty", "x", "y"]);
    (jwk, claims)
}

fn param(url: &str, key: &str) -> Option<String> {
    url::Url::parse(url).unwrap().query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
}

fn service(flow: GoogleAiPlan) -> (Arc<MemoryCredentialStore>, Arc<Integrations>) {
    let store = Arc::new(MemoryCredentialStore::default());
    let integrations = Integrations::new(store.clone());
    integrations.register_oauth(Arc::new(flow));
    (store, integrations)
}

async fn connect(integrations: &Arc<Integrations>) -> (String, String) {
    let attempt = integrations
        .connect_oauth(OAuthConnect {
            integration_id: INTEGRATION_ID.into(),
            method_id: METHOD_ID.into(),
            label: Some("Google".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    (attempt.attempt_id, attempt.url)
}

/// The browser's redirect back to the loopback listener.
async fn callback(url: &str, query: &[(&str, &str)]) -> (u16, String) {
    let redirect = param(url, "redirect_uri").unwrap();
    let target = format!("{redirect}?{}", pkce::form_encode(query));
    let response = reqwest::Client::builder().no_proxy().build().unwrap().get(target).send().await.unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

async fn settled(integrations: &Integrations, attempt: &str) -> AttemptStatus {
    for _ in 0..400 {
        let status = integrations.oauth_status(INTEGRATION_ID, attempt).unwrap();
        if !matches!(status, AttemptStatus::Pending { .. }) {
            return status;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the attempt never settled")
}

fn now_s() -> u64 {
    oc_ai::credentials::now_ms() / 1000
}

#[test]
fn registers_sign_in_with_google_ai_ultra() {
    let flow = GoogleAiPlan::new(FlowContext::new("ua"), Arc::new(MemoryKv::default()));
    assert_eq!(flow.integration_id(), "google-ai-plan");
    assert_eq!(serde_json::to_value(flow.info().method()).unwrap(), json!({"id": "google", "type": "oauth", "label": LABEL}));
    assert_eq!(LABEL, "Sign in with Google (AI Ultra)");
    assert_eq!(NAME, "Google AI Ultra plan");
}

#[tokio::test]
async fn signs_in_with_a_dpop_bound_code_exchange_and_an_immediate_refresh_that_retries_once_with_googles_nonce() {
    let google = Google::start().await;
    let (store, integrations) = service(google.flow(Arc::new(MemoryKv::default())));
    let (attempt, url) = connect(&integrations).await;
    assert_eq!(url.split('?').next(), Some("https://accounts.google.com/o/oauth2/v2/auth"));
    assert_eq!(param(&url, "scope").as_deref(), Some(format!("openid email profile {QUOTA_SCOPE}").as_str()));
    assert_eq!(param(&url, "code_challenge_method").as_deref(), Some("S256"));
    assert_eq!(param(&url, "access_type").as_deref(), Some("offline"));
    assert_eq!(param(&url, "client_id").as_deref(), Some(CLIENT_ID));
    assert!(param(&url, "prompt").is_none());
    let redirect = url::Url::parse(&param(&url, "redirect_uri").unwrap()).unwrap();
    assert_eq!(redirect.host_str(), Some("127.0.0.1"));
    assert_eq!(redirect.path(), "/oauth2callback");
    let keys: Vec<String> = url::Url::parse(&url).unwrap().query_pairs().map(|(k, _)| k.into_owned()).collect();
    assert_eq!(
        keys,
        ["client_id", "redirect_uri", "response_type", "scope", "access_type", "code_challenge", "code_challenge_method", "state", "nonce"]
    );

    google.reply([
        json_reply(
            200,
            json!({
                "access_token": "first-access",
                "refresh_token": "refresh-token",
                "expires_in": 3599,
                "scope": format!("openid {QUOTA_SCOPE}"),
                "id_token": id_token(json!({
                    "iss": "https://accounts.google.com",
                    "aud": CLIENT_ID,
                    "exp": now_s() + 3600,
                    "sub": "1234",
                    "email": "dev@example.com",
                    "nonce": param(&url, "nonce"),
                })),
            }),
        ),
        json_reply(400, json!({"error": "use_dpop_nonce"})).header("DPoP-Nonce", "nonce-1"),
        json_reply(200, json!({"access_token": "refreshed-access", "expires_in": 3599, "scope": QUOTA_SCOPE})).header("DPoP-Nonce", "nonce-2"),
    ]);
    let state = param(&url, "state").unwrap();
    let (status, page) = callback(&url, &[("state", &state), ("code", "auth-code")]).await;
    assert_eq!(status, 200);
    assert!(page.contains("Google AI Ultra plan"));
    assert!(matches!(settled(&integrations, &attempt).await, AttemptStatus::Complete { .. }));

    let requests = google.requests();
    let [exchange, first, retry] = requests.as_slice() else { panic!("{requests:?}") };
    assert_eq!(exchange.path, "/token");
    let sent = form(exchange);
    assert_eq!(
        sent.keys().collect::<Vec<_>>(),
        ["grant_type", "code", "code_verifier", "redirect_uri", "client_id", "client_secret"]
    );
    assert_eq!(sent["grant_type"], "authorization_code");
    assert_eq!(sent["code"], "auth-code");
    assert_eq!(sent["client_id"], CLIENT_ID);
    assert_eq!(sent["redirect_uri"], json!(redirect.as_str()));
    let (exchanged_key, exchanged) = verify(exchange);
    assert_eq!(exchanged["htm"], "POST");
    assert_eq!(exchanged["htu"], json!(format!("{}/token", google.base)));
    // The code exchange's jti is the code's hash.
    use sha2::Digest;
    assert_eq!(exchanged["jti"], json!(pkce::base64url(&sha2::Sha256::digest(b"auth-code"))));
    assert!(exchanged.get("nonce").is_none());
    let (refresh_key, refreshed) = verify(first);
    let (retry_key, retried) = verify(retry);
    assert_eq!(form(first)["grant_type"], "refresh_token");
    assert_eq!(form(first)["refresh_token"], "refresh-token");
    // One device key signs every proof.
    assert_eq!(refresh_key, exchanged_key);
    assert_eq!(retry_key, exchanged_key);
    assert!(refreshed.get("nonce").is_none());
    assert_eq!(retried["nonce"], "nonce-1");
    assert_ne!(retried["jti"], refreshed["jti"]);
    assert_eq!(pkce::base64url_decode(retried["jti"].as_str().unwrap()).unwrap().len(), 24);

    let saved = store.list(INTEGRATION_ID).await.unwrap();
    let [saved] = saved.as_slice() else { panic!("{saved:?}") };
    assert_eq!(saved.label, "Google");
    let oauth = saved.value.as_oauth().unwrap();
    assert_eq!(oauth.method_id, "google");
    assert_eq!(oauth.access, "refreshed-access");
    assert_eq!(oauth.refresh, "refresh-token");
    let metadata = oauth.metadata.clone().unwrap();
    assert_eq!(metadata.keys().collect::<Vec<_>>(), ["email", "sub", "dpopKey", "dpopNonce"]);
    assert_eq!(metadata["email"], "dev@example.com");
    assert_eq!(metadata["sub"], "1234");
    assert_eq!(metadata["dpopNonce"], "nonce-2");
    let key = dpop::Key::decode(&metadata["dpopKey"]).unwrap();
    assert_eq!(key.public(), exchanged_key);
    assert_eq!(metadata["dpopKey"].as_object().unwrap().keys().collect::<Vec<_>>(), ["kty", "crv", "x", "y", "d"]);
}

#[tokio::test]
async fn labels_a_sign_in_with_its_email() {
    let flow = GoogleAiPlan::new(FlowContext::new("ua"), Arc::new(MemoryKv::default()));
    let mut value = oauth("a", "r", Some(json!({"email": "dev@example.com", "sub": "1", "dpopKey": dpop::key().to_json()})));
    assert_eq!(flow.label(&value).as_deref(), Some("dev@example.com"));
    value.metadata = None;
    assert_eq!(flow.label(&value), None);
}

fn oauth(access: &str, refresh: &str, metadata: Option<Value>) -> OAuthValue {
    OAuthValue {
        method_id: METHOD_ID.into(),
        access: access.into(),
        refresh: refresh.into(),
        expires: 1,
        metadata: metadata.and_then(|m| m.as_object().cloned()),
    }
}

#[tokio::test]
async fn revokes_the_refresh_token_at_google_on_removal_and_removes_it_locally_when_that_fails() {
    let google = Google::start().await;
    let (store, integrations) = service(google.flow(Arc::new(MemoryKv::default())));
    let revoked = store.create(CreateCredential::new(INTEGRATION_ID, oauth("access", "refresh-1", None).into_value())).await.unwrap();
    let failed = store.create(CreateCredential::new(INTEGRATION_ID, oauth("access", "refresh-2", None).into_value())).await.unwrap();
    google.reply([Response::new(200, ""), Response::new(503, "")]);
    integrations.remove_connection(&revoked.id).await.unwrap();
    integrations.remove_connection(&failed.id).await.unwrap();
    let sent: Vec<Value> = google
        .requests()
        .iter()
        .map(|r| json!({"path": r.path, "dpop": header(r, "dpop"), "form": form(r)}))
        .collect();
    assert_eq!(
        sent,
        [
            json!({"path": "/revoke", "dpop": null, "form": {"token": "refresh-1"}}),
            json!({"path": "/revoke", "dpop": null, "form": {"token": "refresh-2"}}),
        ]
    );
    assert!(store.list(INTEGRATION_ID).await.unwrap().is_empty());
}

#[tokio::test]
async fn rejects_a_sign_in_that_didnt_grant_the_plan_scope() {
    let google = Google::start().await;
    let (store, integrations) = service(google.flow(Arc::new(MemoryKv::default())));
    let (attempt, url) = connect(&integrations).await;
    google.reply([json_reply(
        200,
        json!({"access_token": "a", "refresh_token": "r", "expires_in": 3599, "scope": "openid", "id_token": id_token(json!({}))}),
    )]);
    let state = param(&url, "state").unwrap();
    let (status, page) = callback(&url, &[("state", &state), ("code", "auth-code")]).await;
    assert_eq!(status, 400);
    assert!(page.contains("Google didn&#39;t grant access to your plan.") || page.contains("Google didn't grant access to your plan."));
    assert_eq!(
        settled(&integrations, &attempt).await,
        AttemptStatus::Failed {
            message: "Google didn't grant access to your plan. Sign in again and approve access.".into(),
            time: match integrations.oauth_status(INTEGRATION_ID, &attempt).unwrap() {
                AttemptStatus::Failed { time, .. } => time,
                other => panic!("{other:?}"),
            },
        }
    );
    assert!(store.list(INTEGRATION_ID).await.unwrap().is_empty());
}

#[tokio::test]
async fn rejects_an_unexpected_identity() {
    for claims in [
        json!({"iss": "https://evil.example", "aud": CLIENT_ID, "exp": now_s() + 3600, "sub": "1"}),
        json!({"iss": "accounts.google.com", "aud": "another-client", "exp": now_s() + 3600, "sub": "1"}),
        json!({"iss": "accounts.google.com", "aud": CLIENT_ID, "exp": now_s() - 120, "sub": "1"}),
        json!({"iss": "accounts.google.com", "aud": CLIENT_ID, "exp": now_s() + 3600}),
    ] {
        let google = Google::start().await;
        let (_, integrations) = service(google.flow(Arc::new(MemoryKv::default())));
        let (attempt, url) = connect(&integrations).await;
        let mut claims = claims;
        claims["nonce"] = json!(param(&url, "nonce"));
        google.reply([json_reply(
            200,
            json!({"access_token": "a", "refresh_token": "r", "expires_in": 3599, "scope": QUOTA_SCOPE, "id_token": id_token(claims)}),
        )]);
        let state = param(&url, "state").unwrap();
        assert_eq!(callback(&url, &[("state", &state), ("code", "c")]).await.0, 400);
        let AttemptStatus::Failed { message, .. } = settled(&integrations, &attempt).await else { panic!() };
        assert_eq!(message, "Google returned an unexpected identity. Sign in again.");
        assert_eq!(google.requests().len(), 1);
    }
}

#[tokio::test]
async fn ignores_a_stray_callback_and_ends_a_pasted_cancellation_with_a_neutral_message() {
    let google = Google::start().await;
    let (_, integrations) = service(google.flow(Arc::new(MemoryKv::default())));
    let (attempt, url) = connect(&integrations).await;
    let (status, body) = callback(&url, &[("state", "stale-tab"), ("code", "x")]).await;
    assert_eq!((status, body.as_str()), (400, "Invalid OAuth state"));
    assert!(matches!(integrations.oauth_status(INTEGRATION_ID, &attempt).unwrap(), AttemptStatus::Pending { .. }));

    let redirect = param(&url, "redirect_uri").unwrap();
    let state = param(&url, "state").unwrap();
    // A paste from another sign-in is refused and the attempt keeps waiting.
    let other = integrations.complete_oauth(INTEGRATION_ID, &attempt, Some(format!("{redirect}?state=nope&code=x"))).await;
    assert!(other.is_err());
    assert!(matches!(integrations.oauth_status(INTEGRATION_ID, &attempt).unwrap(), AttemptStatus::Pending { .. }));
    let _ = integrations
        .complete_oauth(INTEGRATION_ID, &attempt, Some(format!("{redirect}?state={state}&error=access_denied")))
        .await;
    let AttemptStatus::Failed { message, .. } = settled(&integrations, &attempt).await else { panic!() };
    assert_eq!(message, "Google sign-in was cancelled.");
    assert!(google.requests().is_empty());
}

#[tokio::test]
async fn answers_a_denied_callback_with_the_matching_page() {
    for (error, message, page, other) in [
        ("access_denied", "Google sign-in was cancelled.", "Authorization cancelled", "Authorization failed"),
        ("server_error", "Google sign-in didn't finish. Try again.", "Authorization failed", "Authorization cancelled"),
    ] {
        let google = Google::start().await;
        let (_, integrations) = service(google.flow(Arc::new(MemoryKv::default())));
        let (attempt, url) = connect(&integrations).await;
        let state = param(&url, "state").unwrap();
        let (status, html) = callback(&url, &[("state", &state), ("error", error)]).await;
        assert_eq!(status, 400);
        assert!(html.contains(page), "{html}");
        assert!(!html.contains(other));
        let AttemptStatus::Failed { message: got, .. } = settled(&integrations, &attempt).await else { panic!() };
        assert_eq!(got, message);
        assert!(google.requests().is_empty());
    }
}

#[tokio::test]
async fn asks_for_consent_again_after_google_returns_no_refresh_token() {
    let google = Google::start().await;
    let storage: Arc<dyn KvStore> = Arc::new(MemoryKv::default());
    let (_, integrations) = service(google.flow(storage.clone()));
    let (attempt, url) = connect(&integrations).await;
    assert!(param(&url, "prompt").is_none());
    google.reply([json_reply(200, json!({"access_token": "a", "expires_in": 3599, "scope": QUOTA_SCOPE, "id_token": id_token(json!({}))}))]);
    let state = param(&url, "state").unwrap();
    assert_eq!(callback(&url, &[("state", &state), ("code", "auth-code")]).await.0, 400);
    let AttemptStatus::Failed { message, .. } = settled(&integrations, &attempt).await else { panic!() };
    assert_eq!(message, "Google didn't return a refresh token. Sign in again to approve access.");
    assert_eq!(storage.get(RECONSENT_KEY).await.unwrap(), Some(json!(true)));
    let (_, second) = connect(&integrations).await;
    assert_eq!(param(&second, "prompt").as_deref(), Some("consent"));
}

/// A signed-in credential that is due for a refresh, and its resolution.
async fn signed_in(google: &Google, clock: Option<u64>) -> (Arc<MemoryCredentialStore>, Arc<Integrations>, String) {
    let mut flow = google.flow(Arc::new(MemoryKv::default()));
    if let Some(now) = clock {
        flow.clock = Arc::new(move || now);
    }
    let (store, integrations) = service(flow);
    let metadata = json!({"sub": "1234", "dpopKey": dpop::key().to_json(), "dpopNonce": "nonce-0"});
    let created = store.create(CreateCredential::new(INTEGRATION_ID, oauth("access", "refresh", Some(metadata)).into_value())).await.unwrap();
    (store, integrations, created.id)
}

async fn resolve(integrations: &Integrations) -> Result<Option<CredentialValue>, String> {
    let connection = integrations.active(INTEGRATION_ID).await.unwrap().unwrap();
    integrations.resolve(&connection).await.map_err(|e| e.to_string())
}

const GOOGLE_DATE: &str = "Tue, 01 Dec 2026 12:00:00 GMT";
const GOOGLE_TIME: i64 = 1_796_126_400;

fn clock_rejected() -> Response {
    json_reply(400, json!({"error": "invalid_dpop_proof"})).header("Date", GOOGLE_DATE)
}

fn refreshed() -> Response {
    json_reply(200, json!({"access_token": "refreshed-access", "expires_in": 3599, "scope": QUOTA_SCOPE}))
}

fn proofs(google: &Google) -> Vec<Value> {
    google.requests().iter().map(|r| verify(r).1).collect()
}

#[tokio::test]
async fn retries_a_refresh_rejected_for_clock_skew_once_with_googles_time() {
    let google = Google::start().await;
    let (_, integrations, _) = signed_in(&google, Some(0)).await;
    google.reply([clock_rejected(), refreshed()]);
    let value = resolve(&integrations).await.unwrap().unwrap();
    assert_eq!(value.as_oauth().unwrap().access, "refreshed-access");
    let proofs = proofs(&google);
    let [first, retry] = proofs.as_slice() else { panic!("{proofs:?}") };
    assert_eq!(first["iat"], 0);
    assert_eq!(retry["iat"], GOOGLE_TIME);
    assert_eq!(retry["nonce"], "nonce-0");
    assert_ne!(retry["jti"], first["jti"]);

    // A second rejection ends the refresh.
    let google = Google::start().await;
    let (_, integrations, _) = signed_in(&google, Some(0)).await;
    google.reply([clock_rejected(), clock_rejected()]);
    let error = resolve(&integrations).await.unwrap_err();
    assert!(error.contains("Google sign-in failed: invalid_dpop_proof"), "{error}");
    assert_eq!(google.requests().len(), 2);
}

#[tokio::test]
async fn asks_to_sign_in_again_from_connect_when_google_ends_the_sign_in() {
    for code in ["invalid_grant", "unauthorized_client"] {
        let google = Google::start().await;
        let (_, integrations, _) = signed_in(&google, None).await;
        google.reply([json_reply(400, json!({"error": code}))]);
        let error = resolve(&integrations).await.unwrap_err();
        assert!(error.contains("Your Google AI Ultra plan sign-in expired. Run /connect to sign in with Google again."), "{error}");
    }
}

#[tokio::test]
async fn retries_a_refresh_for_a_new_nonce_and_for_clock_skew_in_one_refresh() {
    let google = Google::start().await;
    let (store, integrations, id) = signed_in(&google, None).await;
    google.reply([
        json_reply(400, json!({"error": "use_dpop_nonce"})).header("DPoP-Nonce", "nonce-1"),
        clock_rejected(),
        refreshed(),
    ]);
    let value = resolve(&integrations).await.unwrap().unwrap();
    assert_eq!(value.as_oauth().unwrap().access, "refreshed-access");
    let proofs = proofs(&google);
    assert_eq!(proofs.len(), 3);
    assert_eq!(proofs[0]["nonce"], "nonce-0");
    assert_eq!(proofs[2]["iat"], GOOGLE_TIME);
    assert_eq!(proofs[2]["nonce"], "nonce-1");
    let saved = store.get(&id).await.unwrap().unwrap().value.as_oauth().unwrap();
    assert_eq!(saved.meta_str("dpopNonce"), Some("nonce-1"));
    // The refresh token stays when Google sends none.
    assert_eq!(saved.refresh, "refresh");
}

#[tokio::test]
async fn a_sign_in_without_its_device_key_asks_to_sign_in_again() {
    let google = Google::start().await;
    let (store, integrations) = service(google.flow(Arc::new(MemoryKv::default())));
    store.create(CreateCredential::new(INTEGRATION_ID, oauth("access", "refresh", None).into_value())).await.unwrap();
    let error = resolve(&integrations).await.unwrap_err();
    assert!(error.contains("Sign in again to keep using your Google AI Ultra plan."), "{error}");
    assert!(google.requests().is_empty());
}

#[tokio::test]
async fn refreshes_a_rejected_token_once() {
    let google = Google::start().await;
    let (store, integrations, id) = signed_in(&google, None).await;
    // Not due for a refresh, but Google rejected its token.
    let mut current = store.get(&id).await.unwrap().unwrap().value.as_oauth().unwrap();
    current.expires = oc_ai::credentials::now_ms() + 3_600_000;
    store.update(&id, oc_ai::credentials::CredentialUpdate { label: None, value: Some(current.into_value()) }).await.unwrap();
    google.reply([refreshed()]);
    let rejected = "access".to_string();
    let stale: oc_ai::credentials::integration::Stale = Arc::new(move |value, _| value.access == rejected);
    let value = integrations.refresh_credential(&id, stale.clone()).await.unwrap().unwrap();
    assert_eq!(value.as_oauth().unwrap().access, "refreshed-access");
    // The same rejection again finds the token already refreshed.
    let value = integrations.refresh_credential(&id, stale).await.unwrap().unwrap();
    assert_eq!(value.as_oauth().unwrap().access, "refreshed-access");
    assert_eq!(google.requests().len(), 1);
}

// ---------------------------------------------------------------------------------------------
// Session hooks
// ---------------------------------------------------------------------------------------------

struct Rewritten {
    status: u16,
    retry_after: Option<String>,
    body: String,
}

fn respond(status: u16, body: Value, headers: &[(&str, &str)]) -> Rewritten {
    let response = WireResponse {
        status,
        status_text: String::new(),
        headers: headers.iter().map(|(k, v)| (k.to_ascii_lowercase(), v.to_string())).collect(),
        body: Some(body.to_string()),
    };
    let out = google_ai_plan::rewrite_response(&response).unwrap_or(response);
    Rewritten { status: out.status, retry_after: out.headers.get("retry-after").cloned(), body: out.body.unwrap_or_default() }
}

#[test]
fn rewrites_plan_errors_and_allowances_into_googles_copy_and_keeps_per_minute_limits_retryable() {
    let plan = respond(
        403,
        json!({"error": {"message": "Using your Google AI plan requires an active subscription: https://one.google.com/ai"}}),
        &[],
    );
    assert_eq!(plan.status, 402);
    assert!(plan.body.contains("Upgrade to Google AI Ultra at https://ai.dev/ultra"));
    assert_eq!(
        serde_json::from_str::<Value>(&plan.body).unwrap(),
        json!({"error": {"message": "Your Google account doesn't have an eligible Google AI Ultra plan. Upgrade to Google AI Ultra at https://ai.dev/ultra or use a Gemini API key."}})
    );

    // The monthly allowance is shared by every model: no retry, no model switch, no upgrade link.
    let monthly = respond(
        429,
        json!({"error": {"code": "too_many_requests", "message": "You've reached your monthly Google AI Ultra allowance in third-party apps. Switch to a Gemini API key (https://aistudio.google.com/apikey) or wait for it to reset."}}),
        &[("Retry-After", "277200")],
    );
    assert_eq!(monthly.status, 402);
    assert!(monthly.body.contains("monthly Google AI Ultra allowance"));
    assert!(monthly.body.contains("It resets in 3d 5h."));
    assert!(monthly.body.contains("Gemini API key"));
    assert!(monthly.body.contains("Learn more: https://ai.dev/connect"));
    assert!(!monthly.body.contains("antigravity"));
    assert!(!monthly.body.contains("Switch to another Gemini model"));
    assert!(!monthly.body.contains("ai.dev/ultra"));
    assert_eq!(monthly.retry_after, None);
    // A short default Retry-After isn't a reset time.
    let unknown = respond(
        429,
        json!({"error": {"message": "You've reached your monthly Google AI Ultra allowance in third-party apps."}}),
        &[("Retry-After", "30")],
    );
    assert_eq!(unknown.status, 402);
    assert!(!unknown.body.contains("It resets in"));
    // A long Retry-After alone, or a non-minute quota, also means the allowance.
    let long = respond(429, json!({"error": {"message": "Resource exhausted."}}), &[("Retry-After", "3600")]);
    assert_eq!(long.status, 402);
    assert!(long.body.contains("It resets in 1h 0m."));
    let quota = respond(
        429,
        json!({"error": {"message": "Resource exhausted.", "details": [
            {"@type": "type.googleapis.com/google.rpc.QuotaFailure", "violations": [{"quotaId": "TokensPer30DaysPerUser", "quotaValue": "1000"}]},
            {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "19104s"},
        ]}}),
        &[],
    );
    assert_eq!(quota.status, 402);
    assert!(quota.body.contains("It resets in 5h 18m."));

    // "Quota exceeded" would otherwise read as a quota error, which is never retried.
    let burst = respond(429, json!({"error": {"message": "Quota exceeded for requests per minute."}}), &[("Retry-After", "15")]);
    assert_eq!((burst.status, burst.retry_after.as_deref()), (429, Some("15")));
    assert!(!burst.body.contains("Quota exceeded"));
    assert!(burst.body.contains("Google is limiting requests right now. Retrying shortly."));
    let unspecified = respond(429, json!({"error": {"message": "Quota exceeded for requests per minute."}}), &[]);
    assert_eq!((unspecified.status, unspecified.retry_after.as_deref()), (429, Some("15")));

    // A sanitized allowance message names a tier upgrade too, but with a retry time.
    let sanitized = respond(
        429,
        json!({"error": {"message": "Rate limit exceeded for model gemini-4-hydrogen (tokens per month). Please retry in 5h18m24s or upgrade your tier at https://ai.dev/rate-limit."}}),
        &[],
    );
    assert_eq!(sanitized.status, 402);
    assert!(sanitized.body.contains("monthly Google AI Ultra allowance"));
    assert!(sanitized.body.contains("It resets in 5h 18m."));

    // A model or feature the plan doesn't include is never retried and never reads as a missing plan.
    let unsupported = [
        respond(
            429,
            json!({"error": {"message": "Rate limit exceeded for model gemini-2.5-pro (limit: 0 tokens per day). Please upgrade your tier."}}),
            &[],
        ),
        respond(400, json!({"error": {"message": "google_search is not supported for per-user quota requests."}}), &[]),
        respond(
            429,
            json!({"error": {"message": "Resource exhausted.", "details": [
                {"@type": "type.googleapis.com/google.rpc.QuotaFailure", "violations": [{"quotaId": "GenerateRequestsPerMinutePerUser", "quotaValue": "0"}]},
            ]}}),
            &[],
        ),
        respond(429, json!({"error": {"message": "This feature needs more quota. Please upgrade your tier."}}), &[]),
    ];
    for response in unsupported {
        assert_eq!(response.status, 402);
        assert!(response.body.contains("isn't available on the Google AI Ultra plan"), "{}", response.body);
        assert!(!response.body.contains("ai.dev/ultra"));
    }
    let region = respond(400, json!({"error": {"message": "User location is not supported for the API use."}}), &[]);
    assert_eq!(region.status, 402);
    assert!(region.body.contains("isn't available in your region"));

    let other = respond(400, json!({"error": {"message": "Invalid JSON payload."}}), &[]);
    assert_eq!(other.status, 400);
    assert!(other.body.contains("Invalid JSON payload."));
    let disabled = respond(403, json!({"error": {"message": "Permission denied.", "details": [{"reason": "SERVICE_DISABLED"}]}}), &[]);
    assert_eq!(disabled.status, 403);
    // Statuses the hook doesn't read stay as they are.
    let unavailable = respond(503, json!({"error": {"message": "Please upgrade your tier."}}), &[]);
    assert_eq!(unavailable.status, 503);
}

// ---------------------------------------------------------------------------------------------
// Provider and default model
// ---------------------------------------------------------------------------------------------

use oc_ai::catalog::google_ai_plan::GoogleAiPlan as PlanProvider;
use oc_ai::catalog::{Access, Catalog, CatalogPlugin, ModelInfo, ProviderEditor, ProviderInfo, Variant};

/// Google's provider as the catalog has it, with `models` (id, release time, efforts).
struct GoogleCatalog(Vec<(&'static str, f64, Vec<&'static str>)>);

impl CatalogPlugin for GoogleCatalog {
    fn providers(&mut self, editor: &mut ProviderEditor) {
        let mut info = ProviderInfo::empty("google");
        info.package = "@opencode/ai/providers/google".into();
        let models = self
            .0
            .iter()
            .map(|(id, released, efforts)| {
                let mut model = ModelInfo::default_for("google", id);
                model.time.released = *released;
                model.package = Some("@opencode/ai/providers/google".into());
                model.settings = Some(json!({"maxOutputTokens": 1}).as_object().cloned().unwrap());
                model.cost = vec![serde_json::from_value(json!({"input": 1, "output": 2, "cache": {"read": 0, "write": 0}})).unwrap()];
                model.variants = efforts
                    .iter()
                    .map(|e| Variant { id: e.to_string(), settings: Some(json!({"thinkingConfig": {"thinkingLevel": e}}).as_object().cloned().unwrap()), headers: None, body: None })
                    .collect();
                if *id == "gemini-3.5-flash-lite" {
                    model.family = Some("gemini-flash-lite".into());
                }
                model
            })
            .collect();
        editor.add(info, models, None);
    }
}

/// Sets a configured default, registered after the provider plugins like the config plugin's.
struct Configured(&'static str, &'static str);

impl CatalogPlugin for Configured {
    fn models(&mut self, editor: &mut oc_ai::catalog::ModelEditor<'_>) {
        editor.set_default(self.0, self.1);
    }
}

fn plan_catalog(models: Vec<(&'static str, f64, Vec<&'static str>)>, signed_in: bool, configured: Option<Configured>) -> Catalog {
    let mut plugins: Vec<Box<dyn CatalogPlugin>> = vec![Box::new(GoogleCatalog(models)), Box::new(PlanProvider)];
    if let Some(configured) = configured {
        plugins.push(Box::new(configured));
    }
    let access = Access::new().integration("google", vec![]).integration(INTEGRATION_ID, if signed_in { vec!["cred_1".into()] } else { vec![] });
    Catalog::build(&mut plugins, &access)
}

#[test]
fn lists_the_plan_models_with_helium_first_whatever_the_catalogs_order() {
    let catalog = plan_catalog(
        vec![
            ("gemini-4-neon", 0.0, vec![]),
            ("gemini-helium", 0.0, vec![]),
            ("gemini-2.5-pro", 0.0, vec![]),
            ("gemini-4-hydrogen", 0.0, vec!["low", "high"]),
            ("gemini-4-carbon", 0.0, vec![]),
            ("gemini-3.5-flash-lite", 0.0, vec![]),
        ],
        false,
        None,
    );
    let record = catalog.record("google-ai-plan").unwrap();
    assert_eq!(record.models.keys().collect::<Vec<_>>(), ["gemini-helium", "gemini-4-hydrogen", "gemini-4-neon", "gemini-4-carbon", "gemini-3.5-flash-lite"]);
    // Title models are picked by family (Model.small), so the family stays.
    assert_eq!(record.models["gemini-3.5-flash-lite"].family.as_deref(), Some("gemini-flash-lite"));
    let provider = &record.provider;
    assert_eq!(provider.name, "Google AI Ultra plan");
    assert_eq!(provider.integration_id.as_deref(), Some("google-ai-plan"));
    assert_eq!(provider.package, "@opencode/ai/providers/google/interactions");
    assert_eq!(
        Value::Object(provider.settings.clone().unwrap()),
        json!({"baseURL": "https://generativelanguage.googleapis.com/v1beta", "headerTimeout": 3_600_000, "chunkTimeout": 3_600_000})
    );
    let hydrogen = &record.models["gemini-4-hydrogen"];
    assert_eq!(hydrogen.name, "Gemini 4 Hydrogen");
    assert_eq!(hydrogen.provider_id, "google-ai-plan");
    assert_eq!(hydrogen.package.as_deref(), Some("@opencode/ai/providers/google/interactions"));
    assert!(hydrogen.cost.is_empty());
    assert_eq!(Value::Object(hydrogen.settings.clone().unwrap()), json!({"maxOutputTokens": 1, "thinkingSummaries": "auto"}));
    // The efforts respelled for Interactions.
    assert_eq!(
        serde_json::to_value(&hydrogen.variants).unwrap(),
        json!([
            {"id": "low", "settings": {"thinkingLevel": "low", "thinkingSummaries": "auto"}},
            {"id": "high", "settings": {"thinkingLevel": "high", "thinkingSummaries": "auto"}},
        ])
    );
    // Available only once signed in.
    assert!(!catalog.is_available("google-ai-plan"));
    // Nothing without Google's provider.
    let mut plugins: Vec<Box<dyn CatalogPlugin>> = vec![Box::new(PlanProvider)];
    assert!(Catalog::build(&mut plugins, &Access::new()).record("google-ai-plan").is_none());
}

#[test]
fn defaults_new_sessions_to_helium_with_thinking_summaries() {
    // Neon is newer, so release order alone would make it the default.
    let models = || vec![("gemini-4-neon", 2.0, vec![]), ("gemini-4-hydrogen", 1.0, vec![]), ("gemini-helium", 1.0, vec![])];
    let catalog = plan_catalog(models(), true, None);
    let model = catalog.default_model().unwrap();
    assert_eq!((model.provider_id.as_str(), model.id.as_str()), ("google-ai-plan", "gemini-helium"));
    assert_eq!(model.settings.as_ref().unwrap()["thinkingSummaries"], "auto");
    let neon = catalog.model("google-ai-plan", "gemini-4-neon").unwrap();
    assert_eq!(neon.settings.as_ref().unwrap()["thinkingSummaries"], "auto");
    // Not signed in: no default from the plan.
    assert_ne!(plan_catalog(models(), false, None).configured_default().map(|(p, _)| p.as_str()), Some("google-ai-plan"));
}

#[test]
fn keeps_a_configured_default_model() {
    let catalog = plan_catalog(
        vec![("gemini-4-neon", 2.0, vec![]), ("gemini-4-hydrogen", 1.0, vec![])],
        true,
        Some(Configured("google-ai-plan", "gemini-4-neon")),
    );
    let model = catalog.default_model().unwrap();
    assert_eq!((model.provider_id.as_str(), model.id.as_str()), ("google-ai-plan", "gemini-4-neon"));
}
