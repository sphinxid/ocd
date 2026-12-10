//! provider.test.ts (2.4.6, #68544): "reads Google's API key from the first set of its environment variables".
//! Its own test binary, with one test, because it sets process environment variables.

use oc_ai::*;
use serde_json::json;

const NAMES: [&str; 3] = ["GOOGLE_GENERATIVE_AI_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY"];

async fn key(package: &str, env: &[(&str, &str)]) -> Option<String> {
    for name in NAMES {
        // SAFETY: this binary runs a single test, so no other thread reads the environment meanwhile.
        unsafe { std::env::remove_var(name) };
    }
    for (name, value) in env {
        unsafe { std::env::set_var(name, value) };
    }
    let settings = json!({}).as_object().cloned().unwrap();
    let model = oc_ai::providers::language_model(package, "gemini-3.5-flash", &settings).unwrap();
    let request = LLMRequest::new(model).prompt("hi");
    let compiled = oc_ai::client::Client::new().compile(&request).await;
    compiled.ok().and_then(|c| c.prepared.headers.get("x-goog-api-key").cloned())
}

#[tokio::test]
async fn reads_googles_api_key_from_the_first_set_of_its_environment_variables() {
    for package in ["@opencode/ai/providers/google", "@opencode/ai/providers/google/interactions"] {
        assert_eq!(key(package, &[("GEMINI_API_KEY", "gemini"), ("GOOGLE_API_KEY", "google")]).await.as_deref(), Some("gemini"));
        assert_eq!(key(package, &[("GOOGLE_API_KEY", "google")]).await.as_deref(), Some("google"));
        assert_eq!(
            key(package, &[("GOOGLE_GENERATIVE_AI_API_KEY", "generative"), ("GEMINI_API_KEY", "gemini")]).await.as_deref(),
            Some("generative")
        );
        assert_eq!(key(package, &[]).await, None);
    }
    // The explicit key still wins over the environment.
    unsafe { std::env::set_var("GEMINI_API_KEY", "gemini") };
    let settings = json!({"apiKey": "explicit"}).as_object().cloned().unwrap();
    let model = oc_ai::providers::language_model("@opencode/ai/providers/google", "gemini-3.5-flash", &settings).unwrap();
    let compiled = oc_ai::client::Client::new().compile(&LLMRequest::new(model).prompt("hi")).await.unwrap();
    assert_eq!(compiled.prepared.headers.get("x-goog-api-key").map(String::as_str), Some("explicit"));
    unsafe { std::env::remove_var("GEMINI_API_KEY") };
}
