//! The Kong AI Gateway provider on 2.6.4 (`provider-kong.test.ts`, #69097 #70099): a route with key-auth and a
//! `/models` route in front of it, as Kong's guides add for clients that list models. The route is a stand-in on
//! 127.0.0.1; "models.dev" is the bundled catalog, whose `gpt-5` and `claude-haiku-4-5` stand for upstream's
//! `gpt-test` and `claude-test`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use oc_ai::catalog::{Catalog, ModelInfo};
use oc_ai::credentials::store::CreateCredential;
use oc_ai::credentials::{CredentialValue, Integrations};
use oc_ai::route::transport::{WireRequest, WireResponse};
use oc_config::schema::{Entry, Info};
use oc_core::models::Models;
use oc_core::plugins::Plugins;
use parking_lot::Mutex;
use serde_json::{Value, json};

const KEY: &str = "/loc";
const PROVIDER: &str = "kong";

struct Route {
    origin: String,
    models: Mutex<(u16, Value)>,
    requests: Mutex<Vec<(String, HeaderMap)>>,
    /// The header and value key-auth wants, if any.
    key: Mutex<Option<(String, String)>>,
}

async fn answer(State(route): State<Arc<Route>>, uri: OriginalUri, headers: HeaderMap) -> Response {
    let path = uri.0.path().to_string();
    route.requests.lock().push((path.clone(), headers.clone()));
    if let Some((header, value)) = route.key.lock().clone()
        && headers.get(header.as_str()).and_then(|v| v.to_str().ok()) != Some(value.as_str())
    {
        return (StatusCode::UNAUTHORIZED, Json(json!({"message": "Invalid authentication credentials"}))).into_response();
    }
    if path != "/openai/models" {
        return (StatusCode::NOT_FOUND, Json(json!({"message": "no Route matched with those values"}))).into_response();
    }
    let (status, body) = route.models.lock().clone();
    (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
}

async fn route() -> Arc<Route> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = Arc::new(Route {
        origin: format!("http://{}", listener.local_addr().unwrap()),
        models: Mutex::new((
            200,
            json!({"object": "list", "data": [
                {"id": "gpt-5", "object": "model"},
                {"id": "anthropic/claude-haiku-4-5", "object": "model"},
                {"id": "house-model", "object": "model"},
                {"id": "gpt-5", "object": "model"},
                {"object": "model"},
            ]}),
        )),
        requests: Mutex::default(),
        key: Mutex::default(),
    });
    let app = Router::new().fallback(answer).with_state(route.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    route
}

impl Route {
    fn url(&self) -> String {
        format!("{}/openai", self.origin)
    }

    fn header(&self, index: usize, name: &str) -> Option<String> {
        self.requests.lock().get(index).and_then(|(_, h)| h.get(name)).and_then(|v| v.to_str().ok()).map(String::from)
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
        std::env::remove_var("KONG_API_KEY");
        std::env::remove_var("KONG_BASE_URL");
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

/// Config with `providers.kong` and anything else; "models.dev" is the bundled catalog, which lists OpenAI's
/// `gpt-5` and Anthropic's `claude-haiku-4-5`.
fn config(kong: Option<Value>, extra: Value) -> Vec<Entry> {
    let mut info = extra;
    if let Some(kong) = kong {
        info["providers"] = json!({PROVIDER: kong});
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
        let mut ids: Vec<String> = catalog.provider_models(PROVIDER).into_iter().map(|m| m.id.clone()).collect();
        ids.sort();
        ids
    }

    async fn until(&self, config: &[Entry], done: impl Fn(&[String]) -> bool) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let ids = self.model_ids(config).await;
            if done(&ids) {
                return ids;
            }
            assert!(Instant::now() < deadline, "timed out, last {ids:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn model(&self, config: &[Entry], id: &str) -> ModelInfo {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(model) = self.build(config).await.model(PROVIDER, id) {
                return model.clone();
            }
            assert!(Instant::now() < deadline, "{id} was never discovered");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn connect(&self, key: &str, metadata: Option<Value>) {
        let value = CredentialValue::Key { key: key.into(), metadata: metadata.and_then(|m| m.as_object().cloned()) };
        let input = CreateCredential { id: None, integration_id: PROVIDER.into(), value, label: None, activate: Some(true) };
        self.models.integrations.store().create(input).await.unwrap();
    }

    /// What a chat request sends once the Kong plugin's `http.request` hook ran.
    async fn chat_request(&self, headers: &[(&str, &str)]) -> indexmap::IndexMap<String, String> {
        let mut request = WireRequest {
            url: "https://kong.example.com/openai/chat/completions".into(),
            method: "POST".into(),
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: Some("{}".into()),
        };
        oc_core::kong::http_request(&self.plugins.kong, KEY, &mut request).await;
        request.headers
    }
}

fn chat_response(status: u16, body: Value) -> (u16, Value) {
    let response = WireResponse {
        status,
        status_text: String::new(),
        headers: [("content-length".to_string(), "44".to_string())].into_iter().collect(),
        body: Some(body.to_string()),
    };
    let out = oc_core::kong::http_response(&response).unwrap_or(response);
    (out.status, serde_json::from_str(out.body.as_deref().unwrap_or("null")).unwrap())
}

/// #71024: discovery can't reach the gateway, as for one that is down, so the provider has no name of its own yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn names_the_provider_config_lists_after_its_integration_before_discovery_succeeds() {
    let env = setup();
    let config = config(Some(json!({"settings": {"baseURL": "http://127.0.0.1:9/openai"}})), json!({}));
    let catalog = env.build(&config).await;
    let name = catalog.available_providers().into_iter().find(|p| p.id == PROVIDER).map(|p| p.name.clone());
    assert_eq!(name.as_deref(), Some("Kong AI Gateway"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asks_only_for_the_route_url_and_the_key_and_only_for_the_key_when_something_sets_the_route() {
    let env = setup();
    let kong = route().await;
    env.build(&config(None, json!({}))).await;
    let methods = || async { env.integrations().get(PROVIDER).await.unwrap().unwrap().methods.iter().map(|m| m.to_json()).collect::<Vec<_>>() };
    let listed = methods().await;
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert_eq!((listed[0]["type"].clone(), listed[0]["label"].clone()), (json!("key"), json!("Kong API key")));
    let field = &listed[0]["form"][0];
    assert_eq!((field["key"].clone(), field["required"].clone(), field["format"].clone()), (json!("baseURL"), json!(true), json!("uri")));
    assert_eq!(listed[1], json!({"type": "env", "names": ["KONG_API_KEY"]}));
    assert_eq!(env.integrations().get(PROVIDER).await.unwrap().unwrap().name, "Kong AI Gateway");

    // Managed config that names the route leaves only the key to ask for.
    env.build(&config(Some(json!({"settings": {"baseURL": kong.url()}})), json!({}))).await;
    assert_eq!(methods().await, [json!({"type": "key", "label": "Kong API key"}), json!({"type": "env", "names": ["KONG_API_KEY"]})]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovers_the_routes_models_with_the_key_in_kongs_apikey_header_and_fills_them_from_the_catalog() {
    let env = setup();
    let kong = route().await;
    *kong.key.lock() = Some(("apikey".into(), "kong-key".into()));
    let config = config(None, json!({}));
    // Entered in /connect with a trailing slash.
    env.connect("kong-key", Some(json!({"baseURL": format!("{}/", kong.url())}))).await;

    let gpt = env.model(&config, "gpt-5").await;
    assert_eq!(kong.requests.lock()[0].0, "/openai/models");
    assert_eq!(kong.header(0, "apikey").as_deref(), Some("kong-key"));
    assert_eq!(kong.header(0, "authorization"), None);
    let catalog = env.build(&config).await;
    let provider = catalog.provider(PROVIDER).unwrap();
    assert_eq!(provider.name, "Kong AI Gateway");
    assert_eq!(provider.integration_id.as_deref(), Some("kong"));
    assert_eq!(provider.package, "@opencode/ai/providers/openai-compatible");
    assert_eq!(provider.activation, oc_ai::catalog::Activation::Enabled);
    let settings = Value::Object(provider.settings.clone().unwrap());
    assert_eq!((settings["baseURL"].clone(), settings["provider"].clone()), (json!(kong.url()), json!("kong")));
    assert_eq!(gpt.model_id, "gpt-5");
    assert_eq!(gpt.name, "GPT-5");
    assert_eq!(gpt.family.as_deref(), Some("gpt"));
    // Kong speaks chat completions upstream, so the catalog's PDF input and freeform tools would be left out.
    assert!(gpt.capabilities.tools);
    assert_eq!((gpt.capabilities.input.clone(), gpt.capabilities.output.clone()), (vec!["text".to_string(), "image".into()], vec!["text".to_string()]));
    assert!(gpt.capabilities.freeform.is_none());
    assert_eq!((gpt.limit.context, gpt.limit.output), (400_000, 128_000));
    assert!(gpt.cost.is_empty());
    assert_eq!(gpt.variants.iter().map(|v| v.id.as_str()).collect::<Vec<_>>(), ["minimal", "low", "medium", "high"]);
    // A provider prefix finds the model in that provider's catalog.
    let claude = env.model(&config, "anthropic/claude-haiku-4-5").await;
    assert_eq!(claude.name, "Claude Haiku 4.5 (latest)");
    assert_eq!((claude.limit.context, claude.limit.output), (200_000, 64_000));
    // An ID the catalog doesn't know gets the defaults a hand-written config model gets.
    let house = env.model(&config, "house-model").await;
    assert_eq!(house.name, "house-model");
    assert_eq!((house.limit.context, house.limit.output), (200_000, 32_000));
    assert_eq!(env.model_ids(&config).await, ["anthropic/claude-haiku-4-5", "gpt-5", "house-model"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sends_the_key_in_kongs_apikey_header_and_leaves_other_tokens_alone() {
    let env = setup();
    let kong = route().await;
    let config = config(None, json!({}));
    env.connect("kong-key", Some(json!({"baseURL": kong.url()}))).await;
    env.model(&config, "gpt-5").await;

    let moved = env.chat_request(&[("authorization", "Bearer kong-key"), ("content-type", "application/json")]).await;
    assert_eq!(moved.get("apikey").map(String::as_str), Some("kong-key"));
    assert!(!moved.contains_key("authorization"));
    assert_eq!(moved.get("content-type").map(String::as_str), Some("application/json"));

    // A session that resolved its model before a switch to another key still sends the key it resolved.
    env.connect("second-key", Some(json!({"baseURL": kong.url()}))).await;
    assert_eq!(env.chat_request(&[("authorization", "Bearer kong-key")]).await.get("apikey").map(String::as_str), Some("kong-key"));
    assert_eq!(env.chat_request(&[("authorization", "Bearer second-key")]).await.get("apikey").map(String::as_str), Some("second-key"));

    // A token from the provider's headers, such as a company sign-in, is not a saved key and stays.
    let kept = env.chat_request(&[("authorization", "Bearer company-token")]).await;
    assert_eq!(kept.get("authorization").map(String::as_str), Some("Bearer company-token"));
    assert!(!kept.contains_key("apikey"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_configured_values_over_the_catalog_and_authenticates_discovery_with_the_configured_headers() {
    let env = setup();
    let kong = route().await;
    *kong.key.lock() = Some(("authorization".into(), "Bearer company-token".into()));
    *kong.models.lock() = (404, json!({"message": "no Route matched with those values"}));
    let config = config(
        Some(json!({
            "settings": {"baseURL": kong.url()},
            "headers": {"Authorization": "Bearer company-token", "X-Team": "payments"},
            "models": {"gpt-5": {"name": "Pinned GPT", "limit": {"output": 1_000}}, "fast": {"modelID": "claude-haiku-4-5"}},
        })),
        json!({}),
    );

    let pinned = env.model(&config, "gpt-5").await;
    let deadline = Instant::now() + Duration::from_secs(60);
    while kong.requests.lock().is_empty() {
        assert!(Instant::now() < deadline, "the route was never asked");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(kong.header(0, "authorization").as_deref(), Some("Bearer company-token"));
    assert_eq!(kong.header(0, "x-team").as_deref(), Some("payments"));
    assert_eq!(pinned.name, "Pinned GPT");
    assert!(pinned.capabilities.tools);
    assert_eq!(pinned.capabilities.input, ["text", "image"]);
    assert_eq!((pinned.limit.context, pinned.limit.output), (400_000, 1_000));
    let fast = env.model(&config, "fast").await;
    assert_eq!(fast.model_id, "claude-haiku-4-5");
    assert_eq!(fast.name, "Claude Haiku 4.5 (latest)");
    assert_eq!((fast.limit.context, fast.limit.output), (200_000, 64_000));
    // No key is saved, so nothing is moved out of Authorization.
    let sent = env.chat_request(&[("authorization", "Bearer company-token")]).await;
    assert_eq!(sent.get("authorization").map(String::as_str), Some("Bearer company-token"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explains_kongs_refusals_and_leaves_upstream_errors_as_they_are() {
    let (status, body) = chat_response(401, json!({"message": "Unauthorized", "request_id": "abc"}));
    assert_eq!(status, 401);
    assert!(body["error"]["message"].as_str().unwrap().contains("Kong AI Gateway refused the request: Unauthorized."));
    // A caller Kong knows but may not use this model needs access, not a new key.
    let (status, body) = chat_response(403, json!({"message": "You cannot consume this service", "request_id": "abc"}));
    assert_eq!(status, 403);
    assert_eq!(body, json!({"error": {"message": "Kong AI Gateway denied access to this model: You cannot consume this service."}}));
    let (_, body) = chat_response(400, json!({"error": {"message": "request body doesn't contain valid prompts"}}));
    assert!(body["error"]["message"].as_str().unwrap().contains("max_request_body_size"));
    // The upstream's own refusal, passed through by AI Proxy, is about Kong's upstream key, not the user's.
    let (_, body) = chat_response(401, json!({"error": {"message": "Incorrect API key provided"}}));
    assert_eq!(body, json!({"error": {"message": "Incorrect API key provided"}}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticates_the_first_discovery_from_config() {
    let env = setup();
    let kong = route().await;
    *kong.key.lock() = Some(("apikey".into(), "config-key".into()));
    let config = config(Some(json!({"settings": {"baseURL": kong.url(), "apiKey": "config-key"}, "headers": {"X-Team": "payments"}})), json!({}));

    env.model(&config, "gpt-5").await;
    assert_eq!(kong.header(0, "apikey").as_deref(), Some("config-key"));
    assert_eq!(kong.header(0, "x-team").as_deref(), Some("payments"));
    // Chat sends the configured key as a bearer token, which goes in the apikey header too.
    assert_eq!(env.chat_request(&[("authorization", "Bearer config-key")]).await.get("apikey").map(String::as_str), Some("config-key"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_sending_the_key_as_a_bearer_token_for_a_provider_written_with_its_own_package() {
    let env = setup();
    let kong = route().await;
    // A `providers.kong` written by hand before Kong was built in, for a route that takes a bearer token.
    let config = config(
        Some(json!({"package": "@opencode/ai/providers/openai-compatible", "settings": {"baseURL": kong.url(), "apiKey": "config-key"}, "models": {"gpt-5": {}}})),
        json!({}),
    );
    env.model(&config, "gpt-5").await;

    let configured = env.chat_request(&[("authorization", "Bearer config-key")]).await;
    assert_eq!(configured.get("authorization").map(String::as_str), Some("Bearer config-key"));
    assert!(!configured.contains_key("apikey"));
    // So does a key saved in /connect.
    env.connect("saved-key", None).await;
    let saved = env.chat_request(&[("authorization", "Bearer saved-key")]).await;
    assert_eq!(saved.get("authorization").map(String::as_str), Some("Bearer saved-key"));
    assert!(!saved.contains_key("apikey"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovers_with_a_bearer_token_for_a_provider_written_with_its_own_package() {
    let env = setup();
    let kong = route().await;
    *kong.key.lock() = Some(("authorization".into(), "Bearer config-key".into()));
    let config = config(Some(json!({"package": "@opencode/ai/providers/openai-compatible", "settings": {"baseURL": kong.url(), "apiKey": "config-key"}})), json!({}));

    env.model(&config, "house-model").await;
    assert_eq!(kong.header(0, "apikey"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serves_configured_models_with_kongs_package_before_the_first_discovery_ends() {
    let env = setup();
    // Nothing listens there.
    let config = config(Some(json!({"settings": {"baseURL": "http://127.0.0.1:9/openai"}, "models": {"gpt-5": {}}})), json!({}));
    let catalog = env.build(&config).await;
    let provider = catalog.provider(PROVIDER).unwrap();
    assert_eq!(provider.package, "@opencode/ai/providers/openai-compatible");
    assert_eq!(provider.settings.as_ref().unwrap()["baseURL"], json!("http://127.0.0.1:9/openai"));
    assert_eq!(env.model(&config, "gpt-5").await.name, "GPT-5");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asks_for_a_new_key_when_kong_rejects_one_that_worked() {
    let env = setup();
    env.plugins.kong.set_interval(Duration::from_millis(300));
    let kong = route().await;
    *kong.key.lock() = Some(("apikey".into(), "kong-key".into()));
    let config = config(None, json!({}));
    env.connect("kong-key", Some(json!({"baseURL": kong.url()}))).await;
    env.model(&config, "gpt-5").await;

    *kong.key.lock() = Some(("apikey".into(), "kong-new".into()));
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        env.build(&config).await;
        let integration = env.integrations().get(PROVIDER).await.unwrap().unwrap();
        if let Some(status) = integration.connections.first().map(|c| c.to_json()).and_then(|c| c.get("status").cloned()) {
            break status;
        }
        assert!(Instant::now() < deadline, "no status");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(status, json!({"status": "needs_auth", "message": "Kong rejected the API key (HTTP 401): Invalid authentication credentials"}));
    assert!(env.until(&config, |ids| ids.is_empty()).await.is_empty());

    env.connect("kong-new", Some(json!({"baseURL": kong.url()}))).await;
    env.model(&config, "gpt-5").await;
}

/// A throwaway program that prints `output`: a shell script, or a batch file on Windows.
fn script(dir: &std::path::Path, output: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        let path = dir.join("token.cmd");
        std::fs::write(&path, format!("@echo off\r\necho {output}\r\n")).unwrap();
        vec![path.display().to_string()]
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("token.sh");
        std::fs::write(&path, format!("#!/bin/sh\nprintf '%s' '{output}'\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        vec![path.display().to_string()]
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticates_discovery_with_the_identity_the_provider_names_as_chat_does() {
    let env = setup();
    let dir = tempfile::tempdir().unwrap();
    let kong = route().await;
    *kong.key.lock() = Some(("authorization".into(), "Bearer corp-token".into()));
    let config = config(
        Some(json!({"identity": "corp", "settings": {"baseURL": kong.url()}, "headers": {"X-Tenant": "platform"}})),
        json!({"identities": {"corp": {"type": "command", "name": "Corp SSO", "command": script(dir.path(), "corp-token")}}}),
    );
    // Chat ignores a saved key once the provider names an identity, so discovery must too.
    env.connect("kong-key", Some(json!({"baseURL": kong.url()}))).await;

    env.model(&config, "gpt-5").await;
    assert_eq!(kong.header(0, "authorization").as_deref(), Some("Bearer corp-token"));
    assert_eq!(kong.header(0, "x-tenant").as_deref(), Some("platform"));
    assert_eq!(kong.header(0, "apikey"), None);
}

/// `identityHeaders`: `{identity:corp}` in a header a route reads instead of Authorization, and in Authorization with
/// another scheme. Either way chat sends that header and no bearer token of its own, and so does discovery.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sends_chats_identity_headers_in_discovery() {
    for (configured, sent) in [
        (json!({"X-Corp-Token": "{identity:corp}"}), ("x-corp-token", "corp-token")),
        (json!({"Authorization": "Token {identity:corp}"}), ("authorization", "Token corp-token")),
    ] {
        let env = setup();
        let dir = tempfile::tempdir().unwrap();
        let kong = route().await;
        let config = config(
            Some(json!({"identity": "corp", "settings": {"baseURL": kong.url()}, "headers": configured})),
            json!({"identities": {"corp": {"type": "command", "name": "Corp SSO", "command": script(dir.path(), "corp-token")}}}),
        );
        env.model(&config, "gpt-5").await;
        let pick = |index: usize| {
            ["authorization", "x-corp-token", "apikey"].into_iter().filter_map(|name| Some((name, kong.header(index, name)?))).collect::<Vec<_>>()
        };
        assert_eq!(pick(0), [(sent.0, sent.1.to_string())]);
        // What chat sends: the resolver's headers for the model.
        let catalog = env.build(&config).await;
        let prepared = env.models.prepare(Some(KEY), &catalog, PROVIDER, "gpt-5", None).await.unwrap();
        let headers = prepared.options.identity.and_then(|i| i.headers).unwrap_or_default();
        let chat: Vec<(String, String)> = headers.into_iter().map(|(k, v)| (k.to_ascii_lowercase(), v)).collect();
        assert_eq!(chat, [(sent.0.to_string(), sent.1.to_string())]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drops_the_discovered_models_while_the_providers_identity_is_signed_out() {
    let env = setup();
    let kong = route().await;
    *kong.key.lock() = Some(("authorization".into(), "Bearer corp-token".into()));
    let identity = json!({"issuer": "https://sso.corp.test", "client_id": "opencode"});
    let config = config(
        Some(json!({"identity": "corp", "settings": {"baseURL": kong.url()}, "models": {"team-model": {"name": "Team model"}}})),
        json!({"identities": {"corp": {"type": "oidc", "name": "Corp SSO", "issuer": "https://sso.corp.test", "client_id": "opencode"}}}),
    );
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
    env.model(&config, "gpt-5").await;

    // Only the discovered models go; the one written in config stays.
    env.integrations().remove_connection(&stored).await.unwrap();
    assert_eq!(env.until(&config, |ids| ids.len() == 1).await, ["team-model"]);

    sign_in().await;
    env.model(&config, "gpt-5").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offers_only_the_identitys_sign_in_in_connect_when_the_provider_names_one() {
    let env = setup();
    let kong = route().await;
    let config = config(
        Some(json!({"identity": "corp", "settings": {"baseURL": kong.url()}})),
        json!({"identities": {"corp": {"type": "oidc", "name": "Corp SSO", "issuer": "https://sso.corp.test", "client_id": "x"}}}),
    );
    env.build(&config).await;
    let integration = env.integrations().get(PROVIDER).await.unwrap().unwrap();
    assert_eq!(integration.name, "Kong AI Gateway");
    let methods: Vec<Value> = integration.methods.iter().map(|m| m.to_json()).collect();
    assert_eq!(methods.len(), 1, "{methods:?}");
    assert_eq!((methods[0]["type"].clone(), methods[0]["label"].clone()), (json!("oauth"), json!("Sign in with Corp SSO")));
}
