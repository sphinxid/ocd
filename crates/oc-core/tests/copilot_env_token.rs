//! GitHub Copilot with a `COPILOT_GITHUB_TOKEN` connection (2.5.1, #69152;
//! `packages/core/test/plugin/provider-github-copilot.test.ts` "loads the account's model list for a
//! COPILOT_GITHUB_TOKEN connection"): the key connection loads the account's endpoint, model list and Auto tiers
//! with the token as bearer, like an OAuth login. Its own test binary, since the variable is process-wide. Every
//! request goes to a local mock; the token is a fake value.

use std::sync::Arc;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use oc_core::models::Models;
use oc_core::plugins::Plugins;
use parking_lot::Mutex;
use serde_json::{json, Value};

const KEY: &str = "/loc";

#[derive(Default)]
struct Api {
    /// `(path, authorization)` of every request.
    requests: Mutex<Vec<(String, Option<String>)>>,
    base: Mutex<String>,
}

fn record(api: &Api, path: &str, headers: &HeaderMap) {
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from);
    api.requests.lock().push((path.to_string(), auth));
}

async fn serve(api: Arc<Api>) -> String {
    async fn user(State(api): State<Arc<Api>>, headers: HeaderMap) -> Json<Value> {
        record(&api, "/copilot_internal/user", &headers);
        let base = api.base.lock().clone();
        Json(json!({"chat_enabled": true, "endpoints": {"api": format!("{base}/business")}}))
    }
    async fn models(State(api): State<Arc<Api>>, headers: HeaderMap) -> Json<Value> {
        record(&api, "/business/models", &headers);
        Json(json!({"data": [{
            "model_picker_enabled": true, "id": "gpt-5", "name": "GPT-5", "version": "gpt-5", "supported_endpoints": ["/responses"],
            "capabilities": {"family": "gpt-5", "limits": {"max_prompt_tokens": 128000, "max_output_tokens": 64000}, "supports": {"tool_calls": true}},
        }]}))
    }
    async fn meta(State(api): State<Arc<Api>>, headers: HeaderMap) -> Json<Value> {
        record(&api, "/business/meta", &headers);
        Json(json!({}))
    }
    let app = Router::new()
        .route("/copilot_internal/user", get(user))
        .route("/business/models", get(models))
        .route("/business/meta", get(meta))
        .with_state(api.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    *api.base.lock() = base.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

#[tokio::test]
async fn a_copilot_github_token_connection_loads_the_account_model_list() {
    let api = Arc::new(Api::default());
    let base = serve(api.clone()).await;
    let home = tempfile::tempdir().unwrap();
    // SAFETY: this binary's only test sets them before any client reads them.
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", home.path());
        std::env::remove_var("GITHUB_TOKEN");
        std::env::set_var("COPILOT_GITHUB_TOKEN", "env-token");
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
    plugins.copilot.set_github_api(Some(base.clone()));

    // The models.dev catalog lists models this account's list doesn't offer; the synced list replaces them.
    let catalog = models.catalog_at(&[], Some(KEY)).await.unwrap();
    let copilot = catalog.record("github-copilot").expect("copilot");
    let ids: Vec<&String> = copilot.models.keys().collect();
    assert_eq!(ids, ["gpt-5"]);
    assert_eq!(copilot.models["gpt-5"].settings.as_ref().unwrap()["baseURL"], json!(format!("{base}/business")));
    assert_eq!(copilot.source_connection.as_deref(), Some("env:COPILOT_GITHUB_TOKEN"));
    let state = plugins.copilot.state(KEY);
    assert_eq!(state.token.as_deref(), Some("env-token"));
    // `/meta` lists no Auto block: the account has no tiers.
    assert_eq!(state.tiers, Some(vec![]));

    let mut paths: Vec<String> = api.requests.lock().iter().map(|r| r.0.clone()).collect();
    paths.sort();
    assert_eq!(paths, ["/business/meta", "/business/models", "/copilot_internal/user"]);
    let mut tokens: Vec<Option<String>> = api.requests.lock().iter().map(|r| r.1.clone()).collect();
    tokens.dedup();
    assert_eq!(tokens, [Some("Bearer env-token".to_string())]);
}
