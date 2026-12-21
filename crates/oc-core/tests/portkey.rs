//! The Portkey provider on 2.6.4 (`provider-portkey.test.ts`, #69096 #70161 #71237), behind the `portkey` flag: a
//! Portkey gateway that lists a workspace's Model Catalog at `/v1/models`, two to a page, is a stand-in on 127.0.0.1;
//! "models.dev" is the bundled catalog, whose `chat-latest`, `gpt-5.2` and `claude-haiku-4-5` stand for upstream's
//! `gpt-4o`, `o3` and `claude-sonnet-4-5` (the bundled catalog drops deprecated models, and lists no `claude-sonnet-4-5`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use oc_ai::catalog::{Catalog, ModelInfo};
use oc_ai::credentials::store::CreateCredential;
use oc_ai::credentials::{CredentialValue, Integrations};
use oc_ai::route::transport::WireRequest;
use oc_config::schema::{Entry, Info};
use oc_core::models::Models;
use oc_core::plugins::Plugins;
use parking_lot::Mutex;
use serde_json::{Value, json};

const KEY: &str = "/loc";
const PROVIDER: &str = "portkey";

/// Tests read `PORTKEY_*` while one sets them: that one runs alone.
static ENV: parking_lot::RwLock<()> = parking_lot::const_rwlock(());

/// What `GET /v1/models` lists for a workspace's Model Catalog, as Portkey documents it.
fn listed() -> Vec<Value> {
    vec![
        json!({"id": "@openai-prod/chat-latest", "slug": "chat-latest", "canonical_slug": "chat-latest", "object": "model"}),
        json!({"id": "@openai-prod/gpt-5.2", "slug": "gpt-5.2", "canonical_slug": "gpt-5.2", "object": "model"}),
        json!({"id": "@anthropic-prod/claude-haiku-4-5", "slug": "claude-haiku-4-5", "object": "model"}),
        json!({"id": "@openai-prod/text-embedding-3-small", "slug": "text-embedding-3-small", "object": "model"}),
        json!({"id": "@vllm-local/qwen-coder", "slug": "qwen-coder", "object": "model"}),
        json!({"id": "@vllm-local/bge-embed", "object": "model"}),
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
    // Portkey reads the key from its own header, or from a bearer token without it. `x-corp-token` stands in for a
    // proxy in front of it that reads a header of its own.
    if ["x-portkey-api-key", "authorization", "x-corp-token"].iter().all(|name| !headers.contains_key(*name)) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"status": "failure", "message": "Portkey API Key Not Found"}))).into_response();
    }
    if let Some((status, body)) = gateway.reply.lock().clone() {
        return (StatusCode::from_u16(status).unwrap(), Json(body)).into_response();
    }
    // Two to a page, so discovery has to follow `total`.
    let offset: usize = uri.0.query().and_then(|q| q.strip_prefix("offset=")).and_then(|v| v.parse().ok()).unwrap_or(0);
    let all = listed();
    let data: Vec<Value> = all.iter().skip(offset).take(2).cloned().collect();
    Json(json!({"object": "list", "total": all.len(), "data": data})).into_response()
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
        std::env::remove_var("PORTKEY_API_KEY");
        std::env::remove_var("PORTKEY_BASE_URL");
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
fn config(portkey: Option<Value>, extra: Value, flag: bool) -> Vec<Entry> {
    let mut info = extra;
    info["experimental"] = json!({"portkey": flag});
    if let Some(portkey) = portkey {
        info["providers"] = json!({PROVIDER: portkey});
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

/// What a chat request sends once the Portkey plugin's `http.request` hook ran.
fn chat_request(headers: &[(&str, &str)]) -> indexmap::IndexMap<String, String> {
    let mut request = WireRequest {
        url: "https://api.portkey.ai/v1/chat/completions".into(),
        method: "POST".into(),
        headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        body: Some("{}".into()),
    };
    oc_core::portkey::http_request(&mut request);
    request.headers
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
    let config = config(Some(json!({"settings": {"baseURL": "http://127.0.0.1:9/v1"}})), json!({}), true);
    let catalog = env.build(&config).await;
    let name = catalog.available_providers().into_iter().find(|p| p.id == PROVIDER).map(|p| p.name.clone());
    assert_eq!(name.as_deref(), Some("Portkey"));
}

#[test]
fn is_registered() {
    assert!(oc_core::plugins::BUILTIN_PLUGINS.contains(&"opencode.provider.portkey"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offers_a_key_method_with_an_optional_gateway_url() {
    let env = setup();
    env.build(&on()).await;
    let integration = env.integrations().get(PROVIDER).await.unwrap().unwrap();
    assert_eq!(integration.name, "Portkey");
    let methods: Vec<Value> = integration.methods.iter().map(|m| m.to_json()).collect();
    assert_eq!(methods.len(), 2, "{methods:?}");
    assert_eq!((methods[0]["type"].clone(), methods[0]["label"].clone()), (json!("key"), json!("Portkey API key")));
    let field = &methods[0]["form"][0];
    assert_eq!((field["type"].clone(), field["key"].clone()), (json!("string"), json!("baseURL")));
    assert!(field.get("required").is_none(), "{field}");
    assert_eq!(methods[1], json!({"type": "env", "names": ["PORTKEY_API_KEY"]}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovers_the_catalogs_chat_models_with_models_devs_limits_capabilities_and_prices() {
    let env = setup();
    let portkey = gateway().await;
    // Entered in /connect with `/v1` and a trailing slash, as Portkey spells its gateway URL.
    env.connect("pk-workspace", Some(&format!("{}/v1/", portkey.origin))).await;
    let config = on();

    let gpt = env.model(&config, "@openai-prod/chat-latest").await;
    assert_eq!(portkey.paths(), ["/v1/models", "/v1/models?offset=2", "/v1/models?offset=4", "/v1/models?offset=6"]);
    assert_eq!(portkey.header(0, "x-portkey-api-key").as_deref(), Some("pk-workspace"));
    assert_eq!(portkey.header(0, "authorization").as_deref(), Some("Bearer pk-workspace"));
    let catalog = env.build(&config).await;
    let provider = catalog.provider(PROVIDER).unwrap();
    assert_eq!(provider.name, "Portkey");
    assert_eq!(provider.integration_id.as_deref(), Some("portkey"));
    assert_eq!(provider.package, "@opencode/ai/providers/openai-compatible");
    assert_eq!(provider.activation, oc_ai::catalog::Activation::Enabled);
    let settings = Value::Object(provider.settings.clone().unwrap());
    assert_eq!((settings["baseURL"].clone(), settings["provider"].clone()), (json!(format!("{}/v1", portkey.origin)), json!("portkey")));
    // The maker's entry wins over a reseller's.
    assert_eq!(gpt.model_id, "@openai-prod/chat-latest");
    assert_eq!(gpt.name, "Chat Latest (@openai-prod)");
    assert_eq!(gpt.family.as_deref(), Some("gpt"));
    assert!(gpt.capabilities.tools);
    assert_eq!(gpt.capabilities.temperature, Some(false));
    assert_eq!(gpt.capabilities.output, ["text"]);
    assert!(gpt.capabilities.input.contains(&"image".to_string()));
    assert_eq!((gpt.limit.context, gpt.limit.input, gpt.limit.output), (400_000, Some(272_000), 128_000));
    let cost = gpt.cost.first().expect("models.dev's price");
    assert_eq!((cost.input, cost.output, cost.cache.read), (5.0, 30.0, 0.5));
    assert!(gpt.variants.is_empty());
    let reasoning = env.model(&config, "@openai-prod/gpt-5.2").await;
    let efforts: Vec<&str> = reasoning.variants.iter().map(|v| v.id.as_str()).collect();
    assert!(["low", "medium", "high"].iter().all(|effort| efforts.contains(effort)), "{efforts:?}");
    let claude = env.model(&config, "@anthropic-prod/claude-haiku-4-5").await;
    assert_eq!(claude.name, "Claude Haiku 4.5 (latest) (@anthropic-prod)");
    assert!(claude.capabilities.input.contains(&"pdf".to_string()));
    assert_eq!((claude.limit.context, claude.limit.output), (200_000, 64_000));
    assert_eq!(claude.compatibility.as_ref().and_then(|c| c.cache_format.as_deref()), Some("anthropic"));
    assert!(claude.variants.is_empty());
    // models.dev doesn't know it, so tools stay on and images off.
    let qwen = env.model(&config, "@vllm-local/qwen-coder").await;
    assert_eq!(qwen.name, "@vllm-local/qwen-coder");
    assert!(qwen.capabilities.tools);
    assert_eq!((qwen.capabilities.input.clone(), qwen.capabilities.output.clone()), (vec!["text".to_string()], vec!["text".to_string()]));
    assert!(qwen.cost.is_empty());
    assert_eq!(
        env.model_ids(&config).await,
        ["@anthropic-prod/claude-haiku-4-5", "@openai-prod/chat-latest", "@openai-prod/gpt-5.2", "@vllm-local/qwen-coder"]
    );
}

#[test]
fn sends_the_key_in_portkeys_header_on_chat_requests_unless_the_headers_set_one() {
    assert_eq!(pairs(&chat_request(&[("authorization", "Bearer pk-stored")])), expected(&[("authorization", "Bearer pk-stored"), ("x-portkey-api-key", "pk-stored")]));
    // A header config or an identity filled in, such as an Enterprise JWT, is left as it is.
    assert_eq!(
        pairs(&chat_request(&[("authorization", "Bearer pk-stored"), ("x-portkey-api-key", "corp-jwt")])),
        expected(&[("authorization", "Bearer pk-stored"), ("x-portkey-api-key", "corp-jwt")])
    );
    assert_eq!(pairs(&chat_request(&[("x-portkey-api-key", "corp-jwt")])), expected(&[("x-portkey-api-key", "corp-jwt")]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn applies_its_chat_hook_only_while_its_flag_is_on() {
    let env = setup();
    let model = oc_schema::types::ModelRef { provider_id: PROVIDER.into(), id: "@openai-prod/chat-latest".into(), variant: None };
    let hooks = |env: &Env| oc_core::plugin_request::http_hooks(&env.plugins, KEY, oc_core::plugin_request::Kind::Primary, "ses_portkey", "build", &model).is_some();
    env.build(&config(None, json!({}), false)).await;
    assert!(!hooks(&env));
    env.build(&on()).await;
    assert!(hooks(&env));
    env.build(&config(None, json!({}), false)).await;
    assert!(!hooks(&env));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asks_for_a_new_key_when_portkey_rejects_it() {
    let env = setup();
    let portkey = gateway().await;
    *portkey.reply.lock() = Some((401, json!({"status": "failure", "message": "Invalid API Key"})));
    env.connect("pk-revoked", Some(&portkey.origin)).await;
    let config = on();

    let status = env.needs_auth(&config).await;
    assert_eq!(status, json!({"status": "needs_auth", "message": "Portkey rejected the API key (HTTP 401): Invalid API Key"}));
    assert!(env.model_ids(&config).await.is_empty());

    *portkey.reply.lock() = None;
    env.connect("pk-new", Some(&portkey.origin)).await;
    env.model(&config, "@openai-prod/chat-latest").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticates_discovery_with_the_providers_configured_headers_alone() {
    let env = setup();
    let portkey = gateway().await;
    let config = config(
        Some(json!({"settings": {"baseURL": portkey.origin}, "headers": {"x-portkey-api-key": "pk-header", "x-portkey-config": "pc-routing"}})),
        json!({}),
        true,
    );
    env.model(&config, "@openai-prod/chat-latest").await;
    assert_eq!(portkey.last_header("x-portkey-api-key").as_deref(), Some("pk-header"));
    assert_eq!(portkey.last_header("x-portkey-config").as_deref(), Some("pc-routing"));
    assert_eq!(portkey.last_header("authorization"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticates_the_first_discovery_from_config() {
    let env = setup();
    let portkey = gateway().await;
    // SAFETY: only this test reads the variable.
    unsafe { std::env::set_var("CORP_PORTKEY_KEY", "pk-env-list") };
    let config = config(
        Some(json!({"env": ["CORP_PORTKEY_KEY"], "settings": {"baseURL": portkey.origin}, "headers": {"x-portkey-config": "pc-routing"}})),
        json!({}),
        true,
    );
    env.model(&config, "@openai-prod/chat-latest").await;
    assert_eq!(portkey.header(0, "x-portkey-api-key").as_deref(), Some("pk-env-list"));
    assert_eq!(portkey.header(0, "x-portkey-config").as_deref(), Some("pc-routing"));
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

/// A command identity whose token stands in for a Portkey Enterprise JWT.
fn with_identity(portkey: Value, dir: &std::path::Path) -> Vec<Entry> {
    config(Some(portkey), json!({"identities": {"corp": {"type": "command", "name": "Corp SSO", "command": script(dir, "corp-jwt")}}}), true)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticates_discovery_with_the_identity_the_provider_names_as_chat_does() {
    let env = setup();
    let dir = tempfile::tempdir().unwrap();
    let portkey = gateway().await;
    let config = with_identity(json!({"identity": "corp", "settings": {"baseURL": portkey.origin}, "headers": {"x-portkey-config": "pc-routing"}}), dir.path());
    // Chat ignores a saved key once the provider names an identity, so discovery must too.
    env.connect("pk-saved", None).await;

    env.model(&config, "@openai-prod/chat-latest").await;
    assert_eq!(portkey.header(0, "authorization").as_deref(), Some("Bearer corp-jwt"));
    assert_eq!(portkey.header(0, "x-portkey-api-key").as_deref(), Some("corp-jwt"));
    assert_eq!(portkey.header(0, "x-portkey-config").as_deref(), Some("pc-routing"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sends_an_identitys_jwt_in_x_portkey_api_key_alone_when_the_header_names_it() {
    let env = setup();
    let dir = tempfile::tempdir().unwrap();
    let portkey = gateway().await;
    let config = with_identity(json!({"identity": "corp", "settings": {"baseURL": portkey.origin}, "headers": {"x-portkey-api-key": "{identity:corp}"}}), dir.path());

    env.model(&config, "@openai-prod/chat-latest").await;
    // Chat sends a header that carries the identity's token instead of a bearer token.
    assert_eq!(portkey.header(0, "x-portkey-api-key").as_deref(), Some("corp-jwt"));
    assert_eq!(portkey.header(0, "authorization"), None);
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
        let portkey = gateway().await;
        let config = with_identity(json!({"identity": "corp", "settings": {"baseURL": portkey.origin}, "headers": configured}), dir.path());
        env.model(&config, "@openai-prod/chat-latest").await;
        let names = ["authorization", "x-corp-token", "x-portkey-api-key"];
        let pick = |index: usize| names.into_iter().filter_map(|name| Some((name.to_string(), portkey.header(index, name)?))).collect::<Vec<_>>();
        assert_eq!(pick(0), [(sent.0.to_string(), sent.1.to_string())]);
        // What chat sends: the resolver's headers for the model, once the hook ran.
        let catalog = env.build(&config).await;
        let prepared = env.models.prepare(Some(KEY), &catalog, PROVIDER, "@openai-prod/chat-latest", None).await.unwrap();
        let headers: indexmap::IndexMap<String, String> =
            prepared.options.identity.and_then(|i| i.headers).unwrap_or_default().into_iter().map(|(k, v)| (k.to_ascii_lowercase(), v)).collect();
        let mut request = WireRequest { url: String::new(), method: "POST".into(), headers, body: None };
        oc_core::portkey::http_request(&mut request);
        let chat: Vec<(String, String)> = names.into_iter().filter_map(|name| Some((name.to_string(), request.headers.get(name)?.clone()))).collect();
        assert_eq!(chat, pick(0));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fills_an_identitys_jwt_into_x_portkey_api_key_without_naming_the_identity_beside_a_saved_key() {
    let env = setup();
    let dir = tempfile::tempdir().unwrap();
    let portkey = gateway().await;
    let config = with_identity(json!({"settings": {"baseURL": portkey.origin}, "headers": {"x-portkey-api-key": "{identity:corp}"}}), dir.path());
    env.connect("pk-saved", None).await;

    env.model(&config, "@openai-prod/chat-latest").await;
    // As in chat: the saved key is the bearer token, and the hook leaves the filled header alone.
    assert_eq!(portkey.header(0, "x-portkey-api-key").as_deref(), Some("corp-jwt"));
    assert_eq!(portkey.header(0, "authorization").as_deref(), Some("Bearer pk-saved"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offers_only_the_identitys_sign_in_and_drops_the_models_while_it_is_signed_out_keeping_configured_ones() {
    let env = setup();
    let portkey = gateway().await;
    let identity = json!({"issuer": "https://sso.corp.test", "client_id": "opencode"});
    let config = config(
        Some(json!({"identity": "corp", "settings": {"baseURL": portkey.origin}, "models": {"team-model": {"name": "Team model"}}})),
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
    env.model(&config, "@openai-prod/chat-latest").await;
    assert_eq!(portkey.last_header("x-portkey-api-key").as_deref(), Some("corp-jwt"));

    env.integrations().remove_connection(&stored).await.unwrap();
    assert_eq!(env.until(&config, |ids| ids.len() == 1).await, ["team-model"]);

    sign_in().await;
    env.model(&config, "@openai-prod/chat-latest").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_configured_models_over_discovered_ones_and_rediscovers_when_the_config_changes() {
    let env = setup();
    let portkey = gateway().await;
    let settings = |api_key: &str| {
        config(
            Some(json!({
                "settings": {"baseURL": portkey.origin, "apiKey": api_key},
                "models": {"@openai-prod/chat-latest": {"name": "Pinned", "limit": {"output": 1_000}}, "hand-listed": {}},
            })),
            json!({}),
            true,
        )
    };
    let first = settings("pk-config");
    env.model(&first, "@openai-prod/gpt-5.2").await;
    assert_eq!(portkey.header(0, "x-portkey-api-key").as_deref(), Some("pk-config"));
    let pinned = env.model(&first, "@openai-prod/chat-latest").await;
    assert_eq!(pinned.name, "Pinned");
    assert_eq!((pinned.limit.context, pinned.limit.output), (400_000, 1_000));
    assert!(env.model_ids(&first).await.contains(&"hand-listed".to_string()));

    *portkey.reply.lock() = Some((200, json!({"object": "list", "data": [listed()[0].clone()]})));
    let rotated = settings("pk-rotated");
    env.until(&rotated, |ids| !ids.iter().any(|id| id == "@openai-prod/gpt-5.2")).await;
    assert_eq!(portkey.last_header("x-portkey-api-key").as_deref(), Some("pk-rotated"));
    assert_eq!(env.model_ids(&rotated).await, ["@openai-prod/chat-latest", "hand-listed"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_the_last_model_list_while_the_gateway_is_unavailable() {
    let env = setup();
    env.plugins.portkey.set_interval(Duration::from_millis(200));
    let portkey = gateway().await;
    env.connect("pk-workspace", Some(&portkey.origin)).await;
    let config = on();
    env.model(&config, "@openai-prod/chat-latest").await;
    let before = env.model_ids(&config).await;

    *portkey.reply.lock() = Some((503, json!({"status": "failure", "message": "unavailable"})));
    let sent = portkey.requests.lock().len();
    let deadline = Instant::now() + Duration::from_secs(60);
    // The shared cache retries a 503 three times before keeping its last good value.
    while portkey.requests.lock().len() < sent + 4 {
        assert!(Instant::now() < deadline, "the gateway was never asked again");
        env.build(&config).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.model_ids(&config).await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asks_for_a_new_key_when_portkey_revokes_one_that_worked() {
    let env = setup();
    env.plugins.portkey.set_interval(Duration::from_millis(300));
    let portkey = gateway().await;
    env.connect("pk-workspace", Some(&portkey.origin)).await;
    let config = on();
    env.model(&config, "@openai-prod/chat-latest").await;

    *portkey.reply.lock() = Some((401, json!({"status": "failure", "message": "Invalid API Key"})));
    let status = env.needs_auth(&config).await;
    assert_eq!(status, json!({"status": "needs_auth", "message": "Portkey rejected the API key (HTTP 401): Invalid API Key"}));
    assert!(env.until(&config, |ids| ids.is_empty()).await.is_empty());

    *portkey.reply.lock() = None;
    env.connect("pk-new", Some(&portkey.origin)).await;
    env.model(&config, "@openai-prod/chat-latest").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stays_idle_without_a_key_or_a_gateway_of_its_own() {
    let env = setup();
    assert!(env.build(&on()).await.provider(PROVIDER).is_none());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(env.build(&on()).await.provider(PROVIDER).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connects_from_portkeys_environment_variables() {
    let _alone = ENV.write();
    let env = setup_unlocked();
    let portkey = gateway().await;
    // SAFETY: no other test of this binary runs meanwhile.
    unsafe {
        std::env::set_var("PORTKEY_BASE_URL", &portkey.origin);
        std::env::set_var("PORTKEY_API_KEY", "pk-env");
    }
    let config = on();
    env.model(&config, "@openai-prod/chat-latest").await;
    let methods: Vec<Value> = env.integrations().get(PROVIDER).await.unwrap().unwrap().methods.iter().map(|m| m.to_json()).collect();
    unsafe {
        std::env::remove_var("PORTKEY_BASE_URL");
        std::env::remove_var("PORTKEY_API_KEY");
    }
    assert_eq!(portkey.header(0, "x-portkey-api-key").as_deref(), Some("pk-env"));
    assert_eq!(methods[0], json!({"type": "key", "label": "Portkey API key"}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn does_nothing_while_its_flag_is_off() {
    let env = setup();
    let portkey = gateway().await;
    let config = config(Some(json!({"settings": {"baseURL": portkey.origin, "apiKey": "pk-config"}})), json!({}), false);
    env.build(&config).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    env.build(&config).await;

    // Only the key every provider config names gets, from the configured-provider plugin: none of Portkey's own.
    let integration = env.integrations().get(PROVIDER).await.unwrap().unwrap();
    assert_eq!(integration.name, "portkey");
    let methods: Vec<Value> = integration.methods.iter().map(|m| m.to_json()).collect();
    assert_eq!(methods, [json!({"type": "key", "label": "Manually enter API Key"})]);
    assert!(env.plugins.portkey.location(KEY).is_none());
    assert!(portkey.requests.lock().is_empty());
}
