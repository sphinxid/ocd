//! Gateway discovery on 2.6.4 (`provider-discovery.test.ts`, #70197 #71244 #71750 #71752 #71756 #71758): a provider
//! config gives `discovery` lists the models its gateway serves, authenticated as chat is. The gateways are stand-ins
//! on 127.0.0.1; a command identity runs a throwaway script the test writes. "models.dev" is a slice config adds.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use oc_ai::catalog::{Catalog, ModelInfo};
use oc_ai::credentials::store::CreateCredential;
use oc_ai::credentials::{CredentialValue, Integrations};
use oc_config::schema::{Entry, Info};
use oc_core::models::Models;
use oc_core::plugins::Plugins;
use parking_lot::Mutex;
use serde_json::{Value, json};

const KEY: &str = "/loc";
const PROVIDER: &str = "acme-ai";

#[derive(Clone)]
struct Reply {
    status: u16,
    body: Value,
    /// Held until the test lets it go.
    gate: Option<Arc<tokio::sync::Semaphore>>,
}

impl Reply {
    fn new(status: u16, body: Value) -> Self {
        Reply { status, body, gate: None }
    }
}

/// An in-house gateway. `replies` answers a path; the OpenAI-style list pages two models at a time.
struct Gateway {
    origin: String,
    list: Mutex<Vec<Value>>,
    replies: Mutex<HashMap<String, Reply>>,
    requests: Mutex<Vec<(String, HeaderMap)>>,
}

async fn answer(State(gateway): State<Arc<Gateway>>, uri: OriginalUri, headers: HeaderMap) -> Response {
    let path = uri.0.path().to_string();
    let query = uri.0.query().map(|q| format!("?{q}")).unwrap_or_default();
    gateway.requests.lock().push((format!("{path}{query}"), headers));
    let reply = gateway.replies.lock().get(&path).cloned();
    if let Some(reply) = reply {
        if let Some(gate) = &reply.gate {
            let _ = gate.acquire().await;
        }
        let reply = gateway.replies.lock().get(&path).cloned().unwrap_or(reply);
        return (StatusCode::from_u16(reply.status).unwrap(), Json(reply.body)).into_response();
    }
    if path != "/v1/models" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let after = url::form_urlencoded::parse(uri.0.query().unwrap_or("").as_bytes()).find(|(k, _)| k == "after").map(|(_, v)| v.into_owned());
    let list = gateway.list.lock().clone();
    let start = after.map(|after| list.iter().position(|item| item["id"] == after.as_str()).map(|i| i + 1).unwrap_or(0)).unwrap_or(0);
    let data: Vec<Value> = list.iter().skip(start).take(2).cloned().collect();
    let last = data.last().and_then(|item| item["id"].as_str()).map(String::from);
    Json(json!({"object": "list", "data": data, "has_more": start + 2 < list.len(), "last_id": last})).into_response()
}

async fn gateway() -> Arc<Gateway> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = Arc::new(Gateway {
        origin: format!("http://{}", listener.local_addr().unwrap()),
        list: Mutex::new(vec![
            json!({"id": "openai/gpt-6-astra", "object": "model", "owned_by": "openai"}),
            json!({"id": "claude-sonnet-5-5", "object": "model", "owned_by": "anthropic"}),
            json!({"id": "acme-coder", "object": "model", "owned_by": "acme"}),
            json!({"id": "text-embedding-3-small", "object": "model", "owned_by": "openai"}),
        ]),
        replies: Mutex::default(),
        requests: Mutex::default(),
    });
    let app = Router::new().fallback(answer).with_state(gateway.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    gateway
}

impl Gateway {
    fn paths(&self) -> Vec<String> {
        self.requests.lock().iter().map(|(path, _)| path.clone()).collect()
    }

    fn header(&self, index: usize, name: &str) -> Option<String> {
        self.requests.lock().get(index).and_then(|(_, h)| h.get(name)).and_then(|v| v.to_str().ok()).map(String::from)
    }

    fn last_header(&self, name: &str) -> Option<String> {
        self.requests.lock().last().and_then(|(_, h)| h.get(name)).and_then(|v| v.to_str().ok()).map(String::from)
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

/// The acme provider: an OpenAI-compatible gateway that lists its models at `/v1/models`.
fn acme(origin: &str, patch: Value) -> Value {
    let mut provider = json!({
        "name": "Acme AI",
        "package": "@opencode/ai/providers/openai-compatible",
        "settings": {"baseURL": format!("{origin}/v1")},
        "discovery": {"format": "openai", "path": "/v1/models"},
    });
    for (key, value) in patch.as_object().unwrap() {
        provider[key] = value.clone();
    }
    provider
}

fn config(info: Value) -> Vec<Entry> {
    vec![Entry::document(None, Info::from_value(&info).expect("config document"))]
}

impl Env {
    fn integrations(&self) -> Arc<Integrations> {
        self.models.integrations_for(Some(KEY))
    }

    async fn build(&self, config: &[Entry]) -> Catalog {
        self.models.catalog_at(config, Some(KEY)).await.unwrap()
    }

    async fn model_ids(&self, config: &[Entry], provider: &str) -> Vec<String> {
        let catalog = self.build(config).await;
        let mut ids: Vec<String> = catalog.provider_models(provider).into_iter().map(|m| m.id.clone()).collect();
        ids.sort();
        ids
    }

    /// Builds the catalog until `done` holds for the provider's model IDs, for up to a minute.
    async fn until(&self, config: &[Entry], provider: &str, done: impl Fn(&[String]) -> bool) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let ids = self.model_ids(config, provider).await;
            if done(&ids) {
                return ids;
            }
            assert!(Instant::now() < deadline, "timed out, last {ids:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Builds the catalog until the model is there (discovery runs in the background), for up to a minute.
    async fn discovered(&self, config: &[Entry], id: &str) -> ModelInfo {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(model) = self.build(config).await.model(PROVIDER, id) {
                return model.clone();
            }
            assert!(Instant::now() < deadline, "{id} was never discovered");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn save(&self, integration: &str, value: CredentialValue) -> String {
        let input = CreateCredential { id: None, integration_id: integration.into(), value, label: None, activate: Some(true) };
        self.models.integrations.store().create(input).await.unwrap().id
    }

    async fn save_key(&self, key: &str) -> String {
        self.save(PROVIDER, CredentialValue::Key { key: key.into(), metadata: None }).await
    }

    async fn status(&self, provider: &str) -> Option<Value> {
        let integration = self.integrations().get(provider).await.unwrap()?;
        integration.connections.first().map(|c| c.to_json()).and_then(|c| c.get("status").cloned())
    }

    async fn until_status(&self, config: &[Entry], provider: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            self.build(config).await;
            if let Some(status) = self.status(provider).await {
                return status;
            }
            assert!(Instant::now() < deadline, "no status");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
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

fn command_identity(dir: &std::path::Path) -> Value {
    json!({"type": "command", "name": "Acme SSO", "command": script(dir, "acme-jwt")})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lists_an_in_house_gateways_models_with_the_identitys_token_and_known_metadata() {
    let env = setup();
    let dir = tempfile::tempdir().unwrap();
    let acme_gateway = gateway().await;
    let mut providers = json!({});
    providers[PROVIDER] = acme(
        &acme_gateway.origin,
        json!({"identity": "acme", "models": {"acme-coder": {"name": "Acme Coder", "limit": {"context": 131_072, "output": 16_384}}}}),
    );
    let config = config(json!({"identities": {"acme": command_identity(dir.path())}, "providers": providers}));

    env.until(&config, PROVIDER, |ids| ids.len() == 3).await;
    assert_eq!(acme_gateway.paths(), ["/v1/models", "/v1/models?after=claude-sonnet-5-5"]);
    // The embedding model isn't offered: models.dev says it isn't a chat model.
    assert_eq!(env.model_ids(&config, PROVIDER).await, ["acme-coder", "claude-sonnet-5-5", "openai/gpt-6-astra"]);
    assert_eq!(acme_gateway.header(0, "authorization").as_deref(), Some("Bearer acme-jwt"));
    let astra = env.discovered(&config, "openai/gpt-6-astra").await;
    assert_eq!(astra.model_id, "openai/gpt-6-astra");
    assert_eq!(astra.name, "GPT-6 Astra");
    // Filled from the bundled models.dev entry, as from the maker's.
    assert_eq!(astra.family.as_deref(), Some("gpt-astra"));
    // An OpenAI-compatible gateway carries text and images (PDFs only when it says so); the maker's word on
    // temperature stays.
    assert_eq!(serde_json::to_value(&astra.capabilities).unwrap(), json!({"tools": true, "input": ["text", "image"], "output": ["text"], "temperature": false}));
    assert_eq!((astra.limit.context, astra.limit.input, astra.limit.output), (1_050_000, Some(922_000), 128_000));
    // The maker's price is not necessarily the gateway's.
    assert!(astra.cost.is_empty());
    // Its maker's reasoning efforts.
    let efforts: Vec<&str> = astra.variants.iter().map(|v| v.id.as_str()).collect();
    assert!(efforts.contains(&"low") && efforts.contains(&"high"), "{efforts:?}");
    // Nobody describes it but config, so tools stay on and only text goes in.
    let coder = env.discovered(&config, "acme-coder").await;
    assert_eq!(coder.name, "Acme Coder");
    assert_eq!(serde_json::to_value(&coder.capabilities).unwrap(), json!({"tools": true, "input": ["text"], "output": ["text"]}));
    assert_eq!((coder.limit.context, coder.limit.output), (131_072, 16_384));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fills_an_identitys_token_into_a_header_that_names_it_instead_of_the_bearer_token() {
    let env = setup();
    let dir = tempfile::tempdir().unwrap();
    let acme_gateway = gateway().await;
    let config = config(json!({
        "identities": {"acme": command_identity(dir.path())},
        "providers": {PROVIDER: acme(&acme_gateway.origin, json!({"identity": "acme", "headers": {"x-acme-token": "{identity:acme}"}}))},
    }));

    env.discovered(&config, "acme-coder").await;
    assert_eq!(acme_gateway.header(0, "x-acme-token").as_deref(), Some("acme-jwt"));
    assert_eq!(acme_gateway.header(0, "authorization"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_configured_models_on_sign_out_and_discovers_the_next_accounts_models_on_sign_in() {
    let env = setup();
    let acme_gateway = gateway().await;
    let identity = json!({"issuer": "https://sso.acme.test", "client_id": "opencode"});
    let mut oidc = json!({"type": "oidc", "name": "Acme SSO"});
    oidc.as_object_mut().unwrap().extend(identity.as_object().unwrap().clone());
    let config = config(json!({
        "identities": {"acme": oidc},
        "providers": {PROVIDER: acme(&acme_gateway.origin, json!({"identity": "acme", "models": {"team-model": {"name": "Team model"}}}))},
    }));
    let (env_ref, identity_ref) = (&env, &identity);
    let sign_in = move |access: &'static str| {
        let (env, identity) = (env_ref, identity_ref);
        let value = CredentialValue::Oauth {
            method_id: oc_core::identity::METHOD.into(),
            access: access.into(),
            refresh: "acme-refresh".into(),
            expires: 0,
            metadata: identity.as_object().cloned(),
        };
        let integration = oc_core::identity::integration_id("acme");
        async move { env.save(&integration, value).await }
    };
    let stored = sign_in("acme-jwt").await;

    env.discovered(&config, "openai/gpt-6-astra").await;
    assert_eq!(acme_gateway.last_header("authorization").as_deref(), Some("Bearer acme-jwt"));

    env.integrations().remove_connection(&stored).await.unwrap();
    assert_eq!(env.until(&config, PROVIDER, |ids| ids.len() == 1).await, ["team-model"]);

    *acme_gateway.list.lock() = vec![json!({"id": "new-model"})];
    sign_in("new-jwt").await;
    assert_eq!(env.until(&config, PROVIDER, |ids| ids.len() > 1).await, ["new-model", "team-model"]);
    assert_eq!(acme_gateway.last_header("authorization").as_deref(), Some("Bearer new-jwt"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticates_with_a_saved_key_and_the_providers_headers_at_the_configured_path() {
    let env = setup();
    let acme_gateway = gateway().await;
    acme_gateway.replies.lock().insert(
        "/internal/catalog".into(),
        Reply::new(200, json!({"data": [{"id": "acme-coder"}, {"id": "acme-coder"}, {"id": ""}, {"object": "model"}]})),
    );
    let origin = &acme_gateway.origin;
    let config = config(json!({"providers": {PROVIDER: acme(origin, json!({
        "settings": {"baseURL": format!("{origin}/v1"), "apiKey": "sk-config"},
        "headers": {"x-acme-team": "platform"},
        "discovery": {"format": "openai", "path": "/internal/catalog?team=platform"},
    }))}}));
    env.save_key("sk-saved").await;

    env.discovered(&config, "acme-coder").await;
    assert_eq!(acme_gateway.paths()[0], "/internal/catalog?team=platform");
    assert_eq!(acme_gateway.header(0, "authorization").as_deref(), Some("Bearer sk-saved"));
    assert_eq!(acme_gateway.header(0, "x-acme-team").as_deref(), Some("platform"));
    assert_eq!(env.model_ids(&config, PROVIDER).await, ["acme-coder"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn never_takes_a_path_that_leaves_the_host() {
    // URL parsing reads a backslash as a slash and drops tabs, so each of these names another host.
    for path in ["//other.test/v1/models", "/\\other.test/v1/models", "/\t/other.test/v1/models", "v1/models"] {
        let info = json!({"providers": {PROVIDER: {"discovery": {"format": "openai", "path": path}}}});
        assert!(Info::from_value(&info).is_none(), "{path:?}");
    }
    let info = json!({"providers": {PROVIDER: {"discovery": {"format": "graphql"}}}});
    assert!(Info::from_value(&info).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_limits_modalities_tool_support_and_prices_from_an_openrouter_shaped_list() {
    let env = setup();
    let acme_gateway = gateway().await;
    acme_gateway.replies.lock().insert(
        "/v1/models".into(),
        Reply::new(
            200,
            json!({"data": [
                {
                    "id": "acme/vision-coder",
                    "context_length": 200_000,
                    "max_output_tokens": 32_000,
                    "architecture": {"input_modalities": ["text", "image", "file"], "output_modalities": ["text"]},
                    "supported_parameters": ["tools", "reasoning"],
                    "reasoning": {"supported_efforts": null},
                    "pricing": {"prompt": "0.000002", "completion": "0.000008", "input_cache_read": "0.0000005"},
                },
                {"id": "acme/plain", "supported_parameters": ["temperature"]},
                {"id": "openai/gpt-6-astra", "reasoning": {"supported_efforts": ["xhigh"]}},
                {"id": "acme/painter", "architecture": {"output_modalities": ["image"]}},
            ]}),
        ),
    );
    let mut providers = json!({});
    providers[PROVIDER] = acme(&acme_gateway.origin, json!({"discovery": {"format": "openrouter"}}));
    let config = config(json!({"providers": providers}));

    let coder = env.discovered(&config, "acme/vision-coder").await;
    assert_eq!(serde_json::to_value(&coder.capabilities).unwrap(), json!({"tools": true, "input": ["text", "image", "pdf"], "output": ["text"]}));
    assert_eq!((coder.limit.context, coder.limit.output), (200_000, 32_000));
    assert_eq!(serde_json::to_value(&coder.cost).unwrap(), json!([{"input": 2, "output": 8, "cache": {"read": 0.5, "write": 2}}]));
    assert!(!coder.variants.is_empty());
    let plain = env.discovered(&config, "acme/plain").await;
    assert!(!plain.capabilities.tools);
    assert_eq!(plain.capabilities.input, ["text"]);
    let astra = env.discovered(&config, "openai/gpt-6-astra").await;
    assert_eq!(serde_json::to_value(&astra.variants).unwrap(), json!([{"id": "xhigh", "settings": {"reasoningEffort": "xhigh"}}]));
    assert_eq!(env.model_ids(&config, PROVIDER).await, ["acme/plain", "acme/vision-coder", "openai/gpt-6-astra"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uses_openrouters_supported_efforts_ahead_of_the_makers_variants_behind_explicit_config() {
    let env = setup();
    let acme_gateway = gateway().await;
    let id = "deepseek/deepseek-v4-pro";
    *acme_gateway.list.lock() = vec![
        json!({"id": id, "supported_parameters": ["tools", "reasoning"], "reasoning": {"supported_efforts": ["none", "high", "xhigh"]}}),
        json!({"id": "pinned", "reasoning": {"supported_efforts": ["high"]}}),
    ];
    let config = config(json!({"providers": {
        "deepseek": {
            "models": {"deepseek-v4-pro": {"variants": [{"id": "none"}, {"id": "low"}, {"id": "high"}, {"id": "max"}]}},
        },
        PROVIDER: acme(&acme_gateway.origin, json!({
            "package": "@opencode/ai/providers/openrouter",
            "discovery": {"format": "openrouter"},
            "models": {"pinned": {"capabilities": {"reasoning": {"supported": true, "effort": ["low"]}}}},
        })),
    }}));

    let effort = |e: &str| json!({"id": e, "settings": {"reasoning": {"effort": e}}});
    let model = env.discovered(&config, id).await;
    assert_eq!(serde_json::to_value(&model.variants).unwrap(), json!([effort("none"), effort("high"), effort("xhigh")]));
    let pinned = env.discovered(&config, "pinned").await;
    assert_eq!(serde_json::to_value(&pinned.variants).unwrap(), json!([effort("low")]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_litellms_model_info_and_its_plain_list_when_the_key_cant_read_model_info() {
    let env = setup();
    let acme_gateway = gateway().await;
    let info = |name: &str, model_info: Value| json!({"model_name": name, "model_info": model_info});
    acme_gateway.replies.lock().insert(
        "/v1/model/info".into(),
        Reply::new(
            200,
            json!({"data": [
                info("coder", json!({
                    "mode": "chat", "max_input_tokens": 200_000, "max_output_tokens": 64_000,
                    "supports_function_calling": true, "supports_vision": true,
                    "input_cost_per_token": 0.000003, "output_cost_per_token": 0.000015,
                })),
                // A second deployment of the same name, with a smaller window and no vision.
                info("coder", json!({"mode": "chat", "max_input_tokens": 128_000, "supports_function_calling": true, "supports_vision": false})),
                info("openai/gpt-6-astra", json!({"mode": "chat", "supports_reasoning": true})),
                info("openai/gpt-6-astra", json!({"mode": "chat", "supports_reasoning": false})),
                info("embedder", json!({"mode": "embedding"})),
            ]}),
        ),
    );
    let mut providers = json!({});
    providers[PROVIDER] = acme(&acme_gateway.origin, json!({"discovery": {"format": "litellm"}}));
    let first = config(json!({"providers": providers.clone()}));

    let coder = env.discovered(&first, "coder").await;
    assert!(coder.capabilities.tools);
    assert_eq!(coder.capabilities.input, ["text"]);
    assert_eq!((coder.limit.context, coder.limit.output), (128_000, 64_000));
    assert_eq!(serde_json::to_value(&coder.cost).unwrap(), json!([{"input": 3, "output": 15, "cache": {"read": 3, "write": 3}}]));
    assert!(env.discovered(&first, "openai/gpt-6-astra").await.variants.is_empty());
    assert_eq!(env.model_ids(&first, PROVIDER).await, ["coder", "openai/gpt-6-astra"]);

    acme_gateway.replies.lock().insert("/v1/model/info".into(), Reply::new(404, json!({})));
    acme_gateway.replies.lock().insert("/v1/models".into(), Reply::new(200, json!({"data": [{"id": "coder"}, {"id": "other"}]})));
    providers[PROVIDER] = acme(&acme_gateway.origin, json!({"discovery": {"format": "litellm"}, "headers": {"x-key-scope": "inference"}}));
    let next = config(json!({"providers": providers}));
    assert_eq!(env.until(&next, PROVIDER, |ids| ids.iter().any(|id| id == "other")).await, ["coder", "other"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refreshes_models_after_each_interval() {
    let env = setup();
    env.plugins.gateway.set_interval(Duration::from_millis(300));
    let acme_gateway = gateway().await;
    *acme_gateway.list.lock() = vec![json!({"id": "model-1"})];
    let config = config(json!({"providers": {PROVIDER: acme(&acme_gateway.origin, json!({}))}}));
    assert_eq!(env.until(&config, PROVIDER, |ids| !ids.is_empty()).await, ["model-1"]);

    for id in ["model-2", "model-3"] {
        *acme_gateway.list.lock() = vec![json!({"id": id})];
        assert_eq!(env.until(&config, PROVIDER, |ids| ids == [id]).await, [id]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_the_last_list_while_the_gateway_is_unavailable() {
    let env = setup();
    env.plugins.gateway.set_interval(Duration::from_millis(300));
    let acme_gateway = gateway().await;
    let config = config(json!({"providers": {PROVIDER: acme(&acme_gateway.origin, json!({}))}}));
    let before = env.until(&config, PROVIDER, |ids| ids.len() == 3).await;

    acme_gateway.replies.lock().insert("/v1/models".into(), Reply::new(502, json!({"error": {"message": "bad gateway"}})));
    let sent = acme_gateway.requests.lock().len();
    // The shared cache retries a 502 three times before keeping its last good value.
    let deadline = Instant::now() + Duration::from_secs(60);
    while acme_gateway.requests.lock().len() - sent < 4 {
        assert!(Instant::now() < deadline, "the gateway was never retried");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(env.model_ids(&config, PROVIDER).await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asks_for_a_new_key_when_the_gateway_refuses_it_keeping_configured_models() {
    let env = setup();
    let acme_gateway = gateway().await;
    acme_gateway.replies.lock().insert("/v1/models".into(), Reply::new(401, json!({"error": {"message": "invalid key"}})));
    let config = config(json!({"providers": {PROVIDER: acme(&acme_gateway.origin, json!({"models": {"pinned": {}}}))}}));
    env.save_key("sk-revoked").await;

    let status = env.until_status(&config, PROVIDER).await;
    assert_eq!(status, json!({"status": "needs_auth", "message": "The gateway refused to list models (HTTP 401)"}));
    assert_eq!(env.model_ids(&config, PROVIDER).await, ["pinned"]);

    acme_gateway.replies.lock().remove("/v1/models");
    env.save_key("sk-new").await;
    env.discovered(&config, "openai/gpt-6-astra").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asks_for_a_new_key_when_the_gateway_refuses_one_that_worked() {
    let env = setup();
    env.plugins.gateway.set_interval(Duration::from_millis(300));
    let acme_gateway = gateway().await;
    let config = config(json!({"providers": {PROVIDER: acme(&acme_gateway.origin, json!({"models": {"pinned": {}}}))}}));
    env.save_key("sk-key").await;
    env.discovered(&config, "openai/gpt-6-astra").await;

    acme_gateway.replies.lock().insert("/v1/models".into(), Reply::new(401, json!({"error": {"message": "invalid key"}})));
    let status = env.until_status(&config, PROVIDER).await;
    assert_eq!(status, json!({"status": "needs_auth", "message": "The gateway refused to list models (HTTP 401)"}));
    // The last list isn't kept for a refused key, as the gateway would refuse its chat too.
    assert_eq!(env.until(&config, PROVIDER, |ids| ids.len() == 1).await, ["pinned"]);

    acme_gateway.replies.lock().remove("/v1/models");
    env.save_key("sk-new").await;
    env.discovered(&config, "openai/gpt-6-astra").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publishes_a_healthy_gateways_models_while_another_request_is_still_pending() {
    let env = setup();
    let healthy = gateway().await;
    let slow = gateway().await;
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    *healthy.list.lock() = vec![json!({"id": "ready"})];
    slow.replies.lock().insert("/v1/models".into(), Reply { status: 200, body: json!({"data": [{"id": "late"}]}), gate: Some(gate.clone()) });
    let config = config(json!({"providers": {PROVIDER: acme(&healthy.origin, json!({})), "slow": acme(&slow.origin, json!({}))}}));

    env.until(&config, PROVIDER, |ids| ids == ["ready"]).await;
    assert!(env.model_ids(&config, "slow").await.is_empty());
    gate.add_permits(1);
    assert_eq!(env.until(&config, "slow", |ids| !ids.is_empty()).await, ["late"]);
    assert_eq!(env.model_ids(&config, PROVIDER).await, ["ready"]);
    assert_eq!(healthy.requests.lock().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ignores_late_lists_after_discovery_changes_or_is_removed() {
    let env = setup();
    let old = gateway().await;
    let current = gateway().await;
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    old.replies.lock().insert("/v1/models".into(), Reply { status: 200, body: json!({"data": [{"id": "stale"}]}), gate: Some(gate.clone()) });
    *current.list.lock() = vec![json!({"id": "current"})];
    let first = config(json!({"providers": {PROVIDER: acme(&old.origin, json!({})), "other": acme(&old.origin, json!({}))}}));
    env.build(&first).await;
    let deadline = Instant::now() + Duration::from_secs(60);
    while old.requests.lock().len() < 2 {
        assert!(Instant::now() < deadline, "the old gateway was never asked");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let next = config(json!({"providers": {PROVIDER: acme(&current.origin, json!({})), "other": {"settings": {"baseURL": old.origin}}}}));
    env.until(&next, PROVIDER, |ids| ids == ["current"]).await;
    gate.add_permits(2);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.model_ids(&next, PROVIDER).await, ["current"]);
    assert!(env.build(&next).await.model("other", "stale").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clears_another_gateways_list_when_the_base_url_changes() {
    let env = setup();
    let first = gateway().await;
    let second = gateway().await;
    *second.list.lock() = vec![json!({"id": "second-model"})];
    let before = config(json!({"providers": {PROVIDER: acme(&first.origin, json!({}))}}));
    env.until(&before, PROVIDER, |ids| ids.len() == 3).await;

    let after = config(json!({"providers": {PROVIDER: acme(&second.origin, json!({}))}}));
    // Never the two lists mixed: the first gateway's models go once the second's list loads.
    let ids = env.until(&after, PROVIDER, |ids| ids.iter().any(|id| id == "second-model")).await;
    assert_eq!(ids, ["second-model"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaves_gateways_that_discover_in_their_own_plugin_alone() {
    let env = setup();
    let acme_gateway = gateway().await;
    // LiteLLM's own plugin lists its models; the gateway discovery plugin never asks for the declared list.
    let discovery = json!({"discovery": {"format": "openai", "path": "/gateway/list"}});
    let config = config(json!({"providers": {"litellm": acme(&acme_gateway.origin, discovery)}}));
    env.build(&config).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    env.build(&config).await;
    assert!(acme_gateway.paths().iter().all(|path| !path.starts_with("/gateway/list")), "{:?}", acme_gateway.paths());
}

/// #71024: a provider config adds without a name of its own takes the name of the integration sharing its ID; one
/// with its own name keeps it, and `Provider.get` keeps its ID as its name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn names_a_provider_without_a_name_after_the_integration_sharing_its_id() {
    let env = setup();
    let config = config(json!({"providers": {
        "gateway": {"settings": {"baseURL": "http://127.0.0.1:9", "apiKey": "sk"}, "package": "@opencode/ai/providers/openai-compatible", "models": {"m": {}}},
        "named": {"name": "Own name", "settings": {"apiKey": "sk"}, "package": "@opencode/ai/providers/openai-compatible", "models": {"m": {}}},
    }}));
    env.build(&config).await;
    env.integrations().update("gateway", |r| r.name = "Gateway".into());
    env.integrations().update("named", |r| r.name = "Integration name".into());
    let catalog = env.build(&config).await;
    let names: HashMap<String, String> = catalog.available_providers().into_iter().map(|p| (p.id.clone(), p.name.clone())).collect();
    assert_eq!(names.get("gateway").map(String::as_str), Some("Gateway"));
    assert_eq!(names.get("named").map(String::as_str), Some("Own name"));
    assert_eq!(catalog.provider("gateway").unwrap().name, "gateway");
}
