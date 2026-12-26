//! Port of `packages/core/test/models.test.ts` and `packages/core/test/plugin/models-dev.test.ts` (2.2.2:
//! models.dev v2 catalog; 2.4.6: the gzipped, version-fenced cache; 2.5.1: `models-dev:v7` (2.6.4: `v9`, 2.6.7: `v10`), the speeds
//! list and promotions).

use async_trait::async_trait;
use oc_ai::catalog::models_dev::{
    body_digest, bundled, cache_key, decode_catalog, decode_compiled_snapshot, decode_snapshot, decode_snapshot_for_compile,
    filter_snapshots, gunzip_snapshots, gzip_snapshots, integrations, normalize, released, view, CatalogCache, CompiledSnapshot,
    HttpGet, HttpResponse, IntegrationMethod, MemoryCache, ModelsDev, ModelsDevOptions, Snapshot, CATALOG_PATH, DEFAULT_CACHE_KEY,
};
use oc_ai::catalog::plugins::ModelsDevPlugin;
use oc_ai::catalog::registry::{Access, Catalog, CatalogPlugin, ProviderEditor};
use oc_ai::catalog::types::Activation;
use oc_ai::FreeformFormat;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::Arc;

const META_KEY: &str = "models-dev:v10:catalog:meta";

/// A chat model in the models.dev v2 shape, served over one OpenAI-compatible API.
fn source_model(id: &str, extra: Value) -> Value {
    let mut m = json!({
        "id": id, "type": "chat", "name": id, "description": "A model", "release_date": "2026-01-01",
        "modalities": {"input": ["text"], "output": ["text"]},
        "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}, "temperature": true},
        "limit": {"context": 128000, "output": 8192},
        "api": {"chat-completions": {
            "base_url": "https://api.example.test/v1",
            "sdk": {"aisdk": "@ai-sdk/openai-compatible", "opencodeai": "@opencode/ai/providers/openai-compatible"}
        }}
    });
    for (k, v) in extra.as_object().unwrap() {
        m[k] = v.clone();
    }
    m
}

fn fixture() -> Value {
    json!({
        "acme": {
            "id": "acme", "name": "Acme", "env": ["ACME_API_KEY"],
            "models": {
                "acme-1": source_model("acme-1", json!({
                    "name": "Acme One",
                    "api": {"chat-completions": {
                        "base_url": "https://api.acme.test/v1",
                        "sdk": {"aisdk": "@ai-sdk/openai-compatible", "opencodeai": "@opencode/ai/providers/openai-compatible"},
                        "compatibility": {"reasoning_field": "vendor_reasoning"}
                    }}
                }))
            }
        }
    })
}

fn zero_cost() -> Value {
    json!([{"input": 0, "output": 0, "cache": {"read": 0, "write": 0}}])
}

fn fixture_snapshot() -> Value {
    json!([{
        "info": {"id": "acme", "name": "Acme", "activation": "auto", "package": "@opencode/ai/providers/openai-compatible", "settings": {"baseURL": "https://api.acme.test/v1"}},
        "models": [{
            "id": "acme-1", "modelID": "acme-1", "providerID": "acme", "type": "chat", "name": "Acme One",
            "compatibility": {"reasoningField": "vendor_reasoning"},
            "settings": {"provider": "acme"},
            "capabilities": {"tools": true, "input": ["text"], "output": ["text"], "temperature": true},
            "variants": [], "time": {"released": 1767225600000i64},
            "cost": zero_cost(),
            "status": "active", "enabled": true, "limit": {"context": 128000, "output": 8192}
        }],
        "environment": ["ACME_API_KEY"]
    }])
}

fn fixture2() -> Value {
    json!({
        "beta": {
            "id": "beta", "name": "Beta", "env": ["BETA_API_KEY"],
            "models": {
                "beta-1": source_model("beta-1", json!({
                    "name": "Beta One", "release_date": "2026-02-01",
                    "capabilities": {"tools": {"supported": false}, "reasoning": {"supported": false}, "temperature": false},
                    "limit": {"context": 64000, "output": 4096}
                }))
            }
        }
    })
}

fn fixture2_snapshot() -> Value {
    json!([{
        "info": {"id": "beta", "name": "Beta", "activation": "auto", "package": "@opencode/ai/providers/openai-compatible", "settings": {"baseURL": "https://api.example.test/v1"}},
        "models": [{
            "id": "beta-1", "modelID": "beta-1", "providerID": "beta", "type": "chat", "name": "Beta One",
            "settings": {"provider": "beta"},
            "capabilities": {"tools": false, "input": ["text"], "output": ["text"], "temperature": false},
            "variants": [], "time": {"released": 1769904000000i64},
            "cost": zero_cost(),
            "status": "active", "enabled": true, "limit": {"context": 64000, "output": 4096}
        }],
        "environment": ["BETA_API_KEY"]
    }])
}

fn to_json(data: &[Snapshot]) -> Value {
    Value::Array(
        data.iter()
            .map(|s| json!({"info": s.info, "models": s.models, "environment": s.environment}))
            .collect(),
    )
}

#[derive(Debug, Clone, PartialEq)]
struct Call {
    url: String,
    user_agent: String,
    if_none_match: Option<String>,
}

struct MockHttp {
    status: Mutex<u16>,
    body: Mutex<String>,
    etag: Mutex<Option<String>>,
    calls: Mutex<Vec<Call>>,
}

impl MockHttp {
    fn new(body: &Value, status: u16) -> Arc<Self> {
        Arc::new(Self {
            status: Mutex::new(status),
            body: Mutex::new(body.to_string()),
            etag: Mutex::new(None),
            calls: Mutex::new(vec![]),
        })
    }
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().clone()
    }
}

#[async_trait]
impl HttpGet for MockHttp {
    async fn get(&self, url: &str, user_agent: &str, if_none_match: Option<&str>) -> Result<HttpResponse, String> {
        self.calls.lock().push(Call {
            url: url.to_string(),
            user_agent: user_agent.to_string(),
            if_none_match: if_none_match.map(String::from),
        });
        let status = *self.status.lock();
        let body = if status == 304 { String::new() } else { self.body.lock().clone() };
        Ok(HttpResponse { status, body, etag: self.etag.lock().clone() })
    }
}

struct FailingWrite(MemoryCache);

#[async_trait]
impl CatalogCache for FailingWrite {
    async fn get(&self, key: &str) -> Option<Value> {
        self.0.get(key).await
    }
    async fn set(&self, _: &str, _: Value) -> Result<(), String> {
        Err("Failed query: insert into \"kv\"".into())
    }
    async fn remove(&self, key: &str) {
        self.0.remove(key).await
    }
}

fn options(fetch: bool, snapshot: bool) -> ModelsDevOptions {
    ModelsDevOptions { fetch, snapshot, user_agent: "opencode/test/1.0.0/opencode".into(), ..Default::default() }
}

fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64
}

/// A v7 row as this version writes it: the normalized snapshots gzipped, and their dated prices.
fn cache_row(data: &Value, updated_at: f64) -> Value {
    let text = data.to_string();
    let (snapshots, date_costs) = decode_snapshot_for_compile(&text).unwrap();
    json!({
        "updatedAt": updated_at,
        "digest": body_digest(&text),
        "version": "unknown",
        "base": gzip_snapshots(&snapshots).unwrap(),
        "dateCosts": date_costs,
    })
}

async fn write_cache(cache: &MemoryCache, data: &Value, updated_at: f64) {
    cache.set(DEFAULT_CACHE_KEY, cache_row(data, updated_at)).await.unwrap();
}

/// The base64 of gzipped JSON (`gzipBase64`).
fn gzip_base64(value: &Value) -> String {
    use base64::Engine;
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(value.to_string().as_bytes()).unwrap();
    base64::engine::general_purpose::STANDARD.encode(encoder.finish().unwrap())
}

/// A [`MemoryCache`] that records the keys read (`MockCache.reads`).
#[derive(Default)]
struct Tracking {
    inner: MemoryCache,
    reads: Mutex<Vec<String>>,
    fail_writes: bool,
}

impl Tracking {
    fn reads_of(&self, key: &str) -> usize {
        self.reads.lock().iter().filter(|k| *k == key).count()
    }
}

#[async_trait]
impl CatalogCache for Tracking {
    async fn get(&self, key: &str) -> Option<Value> {
        self.reads.lock().push(key.to_string());
        self.inner.get(key).await
    }
    async fn set(&self, key: &str, value: Value) -> Result<(), String> {
        if self.fail_writes {
            return Err("Failed query: insert into \"kv\"".into());
        }
        self.inner.set(key, value).await
    }
    async fn remove(&self, key: &str) {
        self.inner.remove(key).await
    }
}

async fn cached(data: &Value) -> Vec<Snapshot> {
    let cache = Arc::new(MemoryCache::default());
    write_cache(&cache, data, now()).await;
    let service = ModelsDev::new(options(false, true), cache, MockHttp::new(&fixture(), 200));
    service.get().await.unwrap().as_ref().clone()
}

#[test]
fn cache_keys_and_dates() {
    assert_eq!(cache_key("https://models.opencode.ai"), "models-dev:v10:catalog");
    assert_eq!(cache_key("https://example.com"), format!("models-dev:v10:catalog:{}", oc_util::hash::fast("https://example.com")));
    assert_eq!(CATALOG_PATH, "/experimental/v2.0/api.json?type=chat,decision,image,video,realtime,embedding,transcription,speech&include=openai-codex,openai-chatgpt");
    assert_eq!(released("2026-01-01"), 1767225600000.0);
    assert_eq!(released("2025-02"), 1738368000000.0);
    assert_eq!(released("bogus"), 0.0);
}

#[tokio::test]
async fn get_returns_normalized_snapshots_from_cache() {
    let cache = Arc::new(MemoryCache::default());
    write_cache(&cache, &fixture(), now()).await;
    let http = MockHttp::new(&fixture(), 200);
    let service = ModelsDev::new(options(false, true), cache.clone(), http.clone());
    assert_eq!(to_json(&service.get().await.unwrap()), fixture_snapshot());
    assert!(http.calls().is_empty());
}

#[tokio::test]
/// "frees and ignores catalogs cached under earlier keys" (2.4.6 adds v4, which stored raw JSON bodies; 2.5.1 adds v5,
/// which had no speeds, and v6, which had no promotions; 2.6.4 adds v7, which only stored subscription model IDs and
/// is the key ocd wrote before, and v8, which omitted declared effort defaults).
async fn removes_the_unversioned_v1_and_the_v2_to_v8_cache_rows_at_startup() {
    let cache = Arc::new(MemoryCache::default());
    let old_keys = [
        "models-dev:catalog",
        "models-dev:v2:catalog",
        "models-dev:v3:catalog",
        "models-dev:v4:catalog",
        "models-dev:v5:catalog",
        "models-dev:v6:catalog",
        "models-dev:v7:catalog",
        "models-dev:v8:catalog",
    ];
    for old in old_keys {
        cache.set(old, json!({"updatedAt": 1, "body": "{}"})).await.unwrap();
        cache.set(&format!("{old}:meta"), json!({"updatedAt": 1})).await.unwrap();
    }
    let mirror = format!("models-dev:v7:catalog:{}", oc_util::hash::fast("https://mirror.example"));
    cache.set(&mirror, json!({"updatedAt": 1, "body": "{}"})).await.unwrap();
    write_cache(&cache, &fixture(), now()).await;
    let service = ModelsDev::new(options(false, true), cache.clone(), MockHttp::new(&fixture(), 200));
    service.get().await.unwrap();
    for old in old_keys {
        assert!(cache.get(old).await.is_none(), "{old}");
        assert!(cache.get(&format!("{old}:meta")).await.is_none(), "{old}:meta");
    }
    // Only the rows of this service's source go.
    assert!(cache.get(&mirror).await.is_some());
    assert!(cache.get(DEFAULT_CACHE_KEY).await.is_some());
    let mut opts = options(false, true);
    opts.url = Some("https://mirror.example".into());
    ModelsDev::new(opts, cache.clone(), MockHttp::new(&fixture(), 200)).refresh(false).await;
    assert!(cache.get(&mirror).await.is_none());
}

#[tokio::test]
async fn takes_each_models_package_from_its_first_api_and_skips_urls_packages_build_themselves() {
    let azure_api = |protocol: &str, opencodeai: &str| {
        json!({protocol: {"base_url": "https://${AZURE_RESOURCE_NAME}.openai.azure.com/openai/v1", "sdk": {"aisdk": "@ai-sdk/azure", "opencodeai": opencodeai}}})
    };
    let mut acme = fixture()["acme"].clone();
    acme["models"]["acme-responses"] = source_model("acme-responses", json!({
        "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": true, "effort": ["low"]}},
        "api": {
            "responses": {"base_url": "https://api.acme.test/v1", "sdk": {"aisdk": "@ai-sdk/openai", "opencodeai": "@opencode/ai/providers/openai/responses"},
                "capabilities": {"tools": {"freeform": ["text", "future-grammar", "lark"]}, "reasoning": {"supported": true, "effort": ["high", "disabled"]}}},
            "chat-completions": {"base_url": "https://other.acme.test/v1", "sdk": {"aisdk": "@ai-sdk/openai"}, "capabilities": {"tools": {"freeform": ["regex"]}}}
        }
    }));
    // 2.6.7 (#74258): each API's own efforts; the first one with a package is used.
    acme["models"]["acme-chat"] = source_model("acme-chat", json!({
        "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": true, "effort": ["low", "max"]}},
        "api": {
            "chat-completions": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai/chat"},
                "capabilities": {"reasoning": {"supported": true, "effort": ["low"]}}},
            "responses": {"sdk": {"opencodeai": "@opencode/ai/providers/openai/responses"},
                "capabilities": {"reasoning": {"supported": true, "effort": ["max", "disabled"]}}}
        }
    }));
    acme["models"]["acme-fallback"] = source_model("acme-fallback", json!({"api": {"messages": {
        "base_url": "https://claude.acme.test/v1", "sdk": {"aisdk": "@ai-sdk/anthropic"}, "capabilities": {"tools": {"freeform": ["future-grammar"]}}
    }}}));
    let data = json!({
        "acme": acme,
        "azure": {"id": "azure", "name": "Azure", "env": ["AZURE_RESOURCE_NAME", "AZURE_API_KEY"], "models": {
            "gpt-5": source_model("gpt-5", json!({"api": azure_api("responses", "@opencode/ai/providers/azure/responses")})),
            "custom-chat": source_model("custom-chat", json!({"api": azure_api("chat-completions", "@opencode/ai/providers/azure/chat")})),
            "claude": source_model("claude", json!({"api": {"messages": {"base_url": "https://${AZURE_RESOURCE_NAME}.services.ai.azure.com/anthropic/v1", "sdk": {"aisdk": "@ai-sdk/anthropic", "opencodeai": "@opencode/ai/providers/anthropic-compatible"}}}})),
        }}
    });
    let result = cached(&data).await;
    let model = |p: usize, id: &str| result[p].models.iter().find(|m| m.id == id).unwrap().clone();
    assert_eq!(model(0, "acme-responses").package.as_deref(), Some("@opencode/ai/providers/openai/responses"));
    assert!(model(0, "acme-responses").settings.is_none());
    // A Responses API that declares `disabled` effort offers Persistent mode (2.6.7, #74258).
    let variants = |id: &str| model(0, id).variants.iter().map(|v| v.id.clone()).collect::<Vec<_>>();
    assert_eq!(variants("acme-responses"), ["high", "persistent"]);
    assert_eq!(model(0, "acme-responses").variants[1].settings.as_ref().unwrap()["reasoningEffort"], "disabled");
    assert_eq!(variants("acme-chat"), ["low"]);
    // The selected API's freeform formats, without the ones this version doesn't know (2.3.0).
    assert_eq!(model(0, "acme-responses").capabilities.freeform, Some(vec![FreeformFormat::Text, FreeformFormat::Lark]));
    assert_eq!(model(0, "acme-1").capabilities.freeform, None);
    // Without an opencode package, the AI SDK package maps to the native one as before.
    assert_eq!(model(0, "acme-fallback").package.as_deref(), Some("@opencode/ai/providers/anthropic"));
    assert_eq!(model(0, "acme-fallback").capabilities.freeform, Some(vec![]));
    assert_eq!(Value::Object(model(0, "acme-fallback").settings.unwrap()), json!({"baseURL": "https://claude.acme.test/v1"}));
    assert_eq!(result[1].info.package, "@opencode/ai/providers/azure/responses");
    assert!(result[1].info.settings.is_none());
    assert_eq!(model(1, "gpt-5").package, None);
    assert!(model(1, "gpt-5").settings.is_none());
    assert_eq!(model(1, "custom-chat").package.as_deref(), Some("@opencode/ai/providers/azure/chat"));
    assert!(model(1, "custom-chat").settings.is_none());
    assert_eq!(
        Value::Object(model(1, "claude").settings.unwrap()),
        json!({"baseURL": "https://${AZURE_RESOURCE_NAME}.services.ai.azure.com/anthropic/v1", "provider": "azure"})
    );
}

#[tokio::test]
async fn keeps_non_chat_models_with_their_type_maps_mime_modalities_and_skips_malformed_models() {
    let mut acme = fixture()["acme"].clone();
    acme["models"]["acme-image"] = source_model("acme-image", json!({
        "type": "image",
        "modalities": {"input": ["text", "image/png", "application/pdf"], "output": ["image/png", "image/webp"]},
        "api": {
            "chat-completions": {"base_url": "https://api.example.test/v1", "sdk": {"aisdk": "@acme/ai-sdk-provider"}},
            "images": {"base_url": "https://api.example.test/v1", "sdk": {"aisdk": "@acme/ai-sdk-provider", "opencodeai": "@opencode/ai/providers/openai-compatible/images"}}
        },
        "experimental": {"modes": {"fast": {}}},
        "future_field": {"anything": true}
    }));
    acme["models"]["acme-broken"] = json!({"id": "acme-broken", "type": "chat"});
    acme["models"]["acme-sdk-image"] = source_model("acme-sdk-image", json!({"type": "image", "api": {"images": {"base_url": "https://api.example.test/v1", "sdk": {"aisdk": "@acme/ai-sdk-provider"}}}}));
    let result = cached(&json!({"acme": acme})).await;
    let models = &result[0].models;
    assert_eq!(
        models.iter().map(|m| (m.id.as_str(), m.kind.as_deref().unwrap())).collect::<Vec<_>>(),
        [("acme-1", "chat"), ("acme-image", "image"), ("acme-image-fast", "image")]
    );
    assert_eq!(models[1].capabilities.input, ["text", "image", "pdf"]);
    assert_eq!(models[1].capabilities.output, ["image"]);
    assert_eq!(models[1].package.as_deref(), Some("@opencode/ai/providers/openai-compatible/images"));
}

#[tokio::test]
async fn maps_per_token_text_prices_context_tiers_and_mode_multipliers_onto_cost() {
    let data = json!({"acme": {"id": "acme", "name": "Acme", "env": ["ACME_API_KEY"], "models": {
        "acme-1": source_model("acme-1", json!({
            "cost": {
                "text": {
                    "input": {"price": 2, "cache": {"read": 0.2, "write": {"5m": 2.5, "1h": 4}}, "overrides": [
                        {"when": {"context": {"gt": 200000}}, "price": 4, "cache": {"read": 0.4}},
                        {"when": {"service_tier": {"equals": "flex"}}, "price": 1}
                    ]},
                    "output": {"price": 10, "overrides": [{"when": {"context": {"gt": 200000}}, "price": 15}]}
                },
                "image": {"output": {"unit": "image", "price": 0.04}},
                "multipliers": [{"when": {"service_tier": {"equals": "priority"}}, "factor": {"text": 2}}]
            },
            "experimental": {"modes": {"fast": {"service_tier": "priority", "body": {"service_tier": "priority"}}}}
        }))
    }}});
    let result = cached(&data).await;
    let tier = json!({"tier": {"type": "context", "size": 200000}, "input": 4, "output": 15, "cache": {"read": 0.4, "write": 2.5}});
    assert_eq!(
        serde_json::to_value(&result[0].models[0].cost).unwrap(),
        json!([{"input": 2, "output": 10, "cache": {"read": 0.2, "write": 2.5}}, tier])
    );
    assert_eq!(
        serde_json::to_value(&result[0].models[1].cost).unwrap(),
        json!([{"input": 4, "output": 20, "cache": {"read": 0.4, "write": 5}}, tier])
    );
    assert_eq!(serde_json::to_value(&result[0].models[1].body).unwrap(), json!({"service_tier": "priority"}));
}

#[test]
fn skips_apis_whose_opencode_entrypoint_this_build_doesnt_have() {
    let unknown = |path: &str| json!({"base_url": "https://new.acme.test/v1", "sdk": {"opencodeai": format!("@opencode/ai/providers/acme/{path}")}});
    let image = |id: &str, api: Value| source_model(id, json!({"type": "image", "modalities": {"input": ["text"], "output": ["image/png"]}, "api": api}));
    let mut next_api = json!({"new-api": unknown("new-api")});
    for (k, v) in source_model("next", json!({}))["api"].as_object().unwrap() {
        next_api[k] = v.clone();
    }
    let mut acme = fixture()["acme"].clone();
    acme["models"] = json!({
        "next": source_model("next", json!({"api": next_api})),
        "sdk-fallback": source_model("sdk-fallback", json!({"api": {"new-api": {"base_url": "https://claude.acme.test/v1", "sdk": {"aisdk": "@ai-sdk/anthropic", "opencodeai": "@opencode/ai/providers/acme/new-api"}}}})),
        "unknown-only": source_model("unknown-only", json!({"api": {"new-api": unknown("new-api")}})),
        "image-unknown": image("image-unknown", json!({"images": unknown("images")})),
        "image-known": image("image-known", json!({"images": unknown("images"), "openai-images": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible/images"}}})),
    });
    let result = decode_snapshot(&json!({"acme": acme}).to_string()).unwrap();
    let acme = &result[0];
    assert_eq!(acme.models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["next", "sdk-fallback", "image-known"]);
    assert_eq!(acme.info.package, "@opencode/ai/providers/openai-compatible");
    assert_eq!(acme.info.settings.as_ref().unwrap()["baseURL"], "https://api.example.test/v1");
    let model = |id: &str| acme.models.iter().find(|m| m.id == id).unwrap();
    assert_eq!(model("next").package, None);
    assert_eq!(Value::Object(model("next").settings.clone().unwrap()), json!({"provider": "acme"}));
    assert_eq!(model("sdk-fallback").package.as_deref(), Some("@opencode/ai/providers/anthropic"));
    assert_eq!(model("sdk-fallback").settings.as_ref().unwrap()["baseURL"], "https://claude.acme.test/v1");
    assert_eq!(model("image-known").package.as_deref(), Some("@opencode/ai/providers/openai-compatible/images"));
    assert_eq!(model("image-known").settings.as_ref().unwrap()["baseURL"], "https://api.acme.test/v1");
}

#[test]
fn skips_non_chat_models_whose_only_opencode_package_serves_another_type() {
    let api = |opencodeai: &str| json!({"chat-completions": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": opencodeai}}});
    let chat_package = "@opencode/ai/providers/openai-compatible";
    let mut image_api = api(chat_package);
    image_api["images"] = api("@opencode/ai/providers/openai-compatible/images")["chat-completions"].clone();
    let mut acme = fixture()["acme"].clone();
    acme["models"] = json!({
        "chat": source_model("chat", json!({"api": api(chat_package)})),
        "image-chat-only": source_model("image-chat-only", json!({"type": "image", "api": api(chat_package)})),
        "image": source_model("image", json!({"type": "image", "api": image_api})),
        "decision-chat-only": source_model("decision-chat-only", json!({"type": "decision", "api": api(chat_package)})),
        "decision-image-only": source_model("decision-image-only", json!({"type": "decision", "api": api("@opencode/ai/providers/openrouter/images")})),
        "decision": source_model("decision", json!({"type": "decision", "api": api("@opencode/ai/providers/openrouter/decisions")})),
    });
    let result = decode_snapshot(&json!({"acme": acme}).to_string()).unwrap();
    let acme = &result[0];
    assert_eq!(
        acme.models
            .iter()
            .map(|m| (m.id.as_str(), m.kind.as_deref().unwrap(), m.package.clone().unwrap_or_else(|| acme.info.package.clone())))
            .collect::<Vec<_>>(),
        [
            ("chat", "chat", chat_package.to_string()),
            ("image", "image", "@opencode/ai/providers/openai-compatible/images".to_string()),
            ("decision", "decision", "@opencode/ai/providers/openrouter/decisions".to_string()),
        ]
    );
}

#[tokio::test]
async fn drops_model_types_opencode_doesnt_keep() {
    let api = json!({"images": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai/images"}}});
    let model = |id: &str, kind: &str| {
        json!({"id": id, "type": kind, "name": id, "release_date": "2026-01-01", "modalities": {"input": ["text"], "output": ["image"]},
               "capabilities": {"tools": {"supported": false}, "reasoning": {"supported": false}}, "api": api})
    };
    let mut veo = model("acme-veo", "video");
    veo["api"] = json!({"videos": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/xai/videos"}}});
    let data = json!({"acme": {"id": "acme", "name": "Acme", "env": ["ACME_API_KEY"], "models": {
        "acme-image": model("acme-image", "image"), "acme-video": model("acme-video", "video"), "acme-veo": veo,
        "acme-embed": model("acme-embed", "embedding")
    }}});
    let result = cached(&data).await;
    // 2.3.1 keeps video models, run through their type's own entrypoint (`/videos`); a video model with only an
    // image entrypoint is skipped.
    assert_eq!(result[0].models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["acme-image", "acme-veo"]);
    let veo = result[0].models.iter().find(|m| m.id == "acme-veo").unwrap();
    assert_eq!(veo.kind.as_deref(), Some("video"));
    assert_eq!(veo.package.as_deref(), Some("@opencode/ai/providers/xai/videos"));
}

#[tokio::test]
async fn skips_api_entries_and_modes_it_cant_read_and_keeps_the_model() {
    let data = json!({"acme": {"id": "acme", "name": "Acme", "env": ["ACME_API_KEY"], "models": {
        "acme-1": {
            "id": "acme-1", "type": "chat", "name": "Acme One", "release_date": "2026-01-01",
            "modalities": {"input": ["text"], "output": ["text"]},
            "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}},
            "api": {
                "future": {"url": 42},
                "chat-completions": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible"}}
            },
            "experimental": {"modes": {"future": {"cost": "free"}, "fast": {"body": {"service_tier": "priority"}}}}
        }
    }}});
    let result = cached(&data).await;
    assert_eq!(result[0].info.package, "@opencode/ai/providers/openai-compatible");
    assert_eq!(result[0].info.settings.as_ref().unwrap()["baseURL"], "https://api.acme.test/v1");
    assert_eq!(result[0].models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["acme-1", "acme-1-fast"]);
}

#[tokio::test]
async fn reads_a_models_dev_v1_catalog_by_converting_it_to_v2() {
    let data = json!({"acme": {
        "id": "acme", "name": "Acme", "env": ["ACME_API_KEY"], "npm": "@ai-sdk/openai-compatible", "api": "https://api.acme.test/v1",
        "models": {"acme-1": {
            "id": "acme-1", "name": "Acme One", "release_date": "2026-01-01", "attachment": false, "reasoning": true,
            "reasoning_options": [{"type": "effort", "values": [null, "low", "high"]}, {"type": "budget_tokens", "min": 1024}],
            "temperature": true, "tool_call": true, "interleaved": {"field": "vendor_reasoning"},
            "cost": {"input": 1, "output": 2, "tiers": [{"tier": {"type": "context", "size": 200000}, "input": 3, "output": 4}]},
            "limit": {"context": 128000, "output": 8192}
        }}
    }});
    let result = cached(&data).await;
    let acme = &result[0];
    assert_eq!(acme.info.package, "@opencode/ai/providers/openai-compatible");
    assert_eq!(acme.info.settings.as_ref().unwrap()["baseURL"], "https://api.acme.test/v1");
    let model = &acme.models[0];
    assert_eq!(model.kind.as_deref(), Some("chat"));
    assert_eq!(model.compatibility.as_ref().unwrap().reasoning_field.as_deref(), Some("vendor_reasoning"));
    assert_eq!(model.capabilities.input, ["text"]);
    assert_eq!(model.capabilities.output, ["text"]);
    assert_eq!(model.capabilities.temperature, Some(true));
    assert!(model.capabilities.tools);
    assert_eq!(model.variants.iter().map(|v| v.id.as_str()).collect::<Vec<_>>(), ["low", "high"]);
    assert_eq!(
        model.cost.iter().map(|c| (c.tier.as_ref().map(|t| t.size), c.input, c.output)).collect::<Vec<_>>(),
        [(None, 1.0, 2.0), (Some(200000), 3.0, 4.0)]
    );
}

#[tokio::test]
async fn falls_back_to_api_json_when_a_custom_mirror_has_no_v2_catalog() {
    struct Mirror(Mutex<Vec<String>>);
    #[async_trait]
    impl HttpGet for Mirror {
        async fn get(&self, url: &str, _: &str, _: Option<&str>) -> Result<HttpResponse, String> {
            self.0.lock().push(url.to_string());
            let v1 = url.ends_with("/api.json");
            let body = json!({"beta": {"id": "beta", "name": "Beta", "env": ["BETA_API_KEY"], "npm": "@ai-sdk/openai-compatible",
                "api": "https://api.beta.test/v1", "models": {"beta-1": {"id": "beta-1", "name": "Beta One", "release_date": "2026-02-01",
                "tool_call": true, "limit": {"context": 64000, "output": 4096}}}}});
            Ok(HttpResponse { status: if v1 { 200 } else { 404 }, body: if v1 { body.to_string() } else { String::new() }, etag: None })
        }
    }
    let http = Arc::new(Mirror(Mutex::new(vec![])));
    let mut opts = options(true, false);
    opts.url = Some("https://mirror.example".into());
    let service = ModelsDev::new(opts, Arc::new(MemoryCache::default()), http.clone());
    let result = service.get().await.unwrap();
    assert_eq!(
        *http.0.lock(),
        ["https://mirror.example/experimental/v2.0/api.json?type=chat,decision,image,video,realtime,embedding,transcription,speech&include=openai-codex,openai-chatgpt", "https://mirror.example/api.json"]
    );
    assert_eq!(result[0].models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["beta-1"]);
}

#[tokio::test]
async fn get_returns_empty_without_cache_fetch_or_snapshot() {
    let http = MockHttp::new(&fixture(), 200);
    let service = ModelsDev::new(options(false, false), Arc::new(MemoryCache::default()), http.clone());
    assert!(service.get().await.unwrap().is_empty());
    assert!(http.calls().is_empty());
}

#[tokio::test]
async fn get_falls_back_to_bundled_snapshot() {
    let http = MockHttp::new(&fixture(), 200);
    let service = ModelsDev::new(options(false, true), Arc::new(MemoryCache::default()), http.clone());
    let result = service.get().await.unwrap();
    assert!(result.len() >= 100);
    let anthropic = result.iter().find(|s| s.info.id == "anthropic").unwrap();
    assert!(anthropic.environment.contains(&"ANTHROPIC_API_KEY".to_string()));
    assert_eq!(anthropic.info.package, "@opencode/ai/providers/anthropic");
    assert!(http.calls().is_empty());
}

#[tokio::test]
async fn get_recovers_from_corrupted_cache_by_fetching() {
    let cache = Arc::new(MemoryCache::default());
    cache
        .set(DEFAULT_CACHE_KEY, json!({"updatedAt": now(), "digest": "bad", "version": "unknown", "base": "not-valid-gzip!!!", "dateCosts": []}))
        .await
        .unwrap();
    let http = MockHttp::new(&fixture2(), 200);
    let service = ModelsDev::new(options(true, false), cache.clone(), http.clone());
    assert_eq!(to_json(&service.get().await.unwrap()), fixture2_snapshot());
    let stored = cache.get(DEFAULT_CACHE_KEY).await.unwrap();
    assert_eq!(stored["digest"], json!(body_digest(&fixture2().to_string())));
    assert_eq!(stored["version"], "unknown");
    assert!(stored["base"].is_string());
    let keys: Vec<&String> = stored.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["updatedAt", "digest", "version", "base", "dateCosts"]);
    assert_eq!(to_json(&gunzip_snapshots(stored["base"].as_str().unwrap()).unwrap()), fixture2_snapshot());
    let meta = cache.get(META_KEY).await.unwrap();
    assert_eq!(meta.as_object().unwrap().keys().collect::<Vec<_>>(), ["updatedAt", "version", "digest"]);
    assert_eq!(http.calls().len(), 1);
}

#[tokio::test]
async fn get_populates_when_cache_write_fails() {
    let http = MockHttp::new(&fixture2(), 200);
    let cache = Arc::new(FailingWrite(MemoryCache::default()));
    let service = ModelsDev::new(options(true, false), cache.clone(), http.clone());
    assert_eq!(to_json(&service.get().await.unwrap()), fixture2_snapshot());
    assert!(cache.get(DEFAULT_CACHE_KEY).await.is_none());
    assert_eq!(http.calls().len(), 1);
}

#[tokio::test]
async fn uses_default_url_when_configured_url_is_empty() {
    let http = MockHttp::new(&fixture(), 200);
    let mut opts = options(true, false);
    opts.url = Some(String::new());
    let service = ModelsDev::new(opts, Arc::new(MemoryCache::default()), http.clone());
    service.get().await.unwrap();
    assert_eq!(http.calls()[0].url, "https://models.opencode.ai/experimental/v2.0/api.json?type=chat,decision,image,video,realtime,embedding,transcription,speech&include=openai-codex,openai-chatgpt");
    assert_eq!(http.calls()[0].user_agent, "opencode/test/1.0.0/opencode");
}

#[tokio::test]
async fn get_is_single_flight() {
    let http = MockHttp::new(&fixture(), 200);
    let service = Arc::new(ModelsDev::new(options(true, false), Arc::new(MemoryCache::default()), http.clone()));
    let results = futures::future::join_all((0..5).map(|_| {
        let s = service.clone();
        async move { s.get().await.unwrap() }
    }))
    .await;
    for result in results {
        assert_eq!(to_json(&result), fixture_snapshot());
    }
    assert_eq!(http.calls().len(), 1);
}

#[tokio::test]
async fn get_caches_until_invalidate() {
    let cache = Arc::new(MemoryCache::default());
    write_cache(&cache, &fixture(), now()).await;
    let service = ModelsDev::new(options(false, true), cache.clone(), MockHttp::new(&fixture(), 200));
    let a = service.get().await.unwrap();
    write_cache(&cache, &fixture2(), now()).await;
    let b = service.get().await.unwrap();
    assert_eq!(to_json(&a), fixture_snapshot());
    assert_eq!(to_json(&b), fixture_snapshot());
    service.invalidate();
    assert_eq!(to_json(&service.get().await.unwrap()), fixture2_snapshot());
}

#[tokio::test]
async fn refresh_force_fetches_and_updates_cache() {
    let cache = Arc::new(MemoryCache::default());
    write_cache(&cache, &fixture(), now()).await;
    let http = MockHttp::new(&fixture2(), 200);
    let service = ModelsDev::new(options(false, true), cache.clone(), http.clone());
    let before = service.get().await.unwrap();
    assert!(service.refresh(true).await);
    let after = service.get().await.unwrap();
    assert_eq!(to_json(&before), fixture_snapshot());
    assert_eq!(to_json(&after), fixture2_snapshot());
    assert_eq!(cache.get(DEFAULT_CACHE_KEY).await.unwrap()["digest"], json!(body_digest(&fixture2().to_string())));
    assert_eq!(http.calls().len(), 1);
    assert!(http.calls()[0].url.contains(CATALOG_PATH));
    assert!(http.calls()[0].user_agent.ends_with("/opencode"));
}

#[tokio::test]
async fn refresh_skips_fresh_cache() {
    let cache = Arc::new(MemoryCache::default());
    write_cache(&cache, &fixture(), now() - 1000.0).await;
    let http = MockHttp::new(&fixture2(), 200);
    let service = ModelsDev::new(options(false, true), cache, http.clone());
    assert!(!service.refresh(false).await);
    assert!(http.calls().is_empty());
}

#[tokio::test]
async fn refresh_fetches_stale_cache_and_publishes() {
    let cache = Arc::new(MemoryCache::default());
    write_cache(&cache, &fixture(), now() - 10.0 * 60.0 * 1000.0).await;
    let http = MockHttp::new(&fixture2(), 200);
    let service = ModelsDev::new(options(false, true), cache.clone(), http.clone());
    let mut events = service.subscribe();
    assert!(service.refresh(false).await);
    assert!(events.try_recv().is_ok());
    assert_eq!(http.calls().len(), 1);
    assert_eq!(to_json(&service.get().await.unwrap()), fixture2_snapshot());
    let stored = cache.get(DEFAULT_CACHE_KEY).await.unwrap();
    assert_eq!(stored["digest"], json!(body_digest(&fixture2().to_string())));
    assert_eq!(stored["version"], "unknown");
    assert!(stored.get("body").is_none());
}

#[tokio::test]
async fn refresh_stays_quiet_for_identical_digest() {
    let cache = Arc::new(MemoryCache::default());
    write_cache(&cache, &fixture(), now() - 10.0 * 60.0 * 1000.0).await;
    let seeded = cache.get(DEFAULT_CACHE_KEY).await.unwrap();
    let http = MockHttp::new(&fixture(), 200);
    let service = ModelsDev::new(options(false, true), cache.clone(), http.clone());
    let mut events = service.subscribe();
    assert!(!service.refresh(false).await);
    assert!(events.try_recv().is_err());
    assert_eq!(http.calls().len(), 1);
    assert_eq!(cache.get(DEFAULT_CACHE_KEY).await.unwrap(), seeded);
    let meta = cache.get(META_KEY).await.unwrap();
    assert_eq!(meta["digest"], json!(body_digest(&fixture().to_string())));
    assert!(now() - meta["updatedAt"].as_f64().unwrap() < 60_000.0);
}

#[tokio::test]
async fn refresh_revalidates_with_the_stored_etag_and_treats_304_as_unchanged() {
    let cache = Arc::new(MemoryCache::default());
    let http = MockHttp::new(&fixture(), 200);
    *http.etag.lock() = Some("W/\"v1\"".into());
    let service = ModelsDev::new(options(false, true), cache.clone(), http.clone());
    assert!(service.refresh(true).await);
    let mut meta = cache.get(META_KEY).await.unwrap();
    assert_eq!(meta.as_object().unwrap().keys().collect::<Vec<_>>(), ["updatedAt", "version", "digest", "etag"]);
    meta["updatedAt"] = json!(now() - 10.0 * 60.0 * 1000.0);
    cache.set(META_KEY, meta).await.unwrap();
    let body = cache.get(DEFAULT_CACHE_KEY).await.unwrap();
    *http.status.lock() = 304;
    let mut events = service.subscribe();
    assert!(!service.refresh(false).await);
    assert!(events.try_recv().is_err());
    assert_eq!(to_json(&service.get().await.unwrap()), fixture_snapshot());
    assert_eq!(http.calls().iter().map(|c| c.if_none_match.clone()).collect::<Vec<_>>(), [None, Some("W/\"v1\"".into())]);
    assert_eq!(cache.get(DEFAULT_CACHE_KEY).await.unwrap(), body);
    let meta = cache.get(META_KEY).await.unwrap();
    assert_eq!(meta["etag"], "W/\"v1\"");
    assert!(now() - meta["updatedAt"].as_f64().unwrap() < 60_000.0);
    // A forced refresh never revalidates.
    *http.status.lock() = 200;
    service.refresh(true).await;
    assert_eq!(http.calls()[2].if_none_match, None);
}

/// "refresh() ignores an empty catalog and skips If-None-Match without a digest" (2.4.5, #67387)
#[tokio::test]
async fn refresh_ignores_an_empty_catalog_and_skips_if_none_match_without_a_digest() {
    let cache = Arc::new(MemoryCache::default());
    write_cache(&cache, &fixture(), 0.0).await;
    let http = MockHttp::new(&json!({}), 200);
    let service = ModelsDev::new(options(false, true), cache.clone(), http.clone());
    assert!(!service.refresh(false).await);
    assert_eq!(http.calls().len(), 1);
    assert_eq!(to_json(&service.get().await.unwrap()), fixture_snapshot());

    cache.set(META_KEY, json!({"updatedAt": 0, "version": "unknown", "etag": "W/\"orphan\""})).await.unwrap();
    http.calls.lock().clear();
    *http.body.lock() = fixture2().to_string();
    assert!(service.refresh(false).await);
    assert_eq!(http.calls().iter().map(|c| c.if_none_match.clone()).collect::<Vec<_>>(), [None]);
    assert_eq!(to_json(&service.get().await.unwrap()), fixture2_snapshot());
}

#[tokio::test]
async fn refresh_republishes_legacy_entries_without_digest() {
    let cache = Arc::new(MemoryCache::default());
    let mut row = cache_row(&fixture(), now() - 10.0 * 60.0 * 1000.0);
    row.as_object_mut().unwrap().shift_remove("digest");
    cache.set(DEFAULT_CACHE_KEY, row).await.unwrap();
    let service = ModelsDev::new(options(false, true), cache.clone(), MockHttp::new(&fixture(), 200));
    let mut events = service.subscribe();
    assert!(service.refresh(false).await);
    assert!(events.try_recv().is_ok());
    assert_eq!(cache.get(DEFAULT_CACHE_KEY).await.unwrap()["digest"], json!(body_digest(&fixture().to_string())));
}

#[tokio::test]
async fn refresh_swallows_http_errors_after_retries() {
    let cache = Arc::new(MemoryCache::default());
    write_cache(&cache, &fixture(), now()).await;
    let http = MockHttp::new(&json!("boom"), 500);
    let service = ModelsDev::new(options(false, true), cache.clone(), http.clone());
    assert!(!service.refresh(true).await);
    assert_eq!(to_json(&service.get().await.unwrap()), fixture_snapshot());
    assert_eq!(http.calls().len(), 3);
}

#[tokio::test]
async fn reads_local_file_override() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("api.json");
    std::fs::write(&file, fixture2().to_string()).unwrap();
    let cache = Arc::new(MemoryCache::default());
    write_cache(&cache, &fixture(), now()).await;
    let mut opts = options(false, true);
    opts.file = Some(file);
    let service = ModelsDev::new(opts, cache, MockHttp::new(&fixture(), 200));
    assert_eq!(to_json(&service.get().await.unwrap()), fixture2_snapshot());
}

#[test]
fn normalizes_fixture() {
    assert_eq!(to_json(&normalize(fixture().as_object().unwrap())), fixture_snapshot());
    assert_eq!(to_json(&decode_snapshot(&fixture2().to_string()).unwrap()), fixture2_snapshot());
}

// ---------------------------------------------------------------------------------------------
// Filtering, integrations
// ---------------------------------------------------------------------------------------------

#[test]
fn filters_aliases_deprecated_textless_chat_and_bedrock_profile_models() {
    let model = |id: &str, extra: Value| source_model(id, extra);
    let data = json!({
        "acme": {"id": "acme", "name": "Acme", "env": [], "models": {
            "current": model("current", json!({})),
            "legacy": model("legacy", json!({"status": "deprecated"})),
            "video-gen": model("video-gen", json!({"modalities": {"input": ["text"], "output": ["video/mp4"]}})),
            "transcribe": model("transcribe", json!({"modalities": {"input": ["audio/wav"], "output": ["text"]}})),
            "image": model("image", json!({"type": "image", "modalities": {"input": ["text"], "output": ["image/png"]},
                "api": {"images": {"base_url": "https://api.example.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible/images"}}}})),
        }},
        "azure-cognitive-services": {"id": "azure-cognitive-services", "name": "x", "env": [], "models": {"m": model("m", json!({}))}},
        "google-vertex-anthropic": {"id": "google-vertex-anthropic", "name": "x", "env": [], "models": {"m": model("m", json!({}))}},
        "amazon-bedrock": {"id": "amazon-bedrock", "name": "Bedrock", "env": ["AWS_BEARER_TOKEN_BEDROCK"], "models": {
            "deepseek.r1-v1:0": model("deepseek.r1-v1:0", json!({})),
            "anthropic.claude-sonnet-4-6": model("anthropic.claude-sonnet-4-6", json!({})),
        }},
    });
    let filtered = filter_snapshots(&normalize(data.as_object().unwrap()));
    assert_eq!(filtered.iter().map(|s| s.info.id.as_str()).collect::<Vec<_>>(), ["acme", "amazon-bedrock"]);
    // Non-chat models are kept for lookups; the Model service never offers them for sessions.
    assert_eq!(filtered[0].models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["current", "image"]);
    assert_eq!(filtered[1].models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["anthropic.claude-sonnet-4-6"]);
    let specs = integrations(&filtered);
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].id, "amazon-bedrock");
    assert_eq!(
        specs[0].methods,
        [IntegrationMethod::Key { label: None }, IntegrationMethod::Env { names: vec!["AWS_BEARER_TOKEN_BEDROCK".into()] }]
    );
}

#[test]
fn preserves_url_templates_and_proto_keys() {
    let body: Value = serde_json::from_str(r#"{"__proto__":{"service_tier":"priority"},"keep":true}"#).unwrap();
    let data = json!({
        "acme": {"id": "acme", "name": "Acme", "env": [], "models": {
            "m": source_model("m", json!({"release_date": "", "api": {"chat-completions": {
                "base_url": "https://${ACME_HOST}/${ACME_MODEL_PATH}/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible"}
            }}, "experimental": {"modes": {"x": {"body": body}}}})),
        }}
    });
    let result = normalize(data.as_object().unwrap());
    assert_eq!(result[0].info.settings.as_ref().unwrap()["baseURL"], "https://${ACME_HOST}/${ACME_MODEL_PATH}/v1");
    assert_eq!(result[0].models[0].time.released, 0.0);
    let body = result[0].models[1].body.as_ref().unwrap();
    assert_eq!(body.keys().collect::<Vec<_>>(), ["__proto__", "keep"]);
}

// ---------------------------------------------------------------------------------------------
// Model types through the catalog (`lists non-chat models only by type, so sessions never see them`)
// ---------------------------------------------------------------------------------------------

#[test]
fn lists_non_chat_models_only_by_type_so_sessions_never_see_them() {
    let model = |id: &str, kind: Option<&str>| {
        let mut m = oc_ai::catalog::ModelInfo::default_for("acme", id);
        m.capabilities.input = vec!["text".into()];
        m.kind = kind.map(String::from);
        m.time.released = 1767225600000.0;
        m.limit = oc_ai::catalog::Limit { context: 128_000, input: None, output: 32_000 };
        m
    };
    let snapshot = Snapshot {
        info: oc_ai::catalog::ProviderInfo {
            package: "@opencode/ai/providers/openai-compatible".into(),
            name: "Acme".into(),
            ..oc_ai::catalog::ProviderInfo::empty("acme")
        },
        environment: vec![],
        subscriptions: None,
        speeds: None,
        models: vec![model("gpt-5.5", None), model("gpt-audio", Some("chat")), model("jev-1.13", Some("decision")), model("gpt-image-2", Some("image"))].into(),
    };
    let mut plugins: Vec<Box<dyn CatalogPlugin>> = vec![Box::new(ModelsDevPlugin::new(&[snapshot])), Box::new(Activate)];
    let catalog = Catalog::build(&mut plugins, &Access::new());
    let ids = |models: Vec<&oc_ai::catalog::ModelInfo>| {
        let mut ids: Vec<String> = models.into_iter().map(|m| m.id.clone()).collect();
        ids.sort();
        ids
    };
    let types = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(ids(catalog.available_models()), ["gpt-5.5", "gpt-audio"]);
    assert_eq!(ids(catalog.models().iter().collect()), ["gpt-5.5", "gpt-audio"]);
    assert!(catalog.model("acme", "jev-1.13").is_none());
    assert_eq!(ids(catalog.available_models_of(&types(&["decision"]))), ["jev-1.13"]);
    assert_eq!(ids(catalog.available_models_of(&types(&["image"]))), ["gpt-image-2"]);
    assert_eq!(ids(catalog.available_models_of(&types(&["chat", "image", "image"]))), ["gpt-5.5", "gpt-audio", "gpt-image-2"]);
    assert!(catalog.available_models_of(&types(&["embedding"])).is_empty());
    assert_eq!(ids(catalog.available_models_of(&[])), ["gpt-5.5", "gpt-audio"]);
}

// ---------------------------------------------------------------------------------------------
// Reasoning fixture through the catalog (`converts reasoning options into settings variants`)
// ---------------------------------------------------------------------------------------------

struct Activate;
impl CatalogPlugin for Activate {
    fn providers(&mut self, editor: &mut ProviderEditor) {
        for id in editor.ids() {
            editor.update(&id, |p| p.activation = Activation::Enabled);
        }
    }
}

fn reasoning_catalog() -> Catalog {
    let text = include_str!("fixtures/catalog/models-dev-reasoning.json");
    let data = normalize(&decode_catalog(text).unwrap());
    let mut plugins: Vec<Box<dyn CatalogPlugin>> = vec![Box::new(ModelsDevPlugin::new(&data)), Box::new(Activate)];
    Catalog::build(&mut plugins, &Access::new())
}

fn variants(catalog: &Catalog, p: &str, m: &str) -> Value {
    serde_json::to_value(&catalog.model(p, m).unwrap_or_else(|| panic!("{p}/{m}")).variants).unwrap()
}

#[test]
fn converts_reasoning_options_into_settings_variants() {
    let c = reasoning_catalog();
    let responses = |e: &str| json!({"id": e, "settings": {"reasoningEffort": e, "reasoningSummary": "auto", "include": ["reasoning.encrypted_content"]}});
    assert_eq!(variants(&c, "openai", "gpt-reasoning"), json!([responses("low"), responses("high")]));
    let mode = c.model("openai", "gpt-reasoning-high").unwrap();
    assert_eq!(mode.name, "GPT Reasoning High");
    assert_eq!(serde_json::to_value(&mode.headers).unwrap(), json!({"x-mode": "high"}));
    assert_eq!(serde_json::to_value(&mode.body).unwrap(), json!({"service_tier": "priority"}));
    assert_eq!(variants(&c, "openai", "gpt-reasoning-high"), json!([responses("low"), responses("high")]));
    assert_eq!(serde_json::to_value(&c.model("openai", "gpt-reasoning-pro").unwrap().body).unwrap(), json!({"reasoning": {"mode": "pro"}}));

    let budget = variants(&c, "anthropic", "claude-budget");
    assert!(budget.as_array().unwrap().contains(&json!({"id": "high", "settings": {"thinking": {"type": "enabled", "budgetTokens": 16000}}})));
    assert!(budget.as_array().unwrap().contains(&json!({"id": "max", "settings": {"thinking": {"type": "enabled", "budgetTokens": 31999}}})));
    assert_eq!(
        variants(&c, "anthropic", "claude-opus-4.7"),
        json!([
            {"id": "none", "settings": {"thinking": {"type": "disabled"}}},
            {"id": "low", "settings": {"thinking": {"type": "adaptive", "display": "summarized"}, "effort": "low"}},
        ])
    );
    assert_eq!(
        variants(&c, "anthropic", "claude-toggle"),
        json!([
            {"id": "none", "settings": {"thinking": {"type": "disabled"}}},
            {"id": "thinking", "settings": {"thinking": {"type": "adaptive", "display": "summarized"}}},
        ])
    );
    assert_eq!(
        variants(&c, "anthropic", "claude-opus-4-5"),
        json!([
            {"id": "low", "settings": {"effort": "low", "thinking": {"type": "enabled", "budgetTokens": 8191}}},
            {"id": "high", "settings": {"effort": "high", "thinking": {"type": "enabled", "budgetTokens": 8191}}},
        ])
    );
    assert_eq!(variants(&c, "xai", "grok-4.5"), json!([responses("low").clone(), responses("medium"), responses("high")]));
    assert_eq!(
        variants(&c, "opencode-go", "minimax-m3"),
        json!([
            {"id": "none", "settings": {"thinking": {"type": "disabled"}}},
            {"id": "thinking", "settings": {"thinking": {"type": "adaptive", "display": "summarized"}}},
        ])
    );
    assert_eq!(
        variants(&c, "alibaba", "toggle-only"),
        json!([{"id": "none", "settings": {"enableThinking": false}}, {"id": "thinking", "settings": {"enableThinking": true}}])
    );
    assert_eq!(
        variants(&c, "alibaba", "toggle-budget"),
        json!([
            {"id": "none", "settings": {"enableThinking": false}},
            {"id": "high", "settings": {"enableThinking": true, "thinkingBudget": 8000}},
            {"id": "max", "settings": {"enableThinking": true, "thinkingBudget": 16000}},
        ])
    );
    assert_eq!(
        variants(&c, "vercel", "alibaba/qwen-toggle"),
        json!([
            {"id": "none", "settings": {"thinking": {"type": "disabled"}}},
            {"id": "high", "settings": {"thinking": {"type": "enabled", "budgetTokens": 8000}}},
            {"id": "max", "settings": {"thinking": {"type": "enabled", "budgetTokens": 16000}}},
        ])
    );
    let gateway_effort = json!([
        {"id": "none", "settings": {"thinking": {"type": "disabled"}}},
        {"id": "low", "settings": {"reasoningEffort": "low"}},
        {"id": "high", "settings": {"reasoningEffort": "high"}},
    ]);
    assert_eq!(variants(&c, "vercel", "amazon/nova-2-lite"), gateway_effort);
    assert_eq!(variants(&c, "vercel", "deepseek/deepseek-toggle"), gateway_effort);
    assert_eq!(
        variants(&c, "openrouter", "openrouter-toggle"),
        json!([{"id": "none", "settings": {"reasoning": {"enabled": false}}}, {"id": "thinking", "settings": {"reasoning": {"enabled": true}}}])
    );
    let gemini = json!([
        {"id": "none", "settings": {"thinkingConfig": {"includeThoughts": false, "thinkingBudget": 0}}},
        {"id": "high", "settings": {"thinkingConfig": {"includeThoughts": true, "thinkingBudget": 8000}}},
        {"id": "max", "settings": {"thinkingConfig": {"includeThoughts": true, "thinkingBudget": 16000}}},
    ]);
    assert_eq!(variants(&c, "google", "gemini-2.5-flash"), gemini);
    assert_eq!(variants(&c, "google-vertex", "gemini-2.5-flash-lite"), gemini);
    assert_eq!(
        variants(&c, "amazon-bedrock", "us.amazon.nova-2-lite-v1:0"),
        json!([
            {"id": "none", "body": {"additionalModelRequestFields": {"reasoningConfig": {"type": "disabled"}}}},
            {"id": "low", "body": {"additionalModelRequestFields": {"reasoningConfig": {"type": "enabled", "maxReasoningEffort": "low"}}}},
            {"id": "high", "body": {"additionalModelRequestFields": {"reasoningConfig": {"type": "enabled", "maxReasoningEffort": "high"}}}},
        ])
    );
    let sap = |v: Value| json!({"modelParams": v});
    assert_eq!(
        variants(&c, "sap-ai-core", "gemini-2.5-flash"),
        json!([
            {"id": "none", "settings": sap(json!({"thinkingConfig": {"includeThoughts": false, "thinkingBudget": 0}}))},
            {"id": "high", "settings": sap(json!({"thinkingConfig": {"includeThoughts": true, "thinkingBudget": 8000}}))},
            {"id": "max", "settings": sap(json!({"thinkingConfig": {"includeThoughts": true, "thinkingBudget": 16000}}))},
        ])
    );
    assert_eq!(
        variants(&c, "sap-ai-core", "amazon--nova-lite"),
        json!([
            {"id": "none", "settings": sap(json!({"additionalModelRequestFields": {"thinking": {"type": "disabled"}}}))},
            {"id": "low", "settings": sap(json!({"additionalModelRequestFields": {"output_config": {"effort": "low"}}}))},
            {"id": "high", "settings": sap(json!({"additionalModelRequestFields": {"output_config": {"effort": "high"}}}))},
        ])
    );
    assert_eq!(
        variants(&c, "sap-ai-core", "cohere--command-a-reasoning"),
        json!([
            {"id": "none", "settings": sap(json!({"thinking": {"type": "disabled"}}))},
            {"id": "low", "settings": sap(json!({"reasoning_effort": "low"}))},
            {"id": "high", "settings": sap(json!({"reasoning_effort": "high"}))},
        ])
    );
    assert_eq!(
        variants(&c, "sap-ai-core", "anthropic--claude-4.7-opus"),
        json!([{"id": "low", "settings": sap(json!({"additionalModelRequestFields": {"thinking": {"type": "adaptive", "display": "summarized"}, "output_config": {"effort": "low"}}}))}])
    );
    assert_eq!(
        variants(&c, "sap-ai-core", "anthropic--claude-4-sonnet"),
        json!([
            {"id": "high", "settings": sap(json!({"additionalModelRequestFields": {"thinking": {"type": "enabled", "budget_tokens": 8000}}}))},
            {"id": "max", "settings": sap(json!({"additionalModelRequestFields": {"thinking": {"type": "enabled", "budget_tokens": 16000}}}))},
        ])
    );
}

// ---------------------------------------------------------------------------------------------
// Real bundled snapshot
// ---------------------------------------------------------------------------------------------

#[test]
fn bundled_snapshot_normalizes() {
    let data = bundled();
    assert!(data.len() >= 100, "providers: {}", data.len());
    let anthropic = data.iter().find(|s| s.info.id == "anthropic").unwrap();
    assert_eq!(anthropic.info.package, "@opencode/ai/providers/anthropic");
    assert_eq!(anthropic.info.base_url(), Some("https://api.anthropic.com/v1"));
    // The compiled catalog the 2.6.7 release binary embeds (a release build fetches models.dev when it is built and
    // normalizes it then); `bundled_compiled_snapshot_decodes_like_upstream` checks the decoding against the 2.6.7
    // source.
    assert_eq!(data.len(), 332);
    assert_eq!(data.iter().map(|s| s.models.len()).sum::<usize>(), 11507);
    assert!(data.iter().all(|s| s.info.id != "openai-codex" && s.info.id != "openai-chatgpt"));
    let codex = Snapshot::subscription(&data, "openai-codex").unwrap();
    assert_eq!(codex.len(), 23);
    assert_eq!(codex[0].id, "gpt-6-luna");
    // v9: each subscription model carries its modalities.
    let modalities = codex[0].modalities.as_ref().unwrap();
    assert_eq!(modalities.input, ["text", "image", "pdf"]);
    assert_eq!(modalities.output, ["text"]);
    assert!(codex.iter().any(|m| m.id == "gpt-image-2"));
    assert_eq!(Snapshot::subscription(&data, "openai-chatgpt").unwrap().len(), 18);
    let deepseek = data.iter().find(|s| s.info.id == "deepseek").unwrap();
    assert_eq!(deepseek.info.package, "@opencode/ai/providers/deepseek");
    assert_eq!(deepseek.info.settings.as_ref().and_then(|s| s.get("baseURL")).and_then(Value::as_str), Some("https://api.deepseek.com"));
    let openrouter = data.iter().find(|s| s.info.id == "openrouter").unwrap();
    assert_eq!(openrouter.info.package, "@opencode/ai/providers/openrouter");
    assert!(anthropic.models.iter().any(|m| !m.variants.is_empty()));
    // v10 (2.6.7, #74258): the Responses routes that declare `disabled` effort offer Persistent mode, and the OpenAI
    // GPT models' Chat Completions routes their own efforts.
    let persistent: Vec<String> = data
        .iter()
        .flat_map(|s| s.models.iter())
        .filter(|m| m.variants.iter().any(|v| v.id == "persistent"))
        .map(|m| format!("{}/{}", m.provider_id, m.id))
        .collect();
    assert_eq!(
        persistent,
        [
            "azure/gpt-6.3-astra",
            "openai/gpt-6.3-astra",
            "openai/gpt-6.3-astra-fast",
            "openai/gpt-6.3-astra-healthcare",
            "openai/gpt-6.3-astra-healthcare-fast",
            "opencode/gpt-6.3-astra"
        ]
    );
    let google = data.iter().find(|s| s.info.id == "google").unwrap();
    assert!(google.models.iter().any(|m| m.id == "gemini-helium"));
    for snapshot in data.iter() {
        for model in snapshot.models.iter() {
            assert_eq!(model.provider_id, snapshot.info.id);
            assert!(!model.cost.is_empty());
        }
    }
    // Every Anthropic model with reasoning options gets Messages variants.
    let opus = anthropic.models.iter().find(|m| m.id.contains("opus") && !m.variants.is_empty()).unwrap();
    assert!(opus.variants.iter().all(|v| v.settings.as_ref().map(|s| s.contains_key("thinking")).unwrap_or(false)));
    // The Cloudflare Workers AI provider keeps its URL template out of provider settings.
    if let Some(workers) = data.iter().find(|s| s.info.id == "cloudflare-workers-ai") {
        assert_eq!(workers.info.package, "@opencode/ai/providers/cloudflare-workers-ai");
        assert!(workers.info.settings.is_none());
    }
    // Filtering drops the legacy aliases and keeps only text models.
    let filtered = filter_snapshots(&data);
    assert!(filtered.iter().all(|s| s.info.id != "azure-cognitive-services" && s.info.id != "google-vertex-anthropic"));
    assert!(filtered.iter().flat_map(|s| s.models.iter()).all(|m| m.status != oc_ai::catalog::ModelStatus::Deprecated));
    // Serialization round-trips.
    let encoded = serde_json::to_string(&anthropic.models).unwrap();
    let decoded: Vec<oc_ai::catalog::ModelInfo> = serde_json::from_str(&encoded).unwrap();
    assert_eq!(&decoded, anthropic.models.as_ref());
}

/// Polls of a task running beside `work` on a single-threaded runtime, i.e. how often `work` let the runtime run
/// something else before it finished.
fn polls_beside<T>(work: impl std::future::Future<Output = T>) -> (T, usize) {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let polls = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let ticker = tokio::spawn({
            let (polls, done) = (polls.clone(), done.clone());
            async move {
                while !done.load(Ordering::SeqCst) {
                    polls.fetch_add(1, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                }
            }
        });
        let value = work.await;
        done.store(true, Ordering::SeqCst);
        ticker.await.unwrap();
        (value, polls.load(Ordering::SeqCst))
    })
}

// The catalog is megabytes of JSON. Decoded on a runtime worker it held up the server's other requests (seconds
// in a debug build): a TUI opened with `--session` showed an empty transcript until a location's boot had its
// models. Decoding and normalizing run on the blocking pool, so the runtime keeps serving meanwhile.
#[test]
fn decodes_the_catalog_off_the_runtime_workers() {
    // From the cache.
    let (catalog, polls) = polls_beside(async {
        let cache = Arc::new(MemoryCache::default());
        write_cache(&cache, &fixture(), now()).await;
        ModelsDev::new(options(false, true), cache, MockHttp::new(&fixture(), 200)).get().await.unwrap()
    });
    assert_eq!(catalog.iter().map(|s| s.info.id.as_str()).collect::<Vec<_>>(), ["acme"]);
    assert!(polls > 0, "the cached catalog was decoded on the runtime's thread");
    // The bundled snapshot.
    let (catalog, polls) = polls_beside(async {
        ModelsDev::new(options(false, true), Arc::new(MemoryCache::default()), MockHttp::new(&fixture(), 200)).get().await.unwrap()
    });
    assert!(catalog.iter().any(|s| s.info.id == "anthropic"));
    assert!(polls > 0, "the bundled snapshot was decoded on the runtime's thread");
    // A fetched catalog.
    let (catalog, polls) = polls_beside(async {
        ModelsDev::new(options(true, false), Arc::new(MemoryCache::default()), MockHttp::new(&fixture(), 200)).get().await.unwrap()
    });
    assert_eq!(catalog.iter().map(|s| s.info.id.as_str()).collect::<Vec<_>>(), ["acme"]);
    assert!(polls > 0, "the fetched catalog was decoded on the runtime's thread");
}

/// A cache that tells when the catalog is read.
struct ReadSignal(MemoryCache, Arc<tokio::sync::Notify>);

#[async_trait]
impl CatalogCache for ReadSignal {
    async fn get(&self, key: &str) -> Option<Value> {
        let value = self.0.get(key).await;
        if key == DEFAULT_CACHE_KEY {
            self.1.notify_one();
        }
        value
    }
    async fn set(&self, key: &str, value: Value) -> Result<(), String> {
        self.0.set(key, value).await
    }
    async fn remove(&self, key: &str) {
        self.0.remove(key).await
    }
}

// With decoding off the runtime's thread, a refresh can replace the catalog while a read still decodes the previous
// one: that read must not memoize what it decoded.
#[test]
fn a_read_spanning_a_refresh_is_not_memoized() {
    let mut newer = fixture();
    newer["acme"]["name"] = json!("Acme Two");
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let read = Arc::new(tokio::sync::Notify::new());
        let cache = Arc::new(ReadSignal(MemoryCache::default(), read.clone()));
        write_cache(&cache.0, &fixture(), now()).await;
        let service = Arc::new(ModelsDev::new(options(false, true), cache.clone(), MockHttp::new(&fixture(), 200)));
        // Once the read has the cached text, a refresh stores a newer catalog and invalidates.
        let refresh = tokio::spawn({
            let (service, newer) = (service.clone(), newer.clone());
            async move {
                read.notified().await;
                write_cache(&cache.0, &newer, now()).await;
                service.invalidate();
            }
        });
        let catalog = service.get().await.unwrap();
        refresh.await.unwrap();
        assert_eq!(catalog[0].info.name, "Acme Two");
        assert_eq!(service.get().await.unwrap()[0].info.name, "Acme Two");
    });
}

/// "attaches the OpenAI subscription lists to openai instead of adding them as providers" (2.4.1)
#[test]
fn attaches_the_openai_subscription_lists_to_openai_instead_of_adding_them_as_providers() {
    let list = |id: &str, models: Value| json!({"id": id, "name": id, "env": ["CHATGPT_ACCESS_TOKEN"], "models": models});
    let catalog = json!({
        "openai": {"id": "openai", "name": "OpenAI", "env": ["OPENAI_API_KEY"], "models": {"gpt-6": source_model("gpt-6", json!({}))}},
        "openai-codex": list("openai-codex", json!({"gpt-6": source_model("gpt-6", json!({"experimental": {"modes": {"fast": {}}}}))})),
        "openai-chatgpt": list("openai-chatgpt", json!({"gpt-5.5": source_model("gpt-5.5", json!({}))})),
    });
    let snapshots = decode_snapshot(&catalog.to_string()).unwrap();
    assert_eq!(snapshots.iter().map(|s| s.info.id.as_str()).collect::<Vec<_>>(), ["openai"]);
    // v9 (2.6.4): each listed model carries the modalities the subscription serves it with.
    let text = json!({"input": ["text"], "output": ["text"]});
    assert_eq!(
        serde_json::to_value(&snapshots[0].subscriptions).unwrap(),
        json!({
            "openai-codex": [{"id": "gpt-6", "modalities": text}, {"id": "gpt-6-fast", "modalities": text}],
            "openai-chatgpt": [{"id": "gpt-5.5", "modalities": text}],
        })
    );
    let codex = Snapshot::subscription(&snapshots, "openai-codex").unwrap();
    assert_eq!(codex.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["gpt-6", "gpt-6-fast"]);
    // The filtered snapshots keep them.
    assert_eq!(filter_snapshots(&snapshots)[0].subscriptions, snapshots[0].subscriptions);
    // A catalog without the lists, or with an empty one, has none.
    let empty = json!({
        "openai": catalog["openai"].clone(),
        "openai-chatgpt": list("openai-chatgpt", json!({})),
    });
    let snapshots = decode_snapshot(&empty.to_string()).unwrap();
    assert_eq!(Snapshot::subscription(&snapshots, "openai-chatgpt"), None);
    assert_eq!(Snapshot::subscription(&snapshots, "openai-codex"), None);
    let without = decode_snapshot(&json!({"openai": catalog["openai"].clone()}).to_string()).unwrap();
    assert_eq!(without[0].subscriptions, None);
}

/// What "lists each service tier as a model of its own" checks without speeds: only the modes are models, and a mode's
/// multiplier may hold only for some dates. 2.5.1 reads the `service_tier` capability again, so a malformed one fails
/// its model (2.4.6 kept it).
#[test]
fn modes_are_models_and_take_the_multiplier_for_today() {
    let tiers = |input: Value| {
        let mut capabilities = json!({"tools": {"supported": true}, "reasoning": {"supported": false}});
        for (k, v) in input.as_object().unwrap() {
            capabilities[k] = v.clone();
        }
        json!({"capabilities": capabilities})
    };
    let mut acme1 = source_model("acme-1", tiers(json!({"service_tier": ["ultrafast", "priority", "flex"]})));
    acme1["name"] = json!("Acme One");
    acme1["cost"] = json!({
        "text": {"input": {"price": 2}, "output": {"price": 10}},
        "multipliers": [
            {"when": {"service_tier": {"equals": "priority"}}, "factor": 2},
            // Only the multiplier whose dates hold today applies.
            {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"lt": "2020-01-01"}}, "factor": 3},
            {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"gte": "2020-01-01"}}, "factor": 6},
            // A condition other than the tier and dates never applies.
            {"when": {"service_tier": {"equals": "flex"}, "region": "eu"}, "factor": 0.5}
        ]
    });
    acme1["experimental"] = json!({"modes": {
        "fast": {"service_tier": "priority", "body": {"service_tier": "priority"}, "headers": {"x-old": "1"}},
        "pro": {"body": {"reasoning": {"mode": "pro"}}},
        "ultrafast": {},
        "flex": {}
    }});
    let catalog = json!({"acme": {"id": "acme", "name": "Acme", "env": ["ACME_API_KEY"], "models": {
        "acme-1": acme1,
        "acme-2": source_model("acme-2", tiers(json!({"service_tier": ["flex"]}))),
        "acme-2-flex": source_model("acme-2-flex", json!({})),
        "broken": source_model("broken", tiers(json!({"service_tier": "flex"}))),
        "kimi": source_model("kimi", json!({"experimental": {"modes": {"priority": {"body": {"service_tier": "priority"}}}}}))
    }}});
    let plain = decode_snapshot(&catalog.to_string()).unwrap();
    let models = &plain[0].models;
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["acme-1", "acme-1-fast", "acme-1-pro", "acme-1-ultrafast", "acme-1-flex", "acme-2", "acme-2-flex", "kimi", "kimi-priority"]
    );
    let model = |id: &str| models.iter().find(|m| m.id == id).unwrap();
    let json = serde_json::to_value(model("acme-1-fast")).unwrap();
    assert_eq!(json["body"], json!({"service_tier": "priority"}));
    assert_eq!(json["headers"], json!({"x-old": "1"}));
    assert!(json.get("experimental").is_none());
    assert_eq!((model("acme-1-fast").cost[0].input, model("acme-1-fast").cost[0].output), (4.0, 20.0));
    assert_eq!(model("acme-1-ultrafast").cost[0].input, 12.0);
    assert_eq!(model("acme-1-flex").cost[0].input, 2.0);
}

/// provider.test.ts: "lets either SAP AI Core package build its own URL instead of using the catalog template"
/// (2.4.5, #67848)
#[test]
fn lets_either_sap_ai_core_package_build_its_own_url() {
    let snapshots = decode_snapshot(include_str!("fixtures/catalog/models-dev-reasoning.json")).unwrap();
    let sap = snapshots.iter().find(|s| s.info.id == "sap-ai-core").expect("sap-ai-core");
    let info = serde_json::to_value(&sap.info).unwrap();
    assert_eq!(info["settings"]["baseURL"], Value::Null);
    for (id, package) in [("gemini-2.5-flash", "@jerome-benoit/sap-ai-provider-v2"), ("amazon--nova-lite", "@jerome-benoit/sap-ai-provider")] {
        let model = sap.models.iter().find(|m| m.id == id).unwrap_or_else(|| panic!("{id}"));
        assert_eq!(model.package.clone().unwrap_or_else(|| sap.info.package.clone()), format!("aisdk:{package}"));
        assert_eq!(serde_json::to_value(model).unwrap()["settings"]["baseURL"], Value::Null);
    }
}

/// plugin/models-dev.test.ts: "uses the recommended API and its variants" (2.4.5, #67250: shipped by default). An
/// unusable recommended API falls back to the first usable one, and `google-vertex` keeps its first API (its Gemini
/// models stay on generate-content).
#[test]
fn uses_the_recommended_api_and_its_variants() {
    let acme = |provider: &str, recommended: &str| {
        let model = source_model("acme-1", json!({
            "name": "Acme One",
            "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": true, "effort": ["low", "high"]}},
            "recommended_api": recommended,
            "api": {
                "generate-content": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/google"}},
                "interactions": {"base_url": "https://api.acme.test/v1beta", "sdk": {"opencodeai": "@opencode/ai/providers/google/interactions"}}
            }
        }));
        json!({provider: {"id": provider, "name": "Acme", "env": [], "models": {"acme-1": model}}})
    };
    let catalog = |data: Value| {
        let data = normalize(&decode_catalog(&data.to_string()).unwrap());
        let mut plugins: Vec<Box<dyn CatalogPlugin>> = vec![Box::new(ModelsDevPlugin::new(&data)), Box::new(Activate)];
        Catalog::build(&mut plugins, &Access::new())
    };
    let c = catalog(acme("acme", "interactions"));
    let model = c.model("acme", "acme-1").unwrap();
    assert_eq!(model.package.as_deref().or(Some(c.provider("acme").unwrap().package.as_str())), Some("@opencode/ai/providers/google/interactions"));
    let base_url = |c: &Catalog, p: &str| {
        let model = c.model(p, "acme-1").unwrap();
        model.settings.as_ref().and_then(|s| s.get("baseURL").cloned())
            .or_else(|| c.provider(p).unwrap().settings.as_ref().and_then(|s| s.get("baseURL").cloned()))
    };
    assert_eq!(base_url(&c, "acme"), Some(json!("https://api.acme.test/v1beta")));
    let low = |c: &Catalog, p: &str| {
        variants(c, p, "acme-1").as_array().unwrap().iter().find(|v| v["id"] == "low").map(|v| v["settings"].clone())
    };
    assert_eq!(low(&c, "acme"), Some(json!({"thinkingLevel": "low", "thinkingSummaries": "auto"})));

    // A recommended API the model doesn't list is ignored.
    let c = catalog(acme("acme", "responses"));
    assert_eq!(base_url(&c, "acme"), Some(json!("https://api.acme.test/v1")));
    assert_eq!(low(&c, "acme"), Some(json!({"thinkingConfig": {"includeThoughts": true, "thinkingLevel": "low"}})));

    // google-vertex never takes it.
    let data = normalize(&decode_catalog(&acme("google-vertex", "interactions").to_string()).unwrap());
    let vertex = data.iter().find(|s| s.info.id == "google-vertex").unwrap();
    let model = vertex.models.iter().find(|m| m.id == "acme-1").unwrap();
    assert_ne!(model.package.clone().unwrap_or_else(|| vertex.info.package.clone()), "@opencode/ai/providers/google/interactions");
}

/// "caches gzipped compiled snapshot under v8 and evicts ID-only subscription catalogs" (2.4.6, #68631; 2.5.1, #69456;
/// 2.6.4 writes v9 and frees v7; 2.6.7 writes v10 and frees v9 too)
#[tokio::test]
async fn caches_the_gzipped_compiled_snapshot_under_v10() {
    let models: serde_json::Map<String, Value> =
        (0..40).map(|i| (format!("acme-{i}"), source_model(&format!("acme-{i}"), json!({"name": format!("Acme Model {i}")})))).collect();
    let mut repeated = fixture();
    repeated["acme"]["models"] = Value::Object(models);
    let raw = repeated.to_string();
    let cache = Arc::new(MemoryCache::default());
    cache.set("models-dev:v7:catalog", json!({})).await.unwrap();
    cache.set("models-dev:v7:catalog:meta", json!({})).await.unwrap();
    cache.set("models-dev:v9:catalog", json!({})).await.unwrap();
    cache.set("models-dev:v9:catalog:meta", json!({})).await.unwrap();
    let service = ModelsDev::new(options(false, true), cache.clone(), MockHttp::new(&repeated, 200));
    assert!(service.refresh(true).await);

    let entry = cache.get(DEFAULT_CACHE_KEY).await.unwrap();
    assert!(entry.get("body").is_none());
    assert_eq!(entry["version"], "unknown");
    assert_eq!(entry["digest"], json!(body_digest(&raw)));
    assert!(entry.to_string().len() < raw.len() / 2, "{} >= {}", entry.to_string().len(), raw.len() / 2);
    assert!(cache.get("models-dev:v7:catalog").await.is_none());
    assert!(cache.get("models-dev:v7:catalog:meta").await.is_none());
    assert!(cache.get("models-dev:v8:catalog").await.is_none());
    assert!(cache.get("models-dev:v9:catalog").await.is_none());
    assert!(cache.get("models-dev:v9:catalog:meta").await.is_none());

    let cold_http = MockHttp::new(&json!({}), 200);
    let cold = ModelsDev::new(options(false, true), cache.clone(), cold_http.clone());
    let data = cold.get().await.unwrap();
    assert!(cold_http.calls().is_empty());
    assert_eq!(data[0].models.len(), 40);
}

/// "evicts v7 entries with a mismatched app version and refetches without ETag" (2.4.6, #68631)
#[tokio::test]
async fn evicts_v7_entries_with_a_mismatched_app_version_and_refetches_without_etag() {
    let digest = body_digest(&fixture().to_string());
    let old = || {
        let mut row = cache_row(&fixture(), now());
        row["version"] = json!("0.0.1-old");
        row
    };
    let old_meta = || json!({"updatedAt": now(), "digest": digest, "etag": "W/\"old\"", "version": "0.0.1-old"});
    let cache = Arc::new(MemoryCache::default());
    cache.set(DEFAULT_CACHE_KEY, old()).await.unwrap();
    cache.set(META_KEY, old_meta()).await.unwrap();
    let http = MockHttp::new(&fixture2(), 200);
    *http.etag.lock() = Some("W/\"new\"".into());
    let service = ModelsDev::new(options(false, true), cache.clone(), http.clone());
    let boot = service.get().await.unwrap();
    assert!(boot.len() > 1);
    assert!(cache.get(DEFAULT_CACHE_KEY).await.is_none());
    assert!(cache.get(META_KEY).await.is_none());
    cache.set(META_KEY, old_meta()).await.unwrap();
    service.refresh(false).await;
    assert_eq!(to_json(&service.get().await.unwrap()), fixture2_snapshot());
    assert_eq!(http.calls().iter().map(|c| c.if_none_match.clone()).collect::<Vec<_>>(), [None]);
    assert_eq!(cache.get(DEFAULT_CACHE_KEY).await.unwrap()["version"], "unknown");
}

/// "evicts valid gzipped JSON with an invalid snapshot shape" (2.4.6, #68631)
#[tokio::test]
async fn evicts_valid_gzipped_json_with_an_invalid_snapshot_shape() {
    let cache = Arc::new(MemoryCache::default());
    cache
        .set(DEFAULT_CACHE_KEY, json!({"updatedAt": now(), "digest": "bad", "version": "unknown", "base": gzip_base64(&json!([{}])), "dateCosts": []}))
        .await
        .unwrap();
    cache.set(META_KEY, json!({"updatedAt": now(), "digest": "bad", "version": "unknown"})).await.unwrap();
    let http = MockHttp::new(&fixture2(), 200);
    let service = ModelsDev::new(options(true, false), cache.clone(), http.clone());
    assert_eq!(to_json(&service.get().await.unwrap()), fixture2_snapshot());
    assert_eq!(http.calls().len(), 1);
}

/// A row this version can't read whatever its version: one without `version`, one whose `dateCosts` isn't a list, and
/// one whose `base` isn't base64.
#[tokio::test]
async fn evicts_misshapen_v7_rows() {
    let good = cache_row(&fixture(), now());
    let mut rows = vec![];
    let mut row = good.clone();
    row.as_object_mut().unwrap().shift_remove("version");
    rows.push(row);
    let mut row = good.clone();
    row["dateCosts"] = json!({});
    rows.push(row);
    let mut row = good.clone();
    row["base"] = json!("%%%");
    rows.push(row);
    for row in rows {
        let cache = Arc::new(MemoryCache::default());
        cache.set(DEFAULT_CACHE_KEY, row.clone()).await.unwrap();
        cache.set(META_KEY, json!({"updatedAt": now(), "version": "unknown"})).await.unwrap();
        let http = MockHttp::new(&fixture2(), 200);
        let service = ModelsDev::new(options(true, false), cache.clone(), http.clone());
        assert_eq!(to_json(&service.get().await.unwrap()), fixture2_snapshot(), "{row}");
        assert_eq!(http.calls().len(), 1);
        assert_eq!(cache.get(DEFAULT_CACHE_KEY).await.unwrap()["version"], "unknown");
    }
}

/// "re-applies dateCosts on UTC day rollover for both pending handoff and cold KV reads" (2.4.6, #68631), without a
/// test clock: the row keeps the fallback price and the dated prices, and each read applies the one for its day.
#[tokio::test]
async fn applies_date_costs_when_read_for_both_pending_handoff_and_cold_kv_reads() {
    let day = |offset: i64| (chrono::Utc::now() + chrono::Duration::days(offset)).format("%Y-%m-%d").to_string();
    let mut catalog = fixture();
    catalog["acme"]["models"] = json!({"acme-1": source_model("acme-1", json!({
        "cost": {
            "text": {"input": {"price": 2}, "output": {"price": 10}},
            "multipliers": [{"when": {"service_tier": {"equals": "ultrafast"}, "date": {"lt": day(1)}}, "factor": {"text": 3}}]
        },
        "experimental": {"modes": {"ultrafast": {"body": {"service_tier": "ultrafast"}}}}
    }))});
    let price = |data: &[Snapshot]| data[0].models.iter().find(|m| m.id == "acme-1-ultrafast").unwrap().cost[0].input;

    let cache = Arc::new(Tracking::default());
    let service = ModelsDev::new(options(false, true), cache.clone(), MockHttp::new(&catalog, 200));
    assert!(service.refresh(true).await);
    cache.reads.lock().clear();
    assert_eq!(price(&service.get().await.unwrap()), 6.0);
    assert_eq!(cache.reads_of(DEFAULT_CACHE_KEY), 0);

    // The row keeps the price after the promotion, with the dated cases beside it.
    let row = cache.inner.get(DEFAULT_CACHE_KEY).await.unwrap();
    assert_eq!(price(&gunzip_snapshots(row["base"].as_str().unwrap()).unwrap()), 2.0);
    assert_eq!(row["dateCosts"][0]["modelID"], "acme-1-ultrafast");

    let cold = ModelsDev::new(options(false, true), cache.clone(), MockHttp::new(&json!({}), 200));
    assert_eq!(price(&cold.get().await.unwrap()), 6.0);

    // The next day the promotion is over. Each list adds its own dated case for the mode (as upstream's compiled
    // catalogs have them), the second one applied last.
    let mut row = row;
    assert_eq!(row["dateCosts"].as_array().unwrap().len(), 2);
    for i in 0..2 {
        row["dateCosts"][i]["cases"][0]["date"] = json!({"lt": day(0)});
    }
    cache.inner.set(DEFAULT_CACHE_KEY, row).await.unwrap();
    let cold = ModelsDev::new(options(false, true), cache.clone(), MockHttp::new(&json!({}), 200));
    assert_eq!(price(&cold.get().await.unwrap()), 2.0);
}

/// "refresh() hands its parsed catalog to get() without rereading KV" (2.4.5; 2.4.6 hands over the normalized
/// snapshots)
#[tokio::test]
async fn refresh_hands_its_parsed_catalog_to_get_without_rereading_kv() {
    let cache = Arc::new(Tracking::default());
    let http = MockHttp::new(&fixture(), 200);
    *http.etag.lock() = Some("W/\"v1\"".into());
    let service = ModelsDev::new(options(false, true), cache.clone(), http.clone());
    service.get().await.unwrap();
    service.refresh(true).await;
    service.get().await.unwrap();

    *http.body.lock() = fixture2().to_string();
    *http.etag.lock() = Some("W/\"v2\"".into());
    service.refresh(true).await;
    cache.reads.lock().clear();
    assert_eq!(to_json(&service.get().await.unwrap()), fixture2_snapshot());
    assert_eq!(cache.reads_of(DEFAULT_CACHE_KEY), 0);

    // An unchanged 304 poll also clears any unconsumed pending catalog.
    *http.body.lock() = fixture().to_string();
    *http.etag.lock() = Some("W/\"v3\"".into());
    service.refresh(true).await;
    service.advance_clock(std::time::Duration::from_secs(6 * 60));
    *http.status.lock() = 304;
    service.refresh(false).await;
    cache.reads.lock().clear();
    assert_eq!(to_json(&service.get().await.unwrap()), fixture_snapshot());
    assert_eq!(cache.reads_of(DEFAULT_CACHE_KEY), 1);
}

/// "refresh() serves the new catalog and keeps TTL/ETag in memory when KV writes fail"
#[tokio::test]
async fn refresh_keeps_its_check_state_in_memory_when_kv_writes_fail() {
    let cache = Arc::new(Tracking { fail_writes: true, ..Default::default() });
    let http = MockHttp::new(&fixture2(), 200);
    *http.etag.lock() = Some("W/\"v2\"".into());
    let service = ModelsDev::new(options(false, true), cache.clone(), http.clone());
    service.get_view(false, false).await.unwrap();
    service.get_view(true, false).await.unwrap();
    service.refresh(true).await;
    assert_eq!(to_json(&service.get_view(false, false).await.unwrap()), fixture2_snapshot());
    assert_eq!(to_json(&service.get_view(true, false).await.unwrap()), fixture2_snapshot());
    assert!(cache.inner.values.lock().is_empty());

    service.refresh(false).await;
    assert_eq!(http.calls().len(), 1);

    service.advance_clock(std::time::Duration::from_secs(6 * 60));
    *http.status.lock() = 304;
    service.refresh(false).await;
    assert_eq!(to_json(&service.get_view(false, false).await.unwrap()), fixture2_snapshot());
    assert_eq!(http.calls().iter().map(|c| c.if_none_match.clone()).collect::<Vec<_>>(), [None, Some("W/\"v2\"".into())]);
}

/// A model in the shape `sourceModel` builds with `capabilities` replaced (`tools` supported, no reasoning, and `extra`).
fn tiered(id: &str, extra: Value) -> Value {
    let mut capabilities = json!({"tools": {"supported": true}, "reasoning": {"supported": false}});
    for (k, v) in extra.as_object().unwrap() {
        capabilities[k] = v.clone();
    }
    source_model(id, json!({"capabilities": capabilities}))
}

fn acme(models: Value) -> String {
    let mut catalog = fixture();
    catalog["acme"]["models"] = models;
    catalog.to_string()
}

/// "prices a speed from its tier's own prices when the tier has no multiplier" (2.5.1)
#[test]
fn prices_a_speed_from_its_tiers_own_prices_when_the_tier_has_no_multiplier() {
    let flex = json!({"service_tier": {"equals": "flex"}});
    let with_context = |when: &Value| {
        let mut when = when.clone();
        when["context"] = json!({"gt": 272000});
        when
    };
    let mut model = tiered("acme-1", json!({"service_tier": ["flex"]}));
    model["cost"] = json!({"text": {
        "input": {"price": 2.5, "cache": {"read": 0.25}, "overrides": [
            {"when": {"context": {"gt": 272000}}, "price": 5, "cache": {"read": 0.5}},
            {"when": flex, "price": 1.25, "cache": {"read": 0.13}},
            {"when": with_context(&flex), "price": 2.5, "cache": {"read": 0.25}}
        ]},
        "output": {"price": 15, "overrides": [
            {"when": {"context": {"gt": 272000}}, "price": 22.5},
            {"when": flex, "price": 7.5},
            {"when": with_context(&flex), "price": 11.25}
        ]}
    }});
    let data = view(&decode_snapshot(&acme(json!({"acme-1": model}))).unwrap(), true, false);
    let cost = &data[0].models.iter().find(|m| m.id == "acme-1-flex").unwrap().cost;
    assert_eq!(
        serde_json::to_value(cost).unwrap(),
        json!([
            {"input": 1.25, "output": 7.5, "cache": {"read": 0.13, "write": 0}},
            {"input": 2.5, "output": 11.25, "cache": {"read": 0.25, "write": 0}, "tier": {"type": "context", "size": 272000}}
        ])
    );
}

/// "does not price a speed from its tier's prices when the text prices are not per token" (2.5.1)
#[test]
fn does_not_price_a_speed_from_its_tiers_prices_when_the_text_prices_are_not_per_token() {
    let mut model = tiered("acme-1", json!({"service_tier": ["flex"]}));
    model["cost"] = json!({"text": {
        "input": {"unit": "character", "price": 2, "overrides": [{"when": {"service_tier": {"equals": "flex"}}, "price": 5}]},
        "output": {"unit": "character", "price": 10}
    }});
    let data = view(&decode_snapshot(&acme(json!({"acme-1": model}))).unwrap(), true, false);
    let cost = |id: &str| serde_json::to_value(&data[0].models.iter().find(|m| m.id == id).unwrap().cost).unwrap();
    assert_eq!(cost("acme-1"), zero_cost());
    assert_eq!(cost("acme-1-flex"), zero_cost());
}

/// "marks a model priced below its regular price for a while as a promotion, at its usual price" (2.5.1)
#[test]
fn marks_a_model_priced_below_its_regular_price_for_a_while_as_a_promotion_at_its_usual_price() {
    let priced = |id: &str, multipliers: Value| {
        source_model(id, json!({"cost": {"text": {"input": {"price": 2}, "output": {"price": 10}}, "multipliers": multipliers}}))
    };
    let data = decode_snapshot(&acme(json!({
        "half": priced("half", json!([{"when": {"date": {"lt": "2999-01-01"}}, "factor": 0.5}])),
        "free": priced("free", json!([{"when": {"date": {"lte": "2998-12-31"}}, "factor": 0}])),
        // A price going up later is no promotion now.
        "rising": priced("rising", json!([{"when": {"date": {"gte": "2999-01-01"}}, "factor": 2}]))
    })))
    .unwrap();
    let model = |id: &str| serde_json::to_value(data[0].models.iter().find(|m| m.id == id).unwrap()).unwrap();
    assert_eq!(model("half")["experimental"]["promotion"], json!({"factor": 0.5, "until": "2999-01-01"}));
    assert_eq!(model("free")["experimental"]["promotion"], json!({"factor": 0, "until": "2999-01-01"}));
    assert!(model("rising").get("experimental").is_none());
    // The price stays the base price: the promotion only says what models.dev charges against it.
    assert_eq!(model("half")["cost"][0]["input"].as_f64(), Some(2.0));
    // The second list has no speed, so it isn't kept.
    assert!(data[0].speeds.is_none());
    // Without the model_promotions flag no model says it's on offer.
    assert!(view(&data, false, false)[0].models.iter().all(|m| m.experimental.is_none()));
    assert!(view(&data, false, true)[0].models.iter().any(|m| m.experimental.is_some()));
}

/// "keeps the ID of a mode the catalog lists for a service tier" (2.5.1)
#[test]
fn keeps_the_id_of_a_mode_the_catalog_lists_for_a_service_tier() {
    let mut oci = tiered("oci", json!({"service_tier": ["priority"]}));
    oci["api"] = json!({"converse": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/amazon-bedrock"}}});
    oci["experimental"] = json!({"modes": {"priority": {"body": {"service_tier": "priority"}}}});
    let snapshots = decode_snapshot(&acme(json!({"oci": oci}))).unwrap();
    let ids = |speeds: bool| view(&snapshots, speeds, false)[0].models.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
    // Saved as "oci-priority" before speeds, still "oci-priority" with them.
    assert_eq!(ids(false), ["oci", "oci-priority"]);
    assert_eq!(ids(true), ["oci", "oci-priority"]);
}

/// "lists each service tier as a model of its own, marked as a speed of the model" (2.5.1)
#[test]
fn lists_each_service_tier_as_a_model_of_its_own_marked_as_a_speed_of_the_model() {
    let api = |protocol: &str, opencodeai: &str| json!({protocol: {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": opencodeai}}});
    let with = |mut model: Value, extra: Value| {
        for (k, v) in extra.as_object().unwrap() {
            model[k] = v.clone();
        }
        model
    };
    let catalog = acme(json!({
        "acme-1": with(tiered("acme-1", json!({"service_tier": ["ultrafast", "priority", "flex"]})), json!({
            "name": "Acme One",
            "cost": {
                "text": {"input": {"price": 2}, "output": {"price": 10}},
                "multipliers": [
                    {"when": {"service_tier": {"equals": "priority"}}, "factor": 2},
                    // Only the multiplier whose dates hold today applies.
                    {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"lt": "2020-01-01"}}, "factor": 3},
                    {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"gte": "2020-01-01"}}, "factor": 6}
                ]
            },
            "experimental": {"modes": {
                // Kept in the catalog for versions that don't read the tiers; the tier takes its place.
                "fast": {"service_tier": "priority", "body": {"service_tier": "priority"}, "headers": {"x-old": "1"}},
                "pro": {"body": {"reasoning": {"mode": "pro"}}}
            }}
        })),
        // A real model already has the ID the tier would take.
        "acme-2": tiered("acme-2", json!({"service_tier": ["flex"]})),
        "acme-2-flex": source_model("acme-2-flex", json!({})),
        "claude": with(tiered("claude", json!({"service_tier": ["fast"]})), json!({"api": api("messages", "@opencode/ai/providers/anthropic")})),
        "nova": with(tiered("nova", json!({"service_tier": ["priority", "ultrafast"]})), json!({"api": api("converse", "@opencode/ai/providers/amazon-bedrock")})),
        // No tier list: its mode still says how to ask for the speed.
        "kimi": source_model("kimi", json!({"experimental": {"modes": {"priority": {"body": {"service_tier": "priority"}}}}}))
    }));
    let snapshots = decode_snapshot(&catalog).unwrap();
    // Without speeds the catalog reads as before: modes are models of their own and tiers add nothing.
    assert!(view(&snapshots, false, false)[0].models.iter().all(|m| m.experimental.as_ref().and_then(|e| e.speed.as_ref()).is_none()));
    let data = view(&snapshots, true, false);
    let models: Vec<Value> = data[0].models.iter().map(|m| serde_json::to_value(m).unwrap()).collect();
    let model = |id: &str| models.iter().find(|m| m["id"] == id).unwrap().clone();
    let speed = |base: &str, id: &str, faster: bool| json!({"speed": {"base": base, "id": id, "faster": faster}});

    // Slowest first, whatever order the catalog lists them in. "priority" is the tier known as fast.
    assert_eq!(
        models.iter().map(|m| json!([m["id"], m["name"], m["experimental"]["speed"]["id"]])).collect::<Vec<_>>(),
        [
            json!(["acme-1", "Acme One", null]),
            json!(["acme-1-flex", "Acme One Flex", "flex"]),
            json!(["acme-1-fast", "Acme One Fast", "fast"]),
            json!(["acme-1-ultrafast", "Acme One Ultrafast", "ultrafast"]),
            json!(["acme-1-pro", "Acme One Pro", null]),
            json!(["acme-2", "acme-2", null]),
            json!(["acme-2-flex", "acme-2-flex", null]),
            json!(["claude", "claude", null]),
            json!(["claude-fast", "claude Fast", "fast"]),
            json!(["nova", "nova", null]),
            json!(["nova-fast", "nova Fast", "fast"]),
            json!(["nova-ultrafast", "nova Ultrafast", "ultrafast"]),
            json!(["kimi", "kimi", null]),
            json!(["kimi-priority", "kimi Priority", "priority"]),
        ]
    );
    let flex = model("acme-1-flex");
    assert_eq!(flex["modelID"], "acme-1");
    assert_eq!(flex["experimental"], speed("acme-1", "flex", false));
    assert_eq!(flex["settings"]["serviceTier"], "flex");
    // A tier without a multiplier keeps the base prices.
    assert_eq!((flex["cost"][0]["input"].as_f64(), flex["cost"][0]["output"].as_f64()), (Some(2.0), Some(10.0)));
    let fast = model("acme-1-fast");
    assert_eq!(fast["experimental"], speed("acme-1", "fast", true));
    assert_eq!(fast["settings"]["serviceTier"], "priority");
    assert_eq!((fast["cost"][0]["input"].as_f64(), fast["cost"][0]["output"].as_f64()), (Some(4.0), Some(20.0)));
    assert!(fast.get("body").is_none());
    assert!(fast.get("headers").is_none());
    assert_eq!(model("acme-1-ultrafast")["cost"][0]["input"].as_f64(), Some(12.0));
    assert_eq!(model("acme-1-pro")["body"], json!({"reasoning": {"mode": "pro"}}));
    // The Messages API calls its fast tier a speed, and Converse only names Bedrock's own tiers.
    assert_eq!(model("claude-fast")["settings"]["speed"], "fast");
    assert_eq!(model("nova-fast")["settings"]["serviceTier"], "priority");
    assert_eq!(model("nova-ultrafast")["body"], json!({"additionalModelRequestFields": {"service_tier": "ultrafast"}}));
    let kimi = model("kimi-priority");
    assert_eq!(kimi["experimental"], speed("kimi", "priority", true));
    assert_eq!(kimi["body"], json!({"service_tier": "priority"}));

    // Without speeds only the modes are models, as before, and nothing is marked.
    let plain = &snapshots[0];
    assert_eq!(
        plain.models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["acme-1", "acme-1-fast", "acme-1-pro", "acme-2", "acme-2-flex", "claude", "nova", "kimi", "kimi-priority"]
    );
    assert!(plain.models.iter().all(|m| m.experimental.is_none()));
    let old = serde_json::to_value(plain.models.iter().find(|m| m.id == "acme-1-fast").unwrap()).unwrap();
    assert_eq!(old["body"], json!({"service_tier": "priority"}));
    assert_eq!(old["headers"], json!({"x-old": "1"}));
    // The second list is kept beside the first; a read sees one of them.
    assert_eq!(plain.speeds.as_ref().map(|s| s.len()), Some(14));
    assert!(view(&snapshots, true, false)[0].speeds.is_none());
    // A view shares the catalog's lists rather than copying them.
    assert!(Arc::ptr_eq(&view(&snapshots, false, false)[0].models, &plain.models));
    assert!(Arc::ptr_eq(&view(&snapshots, true, false)[0].models, plain.speeds.as_ref().unwrap()));
}

/// `compileModelsSnapshot(text)`: the compiled snapshot a release build bundles.
fn compile(catalog: &str) -> CompiledSnapshot {
    let (snapshots, date_costs) = decode_snapshot_for_compile(catalog).unwrap();
    CompiledSnapshot { base: gzip_snapshots(&snapshots).unwrap(), date_costs }
}

/// "decodeCompiledSnapshot applies date-scoped multipliers for the requested UTC day" (2.4.6; 2.5.1 reads it in both
/// views and marks the introductory price as a promotion)
#[test]
fn decode_compiled_snapshot_applies_date_scoped_multipliers_for_the_requested_utc_day() {
    let mut model = tiered("acme-1", json!({"temperature": true, "service_tier": ["priority", "ultrafast"]}));
    model["cost"] = json!({
        "text": {"input": {"price": 2}, "output": {"price": 10}},
        "multipliers": [
            {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"lt": "2027-03-01"}}, "factor": {"text": 3}},
            {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"gte": "2027-03-01", "lt": "2027-06-01"}}, "factor": {"text": 6}}
        ]
    });
    model["experimental"] = json!({"modes": {"ultrafast": {"body": {"service_tier": "ultrafast"}}}});
    let compiled = compile(&acme(json!({"acme-1": model})));
    let find = |data: &[Snapshot]| data[0].models.iter().find(|m| m.id == "acme-1-ultrafast").cloned().unwrap();
    let price = |data: &[Snapshot]| find(data).cost[0].input;
    let promotion = |data: &[Snapshot]| find(data).experimental.and_then(|e| e.promotion).map(|p| serde_json::to_value(p).unwrap());
    let at = |day: &str, speeds: bool, promotions: bool| view(&decode_compiled_snapshot(&compiled, day).unwrap(), speeds, promotions);
    for speeds in [false, true] {
        let promo = at("2027-02-28", speeds, false);
        let standard = at("2027-03-01", speeds, false);
        let fallback = at("2027-06-01", speeds, false);
        assert_eq!(price(&promo), 6.0);
        assert_eq!(price(&standard), 12.0);
        assert_eq!(price(&fallback), 2.0);
        // The introductory price is a promotion until the regular one is back.
        assert_eq!(promotion(&at("2027-02-28", speeds, true)), Some(json!({"factor": 0.5, "until": "2027-03-01"})));
        // Without the model_promotions flag no model says it's on offer.
        assert_eq!(promotion(&promo), None);
        assert_eq!(promotion(&standard), None);
    }
    // With speeds the tier keeps its promotion and its speed.
    let offered = find(&at("2027-02-28", true, true));
    assert_eq!(offered.experimental.unwrap().speed.unwrap().id, "ultrafast");
    let plain = find(&at("2027-02-28", true, false));
    assert_eq!(plain.experimental.unwrap().speed.unwrap().id, "ultrafast");
}

/// The service reads one cached catalog in every view: a refresh caches both lists, and a cold read of the row gives
/// each view its own models (`get(speeds, promotions)`).
#[tokio::test]
async fn one_cached_catalog_serves_every_view() {
    let mut model = tiered("acme-1", json!({"service_tier": ["priority"]}));
    model["cost"] = json!({
        "text": {"input": {"price": 2}, "output": {"price": 10}},
        "multipliers": [{"when": {"date": {"lt": "2999-01-01"}}, "factor": 0.5}]
    });
    let catalog: Value = serde_json::from_str(&acme(json!({"acme-1": model}))).unwrap();
    let cache = Arc::new(MemoryCache::default());
    let service = ModelsDev::new(options(false, true), cache.clone(), MockHttp::new(&catalog, 200));
    assert!(service.refresh(true).await);
    let row = cache.get(DEFAULT_CACHE_KEY).await.unwrap();
    let stored = gunzip_snapshots(row["base"].as_str().unwrap()).unwrap();
    assert_eq!(stored[0].speeds.as_ref().map(|s| s.iter().map(|m| m.id.as_str()).collect::<Vec<_>>()), Some(vec!["acme-1", "acme-1-fast"]));
    // The base model's promotion is a dated case, applied when read.
    assert_eq!(row["dateCosts"][0]["modelID"], "acme-1");
    assert_eq!(row["dateCosts"][0]["cases"][0]["promotion"], json!({"factor": 0.5, "until": "2999-01-01"}));
    assert!(stored[0].models[0].experimental.is_none());

    let cold = ModelsDev::new(options(false, true), cache.clone(), MockHttp::new(&json!({}), 200));
    let ids = |data: &[Snapshot]| data[0].models.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
    let promoted = |data: &[Snapshot]| data[0].models[0].experimental.as_ref().and_then(|e| e.promotion.clone()).is_some();
    let plain = cold.get().await.unwrap();
    assert_eq!(ids(&plain), ["acme-1"]);
    assert!(!promoted(&plain));
    assert!(plain[0].speeds.is_none());
    let speeds = cold.get_view(true, false).await.unwrap();
    assert_eq!(ids(&speeds), ["acme-1", "acme-1-fast"]);
    assert!(!promoted(&speeds));
    let offered = cold.get_view(false, true).await.unwrap();
    assert_eq!(ids(&offered), ["acme-1"]);
    assert!(promoted(&offered));
    assert!(promoted(&cold.get_view(true, true).await.unwrap()));
    // Each view is made once for a catalog.
    assert!(Arc::ptr_eq(&plain, &cold.get().await.unwrap()));
}

/// The bundled catalog is 2.6.7's: its second list and its promotions are kept, and a read without the flags sees
/// neither (a model's declared default variant stays).
#[test]
fn the_bundled_catalog_carries_the_speeds_list_and_promotions() {
    let data = bundled();
    assert_eq!(data.len(), 332);
    assert_eq!(data.iter().filter(|s| s.speeds.is_some()).count(), 32);
    let openai = data.iter().find(|s| s.info.id == "openai").unwrap();
    let speeds = openai.speeds.as_ref().unwrap();
    assert!(speeds.iter().any(|m| m.experimental.as_ref().and_then(|e| e.speed.as_ref()).is_some()));
    let plain = view(&data, false, false);
    assert!(plain.iter().all(|s| s.speeds.is_none()
        && s.models.iter().all(|m| m.experimental.as_ref().is_none_or(|e| e.speed.is_none() && e.promotion.is_none()))));
    assert!(plain.iter().any(|s| s.models.iter().any(|m| m.experimental.as_ref().is_some_and(|e| e.default_variant.is_some()))));
    assert_eq!(plain.iter().map(|s| s.models.len()).sum::<usize>(), 11_507);
    // Decoded once and shared, with no spare capacity left in the lists: the catalog is tens of megabytes.
    assert!(Arc::ptr_eq(&data, &bundled()));
    assert!(data.iter().all(|s| s.models.capacity() == s.models.len()));
    // A view copies only a list it takes a dated promotion off.
    let on_offer = |s: &&Snapshot| s.models.iter().any(|m| m.experimental.as_ref().is_some_and(|e| e.promotion.is_some()));
    assert!(plain.iter().zip(data.iter()).all(|(v, s)| on_offer(&s) != Arc::ptr_eq(&v.models, &s.models)));
}

/// "only advertises a declared default when the API offers that variant, including on speeds" (2.6.4)
#[test]
fn only_advertises_a_declared_default_when_the_api_offers_that_variant_including_on_speeds() {
    let model = |id: &str, reasoning: Value| {
        let mut r = json!({"supported": true});
        for (k, v) in reasoning.as_object().unwrap() {
            r[k] = v.clone();
        }
        source_model(id, json!({"capabilities": {"tools": {"supported": true}, "reasoning": r, "service_tier": ["priority"]}}))
    };
    let effort = json!(["low", "medium", "high"]);
    let mut toggle = model("toggle", json!({"toggle": true, "default": {"type": "toggle", "value": false}}));
    toggle["api"] = json!({"chat-completions": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/deepseek"}}});
    let catalog = json!({"acme": {"id": "acme", "name": "Acme", "env": ["ACME_KEY"], "models": {
        "precise": model("precise", json!({"effort": effort, "default": {"type": "effort", "value": "high"}})),
        "toggle": toggle,
        "unavailable": model("unavailable", json!({"effort": effort, "default": {"type": "effort", "value": "max"}})),
        "unknown": model("unknown", json!({"effort": effort})),
    }}});
    let snapshots = decode_snapshot(&catalog.to_string()).unwrap();
    let listed = view(&snapshots, true, false);
    let default = |id: &str| {
        listed[0].models.iter().find(|m| m.id == id).unwrap().experimental.as_ref().and_then(|e| e.default_variant.clone())
    };
    assert_eq!(default("precise").as_deref(), Some("high"));
    assert_eq!(default("precise-fast").as_deref(), Some("high"));
    assert_eq!(default("toggle").as_deref(), Some("none"));
    assert_eq!(default("unavailable"), None);
    assert_eq!(default("unknown"), None);
}

/// "keeps embedding and transcription models at their entrypoints and skips ones this build can't load" (2.6.4)
#[test]
fn keeps_transcription_models_at_a_loadable_entrypoint() {
    let api = |protocol: &str, package: &str| json!({protocol: {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": package}}});
    let transcription = |id: &str, api: Value| source_model(id, json!({"type": "transcription", "api": api}));
    let both = json!({
        "chat-completions": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible"}},
        "transcriptions": {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": "@opencode/ai/providers/openai/transcriptions"}},
    });
    let catalog = json!({"acme": {"id": "acme", "name": "Acme", "env": ["ACME_KEY"], "models": {
        "chat": source_model("chat", json!({})),
        "embed": source_model("embed", json!({"type": "embedding", "api": api("embeddings", "@opencode/ai/providers/openai-compatible/embeddings")})),
        "transcribe": transcription("transcribe", api("transcriptions", "@opencode/ai/providers/openai-compatible/transcriptions")),
        "transcribe-chat": transcription("transcribe-chat", api("chat-completions", "@opencode/ai/providers/alibaba/chat")),
        "transcribe-both": transcription("transcribe-both", both),
        "transcribe-realtime": transcription("transcribe-realtime", api("realtime", "@opencode/ai/providers/openai/transcriptions")),
        "transcribe-unloadable": transcription("transcribe-unloadable", api("transcriptions", "@opencode/ai/providers/elevenlabs")),
        "transcribe-unknown": transcription("transcribe-unknown", json!({"transcriptions": {"base_url": "https://api.acme.test/v1", "sdk": {}}})),
    }}});
    let snapshots = decode_snapshot(&catalog.to_string()).unwrap();
    assert_eq!(
        snapshots[0].models.iter().map(|m| (m.id.as_str(), m.kind.as_deref(), m.package.as_deref())).collect::<Vec<_>>(),
        [
            ("chat", Some("chat"), None),
            ("embed", Some("embedding"), Some("@opencode/ai/providers/openai-compatible/embeddings")),
            ("transcribe", Some("transcription"), Some("@opencode/ai/providers/openai-compatible/transcriptions")),
            ("transcribe-chat", Some("transcription"), Some("@opencode/ai/providers/alibaba/chat")),
            ("transcribe-both", Some("transcription"), Some("@opencode/ai/providers/openai/transcriptions")),
        ]
    );
}

/// "serves the bundled catalog and repairs malformed JSON despite fresh metadata" (2.6.4): a catalog row that is no
/// catalog (the KV cache reads malformed JSON as null) is evicted with its metadata, the bundled catalog serves, and a
/// background refresh fetches the catalog again without revalidating.
#[tokio::test]
async fn serves_the_bundled_catalog_and_repairs_a_malformed_row_despite_fresh_metadata() {
    for malformed in [Value::Null, json!({"digest": "&"})] {
        let digest = body_digest(&fixture().to_string());
        let cache = Arc::new(MemoryCache::default());
        cache.set(DEFAULT_CACHE_KEY, malformed).await.unwrap();
        cache.set(META_KEY, json!({"updatedAt": now(), "digest": digest, "version": "unknown", "etag": "old"})).await.unwrap();
        let http = MockHttp::new(&fixture(), 200);
        *http.etag.lock() = Some("new".into());
        let service = Arc::new(ModelsDev::new(options(true, true), cache.clone(), http.clone()));
        service.refresh_on_first_use();
        let mut events = service.subscribe();
        assert!(service.get().await.unwrap().len() > 1);
        tokio::time::timeout(std::time::Duration::from_secs(10), events.recv()).await.unwrap().unwrap();
        assert_eq!(to_json(&service.get().await.unwrap()), fixture_snapshot());
        let calls = http.calls();
        assert!(!calls.is_empty());
        assert!(calls.iter().all(|c| c.if_none_match.is_none()), "{calls:?}");
        let row = cache.get(DEFAULT_CACHE_KEY).await.unwrap();
        assert_eq!(row["digest"], json!(digest));
        assert!(row["base"].is_string());
        let meta = cache.get(META_KEY).await.unwrap();
        assert_eq!(meta["digest"], json!(digest));
        assert_eq!(meta["etag"], "new");
    }
}
