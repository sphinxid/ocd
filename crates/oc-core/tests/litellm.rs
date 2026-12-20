//! The LiteLLM provider on 2.5.1 (`provider-litellm.test.ts`, #68347), on in every build since 2.6.4 dropped the
//! `litellm` flag: models discovered from a proxy's `/v1/model/info` (or `/v1/models`), with a saved key, config, an
//! identity, or the proxy's browser sign-in, which renews once and revokes when removed. The proxy is a stand-in on
//! 127.0.0.1 with a master key: its model routes answer 401 without a key it issued, and its sign-in endpoints answer
//! as the proxy does once the user has signed in and approved the consent page.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, Method as HttpMethod, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use oc_ai::catalog::{Catalog, ModelInfo};
use oc_ai::credentials::integration::{AttemptStatus, OAuthConnect};
use oc_ai::credentials::store::{CreateCredential, CredentialUpdate};
use oc_ai::credentials::{CredentialValue, Integrations};
use oc_config::schema::{Entry, Info};
use oc_core::models::Models;
use oc_core::plugins::Plugins;
use parking_lot::Mutex;
use serde_json::{Value, json};

const KEY: &str = "/loc";

fn captured() -> Value {
    serde_json::from_str(include_str!("fixtures/litellm.json")).unwrap()
}

#[derive(Default)]
struct Proxy {
    origin: Mutex<String>,
    info: Mutex<Value>,
    info_status: Mutex<u16>,
    /// The keys the proxy issued.
    keys: Mutex<Vec<String>>,
    refusal: Mutex<Option<String>>,
    challenge: Mutex<String>,
    redirect: Mutex<String>,
    generation: Mutex<u32>,
    /// The access and refresh token issued last.
    live: Mutex<(String, String)>,
    requests: Mutex<Vec<(String, HeaderMap)>>,
    refreshes: Mutex<Vec<BTreeMap<String, String>>>,
    revoked: Mutex<Vec<BTreeMap<String, String>>>,
}

fn form(body: &[u8]) -> BTreeMap<String, String> {
    url::form_urlencoded::parse(body).into_owned().collect()
}

impl Proxy {
    fn issue(&self) -> Response {
        let mut generation = self.generation.lock();
        *generation += 1;
        let live = (format!("sk-cli-{generation}"), format!("llm_srefresh_{generation}"));
        *self.live.lock() = live.clone();
        Json(json!({
            "access_token": live.0,
            "token_type": "Bearer",
            "expires_in": 86_400,
            "refresh_token": live.1,
            "user_id": "alice@company.example",
            "team_id": "team-payments",
        }))
        .into_response()
    }
}

fn invalid(description: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_grant", "error_description": description}))).into_response()
}

async fn answer(State(proxy): State<Arc<Proxy>>, method: HttpMethod, uri: OriginalUri, headers: HeaderMap, body: Bytes) -> Response {
    let path = uri.0.path().to_string();
    let query: BTreeMap<String, String> = url::form_urlencoded::parse(uri.0.query().unwrap_or("").as_bytes()).into_owned().collect();
    let origin = proxy.origin.lock().clone();
    let access = proxy.live.lock().0.clone();
    let authorization = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let keys = proxy.keys.lock().iter().chain([&access]).map(|key| format!("Bearer {key}")).collect::<Vec<_>>();
    let authorized = keys.contains(&authorization)
        || authorization == "Token corp-token"
        // As a proxy set to read keys from another header does.
        || headers.get("x-corp-token").and_then(|v| v.to_str().ok()) == Some("corp-token");
    proxy.requests.lock().push((path.clone(), headers));
    match path.as_str() {
        "/.well-known/litellm-cli-auth" => {
            return Json(json!({
                "contract_version": 1,
                "issuer": origin,
                "authorization_endpoint": format!("{origin}/authorize"),
                "token_endpoint": format!("{origin}/token"),
                "registration_endpoint": format!("{origin}/register"),
                "revocation_endpoint": format!("{origin}/revoke"),
                "resource": origin,
                "code_challenge_methods_supported": ["S256"],
            }))
            .into_response();
        }
        "/register" => {
            return (StatusCode::CREATED, Json(json!({"client_id": "llm_dcrc_test", "token_endpoint_auth_method": "none"}))).into_response();
        }
        "/authorize" => {
            *proxy.challenge.lock() = query.get("code_challenge").cloned().unwrap_or_default();
            let redirect = query.get("redirect_uri").cloned().unwrap_or_default();
            *proxy.redirect.lock() = redirect.clone();
            let mut back = url::Url::parse(&redirect).unwrap();
            back.query_pairs_mut().append_pair("code", "llm_gcode_test").append_pair("state", query.get("state").map(String::as_str).unwrap_or(""));
            return (StatusCode::SEE_OTHER, [("location", back.to_string())]).into_response();
        }
        "/token" => {
            let form = form(&body);
            if form.get("grant_type").map(String::as_str) == Some("authorization_code") {
                let verifier = form.get("code_verifier").cloned().unwrap_or_default();
                let challenge = oc_ai::credentials::pkce::challenge(&verifier);
                if challenge != *proxy.challenge.lock()
                    || form.get("redirect_uri") != Some(&*proxy.redirect.lock())
                    || form.get("resource") != Some(&origin)
                {
                    return invalid("PKCE verification failed");
                }
                return proxy.issue();
            }
            proxy.refreshes.lock().push(form.clone());
            if let Some(refusal) = proxy.refusal.lock().clone() {
                return invalid(&refusal);
            }
            if form.get("refresh_token") != Some(&proxy.live.lock().1) {
                return invalid("the refresh token was already used");
            }
            return proxy.issue();
        }
        "/revoke" => {
            proxy.revoked.lock().push(form(&body));
            return Json(json!({})).into_response();
        }
        _ => {}
    }
    if method != HttpMethod::GET || !authorized {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": {"message": "No api key passed in."}}))).into_response();
    }
    match path.as_str() {
        "/team/info" => Json(json!({"team_info": {"team_alias": "Payments"}})).into_response(),
        "/v1/model/info" => {
            let status = StatusCode::from_u16(*proxy.info_status.lock()).unwrap();
            (status, Json(proxy.info.lock().clone())).into_response()
        }
        "/v1/models" => Json(captured()["models"].clone()).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn proxy() -> Arc<Proxy> {
    let proxy = Arc::new(Proxy::default());
    *proxy.info.lock() = captured()["model_info"].clone();
    *proxy.info_status.lock() = 200;
    *proxy.keys.lock() = vec!["sk-key".into(), "corp-token".into()];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    *proxy.origin.lock() = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(answer).with_state(proxy.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    proxy
}

impl Proxy {
    fn origin(&self) -> String {
        self.origin.lock().clone()
    }
}

struct Env {
    _home: tempfile::TempDir,
    models: Arc<Models>,
    plugins: Arc<Plugins>,
}

fn setup() -> Env {
    let home = tempfile::tempdir().unwrap();
    // SAFETY: every test of this binary sets the same values.
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", home.path());
        for name in ["LITELLM_API_KEY", "LITELLM_PROXY_API_KEY", "LITELLM_BASE_URL", "LITELLM_PROXY_URL"] {
            std::env::remove_var(name);
        }
    }
    let root = home.path();
    let global = Arc::new(oc_util::Global {
        home: root.to_path_buf(),
        data: root.join("data"),
        cache: root.join("cache"),
        config: root.join("config"),
        state: root.join("state"),
        tmp: root.join("tmp"),
        bin: root.join("cache/bin"),
        log: root.join("data/log"),
        repos: root.join("data/repos"),
    });
    let db = oc_storage::Database::memory().unwrap();
    let bus = oc_core::bus::Bus::new(db.clone());
    let models = Arc::new(Models::new(db.clone(), bus.clone(), "latest", "1.2.3"));
    let plugins = Plugins::new(global, db, bus, "1.2.3");
    models.set_plugins(plugins.clone());
    Env { _home: home, models, plugins }
}

/// LiteLLM is on in every build since 2.6.4 dropped the `litellm` flag (#70003).
fn config(providers: Option<Value>) -> Vec<Entry> {
    let mut info = json!({});
    if let Some(providers) = providers {
        info["providers"] = providers;
    }
    vec![Entry::document(None, Info::from_value(&info).expect("config document"))]
}

impl Env {
    fn integrations(&self) -> Arc<Integrations> {
        self.models.integrations_for(Some(KEY))
    }

    async fn build(&self, config: &[Entry]) -> Catalog {
        self.models.catalog_at(config, Some(KEY)).await.unwrap()
    }

    async fn model_ids(&self, config: &[Entry]) -> Vec<String> {
        let catalog = self.build(config).await;
        let mut ids: Vec<String> = catalog.provider_models("litellm").into_iter().map(|m| m.id.clone()).collect();
        ids.sort();
        ids
    }

    /// Builds the catalog until the model is there (discovery runs in the background), for up to a minute.
    async fn discovered(&self, config: &[Entry], id: &str) -> ModelInfo {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(model) = self.build(config).await.model("litellm", id) {
                return model.clone();
            }
            assert!(Instant::now() < deadline, "{id} was never discovered");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn save_key(&self, key: &str, metadata: Option<Value>) {
        let value = CredentialValue::Key { key: key.into(), metadata: metadata.and_then(|m| m.as_object().cloned()) };
        let input = CreateCredential { id: None, integration_id: "litellm".into(), value, label: None, activate: Some(true) };
        self.models.integrations.store().create(input).await.unwrap();
    }

    /// The browser: it follows the proxy's redirect back to OpenCode's loopback callback.
    async fn sign_in(&self) -> AttemptStatus {
        let integrations = self.integrations();
        let connect = OAuthConnect { integration_id: "litellm".into(), method_id: "browser".into(), answer: None, label: None };
        let attempt = integrations.connect_oauth(connect).await.unwrap();
        let browser = reqwest::Client::builder().no_proxy().build().unwrap();
        browser.get(&attempt.url).header("Connection", "close").send().await.unwrap().text().await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let status = integrations.oauth_status("litellm", &attempt.attempt_id).unwrap();
            if !matches!(status, AttemptStatus::Pending { .. }) || Instant::now() > deadline {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Moves the stored sign-in to within the five minutes before expiry in which OpenCode renews it.
    async fn expire_soon(&self) {
        let store = self.models.integrations.store();
        let stored = store.list("litellm").await.unwrap().pop().expect("a sign-in");
        let Some(mut oauth) = stored.value.as_oauth() else { panic!("Expected a sign-in") };
        oauth.expires = oc_ai::credentials::now_ms() + 60_000;
        store.update(&stored.id, CredentialUpdate { label: None, value: Some(oauth.into_value()) }).await.unwrap();
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn first_request(proxy: &Proxy) -> (String, HeaderMap) {
    proxy.requests.lock().first().cloned().expect("a request")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovers_the_keys_chat_models_with_their_limits_capabilities_and_cost() {
    let env = setup();
    let litellm = proxy().await;
    let mut info = captured()["model_info"].clone();
    let data = info["data"].as_array_mut().unwrap();
    data.push(json!({"litellm_params": {"model": "openai/nameless"}}));
    data.push(json!({"model_name": "bad-limit", "model_info": {"max_input_tokens": "lots"}}));
    *litellm.info.lock() = info;
    let config = config(None);
    // Entered in /connect with `/v1` and a trailing slash, as LiteLLM's docs spell the OpenAI base URL.
    env.save_key("sk-key", Some(json!({"baseURL": format!("{}/v1/", litellm.origin())}))).await;

    let claude = env.discovered(&config, "claude-sonnet").await;
    assert_eq!(first_request(&litellm).0, "/v1/model/info");
    let catalog = env.build(&config).await;
    let provider = catalog.provider("litellm").unwrap();
    assert_eq!(provider.name, "LiteLLM");
    assert_eq!(provider.package, "@opencode/ai/providers/openai-compatible");
    assert_eq!(provider.activation, oc_ai::catalog::Activation::Enabled);
    assert_eq!(provider.integration_id.as_deref(), Some("litellm"));
    let settings = Value::Object(provider.settings.clone().unwrap());
    assert_eq!(settings["baseURL"], json!(format!("{}/v1", litellm.origin())));
    assert_eq!(settings["provider"], json!("litellm"));
    assert_eq!(serde_json::to_value(&claude.capabilities).unwrap(), json!({"tools": true, "input": ["text", "image", "pdf"], "output": ["text"]}));
    assert_eq!((claude.limit.context, claude.limit.output), (200_000, 64_000));
    assert_eq!(serde_json::to_value(&claude.cost).unwrap(), json!([{"input": 3, "output": 15, "cache": {"read": 0.3, "write": 3.75}}]));
    assert_eq!(claude.compatibility.as_ref().and_then(|c| c.cache_format.as_deref()), Some("anthropic"));
    assert_eq!(claude.variants.iter().map(|v| v.id.as_str()).collect::<Vec<_>>(), ["low", "medium", "high"]);
    // Two deployments share this name, so it gets the smaller of their limits. Without cache prices, cached tokens
    // are priced as input rather than as free.
    let stub = env.discovered(&config, "stub-chat").await;
    assert!(stub.capabilities.tools);
    assert_eq!(stub.capabilities.input, ["text"]);
    assert_eq!((stub.limit.context, stub.limit.output), (32_768, 4_096));
    assert_eq!(serde_json::to_value(&stub.cost).unwrap(), json!([{"input": 1, "output": 2, "cache": {"read": 1, "write": 1}}]));
    assert!(stub.compatibility.as_ref().and_then(|c| c.cache_format.as_deref()).is_none());
    let bare = env.discovered(&config, "bare-custom").await;
    assert!(!bare.capabilities.tools);
    assert_eq!(bare.capabilities.input, ["text"]);
    assert_eq!((bare.limit.context, bare.limit.output), (200_000, 32_000));
    assert!(bare.cost.is_empty());
    assert!(bare.variants.is_empty());
    // Embedding, transcription and malformed entries are left out.
    assert_eq!(env.model_ids(&config).await, ["bare-custom", "claude-sonnet", "stub-chat"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn falls_back_to_v1_models_when_the_model_info_isnt_litellms() {
    let env = setup();
    let litellm = proxy().await;
    // A gateway in front of the proxy answers every path with a plain model list.
    *litellm.info.lock() = captured()["models"].clone();
    let config = config(Some(json!({"litellm": {"settings": {"baseURL": litellm.origin(), "apiKey": "sk-key"}}})));

    let claude = env.discovered(&config, "claude-sonnet").await;
    assert!(!claude.capabilities.tools);
    assert_eq!(claude.capabilities.input, ["text"]);
    assert_eq!((claude.limit.context, claude.limit.output), (200_000, 64_000));
    assert_eq!(env.model_ids(&config).await, ["claude-sonnet", "stub-chat"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticates_the_first_discovery_from_config_before_configs_plugin_applies_it() {
    let env = setup();
    let litellm = proxy().await;
    let config = config(
        Some(json!({"litellm": {"settings": {"baseURL": litellm.origin(), "apiKey": "sk-key"}, "headers": {"X-Tenant": "engineering"}}})),
    );
    env.discovered(&config, "claude-sonnet").await;
    let (_, headers) = first_request(&litellm);
    assert_eq!(header(&headers, "authorization"), Some("Bearer sk-key"));
    assert_eq!(header(&headers, "x-tenant"), Some("engineering"));
}

/// A program that prints `corp-token`: a shell script, or a batch file on Windows.
fn corp_token(dir: &std::path::Path) -> String {
    #[cfg(windows)]
    {
        let path = dir.join("corp.cmd");
        std::fs::write(&path, "@echo off\r\necho corp-token\r\n").unwrap();
        path.display().to_string()
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("corp.sh");
        std::fs::write(&path, "#!/bin/sh\nprintf 'corp-token'\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticates_discovery_with_the_identity_the_provider_names_as_chat_does() {
    let env = setup();
    let litellm = proxy().await;
    let dir = tempfile::tempdir().unwrap();
    let info = json!({
        "identities": {"corp": {"type": "command", "name": "Corp SSO", "command": [corp_token(dir.path())]}},
        "providers": {"litellm": {
            "identity": "corp",
            "settings": {"baseURL": litellm.origin()},
            "headers": {"X-Tenant": "platform"},
        }},
    });
    let config = vec![Entry::document(None, Info::from_value(&info).unwrap())];
    // Chat ignores a saved key once the provider names an identity, so discovery must too.
    env.save_key("sk-key", None).await;

    env.discovered(&config, "claude-sonnet").await;
    let (_, headers) = first_request(&litellm);
    assert_eq!(header(&headers, "authorization"), Some("Bearer corp-token"));
    assert_eq!(header(&headers, "x-tenant"), Some("platform"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_configured_models_over_discovered_ones() {
    let env = setup();
    let litellm = proxy().await;
    let config = config(
        Some(json!({"litellm": {
            "settings": {"baseURL": litellm.origin(), "apiKey": "sk-key"},
            "models": {"claude-sonnet": {"name": "Pinned Sonnet", "limit": {"output": 1_000}}, "hand-listed": {}},
        }})),
    );
    env.discovered(&config, "stub-chat").await;
    let catalog = env.build(&config).await;
    let claude = catalog.model("litellm", "claude-sonnet").unwrap();
    assert_eq!(claude.name, "Pinned Sonnet");
    assert!(claude.capabilities.tools);
    assert_eq!((claude.limit.context, claude.limit.output), (200_000, 1_000));
    assert_eq!(env.model_ids(&config).await, ["bare-custom", "claude-sonnet", "hand-listed", "stub-chat"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signs_in_through_the_browser_renews_once_and_revokes_when_removed() {
    let env = setup();
    let litellm = proxy().await;
    let config = config(Some(json!({"litellm": {"settings": {"baseURL": litellm.origin()}}})));
    env.build(&config).await;
    let integrations = env.integrations();

    let integration = integrations.get("litellm").await.unwrap().unwrap();
    assert_eq!(integration.name, "LiteLLM");
    assert_eq!(integration.methods[0].to_json(), json!({"id": "browser", "type": "oauth", "label": "Sign in with LiteLLM"}));
    assert!(matches!(env.sign_in().await, AttemptStatus::Complete { .. }));
    let stored = env.models.integrations.store().list("litellm").await.unwrap();
    assert_eq!(stored[0].label, "alice@company.example · Payments");
    let oauth = stored[0].value.as_oauth().unwrap();
    assert_eq!(oauth.access, "sk-cli-1");
    let metadata = Value::Object(oauth.metadata.clone().unwrap());
    assert_eq!(metadata["clientID"], json!("llm_dcrc_test"));
    assert_eq!(metadata["teamID"], json!("team-payments"));
    assert_eq!(metadata["teamName"], json!("Payments"));
    env.discovered(&config, "claude-sonnet").await;

    // A chat request and discovery can renew at once, and LiteLLM refuses a reused refresh token, so only one
    // renewal may reach it.
    env.expire_soon().await;
    let connection = integrations.active("litellm").await.unwrap().expect("a connection");
    let (a, b) = tokio::join!(integrations.resolve(&connection), integrations.resolve(&connection));
    let access = |value: Option<CredentialValue>| value.and_then(|v| v.as_oauth()).map(|o| o.access);
    assert_eq!([access(a.unwrap()), access(b.unwrap())], [Some("sk-cli-2".to_string()), Some("sk-cli-2".to_string())]);
    let expected: BTreeMap<String, String> = [
        ("grant_type", "refresh_token"),
        ("refresh_token", "llm_srefresh_1"),
        ("client_id", "llm_dcrc_test"),
        ("resource", litellm.origin().as_str()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    assert_eq!(*litellm.refreshes.lock(), [expected]);

    let stored = env.models.integrations.store().list("litellm").await.unwrap().pop().unwrap();
    integrations.remove_connection(&stored.id).await.unwrap();
    let revoked: BTreeMap<String, String> =
        [("token", "llm_srefresh_2"), ("token_type_hint", "refresh_token"), ("client_id", "llm_dcrc_test")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
    assert_eq!(*litellm.revoked.lock(), [revoked]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asks_to_sign_in_again_when_litellm_refuses_the_renewal_keeping_the_models_it_had() {
    let env = setup();
    // The next background refresh of the model list is the first to need the renewed token.
    env.plugins.litellm.set_interval(Duration::from_millis(300));
    let litellm = proxy().await;
    let config = config(Some(json!({"litellm": {"settings": {"baseURL": litellm.origin()}}})));
    env.build(&config).await;
    assert!(matches!(env.sign_in().await, AttemptStatus::Complete { .. }));
    env.discovered(&config, "claude-sonnet").await;

    *litellm.refusal.lock() = Some("the user is no longer a member of the team this grant was issued for".into());
    env.expire_soon().await;
    let integrations = env.integrations();
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        let integration = integrations.get("litellm").await.unwrap().unwrap();
        if let Some(status) = integration.connections.first().and_then(|c| c.to_json().get("status").cloned()) {
            break status;
        }
        assert!(Instant::now() < deadline, "the connection never needed a sign-in");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(
        status,
        json!({
            "status": "needs_auth",
            "message": "LiteLLM refused to renew your sign-in (the user is no longer a member of the team this grant was issued for). Sign in with LiteLLM again.",
        })
    );
    assert_eq!(env.model_ids(&config).await, ["bare-custom", "claude-sonnet", "stub-chat"]);
}

/// 2.6.4 drops the `litellm` flag (#70003): LiteLLM's sign-in comes first in /connect, with or without config, and an
/// `experimental.litellm: false` left in a config changes nothing (the key is dropped like any unknown one).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offers_litellm_in_connect_without_a_flag() {
    let env = setup();
    let providers = json!({"litellm": {"models": {"hand-listed": {}}}});
    let methods = async |config: Vec<Entry>| {
        env.build(&config).await;
        let integration = env.integrations().get("litellm").await.unwrap().unwrap();
        (integration.name, serde_json::to_value(&integration.methods).unwrap())
    };
    let field = json!({"type": "string", "key": "baseURL", "title": "LiteLLM proxy URL", "placeholder": "e.g. http://localhost:4000",
        "pattern": "^https?://\\S+$", "required": true});
    let on = json!([
        {"id": "browser", "type": "oauth", "label": "Sign in with LiteLLM", "form": [field]},
        {"type": "key", "label": "LiteLLM API key", "form": [field]},
        {"type": "env", "names": ["LITELLM_API_KEY", "LITELLM_PROXY_API_KEY"]},
    ]);
    assert_eq!(methods(config(Some(providers.clone()))).await, ("LiteLLM".to_string(), on.clone()));
    let old_flag = json!({"experimental": {"litellm": false}, "providers": providers});
    assert_eq!(methods(vec![Entry::document(None, Info::from_value(&old_flag).unwrap())]).await.1, on);
    // Without config, LiteLLM is offered in /connect too.
    assert_eq!(methods(config(None)).await.1, on);
    let connect = OAuthConnect { integration_id: "litellm".into(), method_id: "browser".into(), answer: None, label: None };
    // Asking for the proxy URL: the form must be answered.
    assert!(env.integrations().connect_oauth(connect).await.is_err());
}

/// #71024: discovery can't reach the proxy, so the provider has no name of its own yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn names_the_provider_config_lists_after_its_integration_before_discovery_succeeds() {
    let env = setup();
    let config = config(Some(json!({"litellm": {"settings": {"baseURL": "http://127.0.0.1:9"}}})));
    let catalog = env.build(&config).await;
    let name = catalog.available_providers().into_iter().find(|p| p.id == "litellm").map(|p| p.name.clone());
    assert_eq!(name.as_deref(), Some("LiteLLM"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_a_hand_written_models_capabilities_when_the_key_cant_read_model_info() {
    let env = setup();
    let litellm = proxy().await;
    // What LiteLLM answers a key limited to inference routes.
    *litellm.info_status.lock() = 401;
    *litellm.info.lock() = json!({"error": {"message": "key not allowed to access route"}});
    let config = config(Some(json!({"litellm": {
        "package": "@opencode/ai/providers/openai-compatible",
        "settings": {"baseURL": litellm.origin(), "apiKey": "sk-key"},
        "models": {"claude-sonnet": {}},
    }})));
    let stub = env.discovered(&config, "stub-chat").await;
    assert!(!stub.capabilities.tools);
    assert_eq!(stub.capabilities.input, ["text"]);
    let catalog = env.build(&config).await;
    let claude = catalog.model("litellm", "claude-sonnet").unwrap();
    assert_eq!(claude.capabilities, oc_ai::catalog::Capabilities::default());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asks_for_a_new_key_when_litellm_rejects_one_that_worked() {
    let env = setup();
    env.plugins.litellm.set_interval(Duration::from_millis(300));
    let litellm = proxy().await;
    let config = config(None);
    env.save_key("sk-key", Some(json!({"baseURL": litellm.origin()}))).await;
    env.discovered(&config, "claude-sonnet").await;

    *litellm.keys.lock() = vec!["sk-new".into()];
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        env.build(&config).await;
        let integration = env.integrations().get("litellm").await.unwrap().unwrap();
        if let Some(status) = integration.connections.first().map(|c| c.to_json()).and_then(|c| c.get("status").cloned()) {
            break status;
        }
        assert!(Instant::now() < deadline, "no status");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(status, json!({"status": "needs_auth", "message": "LiteLLM rejected the credential (HTTP 401): No api key passed in."}));
    let deadline = Instant::now() + Duration::from_secs(60);
    while !env.model_ids(&config).await.is_empty() {
        assert!(Instant::now() < deadline, "the models stayed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    env.save_key("sk-new", Some(json!({"baseURL": litellm.origin()}))).await;
    env.discovered(&config, "claude-sonnet").await;
}

fn corp(dir: &std::path::Path, providers: Value) -> Vec<Entry> {
    let info = json!({
        "identities": {"corp": {"type": "command", "name": "Corp SSO", "command": [corp_token(dir)]}},
        "providers": providers,
    });
    vec![Entry::document(None, Info::from_value(&info).unwrap())]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offers_no_way_to_connect_while_a_command_identity_supplies_the_token_keeping_saved_connections() {
    let env = setup();
    let dir = tempfile::tempdir().unwrap();
    let config = corp(dir.path(), json!({"litellm": {"identity": "corp"}}));
    env.save_key("sk-key", None).await;
    env.build(&config).await;

    // Requests send the command's token, so neither a sign-in nor a key entered in /connect would be used.
    let integrations = env.integrations();
    let integration = integrations.get("litellm").await.unwrap().unwrap();
    assert!(integration.methods.is_empty(), "{:?}", integration.methods);
    let listed = integrations.list().await.unwrap();
    assert!(listed.iter().find(|i| i.id == "litellm").unwrap().methods.is_empty());
    let connections: Vec<Value> = integration.connections.iter().map(|c| c.to_json()).collect();
    assert_eq!(connections.len(), 1);
    assert_eq!((connections[0]["type"].clone(), connections[0]["method"].clone()), (json!("credential"), json!("key")));
    let id = connections[0]["id"].as_str().unwrap().to_string();
    integrations.remove_connection(&id).await.unwrap();
    assert!(integrations.get("litellm").await.unwrap().unwrap().connections.is_empty());
}

/// `identityHeaders`: `{identity:corp}` in a header the proxy reads keys from, and in Authorization with another scheme.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sends_chats_identity_headers_in_discovery() {
    for (configured, sent) in [
        (json!({"X-Corp-Token": "{identity:corp}"}), ("x-corp-token", "corp-token")),
        (json!({"Authorization": "Token {identity:corp}"}), ("authorization", "Token corp-token")),
    ] {
        let env = setup();
        let litellm = proxy().await;
        let dir = tempfile::tempdir().unwrap();
        let config = corp(dir.path(), json!({"litellm": {"identity": "corp", "settings": {"baseURL": litellm.origin()}, "headers": configured}}));
        env.discovered(&config, "claude-sonnet").await;

        let names = ["authorization", "x-corp-token"];
        let catalog = env.build(&config).await;
        let prepared = env.models.prepare(Some(KEY), &catalog, "litellm", "claude-sonnet", None).await.unwrap();
        let chat: Vec<(String, String)> = prepared
            .options
            .identity
            .and_then(|i| i.headers)
            .unwrap_or_default()
            .into_iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .filter(|(k, _)| names.contains(&k.as_str()))
            .collect();
        assert_eq!(chat, [(sent.0.to_string(), sent.1.to_string())]);
        let (_, headers) = first_request(&litellm);
        let discovery: Vec<(String, String)> =
            names.iter().filter_map(|name| Some((name.to_string(), header(&headers, name)?.to_string()))).collect();
        assert_eq!(discovery, chat);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drops_the_models_when_the_providers_identity_is_signed_out_until_it_signs_in_again() {
    let env = setup();
    let litellm = proxy().await;
    let identity = json!({"issuer": "https://sso.corp.test", "client_id": "opencode"});
    let info = json!({
        "identities": {"corp": {"type": "oidc", "name": "Corp SSO", "issuer": "https://sso.corp.test", "client_id": "opencode"}},
        "providers": {"litellm": {"identity": "corp", "settings": {"baseURL": litellm.origin()}, "models": {"team-model": {"name": "Team model"}}}},
    });
    let config = vec![Entry::document(None, Info::from_value(&info).unwrap())];
    let sign_in = || async {
        let value = CredentialValue::Oauth {
            method_id: oc_core::identity::METHOD.into(),
            access: "corp-token".into(),
            refresh: "corp-refresh".into(),
            expires: oc_ai::credentials::now_ms() + 3_600_000,
            metadata: identity.as_object().cloned(),
        };
        let input = CreateCredential { id: None, integration_id: oc_core::identity::integration_id("corp"), value, label: None, activate: Some(true) };
        env.models.integrations.store().create(input).await.unwrap().id
    };
    let stored = sign_in().await;
    env.discovered(&config, "claude-sonnet").await;

    // Only the discovered models go; the one written in config stays.
    env.integrations().remove_connection(&stored).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let ids = env.model_ids(&config).await;
        if ids == ["team-model"] {
            break;
        }
        assert!(Instant::now() < deadline, "still {ids:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    sign_in().await;
    env.discovered(&config, "claude-sonnet").await;
}
