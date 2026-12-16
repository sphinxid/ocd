//! bedrock-converse.test.ts (2.5.1, #69242): "signs for the region its URL was built for, whatever the request's
//! ConfigProvider says". The region is resolved once, when the model is made, for the URL and the SigV4 scope alike;
//! an environment that changes afterwards (upstream: the request's ConfigProvider) changes neither. Its own test
//! binary, since it sets process environment variables.

use oc_ai::*;
use serde_json::json;

#[tokio::test]
async fn signs_for_the_region_its_url_was_built_for() {
    let scratch = std::env::temp_dir().join(format!("ocd-bedrock-region-{}", std::process::id()));
    // SAFETY: this binary has this one test, so nothing reads the environment concurrently.
    unsafe {
        for name in ["AWS_PROFILE", "AWS_DEFAULT_PROFILE", "AWS_SESSION_TOKEN", "AWS_BEARER_TOKEN_BEDROCK", "AWS_DEFAULT_REGION"] {
            std::env::remove_var(name);
        }
        // No shared files are read: the credentials come from the environment.
        std::env::set_var("AWS_CONFIG_FILE", scratch.join("config"));
        std::env::set_var("AWS_SHARED_CREDENTIALS_FILE", scratch.join("credentials"));
        std::env::set_var("AWS_REGION", "eu-central-1");
        std::env::set_var("AWS_ACCESS_KEY_ID", "AKIACHAINEXAMPLE");
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "chain-secret");
    }
    let model = oc_ai::providers::language_model(
        "@opencode/ai/providers/amazon-bedrock",
        "anthropic.claude-3-5-sonnet-20240620-v1:0",
        json!({}).as_object().unwrap(),
    )
    .unwrap();
    // SAFETY: as above.
    unsafe { std::env::set_var("AWS_REGION", "us-west-2") };
    let compiled = Client::new().compile(&LLMRequest::new(model).prompt("hi")).await.unwrap();
    let url = url::Url::parse(&compiled.prepared.url).unwrap();
    assert_eq!(url.origin().ascii_serialization(), "https://bedrock-runtime.eu-central-1.amazonaws.com");
    let authorization = compiled.prepared.headers.get("authorization").cloned().unwrap_or_default();
    assert!(authorization.contains("/eu-central-1/bedrock/aws4_request"), "{authorization}");
}
