//! The LiteLLM provider's env variables (`provider-litellm.test.ts`, #68347): `LITELLM_BASE_URL` names the proxy and
//! `LITELLM_PROXY_API_KEY` authenticates discovery from its first request. Its own binary, since the variables are
//! the process's; the proxy is a stand-in on 127.0.0.1 whose model routes answer 401 without the key.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use oc_config::schema::{Entry, Info};
use oc_core::models::Models;
use oc_core::plugins::Plugins;
use parking_lot::Mutex;
use serde_json::{Value, json};

const KEY: &str = "/loc";

#[derive(Default)]
struct Proxy {
    requests: Mutex<Vec<(String, Option<String>)>>,
}

async fn answer(State(proxy): State<Arc<Proxy>>, uri: OriginalUri, headers: HeaderMap) -> Response {
    let path = uri.0.path().to_string();
    let authorization = headers.get("authorization").and_then(|v| v.to_str().ok()).map(str::to_string);
    proxy.requests.lock().push((path.clone(), authorization.clone()));
    if authorization.as_deref() != Some("Bearer sk-key") {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": {"message": "No api key passed in."}}))).into_response();
    }
    let captured: Value = serde_json::from_str(include_str!("fixtures/litellm.json")).unwrap();
    match path.as_str() {
        "/v1/model/info" => Json(captured["model_info"].clone()).into_response(),
        "/v1/models" => Json(captured["models"].clone()).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovers_with_litellms_environment_variables_from_the_first_request() {
    let proxy = Arc::new(Proxy::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(answer).with_state(proxy.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let home = tempfile::tempdir().unwrap();
    // SAFETY: this binary's only test sets them before anything reads the environment.
    unsafe {
        std::env::set_var("OPENCODE_DISABLE_MODELS_FETCH", "1");
        std::env::set_var("OPENCODE_TEST_HOME", home.path());
        std::env::remove_var("LITELLM_API_KEY");
        std::env::remove_var("LITELLM_PROXY_URL");
        std::env::set_var("LITELLM_BASE_URL", format!("{origin}/v1"));
        std::env::set_var("LITELLM_PROXY_API_KEY", "sk-key");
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
    let config = vec![Entry::document(None, Info::from_value(&json!({"experimental": {"litellm": true}})).unwrap())];

    let deadline = Instant::now() + Duration::from_secs(60);
    let catalog = loop {
        let catalog = models.catalog_at(&config, Some(KEY)).await.unwrap();
        if catalog.model("litellm", "stub-chat").is_some() {
            break catalog;
        }
        assert!(Instant::now() < deadline, "stub-chat was never discovered");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let first = proxy.requests.lock().first().cloned().expect("a request");
    assert_eq!(first, ("/v1/model/info".to_string(), Some("Bearer sk-key".to_string())));
    let settings = Value::Object(catalog.provider("litellm").unwrap().settings.clone().unwrap());
    assert_eq!(settings["baseURL"], json!(format!("{origin}/v1")));
    // The env variables connect the integration without a form: the environment names the proxy.
    let integration = models.integrations_for(Some(KEY)).get("litellm").await.unwrap().expect("the LiteLLM integration");
    let methods = serde_json::to_value(&integration.methods).unwrap();
    assert!(methods.as_array().unwrap().iter().all(|m| m.get("form").is_none() || m["form"].is_null()), "{methods}");
    plugins.close(KEY).await;
}
