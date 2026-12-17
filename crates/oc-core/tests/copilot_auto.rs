//! GitHub Copilot on 2.2.7 (`packages/core/test/plugin/provider-github-copilot.test.ts`): the account's API
//! endpoint from `/copilot_internal/user` (the stored one when the lookup fails), the native packages of the synced
//! catalog, and Copilot Auto (the `auto` model, the `/auto` router with the session's prompt, the pick kept per
//! session with its `Copilot-Session-Token`, a new route after compaction, the chat fallback, and
//! `experimental.model.resolve` choosing a model hidden from the picker). 2.5.1 (#63093): the account's Auto tiers
//! from `/meta` as the Auto model's variants, the variant sent to `/auto` as `tier`, a pick per tier, a compaction
//! keeping the last pick when routing fails, and the failures of a tier the account lacks or can't route. Every
//! request goes to a local mock.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use oc_ai::credentials::store::CreateCredential;
use oc_ai::credentials::{CredentialValue, OAuthValue};
use oc_core::models::Models;
use oc_core::plugin_request::{self, Kind};
use oc_core::plugins::Plugins;
use oc_schema::types::ModelRef;
use parking_lot::Mutex;
use serde_json::{json, Value};

const KEY: &str = "/loc";

#[derive(Default)]
struct Api {
    /// `(method path, authorization, body)` of every request.
    requests: Mutex<Vec<(String, Option<String>, Value)>>,
    picks: Mutex<Vec<(u16, Value)>>,
    /// The answer once `picks` is empty: `Some` picks it, `None` is a 503.
    pick: Mutex<Option<Value>>,
    user_fails: Mutex<bool>,
    base: Mutex<String>,
    /// The `/models` list (`None`: the default one).
    models: Mutex<Option<Value>>,
    /// The `/meta` answer (`None`: 404).
    meta: Mutex<Option<(u16, Value)>>,
}

fn remote(id: &str, extra: Value) -> Value {
    let mut model = json!({
        "model_picker_enabled": false, "id": id, "name": id, "version": id, "supported_endpoints": ["/chat/completions"],
        "capabilities": {"family": id, "limits": {"max_prompt_tokens": 128000, "max_output_tokens": 64000}, "supports": {"tool_calls": true}},
    });
    for (k, v) in extra.as_object().unwrap() {
        model[k] = v.clone();
    }
    model
}

async fn serve(api: Arc<Api>) -> String {
    async fn user(State(api): State<Arc<Api>>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
        let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from);
        api.requests.lock().push(("GET /copilot_internal/user".into(), auth, Value::Null));
        if *api.user_fails.lock() {
            return (StatusCode::NOT_FOUND, Json(json!({})));
        }
        let base = api.base.lock().clone();
        (StatusCode::OK, Json(json!({"chat_enabled": true, "endpoints": {"api": format!("{base}/live//")}})))
    }
    async fn models(State(api): State<Arc<Api>>, headers: HeaderMap) -> Json<Value> {
        let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from);
        api.requests.lock().push(("GET /models".into(), auth, Value::Null));
        if let Some(models) = api.models.lock().clone() {
            return Json(models);
        }
        Json(json!({"data": [
            remote("routed", json!({"billing": {"auto_discount": 0.1}})),
            remote("other", json!({"billing": {"auto_discount": 0.1}, "supported_endpoints": ["/v1/messages"]})),
            remote("fallback", json!({"is_chat_fallback": true})),
        ]}))
    }
    async fn auto(State(api): State<Arc<Api>>, headers: HeaderMap, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
        let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from);
        assert_eq!(headers.get("x-github-api-version").and_then(|v| v.to_str().ok()), Some("2026-08-01"));
        api.requests.lock().push(("POST /auto".into(), auth, body));
        let mut picks = api.picks.lock();
        if !picks.is_empty() {
            let (status, answer) = picks.remove(0);
            return (StatusCode::from_u16(status).unwrap(), Json(answer));
        }
        match api.pick.lock().clone() {
            Some(answer) => (StatusCode::OK, Json(answer)),
            None => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({}))),
        }
    }
    async fn meta(State(api): State<Arc<Api>>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
        let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from);
        assert_eq!(headers.get("x-github-api-version").and_then(|v| v.to_str().ok()), Some("2026-08-01"));
        api.requests.lock().push(("GET /meta".into(), auth, Value::Null));
        match api.meta.lock().clone() {
            Some((status, body)) => (StatusCode::from_u16(status).unwrap(), Json(body)),
            None => (StatusCode::NOT_FOUND, Json(json!({}))),
        }
    }
    let app = Router::new()
        .route("/copilot_internal/user", get(user))
        .route("/live/models", get(models))
        .route("/stored/models", get(models))
        .route("/live/auto", post(auto))
        .route("/live/meta", get(meta))
        .route("/stored/meta", get(meta))
        .with_state(api.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    *api.base.lock() = base.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

struct Env {
    _home: tempfile::TempDir,
    models: Arc<Models>,
    plugins: Arc<Plugins>,
}

async fn setup(api: &Arc<Api>, base: &str) -> Env {
    let home = tempfile::tempdir().unwrap();
    // SAFETY: every test of this binary sets the same values, before any client reads them.
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", home.path());
        std::env::remove_var("GITHUB_TOKEN");
        std::env::remove_var("COPILOT_GITHUB_TOKEN");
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
    models.integrations_for(Some(KEY));
    // The account lookup goes to the mock (`OCD_TEST_GITHUB_API` for the binary).
    plugins.copilot.set_github_api(Some(base.to_string()));
    let _ = api;
    Env { _home: home, models, plugins }
}

async fn sign_in(env: &Env, token: &str, base: &str) {
    let store = env.models.integrations.store();
    let value: CredentialValue = OAuthValue {
        method_id: "device".into(),
        refresh: token.into(),
        access: token.into(),
        expires: 0,
        metadata: Some(json!({"apiEndpoint": format!("{base}/stored")}).as_object().unwrap().clone()),
    }
    .into_value();
    store.create(CreateCredential { id: None, integration_id: "github-copilot".into(), value, label: None, activate: Some(true) }).await.unwrap();
}

fn auto() -> ModelRef {
    ModelRef { id: "auto".into(), provider_id: "github-copilot".into(), variant: None }
}

async fn resolve(env: &Env, kind: Kind, session: &str) -> String {
    plugin_request::resolve_model(&env.plugins, KEY, session, "build", kind, &auto()).await.unwrap().id
}

/// Resolves `auto` with the Auto tier `tier` (a variant) for a primary request: the routed model, or the failure.
async fn resolve_tier(env: &Env, tier: Option<&str>, session: &str) -> Result<String, String> {
    let model = ModelRef { variant: tier.map(String::from), ..auto() };
    plugin_request::resolve_model(&env.plugins, KEY, session, "build", Kind::Primary, &model).await.map(|m| m.id).map_err(|e| e.to_string())
}

fn sorted_paths(api: &Api) -> Vec<String> {
    let mut paths: Vec<String> = api.requests.lock().iter().map(|r| r.0.clone()).collect();
    paths.sort();
    paths
}

async fn session_token(env: &Env, model: &str) -> Option<String> {
    let resolved = env.models.catalog_at(&[], Some(KEY)).await.unwrap().resolve("github-copilot", model, None, None).unwrap();
    let mut req = oc_ai::LLMRequest::new(resolved.language_model.clone());
    let reference = ModelRef { id: model.into(), provider_id: "github-copilot".into(), variant: None };
    plugin_request::model_request(&env.plugins, KEY, Kind::Primary, "ses_1", "build", &reference, &mut req).await.unwrap();
    req.http.and_then(|h| h.headers).and_then(|h| h.get("Copilot-Session-Token").cloned())
}

#[tokio::test]
async fn copilot_auto_routes_each_session_and_keeps_the_pick_until_compaction() {
    let api = Arc::new(Api::default());
    let base = serve(api.clone()).await;
    let env = setup(&api, &base).await;
    sign_in(&env, "gho_first", &base).await;
    *api.picks.lock() = vec![
        (200, json!({"session_token": "token-routed", "expires_at": 4_000_000_000u64, "selected_model": {"id": "routed"}})),
        (200, json!({"session_token": "token-other", "expires_at": 4_000_000_000u64, "selected_model": {"id": "other"}})),
        (503, json!({})),
    ];

    // The account's endpoint (trailing slashes removed) serves the list, and the catalog runs on native packages.
    let catalog = env.models.catalog_at(&[], Some(KEY)).await.unwrap();
    let copilot = catalog.record("github-copilot").expect("copilot");
    let live = format!("{base}/live");
    let auto_model = &copilot.models["auto"];
    assert_eq!(auto_model.package.as_deref(), Some("@opencode/ai/providers/openai-compatible"));
    assert_eq!(auto_model.settings.as_ref().unwrap()["baseURL"], json!(live));
    assert_eq!(copilot.models["other"].package.as_deref(), Some("@opencode/ai/providers/anthropic"));
    assert_eq!(copilot.models["other"].settings.as_ref().unwrap()["baseURL"], json!(format!("{live}/v1")));
    // Free plans hide every model from the picker; Auto is the one they can select.
    assert!(!copilot.models["routed"].enabled);
    // The model list and the Auto tiers load side by side; without `/meta` (404), the standard tiers.
    assert_eq!(sorted_paths(&api), ["GET /copilot_internal/user", "GET /meta", "GET /models"]);
    let tiers: Vec<&str> = auto_model.variants.iter().map(|v| v.id.as_str()).collect();
    assert_eq!(tiers, ["efficiency", "balance", "intelligence"]);
    assert_eq!(api.requests.lock()[0].1.as_deref(), Some("Bearer gho_first"));

    // Titles use Copilot's utility model, so they never route.
    assert_eq!(resolve(&env, Kind::Title, "ses_1").await, "auto");
    assert_eq!(resolve(&env, Kind::Primary, "ses_1").await, "routed");
    assert_eq!(resolve(&env, Kind::Primary, "ses_1").await, "routed");
    assert_eq!(resolve(&env, Kind::Generate, "ses_1").await, "routed");
    let autos: Vec<(Option<String>, Value)> = api.requests.lock().iter().filter(|r| r.0 == "POST /auto").map(|r| (r.1.clone(), r.2.clone())).collect();
    assert_eq!(autos, [(Some("Bearer gho_first".to_string()), json!({"prompt": ""}))]);
    assert_eq!(session_token(&env, "routed").await.as_deref(), Some("token-routed"));
    // Copilot rejects the token for any model but the one it was issued for.
    assert_eq!(session_token(&env, "other").await, None);

    // The request after a compaction routes again; the compaction request itself keeps the token.
    env.plugins.copilot.compacted(KEY, "ses_1");
    assert_eq!(session_token(&env, "routed").await.as_deref(), Some("token-routed"));
    assert_eq!(resolve(&env, Kind::Primary, "ses_1").await, "other");
    assert_eq!(session_token(&env, "other").await.as_deref(), Some("token-other"));

    // A router failure serves the chat fallback, without a token.
    assert_eq!(resolve(&env, Kind::Primary, "ses_2").await, "fallback");
    assert_eq!(api.requests.lock().iter().filter(|r| r.0 == "POST /auto").count(), 3);

    // `experimental.model.resolve` serves the session with the routed model, though the picker hides it.
    let catalog = env.models.catalog_at(&[], Some(KEY)).await.unwrap();
    let resolved = env.models.resolve_for_session(Some(KEY), &catalog, "ses_1", Some(&auto()), None, Kind::Primary, "build").await.unwrap();
    assert_eq!((resolved.model.provider_id.as_str(), resolved.model.id.as_str()), ("github-copilot", "other"));
}

#[tokio::test]
async fn the_stored_endpoint_serves_when_the_account_lookup_fails() {
    let api = Arc::new(Api::default());
    let base = serve(api.clone()).await;
    *api.user_fails.lock() = true;
    let env = setup(&api, &base).await;
    sign_in(&env, "gho_stored", &base).await;
    let catalog = env.models.catalog_at(&[], Some(KEY)).await.unwrap();
    let copilot = catalog.record("github-copilot").expect("copilot");
    assert_eq!(copilot.models["auto"].settings.as_ref().unwrap()["baseURL"], json!(format!("{base}/stored")));
    assert_eq!(sorted_paths(&api), ["GET /copilot_internal/user", "GET /meta", "GET /models"]);
}

fn tiered_models() -> Value {
    json!({"data": [remote("routed", json!({"auto": true, "billing": {"restricted_to": ["free"]},
        "capabilities": {"family": "routed", "limits": {"max_prompt_tokens": 128000, "max_output_tokens": 64000},
                         "supports": {"tool_calls": true, "reasoning_effort": ["low", "high"]}}}))]})
}

fn autos(api: &Api) -> Vec<Value> {
    api.requests.lock().iter().filter(|r| r.0 == "POST /auto").map(|r| r.2.clone()).collect()
}

// provider-github-copilot.test.ts "offers account-enabled Auto tiers and routes again when the selected tier
// changes" (2.5.1, #63093).
#[tokio::test]
async fn copilot_auto_offers_the_account_tiers_and_routes_again_when_the_tier_changes() {
    let api = Arc::new(Api::default());
    let base = serve(api.clone()).await;
    *api.models.lock() = Some(tiered_models());
    *api.meta.lock() = Some((200, json!({"auto": {"tiers": [
        {"id": "efficiency", "type": "auto", "status": {"enabled": true}},
        {"id": "balance", "type": "auto", "status": {"enabled": false}},
        {"id": "intelligence", "type": "auto", "status": {"enabled": true}},
        {"id": "manual", "type": "manual", "status": {"enabled": true}},
    ]}})));
    *api.pick.lock() = Some(json!({"selected_model": {"id": "routed"}, "session_token": "tier-token", "expires_at": 4_000_000_000u64}));
    let env = setup(&api, &base).await;
    sign_in(&env, "gho_tiers", &base).await;

    let catalog = env.models.catalog_at(&[], Some(KEY)).await.unwrap();
    let copilot = catalog.record("github-copilot").expect("copilot");
    // A model marked `auto` joins the pool; the picker hides it, so Auto is the one to select.
    let enabled: Vec<&String> = copilot.models.values().filter(|m| m.enabled).map(|m| &m.id).collect();
    assert_eq!(enabled, ["auto"]);
    let tiers: Vec<&str> = copilot.models["auto"].variants.iter().map(|v| v.id.as_str()).collect();
    assert_eq!(tiers, ["efficiency", "intelligence"]);

    assert_eq!(resolve_tier(&env, Some("efficiency"), "ses_1").await.unwrap(), "routed");
    assert_eq!(resolve_tier(&env, Some("efficiency"), "ses_1").await.unwrap(), "routed");
    assert_eq!(autos(&api), [json!({"prompt": "", "tier": "efficiency"})]);
    resolve_tier(&env, Some("intelligence"), "ses_1").await.unwrap();
    assert_eq!(autos(&api).len(), 2);
    assert_eq!(autos(&api)[1]["tier"], "intelligence");
    // Untiered: routed again, without a tier, and the pick's token goes with the request.
    assert_eq!(resolve_tier(&env, None, "ses_1").await.unwrap(), "routed");
    assert_eq!(session_token(&env, "routed").await.as_deref(), Some("tier-token"));
    assert_eq!(autos(&api)[2], json!({"prompt": ""}));
    // `default` is no tier.
    resolve_tier(&env, Some("default"), "ses_1").await.unwrap();
    assert_eq!(autos(&api).len(), 3);
    let rejected = resolve_tier(&env, Some("balance"), "ses_1").await.unwrap_err();
    assert_eq!(rejected, "Copilot Auto tier 'balance' is not enabled for this account");
    // A failed hook is a defect upstream: the session error is `unknown`, not `provider.no-route`.
    let catalog = env.models.catalog_at(&[], Some(KEY)).await.unwrap();
    let balance = ModelRef { variant: Some("balance".into()), ..auto() };
    let Err(error) = env.models.resolve_for_session(Some(KEY), &catalog, "ses_1", Some(&balance), None, Kind::Primary, "build").await else {
        panic!("the tier should fail")
    };
    assert_eq!(error.to_string(), rejected);
    assert_eq!(oc_core::models::ModelError::session_error_type(&error), "unknown");
    assert_eq!(autos(&api).len(), 3);
    resolve_tier(&env, Some("intelligence"), "ses_1").await.unwrap();
    assert_eq!(autos(&api).len(), 4);

    // After compaction, a failed route keeps the last pick while its token is valid and the next request tries again.
    env.plugins.copilot.compacted(KEY, "ses_1");
    *api.pick.lock() = None;
    assert_eq!(resolve_tier(&env, Some("intelligence"), "ses_1").await.unwrap(), "routed");
    resolve_tier(&env, Some("intelligence"), "ses_1").await.unwrap();
    assert_eq!(autos(&api).len(), 6);
    let failed = resolve_tier(&env, Some("intelligence"), "ses_child").await.unwrap_err();
    assert_eq!(failed, "Copilot Auto could not select tier 'intelligence'");
    // An Auto-only model needs the router's session token, so there is no fallback.
    let untiered = resolve_tier(&env, None, "ses_child").await.unwrap_err();
    assert_eq!(untiered, "Copilot Auto could not select a model");
    assert_eq!(autos(&api).len(), 8);

    // A tier the router answers with a model the account's list lacks.
    *api.pick.lock() = Some(json!({"selected_model": {"id": "gone"}, "session_token": "t", "expires_at": 4_000_000_000u64}));
    let unavailable = resolve_tier(&env, Some("efficiency"), "ses_other").await.unwrap_err();
    assert_eq!(unavailable, "Copilot Auto tier 'efficiency' selected an unavailable model");
}

// The same test's last part: until the account's tiers are known (`/meta` failed), the standard ones are offered and
// left to the router.
#[tokio::test]
async fn copilot_auto_offers_the_standard_tiers_until_the_account_tiers_are_known() {
    let api = Arc::new(Api::default());
    let base = serve(api.clone()).await;
    *api.models.lock() = Some(tiered_models());
    *api.meta.lock() = Some((403, json!({})));
    *api.pick.lock() = Some(json!({"selected_model": {"id": "routed"}, "session_token": "tier-token", "expires_at": 4_000_000_000u64}));
    let env = setup(&api, &base).await;
    sign_in(&env, "gho_tiers", &base).await;
    let catalog = env.models.catalog_at(&[], Some(KEY)).await.unwrap();
    let copilot = catalog.record("github-copilot").expect("copilot");
    let tiers: Vec<&str> = copilot.models["auto"].variants.iter().map(|v| v.id.as_str()).collect();
    assert_eq!(tiers, ["efficiency", "balance", "intelligence"]);
    assert_eq!(resolve_tier(&env, Some("balance"), "ses_child").await.unwrap(), "routed");
    // An unknown tier list leaves any tier to the router.
    assert_eq!(resolve_tier(&env, Some("custom"), "ses_other").await.unwrap(), "routed");
    assert_eq!(autos(&api), [json!({"prompt": "", "tier": "balance"}), json!({"prompt": "", "tier": "custom"})]);
}

// models.test.ts "offers standard Auto tiers when metadata discovery is unsupported" (405; 404 is the default above).
#[tokio::test]
async fn copilot_auto_offers_the_standard_tiers_without_metadata_discovery() {
    let api = Arc::new(Api::default());
    let base = serve(api.clone()).await;
    *api.models.lock() = Some(tiered_models());
    *api.meta.lock() = Some((405, json!({})));
    let env = setup(&api, &base).await;
    sign_in(&env, "gho_tiers", &base).await;
    let catalog = env.models.catalog_at(&[], Some(KEY)).await.unwrap();
    let copilot = catalog.record("github-copilot").expect("copilot");
    let tiers: Vec<&str> = copilot.models["auto"].variants.iter().map(|v| v.id.as_str()).collect();
    assert_eq!(tiers, ["efficiency", "balance", "intelligence"]);
    // The standard list limits the choices.
    assert_eq!(
        resolve_tier(&env, Some("custom"), "ses_1").await.unwrap_err(),
        "Copilot Auto tier 'custom' is not enabled for this account"
    );
}
