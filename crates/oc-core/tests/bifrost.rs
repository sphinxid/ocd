//! The Bifrost provider on 2.6.4 (`provider-bifrost.test.ts`, #70178 #71229), behind the `bifrost` flag: a
//! self-hosted Bifrost gateway that lists a virtual key's models at `/v1/models`, four to a page, is a stand-in on
//! 127.0.0.1; "models.dev" is the bundled catalog, whose `chat-latest`, `gpt-5.2`, `claude-haiku-4-5` and
//! `gemini-3.1-pro-preview` stand for upstream's `gpt-4o`, `o3`, `claude-sonnet-4-5` and `gemini-2.5-pro` (the bundled
//! catalog drops deprecated models, and lists no `claude-sonnet-4-5`).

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
const PROVIDER: &str = "bifrost";

/// Tests read `BIFROST_*` while some set them: those run alone.
static ENV: parking_lot::RwLock<()> = parking_lot::const_rwlock(());

/// What Bifrost's `GET /v1/models` answers: the upstreams' models by `<provider>/<model>`, with the limits and per-token
/// prices from Bifrost's own catalog where it has them.
fn listed() -> Vec<Value> {
    vec![
        json!({"id": "openai/chat-latest", "normalized_name": "Chat Latest", "context_length": 128_000, "max_input_tokens": 111_616, "max_output_tokens": 16_384,
               "pricing": {"prompt": "0.0000025000", "completion": "0.0000100000", "input_cache_read": "0.0000012500"}}),
        json!({"id": "openai/gpt-5.2", "context_length": 190_000, "max_output_tokens": 90_000}),
        json!({"id": "anthropic/claude-haiku-4-5", "context_length": 200_000, "max_output_tokens": 64_000,
               "pricing": {"prompt": "0.0000030000", "completion": "0.0000150000", "input_cache_read": "0.0000003000", "input_cache_write": "0.0000037500"}}),
        json!({"id": "gemini/gemini-3.1-pro-preview", "context_length": 1_048_576, "max_output_tokens": 65_536}),
        json!({"id": "openai/text-embedding-3-small", "context_length": 8_191}),
        json!({"id": "vllm/qwen-coder", "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]}}),
        json!({"id": "vllm/bge-embed"}),
        json!({"id": "openai/sora-2", "architecture": {"output_modalities": ["video"]}}),
        json!({"object": "model"}),
    ]
}

struct Gateway {
    origin: String,
    /// Replaces the paged catalog when set.
    reply: Mutex<Option<(u16, Value)>>,
    requests: Mutex<Vec<(String, HeaderMap)>>,
}

async fn answer(State(gateway): State<Arc<Gateway>>, uri: OriginalUri, headers: HeaderMap) -> Response {
    let path = uri.0.path().to_string();
    let query = uri.0.query().map(|q| format!("?{q}")).unwrap_or_default();
    gateway.requests.lock().push((format!("{path}{query}"), headers.clone()));
    if path != "/v1/models" {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some((status, body)) = gateway.reply.lock().clone() {
        return (StatusCode::from_u16(status).unwrap(), Json(body)).into_response();
    }
    // Four to a page, so discovery has to follow `next_page_token`.
    let offset: usize = uri.0.query().and_then(|q| q.strip_prefix("page_token=")).and_then(|v| v.parse().ok()).unwrap_or(0);
    let all = listed();
    let data: Vec<Value> = all.iter().skip(offset).take(4).cloned().collect();
    let mut body = json!({"data": data});
    if offset + 4 < all.len() {
        body["next_page_token"] = json!((offset + 4).to_string());
    }
    Json(body).into_response()
}

async fn gateway() -> Arc<Gateway> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = Arc::new(Gateway { origin: format!("http://{}", listener.local_addr().unwrap()), reply: Mutex::default(), requests: Mutex::default() });
    let app = Router::new().fallback(answer).with_state(gateway.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    gateway
}

impl Gateway {
    fn header(&self, index: usize, name: &str) -> Option<String> {
        self.requests.lock().get(index).and_then(|(_, h)| h.get(name)).and_then(|v| v.to_str().ok()).map(String::from)
    }

    fn last_header(&self, name: &str) -> Option<String> {
        let index = self.requests.lock().len().checked_sub(1)?;
        self.header(index, name)
    }

    fn paths(&self) -> Vec<String> {
        self.requests.lock().iter().map(|(p, _)| p.clone()).collect()
    }
}

struct Env {
    _env: Option<parking_lot::RwLockReadGuard<'static, ()>>,
    _home: tempfile::TempDir,
    models: Arc<Models>,
    plugins: Arc<Plugins>,
}

fn setup() -> Env {
    let guard = ENV.read();
    let mut env = setup_unlocked();
    env._env = Some(guard);
    env
}

fn setup_unlocked() -> Env {
    let home = tempfile::tempdir().unwrap();
    // SAFETY: every test of this binary sets the same values.
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", home.path());
        std::env::remove_var("BIFROST_API_KEY");
        std::env::remove_var("BIFROST_BASE_URL");
        std::env::remove_var("OPENCODE_FLAGS");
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
    Env { _env: None, _home: home, models, plugins }
}

/// The flag is off outside local and dev builds, so each test turns it on the way a user would.
fn config(bifrost: Option<Value>, extra: Value, flag: bool) -> Vec<Entry> {
    let mut info = extra;
    info["experimental"] = json!({"bifrost": flag});
    if let Some(bifrost) = bifrost {
        info["providers"] = json!({PROVIDER: bifrost});
    }
    vec![Entry::document(None, Info::from_value(&info).expect("config document"))]
}

fn on() -> Vec<Entry> {
    config(None, json!({}), true)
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

    async fn connect(&self, key: &str, base_url: Option<&str>) {
        let metadata = base_url.map(|url| json!({"baseURL": url}).as_object().cloned().unwrap());
        let value = CredentialValue::Key { key: key.into(), metadata };
        let input = CreateCredential { id: None, integration_id: PROVIDER.into(), value, label: None, activate: Some(true) };
        self.models.integrations.store().create(input).await.unwrap();
    }

    async fn needs_auth(&self, config: &[Entry]) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            self.build(config).await;
            let integration = self.integrations().get(PROVIDER).await.unwrap().unwrap();
            if let Some(status) = integration.connections.first().map(|c| c.to_json()).and_then(|c| c.get("status").cloned()) {
                return status;
            }
            assert!(Instant::now() < deadline, "no status");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Env {
    /// What a chat request sends once the Bifrost plugin's `http.request` hook ran.
    async fn chat_request(&self, headers: &[(&str, &str)]) -> indexmap::IndexMap<String, String> {
        let mut request = WireRequest {
            url: "http://bifrost.test/v1/chat/completions".into(),
            method: "POST".into(),
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: Some("{}".into()),
        };
        oc_core::bifrost::http_request(&self.plugins.bifrost, KEY, &mut request).await;
        request.headers
    }
}

/// What a chat response says once the Bifrost plugin's `http.response` hook ran.
fn chat_response(status: u16, body: Value) -> Value {
    let response = WireResponse {
        status,
        status_text: String::new(),
        headers: [("content-length".to_string(), "44".to_string())].into_iter().collect(),
        body: Some(body.to_string()),
    };
    let out = oc_core::bifrost::http_response(&response).unwrap_or(response);
    serde_json::from_str(out.body.as_deref().unwrap_or("null")).unwrap()
}

fn pairs(headers: &indexmap::IndexMap<String, String>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    out.sort();
    out
}

fn expected(list: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    out.sort();
    out
}

/// #71024: discovery can't reach the gateway, as for one that is down, so the provider has no name of its own yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn names_the_provider_config_lists_after_its_integration_before_discovery_succeeds() {
    let env = setup();
    let config = config(Some(json!({"settings": {"baseURL": "http://127.0.0.1:9"}})), json!({}), true);
    let catalog = env.build(&config).await;
    let name = catalog.available_providers().into_iter().find(|p| p.id == PROVIDER).map(|p| p.name.clone());
    assert_eq!(name.as_deref(), Some("Bifrost"));
}

#[test]
fn is_registered() {
    assert!(oc_core::plugins::BUILTIN_PLUGINS.contains(&"opencode.provider.bifrost"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offers_a_virtual_key_method_that_asks_for_the_gateway_url() {
    let env = setup();
    env.build(&on()).await;
    let integration = env.integrations().get(PROVIDER).await.unwrap().unwrap();
    assert_eq!(integration.name, "Bifrost");
    let methods: Vec<Value> = integration.methods.iter().map(|m| m.to_json()).collect();
    assert_eq!(methods.len(), 2, "{methods:?}");
    assert_eq!((methods[0]["type"].clone(), methods[0]["label"].clone()), (json!("key"), json!("Bifrost virtual key")));
    let field = &methods[0]["form"][0];
    assert_eq!((field["type"].clone(), field["key"].clone(), field["required"].clone()), (json!("string"), json!("baseURL"), json!(true)));
    assert_eq!(methods[1], json!({"type": "env", "names": ["BIFROST_API_KEY"]}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovers_the_keys_chat_models_with_bifrosts_limits_and_prices_and_models_devs_capabilities() {
    let env = setup();
    let bifrost = gateway().await;
    // Entered in /connect with `/v1` and a trailing slash.
    env.connect("sk-bf-team", Some(&format!("{}/v1/", bifrost.origin))).await;
    let config = on();

    let gpt = env.model(&config, "openai/chat-latest").await;
    assert_eq!(bifrost.paths(), ["/v1/models", "/v1/models?page_token=4", "/v1/models?page_token=8"]);
    assert_eq!(bifrost.header(0, "x-bf-vk").as_deref(), Some("sk-bf-team"));
    assert_eq!(bifrost.header(0, "authorization"), None);
    let catalog = env.build(&config).await;
    let provider = catalog.provider(PROVIDER).unwrap();
    assert_eq!(provider.name, "Bifrost");
    assert_eq!(provider.integration_id.as_deref(), Some("bifrost"));
    assert_eq!(provider.package, "@opencode/ai/providers/openai-compatible");
    assert_eq!(provider.activation, oc_ai::catalog::Activation::Enabled);
    let settings = Value::Object(provider.settings.clone().unwrap());
    assert_eq!((settings["baseURL"].clone(), settings["provider"].clone()), (json!(format!("{}/v1", bifrost.origin)), json!("bifrost")));
    assert_eq!(gpt.model_id, "openai/chat-latest");
    assert_eq!(gpt.name, "Chat Latest (openai)");
    assert_eq!(gpt.family.as_deref(), Some("gpt"));
    assert!(gpt.capabilities.tools);
    assert_eq!(gpt.capabilities.temperature, Some(false));
    assert!(gpt.capabilities.input.contains(&"image".to_string()));
    // Bifrost's limits over models.dev's (400000, 272000 and 128000).
    assert_eq!((gpt.limit.context, gpt.limit.input, gpt.limit.output), (128_000, Some(111_616), 16_384));
    // Bifrost's prices, which its budgets use; no cache write price, so it is the input price.
    assert_eq!(gpt.cost.len(), 1);
    let cost = &gpt.cost[0];
    assert_eq!((cost.input, cost.output, cost.cache.read, cost.cache.write), (2.5, 10.0, 1.25, 2.5));
    assert!(gpt.variants.is_empty());
    // Without prices from Bifrost, models.dev's stay; its limits are Bifrost's.
    let reasoning = env.model(&config, "openai/gpt-5.2").await;
    assert_eq!((reasoning.limit.context, reasoning.limit.output), (190_000, 90_000));
    assert_eq!((reasoning.cost[0].input, reasoning.cost[0].output), (1.75, 14.0));
    let efforts: Vec<&str> = reasoning.variants.iter().map(|v| v.id.as_str()).collect();
    assert!(["low", "medium", "high"].iter().all(|effort| efforts.contains(effort)), "{efforts:?}");
    let claude = env.model(&config, "anthropic/claude-haiku-4-5").await;
    assert_eq!(claude.name, "Claude Haiku 4.5 (latest) (anthropic)");
    assert!(claude.capabilities.input.contains(&"pdf".to_string()));
    let cost = &claude.cost[0];
    assert_eq!((cost.input, cost.output, cost.cache.read, cost.cache.write), (3.0, 15.0, 0.3, 3.75));
    assert_eq!(claude.compatibility.as_ref().and_then(|c| c.cache_format.as_deref()), Some("anthropic"));
    // Bifrost's `gemini` provider is models.dev's `google`.
    assert_eq!(env.model(&config, "gemini/gemini-3.1-pro-preview").await.name, "Gemini 3.1 Pro Preview (gemini)");
    // models.dev doesn't know it, so tools stay on and the inputs are the ones Bifrost reports.
    let qwen = env.model(&config, "vllm/qwen-coder").await;
    assert_eq!(qwen.name, "vllm/qwen-coder");
    assert!(qwen.capabilities.tools);
    assert_eq!((qwen.capabilities.input.clone(), qwen.capabilities.output.clone()), (vec!["text".to_string(), "image".into()], vec!["text".to_string()]));
    assert!(qwen.cost.is_empty());
    assert_eq!(
        env.model_ids(&config).await,
        ["anthropic/claude-haiku-4-5", "gemini/gemini-3.1-pro-preview", "openai/chat-latest", "openai/gpt-5.2", "vllm/qwen-coder"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sends_a_key_opencode_knows_in_x_bf_vk_and_leaves_other_bearer_tokens_alone() {
    let env = setup();
    let bifrost = gateway().await;
    env.connect("vk-legacy-without-prefix", Some(&bifrost.origin)).await;
    env.build(&on()).await;

    assert_eq!(pairs(&env.chat_request(&[("authorization", "Bearer vk-legacy-without-prefix")]).await), expected(&[("x-bf-vk", "vk-legacy-without-prefix")]));
    // Such as an identity provider's token, which Bifrost Enterprise reads from the bearer token.
    assert_eq!(pairs(&env.chat_request(&[("authorization", "Bearer corp-jwt")]).await), expected(&[("authorization", "Bearer corp-jwt")]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn applies_its_chat_hooks_only_while_its_flag_is_on() {
    let env = setup();
    let model = oc_schema::types::ModelRef { provider_id: PROVIDER.into(), id: "openai/chat-latest".into(), variant: None };
    let hooks = |env: &Env| oc_core::plugin_request::http_hooks(&env.plugins, KEY, oc_core::plugin_request::Kind::Primary, "ses_bifrost", "build", &model).is_some();
    env.build(&config(None, json!({}), false)).await;
    assert!(!hooks(&env));
    env.build(&on()).await;
    assert!(hooks(&env));
    env.build(&config(None, json!({}), false)).await;
    assert!(!hooks(&env));
}

#[test]
fn explains_bifrosts_refusals_in_opencodes_terms() {
    let refusal = |kind: &str, message: &str| json!({"type": kind, "is_bifrost_error": false, "error": {"message": message}});
    assert_eq!(
        chat_response(401, refusal("virtual_key_required", "virtual key is required. Provide a virtual key via the x-bf-vk header.")),
        json!({"type": "virtual_key_required", "error": {"message": "Bifrost requires a virtual key. Add one in /connect, set BIFROST_API_KEY, or set the provider's identity."}})
    );
    assert_eq!(
        chat_response(401, refusal("access_not_found", "access not found. The provided credential does not exist or has been revoked."))["error"]["message"],
        json!("Bifrost refused the request: access not found. The provided credential does not exist or has been revoked. Check the virtual key in /connect, or the header or token set in the provider's headers.")
    );
    assert_eq!(
        chat_response(403, refusal("model_blocked", "Model 'o3' is not allowed for virtual key 'mini-only'"))["error"]["message"],
        json!("Bifrost denied the request: Model 'o3' is not allowed for virtual key 'mini-only'.")
    );
    // Budgets and rate limits already say what happened, and keep their status for retries.
    let budget = refusal("budget_exceeded", "Budget exceeded: 1.0000 >= 1.0000 dollars");
    assert_eq!(chat_response(402, budget.clone()), budget);
    // Not Bifrost's own refusal, such as an upstream's.
    assert_eq!(chat_response(401, json!({"error": {"message": "Incorrect API key provided"}})), json!({"error": {"message": "Incorrect API key provided"}}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asks_for_a_new_key_when_bifrost_rejects_it() {
    let env = setup();
    let bifrost = gateway().await;
    *bifrost.reply.lock() = Some((401, json!({"type": "access_not_found", "error": {"message": "access not found. The provided credential does not exist or has been revoked."}})));
    env.connect("sk-bf-revoked", Some(&bifrost.origin)).await;
    let config = on();

    let status = env.needs_auth(&config).await;
    assert_eq!(
        status,
        json!({"status": "needs_auth", "message": "Bifrost rejected the virtual key (HTTP 401): access not found. The provided credential does not exist or has been revoked."})
    );
    assert!(env.model_ids(&config).await.is_empty());

    *bifrost.reply.lock() = None;
    env.connect("sk-bf-new", Some(&bifrost.origin)).await;
    env.model(&config, "openai/chat-latest").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serves_configured_models_through_bifrost_when_it_refuses_the_key_so_their_requests_show_why() {
    let env = setup();
    let bifrost = gateway().await;
    *bifrost.reply.lock() = Some((401, json!({"type": "access_not_found", "error": {"message": "access not found"}})));
    let config = config(Some(json!({"settings": {"baseURL": format!("{}/v1", bifrost.origin), "apiKey": "sk-bf-revoked"}, "models": {"openai/gpt-5.2": {}}})), json!({}), true);

    let deadline = Instant::now() + Duration::from_secs(60);
    while bifrost.requests.lock().is_empty() {
        assert!(Instant::now() < deadline, "the gateway was never asked");
        env.build(&config).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(env.model_ids(&config).await, ["openai/gpt-5.2"]);
    let catalog = env.build(&config).await;
    let provider = catalog.provider(PROVIDER).unwrap();
    assert_eq!(provider.package, "@opencode/ai/providers/openai-compatible");
    assert_eq!(provider.settings.as_ref().unwrap()["baseURL"], json!(format!("{}/v1", bifrost.origin)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovers_without_a_key_from_a_gateway_that_doesnt_enforce_one() {
    let env = setup();
    let bifrost = gateway().await;
    let config = config(Some(json!({"settings": {"baseURL": bifrost.origin}, "headers": {"x-bf-dim-team": "core"}})), json!({}), true);
    env.model(&config, "openai/chat-latest").await;
    assert_eq!(bifrost.header(0, "x-bf-vk"), None);
    assert_eq!(bifrost.header(0, "authorization"), None);
    assert_eq!(bifrost.header(0, "x-bf-dim-team").as_deref(), Some("core"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticates_the_first_discovery_from_config() {
    let env = setup();
    let bifrost = gateway().await;
    // SAFETY: only this test reads the variable.
    unsafe { std::env::set_var("CORP_BIFROST_KEY", "sk-bf-env-list") };
    let config = config(Some(json!({"env": ["CORP_BIFROST_KEY"], "settings": {"baseURL": format!("{}/v1", bifrost.origin)}})), json!({}), true);
    env.model(&config, "openai/chat-latest").await;
    assert_eq!(bifrost.header(0, "x-bf-vk").as_deref(), Some("sk-bf-env-list"));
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

/// A command identity whose token stands in for an IdP token Bifrost Enterprise validates.
fn with_identity(bifrost: Value, dir: &std::path::Path) -> Vec<Entry> {
    config(Some(bifrost), json!({"identities": {"corp": {"type": "command", "name": "Corp SSO", "command": script(dir, "corp-jwt")}}}), true)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticates_discovery_with_the_identity_the_provider_names_as_chat_does() {
    let env = setup();
    let dir = tempfile::tempdir().unwrap();
    let bifrost = gateway().await;
    let config = with_identity(json!({"identity": "corp", "settings": {"baseURL": bifrost.origin}, "headers": {"x-bf-dim-team": "core"}}), dir.path());
    // Chat ignores a saved key once the provider names an identity, so discovery must too.
    env.connect("sk-bf-saved", None).await;

    env.model(&config, "openai/chat-latest").await;
    assert_eq!(bifrost.header(0, "authorization").as_deref(), Some("Bearer corp-jwt"));
    assert_eq!(bifrost.header(0, "x-bf-vk"), None);
    assert_eq!(bifrost.header(0, "x-bf-dim-team").as_deref(), Some("core"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fills_an_identitys_token_into_a_header_that_names_it_instead_of_the_bearer_token() {
    let env = setup();
    let dir = tempfile::tempdir().unwrap();
    let bifrost = gateway().await;
    let config = with_identity(json!({"identity": "corp", "settings": {"baseURL": bifrost.origin}, "headers": {"x-corp-token": "{identity:corp}"}}), dir.path());

    env.model(&config, "openai/chat-latest").await;
    assert_eq!(bifrost.header(0, "x-corp-token").as_deref(), Some("corp-jwt"));
    assert_eq!(bifrost.header(0, "authorization"), None);
}

/// `identityHeaders`: `{identity:corp}` in a header a proxy reads instead of Authorization, and in Authorization with
/// another scheme. Either way chat sends that header and no bearer token of its own, and so does discovery.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sends_chats_identity_headers_in_discovery() {
    for (configured, sent) in [
        (json!({"X-Corp-Token": "{identity:corp}"}), ("x-corp-token", "corp-jwt")),
        (json!({"Authorization": "Token {identity:corp}"}), ("authorization", "Token corp-jwt")),
    ] {
        let env = setup();
        let dir = tempfile::tempdir().unwrap();
        let bifrost = gateway().await;
        let config = with_identity(json!({"identity": "corp", "settings": {"baseURL": bifrost.origin}, "headers": configured}), dir.path());
        env.model(&config, "openai/chat-latest").await;
        let names = ["authorization", "x-corp-token", "x-bf-vk"];
        let pick = |index: usize| names.into_iter().filter_map(|name| Some((name.to_string(), bifrost.header(index, name)?))).collect::<Vec<_>>();
        assert_eq!(pick(0), [(sent.0.to_string(), sent.1.to_string())]);
        // What chat sends: the resolver's headers for the model, once the hook ran.
        let catalog = env.build(&config).await;
        let prepared = env.models.prepare(Some(KEY), &catalog, PROVIDER, "openai/chat-latest", None).await.unwrap();
        let headers: Vec<(String, String)> =
            prepared.options.identity.and_then(|i| i.headers).unwrap_or_default().into_iter().map(|(k, v)| (k.to_ascii_lowercase(), v)).collect();
        let pairs: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let sent = env.chat_request(&pairs).await;
        let chat: Vec<(String, String)> = names.into_iter().filter_map(|name| Some((name.to_string(), sent.get(name)?.clone()))).collect();
        assert_eq!(chat, pick(0));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offers_only_the_identitys_sign_in_and_drops_the_models_while_it_is_signed_out_keeping_configured_ones() {
    let env = setup();
    let bifrost = gateway().await;
    let identity = json!({"issuer": "https://sso.corp.test", "client_id": "opencode"});
    let config = config(
        Some(json!({"identity": "corp", "settings": {"baseURL": bifrost.origin}, "models": {"team-model": {"name": "Team model"}}})),
        json!({"identities": {"corp": {"type": "oidc", "name": "Corp SSO", "issuer": "https://sso.corp.test", "client_id": "opencode"}}}),
        true,
    );
    let sign_in = || async {
        let value = CredentialValue::Oauth {
            method_id: oc_core::identity::METHOD.into(),
            access: "corp-jwt".into(),
            refresh: "corp-refresh".into(),
            expires: oc_ai::credentials::now_ms() + 3_600_000,
            metadata: identity.as_object().cloned(),
        };
        let input = CreateCredential { id: None, integration_id: oc_core::identity::integration_id("corp"), value, label: None, activate: Some(true) };
        env.models.integrations.store().create(input).await.unwrap().id
    };
    let stored = sign_in().await;
    env.build(&config).await;
    let methods: Vec<Value> = env.integrations().get(PROVIDER).await.unwrap().unwrap().methods.iter().map(|m| m.to_json()).collect();
    assert_eq!(methods, [json!({"id": "identity:corp", "type": "oauth", "label": "Sign in with Corp SSO"})]);
    env.model(&config, "openai/chat-latest").await;
    assert_eq!(bifrost.last_header("authorization").as_deref(), Some("Bearer corp-jwt"));

    env.integrations().remove_connection(&stored).await.unwrap();
    assert_eq!(env.until(&config, |ids| ids.len() == 1).await, ["team-model"]);

    sign_in().await;
    env.model(&config, "openai/chat-latest").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_configured_models_over_discovered_ones_and_rediscovers_when_the_config_changes() {
    let env = setup();
    let bifrost = gateway().await;
    let settings = |api_key: &str| {
        config(
            Some(json!({
                "settings": {"baseURL": bifrost.origin, "apiKey": api_key},
                "models": {"openai/chat-latest": {"name": "Pinned", "limit": {"input": 100_000, "output": 1_000}}, "hand-listed": {}},
            })),
            json!({}),
            true,
        )
    };
    let first = settings("sk-bf-config");
    env.model(&first, "openai/gpt-5.2").await;
    assert_eq!(bifrost.header(0, "x-bf-vk").as_deref(), Some("sk-bf-config"));
    let pinned = env.model(&first, "openai/chat-latest").await;
    assert_eq!(pinned.name, "Pinned");
    assert_eq!((pinned.limit.context, pinned.limit.input, pinned.limit.output), (128_000, Some(100_000), 1_000));
    assert!(env.model_ids(&first).await.contains(&"hand-listed".to_string()));

    *bifrost.reply.lock() = Some((200, json!({"data": [listed()[0].clone()]})));
    let rotated = settings("sk-bf-rotated");
    env.until(&rotated, |ids| !ids.iter().any(|id| id == "openai/gpt-5.2")).await;
    assert_eq!(bifrost.last_header("x-bf-vk").as_deref(), Some("sk-bf-rotated"));
    assert_eq!(env.model_ids(&rotated).await, ["hand-listed", "openai/chat-latest"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_the_last_model_list_while_the_gateway_is_unavailable() {
    let env = setup();
    env.plugins.bifrost.set_interval(Duration::from_millis(200));
    let bifrost = gateway().await;
    env.connect("sk-bf-team", Some(&bifrost.origin)).await;
    let config = on();
    env.model(&config, "openai/chat-latest").await;
    let before = env.model_ids(&config).await;

    *bifrost.reply.lock() = Some((503, json!({"error": {"message": "unavailable"}})));
    let sent = bifrost.requests.lock().len();
    let deadline = Instant::now() + Duration::from_secs(60);
    // The shared cache retries a 503 three times before keeping its last good value.
    while bifrost.requests.lock().len() < sent + 4 {
        assert!(Instant::now() < deadline, "the gateway was never asked again");
        env.build(&config).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.model_ids(&config).await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asks_for_a_new_key_when_bifrost_revokes_one_that_worked() {
    let env = setup();
    env.plugins.bifrost.set_interval(Duration::from_millis(300));
    let bifrost = gateway().await;
    env.connect("sk-bf-team", Some(&bifrost.origin)).await;
    let config = on();
    env.model(&config, "openai/chat-latest").await;

    *bifrost.reply.lock() = Some((401, json!({"type": "access_not_found", "error": {"message": "access not found"}})));
    let status = env.needs_auth(&config).await;
    assert_eq!(status, json!({"status": "needs_auth", "message": "Bifrost rejected the virtual key (HTTP 401): access not found"}));
    assert!(env.until(&config, |ids| ids.is_empty()).await.is_empty());

    *bifrost.reply.lock() = None;
    env.connect("sk-bf-new", Some(&bifrost.origin)).await;
    env.model(&config, "openai/chat-latest").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connects_from_bifrosts_environment_variables() {
    let _alone = ENV.write();
    let env = setup_unlocked();
    let bifrost = gateway().await;
    // SAFETY: no other test of this binary runs meanwhile.
    unsafe {
        std::env::set_var("BIFROST_BASE_URL", &bifrost.origin);
        std::env::set_var("BIFROST_API_KEY", "sk-bf-env");
    }
    let config = on();
    env.model(&config, "openai/chat-latest").await;
    let methods: Vec<Value> = env.integrations().get(PROVIDER).await.unwrap().unwrap().methods.iter().map(|m| m.to_json()).collect();
    unsafe {
        std::env::remove_var("BIFROST_BASE_URL");
        std::env::remove_var("BIFROST_API_KEY");
    }
    assert_eq!(bifrost.header(0, "x-bf-vk").as_deref(), Some("sk-bf-env"));
    assert_eq!(methods[0], json!({"type": "key", "label": "Bifrost virtual key"}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stays_idle_without_a_gateway_url() {
    let _alone = ENV.write();
    let env = setup_unlocked();
    // SAFETY: no other test of this binary runs meanwhile.
    unsafe { std::env::set_var("BIFROST_API_KEY", "sk-bf-env") };
    let first = env.build(&on()).await.provider(PROVIDER).is_none();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let later = env.build(&on()).await.provider(PROVIDER).is_none();
    unsafe { std::env::remove_var("BIFROST_API_KEY") };
    assert!(first && later);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn does_nothing_while_its_flag_is_off() {
    let env = setup();
    let bifrost = gateway().await;
    let config = config(Some(json!({"settings": {"baseURL": bifrost.origin, "apiKey": "sk-bf-config"}})), json!({}), false);
    env.build(&config).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    env.build(&config).await;

    // Only the key every provider config names gets, from the configured-provider plugin: none of Bifrost's own.
    let integration = env.integrations().get(PROVIDER).await.unwrap().unwrap();
    assert_eq!(integration.name, "bifrost");
    let methods: Vec<Value> = integration.methods.iter().map(|m| m.to_json()).collect();
    assert_eq!(methods, [json!({"type": "key", "label": "Manually enter API Key"})]);
    assert!(env.plugins.bifrost.location(KEY).is_none());
    assert!(bifrost.requests.lock().is_empty());
}
