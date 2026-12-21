//! The catalog half of the Portkey provider plugin (`opencode.provider.portkey`,
//! `packages/core/src/plugin/provider/portkey.ts`, 2.6.4 #69096 #70161 #71237, behind the `portkey` flag): the models
//! a Portkey key's Model Catalog lists at `<gateway>/v1/models`, matched to the models.dev entries of the models they
//! route to, and the provider transform. Discovery itself (connection, key, refresh) and the request hook run in
//! `oc_core::portkey`.

use std::collections::HashMap;

use serde_json::Value;

use super::gateway::MAKERS;
use super::registry::{CatalogPlugin, ProviderEditor};
use super::types::{Activation, Capabilities, ModelInfo};
use super::variant::{self, Support};

pub const PROVIDER_ID: &str = "portkey";
pub const INTEGRATION_ID: &str = "portkey";
pub const PLUGIN_ID: &str = "opencode.provider.portkey";
/// The flag the plugin waits for (off in a release).
pub const FLAG: &str = "portkey";
/// The provider's name, and the integration's.
pub const NAME: &str = "Portkey";
pub const PACKAGE: &str = "@opencode/ai/providers/openai-compatible";
/// Portkey Cloud, used without a gateway of its own.
pub const CLOUD: &str = "https://api.portkey.ai";
/// The names Portkey's SDKs read.
pub const KEY_ENV: [&str; 1] = ["PORTKEY_API_KEY"];
pub const BASE_URL_ENV: &str = "PORTKEY_BASE_URL";
pub const KEY_HEADER: &str = "x-portkey-api-key";
pub const KEY_LABEL: &str = "Portkey API key";
/// The most pages of a Model Catalog that are followed.
pub const MAX_PAGES: usize = 50;
/// Portkey normalizes its gateway URL with or without `/v1`, so both spellings name the same gateway.
pub const VERSION_PATH: &str = "/v1";

/// `gatewayURL(input, "/v1")`.
pub fn gateway_root(input: Option<&Value>) -> Option<String> {
    super::gateway::gateway_url(input, VERSION_PATH)
}

/// `Form.StringField` of a self-hosted gateway's URL, asked by the key method when neither config nor the environment
/// names one. Optional: without it the key goes to Portkey Cloud.
pub fn base_url_field() -> Value {
    serde_json::json!({
        "type": "string",
        "key": "baseURL",
        "title": "Gateway URL, for a self-hosted Portkey gateway",
        "placeholder": format!("{CLOUD}/v1"),
        "pattern": "^https?://\\S+$",
    })
}

/// A Model Catalog lists every model its integrations enable, embeddings and media models included, and says nothing
/// about their type. models.dev's type decides for a model it knows; these names leave out the rest.
fn non_chat(name: &str) -> bool {
    let name = name.to_lowercase();
    ["embed", "rerank", "moderation", "whisper", "transcribe", "tts", "dall-e", "image-gen"].iter().any(|word| name.contains(word))
}

/// One model of the list.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub id: String,
    /// The provider's own model IDs this one may go by, most specific first, to find it on models.dev.
    pub names: Vec<String>,
}

/// One page of the list: its models, how many items it held, and the `total` the catalog reports.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Page {
    pub items: Vec<Listed>,
    pub count: usize,
    pub total: Option<f64>,
}

/// `Schema.optional(Schema.NullOr(Schema.String))`: `Ok(None)` when absent or null, `Err` for another type.
fn optional_string(object: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(()),
    }
}

/// `decodeListed` and `names`: a catalog ID is `@<integration slug>/<model>`; Portkey also reports the model's slug and
/// canonical slug.
pub fn listed(raw: &Value) -> Option<Listed> {
    let object = raw.as_object()?;
    let id = object.get("id")?.as_str().filter(|id| !id.is_empty())?.to_string();
    let slug = optional_string(object, "slug").ok()?;
    let canonical = optional_string(object, "canonical_slug").ok()?;
    let bare = match id.find('/') {
        Some(slash) if id.starts_with('@') => id[slash + 1..].to_string(),
        _ => id.clone(),
    };
    let mut names: Vec<String> = vec![];
    for name in [slug, canonical, Some(bare)].into_iter().flatten() {
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    Some(Listed { id, names })
}

/// `Page`: `{data: unknown[], total?: number | null}`; `None` when the body isn't one.
pub fn page(body: &Value) -> Option<Page> {
    let object = body.as_object()?;
    let data = object.get("data")?.as_array()?;
    let total = match object.get("total") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => n.as_f64(),
        Some(_) => return None,
    };
    Some(Page { items: data.iter().filter_map(listed).collect(), count: data.len(), total })
}

/// `reason`: Portkey answers `{ "message" }`; a gateway in front of it may answer OpenAI's `{ "error": { "message" } }`.
pub fn reason(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    let object = value.as_object()?;
    let message = match object.get("message") {
        None => None,
        Some(Value::String(m)) => Some(m.clone()),
        Some(_) => return None,
    };
    let error = match object.get("error") {
        None => None,
        Some(Value::String(e)) => Some(e.clone()),
        Some(Value::Object(e)) => match e.get("message") {
            None => None,
            Some(Value::String(m)) => Some(m.clone()),
            Some(_) => return None,
        },
        Some(_) => return None,
    };
    message.or(error)
}

/// `Portkey.Rejected`'s message.
pub fn rejected_message(status: u16, reason: Option<&str>) -> String {
    let reason = reason.filter(|r| !r.is_empty()).map(|r| format!(": {r}")).unwrap_or_default();
    format!("Portkey rejected the API key (HTTP {status}){reason}")
}

/// What discovery found: the cache key it loaded under, the provider's base URL (`<root>/v1`) and the models.
#[derive(Debug, Clone, PartialEq)]
pub struct Discovery {
    pub key: String,
    pub base_url: String,
    pub models: Vec<Listed>,
}

/// `catalog`: models.dev's models by the ID their provider calls them. A later entry wins, so the makers' come last.
fn catalog(editor: &ProviderEditor) -> HashMap<String, ModelInfo> {
    let rank = |id: &str| MAKERS.iter().position(|maker| *maker == id).unwrap_or(MAKERS.len());
    let mut records: Vec<_> = editor.list().filter(|record| record.provider.id != PROVIDER_ID).collect();
    // Stable, so providers of the same rank keep their order.
    records.sort_by_key(|record| std::cmp::Reverse(rank(&record.provider.id)));
    let mut out = HashMap::new();
    for record in records {
        for model in record.models.values() {
            out.insert(model.model_id.clone(), model.clone());
        }
    }
    out
}

/// `slug`: the `@<integration slug>` a catalog ID starts with (`item.id.slice(0, item.id.indexOf("/"))`).
fn slug(id: &str) -> Option<&str> {
    if !id.starts_with('@') {
        return None;
    }
    Some(match id.find('/') {
        Some(slash) => &id[..slash],
        // `slice(0, -1)`.
        None => &id[..id.char_indices().last().map(|(i, _)| i).unwrap_or(0)],
    })
}

/// The provider transform.
pub struct PortkeyProviders {
    pub discovery: Option<std::sync::Arc<Discovery>>,
}

/// Publishes the discovered models.
pub fn apply(editor: &mut ProviderEditor, state: &Discovery) {
    if state.models.is_empty() {
        return;
    }
    let known = catalog(editor);
    editor.update(PROVIDER_ID, |provider| {
        provider.name = NAME.into();
        provider.integration_id = Some(INTEGRATION_ID.into());
        provider.package = PACKAGE.into();
        // Discovery succeeded, so the provider works without a stored key too, as with a key in its headers.
        provider.activation = Activation::Enabled;
        let mut settings = provider.settings.clone().unwrap_or_default();
        settings.insert("baseURL".into(), Value::String(state.base_url.clone()));
        settings.insert("provider".into(), Value::String(PROVIDER_ID.into()));
        provider.settings = Some(settings);
    });
    for item in &state.models {
        let found = item.names.iter().find_map(|name| known.get(name)).cloned();
        let skip = match &found {
            Some(model) => model.kind.as_deref().is_some_and(|kind| kind != "chat"),
            None => item.names.iter().any(|name| non_chat(name)),
        };
        if skip {
            continue;
        }
        let claude = item.names.iter().any(|name| name.to_lowercase().contains("claude"));
        editor.update_model(PROVIDER_ID, &item.id, |model| {
            model.model_id = item.id.clone();
            model.name = item.id.clone();
            // Without models.dev's word on a model, tools stay on so it can run an agent, and images stay off so a
            // text-only model never receives one. Config can say otherwise.
            model.capabilities = Capabilities { tools: true, freeform: None, input: vec!["text".into()], output: vec!["text".into()], temperature: None };
            // Portkey's own `/v1/models` says nothing of limits, capabilities or prices, so the model it routes to on
            // models.dev does.
            if let Some(found) = &found {
                model.name = match slug(&item.id) {
                    Some(slug) => format!("{} ({slug})", found.name),
                    None => found.name.clone(),
                };
                if found.family.is_some() {
                    model.family = found.family.clone();
                }
                model.capabilities = Capabilities {
                    tools: found.capabilities.tools,
                    freeform: None,
                    input: found.capabilities.input.clone(),
                    output: found.capabilities.output.clone(),
                    temperature: found.capabilities.temperature,
                };
                model.limit = found.limit;
                model.cost = found.cost.clone();
                model.time = found.time.clone();
                model.status = found.status;
            }
            // Portkey passes Claude's `cache_control` breakpoints on to Anthropic, Bedrock and Vertex.
            if claude {
                let mut compatibility = model.compatibility.clone().unwrap_or_default();
                if compatibility.cache_format.is_none() {
                    compatibility.cache_format = Some("anthropic".into());
                }
                model.compatibility = Some(compatibility);
            }
            // Portkey's gateway maps OpenAI's `reasoning_effort` for OpenAI-style models; Claude takes its own
            // `thinking` parameter instead, which config can set.
            if found.as_ref().is_some_and(|f| !f.variants.is_empty()) && !claude {
                let mut resolved = model.clone();
                resolved.package = Some(PACKAGE.into());
                model.variants = variant::resolve(&resolved, &[Support::effort()]);
            }
        });
    }
}

impl CatalogPlugin for PortkeyProviders {
    fn providers(&mut self, editor: &mut ProviderEditor) {
        if let Some(state) = &self.discovery {
            apply(editor, state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_the_gateway_and_its_catalog() {
        let root = |s: &str| gateway_root(Some(&json!(s)));
        assert_eq!(root("https://api.portkey.ai/v1/").as_deref(), Some("https://api.portkey.ai"));
        assert_eq!(root("http://127.0.0.1:8787").as_deref(), Some("http://127.0.0.1:8787"));
        assert_eq!(root("ftp://portkey.example"), None);
        let body = json!({"object": "list", "total": 5, "data": [
            {"id": "@openai-prod/gpt-4o", "slug": "gpt-4o", "canonical_slug": "gpt-4o"},
            {"id": "@vllm-local/bge-embed"},
            {"id": "plain", "slug": null},
            {"id": "bad", "slug": 3},
            {"object": "model"},
        ]});
        let page = page(&body).unwrap();
        assert_eq!((page.count, page.total), (5, Some(5.0)));
        assert_eq!(
            page.items.iter().map(|i| (i.id.as_str(), i.names.clone())).collect::<Vec<_>>(),
            [
                ("@openai-prod/gpt-4o", vec!["gpt-4o".to_string()]),
                ("@vllm-local/bge-embed", vec!["bge-embed".to_string()]),
                ("plain", vec!["plain".to_string()]),
            ]
        );
        assert_eq!(super::page(&json!({"data": [], "total": "5"})), None);
        assert!(non_chat("text-embedding-3-small") && non_chat("DALL-E-3") && !non_chat("gpt-4o"));
        assert_eq!(slug("@openai-prod/gpt-4o"), Some("@openai-prod"));
        assert_eq!(slug("gpt-4o"), None);
    }

    #[test]
    fn reads_portkeys_refusals() {
        assert_eq!(reason(r#"{"status": "failure", "message": "Invalid API Key"}"#).as_deref(), Some("Invalid API Key"));
        assert_eq!(reason(r#"{"error": {"message": "nope"}}"#).as_deref(), Some("nope"));
        assert_eq!(reason(r#"{"error": "plain"}"#).as_deref(), Some("plain"));
        assert_eq!(reason("not json"), None);
        assert_eq!(rejected_message(401, Some("Invalid API Key")), "Portkey rejected the API key (HTTP 401): Invalid API Key");
        assert_eq!(rejected_message(403, None), "Portkey rejected the API key (HTTP 403)");
    }
}
