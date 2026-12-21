//! The catalog half of the Bifrost provider plugin (`opencode.provider.bifrost`,
//! `packages/core/src/plugin/provider/bifrost.ts`, 2.6.4 #70178 #71229, behind the `bifrost` flag): the models a
//! virtual key may use, as a self-hosted Bifrost gateway lists them at `<gateway>/v1/models` with its own limits and
//! prices, matched to models.dev for their capabilities, and the provider transform. Discovery itself (connection,
//! key, refresh) and the request and response hooks run in `oc_core::bifrost`.

use serde_json::{Map, Value};

use super::gateway::{per_million, CATALOG_ALIASES, MAKERS};
use super::registry::{CatalogPlugin, ProviderEditor};
use super::types::{Activation, Capabilities, Cost, CostCache, ModelInfo};
use super::variant::{self, Support};

pub const PROVIDER_ID: &str = "bifrost";
pub const INTEGRATION_ID: &str = "bifrost";
pub const PLUGIN_ID: &str = "opencode.provider.bifrost";
/// The flag the plugin waits for (off in a release).
pub const FLAG: &str = "bifrost";
/// The provider's name, and the integration's.
pub const NAME: &str = "Bifrost";
pub const PACKAGE: &str = "@opencode/ai/providers/openai-compatible";
pub const KEY_ENV: [&str; 1] = ["BIFROST_API_KEY"];
pub const BASE_URL_ENV: &str = "BIFROST_BASE_URL";
pub const KEY_LABEL: &str = "Bifrost virtual key";
/// Bifrost reads a virtual key from `x-bf-vk` before any other header, and only from there when it lacks the `sk-bf-`
/// prefix. A bearer token stays free for an identity provider's token, which Bifrost Enterprise accepts.
pub const KEY_HEADER: &str = "x-bf-vk";
/// The most pages of a list that are followed.
pub const MAX_PAGES: usize = 20;

/// `resolveRoot`: Bifrost serves its OpenAI-compatible API under `/v1`, behind any `server.base_path`, so both
/// spellings of the URL name the same gateway.
pub fn resolve_root(input: Option<&Value>) -> Option<String> {
    super::gateway::gateway_url(input, "/v1")
}

/// `Form.StringField` of the gateway's URL: Bifrost is self-hosted, so the key method asks for it unless config or the
/// environment names one.
pub fn base_url_field() -> Value {
    serde_json::json!({
        "type": "string",
        "key": "baseURL",
        "title": "Bifrost gateway URL",
        "placeholder": "e.g. http://localhost:8080",
        "pattern": "^https?://\\S+$",
        "required": true,
    })
}

/// A provider lists its embeddings and media models too. models.dev's type decides for a model it knows; these names
/// leave out the rest.
fn non_chat(name: &str) -> bool {
    let name = name.to_lowercase();
    ["embed", "rerank", "moderation", "whisper", "transcri", "tts", "dall-e", "image", "audio", "realtime", "speech", "container"]
        .iter()
        .any(|word| name.contains(word))
}

/// One model of the list, with what Bifrost's own catalog says of it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Listed {
    pub id: String,
    pub context_length: Option<f64>,
    pub max_input_tokens: Option<f64>,
    pub max_output_tokens: Option<f64>,
    pub input_modalities: Option<Vec<String>>,
    pub output_modalities: Option<Vec<String>>,
    pub prompt: Option<String>,
    pub completion: Option<String>,
    pub input_cache_read: Option<String>,
    pub input_cache_write: Option<String>,
}

/// `Schema.optional(Schema.NullOr(...))`: absent and `null` are `None`; a value of another type fails the entry.
fn optional<T>(object: &Map<String, Value>, key: &str, read: impl Fn(&Value) -> Option<T>) -> Result<Option<T>, ()> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => read(value).map(Some).ok_or(()),
    }
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(String::from)
}

fn strings(value: &Value) -> Option<Vec<String>> {
    value.as_array()?.iter().map(string).collect()
}

/// `decodeListed`.
pub fn listed(raw: &Value) -> Option<Listed> {
    let object = raw.as_object()?;
    let id = object.get("id")?.as_str().filter(|id| !id.is_empty())?.to_string();
    let architecture = optional(object, "architecture", |v| v.as_object().cloned()).ok()?;
    let pricing = optional(object, "pricing", |v| v.as_object().cloned()).ok()?;
    let mut out = Listed {
        id,
        context_length: optional(object, "context_length", Value::as_f64).ok()?,
        max_input_tokens: optional(object, "max_input_tokens", Value::as_f64).ok()?,
        max_output_tokens: optional(object, "max_output_tokens", Value::as_f64).ok()?,
        ..Default::default()
    };
    if let Some(architecture) = &architecture {
        out.input_modalities = optional(architecture, "input_modalities", strings).ok()?;
        out.output_modalities = optional(architecture, "output_modalities", strings).ok()?;
    }
    if let Some(pricing) = &pricing {
        out.prompt = optional(pricing, "prompt", string).ok()?;
        out.completion = optional(pricing, "completion", string).ok()?;
        out.input_cache_read = optional(pricing, "input_cache_read", string).ok()?;
        out.input_cache_write = optional(pricing, "input_cache_write", string).ok()?;
    }
    Some(out)
}

/// One page of the list: its models and the token of the next page.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Page {
    pub items: Vec<Listed>,
    pub next: Option<String>,
}

/// `Page`: `{data: unknown[], next_page_token?: string | null}`; `None` when the body isn't one.
pub fn page(body: &Value) -> Option<Page> {
    let object = body.as_object()?;
    let data = object.get("data")?.as_array()?;
    let next = optional(object, "next_page_token", string).ok()?.filter(|token| !token.is_empty());
    Some(Page { items: data.iter().filter_map(listed).collect(), next })
}

/// `decodeRefusal`: Bifrost's refusals carry OpenAI's `error.message` and a `type` such as `virtual_key_required` or
/// `access_blocked`. `(type, error.message)`.
pub fn refusal(text: &str) -> Option<(Option<String>, Option<String>)> {
    let value: Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    let kind = optional(object, "type", string).ok()?;
    let message = match object.get("error") {
        None => None,
        Some(Value::Object(error)) => match error.get("message") {
            None => None,
            Some(Value::String(m)) => Some(m.clone()),
            Some(_) => return None,
        },
        Some(_) => return None,
    };
    // `type: null` isn't a string either.
    if object.get("type").is_some_and(Value::is_null) {
        return None;
    }
    Some((kind, message))
}

/// `Bifrost.Rejected`'s message.
pub fn rejected_message(status: u16, reason: Option<&str>) -> String {
    let reason = reason.filter(|r| !r.is_empty()).map(|r| format!(": {r}")).unwrap_or_default();
    format!("Bifrost rejected the virtual key (HTTP {status}){reason}")
}

/// The `http.response` hook: Bifrost's own wording points at its headers; this points at what to change in OpenCode.
/// The `{type, error: {message}}` body a 401 or 403 from Bifrost gets instead, if any.
pub fn response_body(status: u16, text: &str) -> Option<Value> {
    if status != 401 && status != 403 {
        return None;
    }
    let (kind, message) = refusal(text)?;
    let kind = kind.filter(|k| !k.is_empty())?;
    let reason = message.map(|m| m.strip_suffix('.').map(String::from).unwrap_or(m)).filter(|r| !r.is_empty())?;
    let message = if kind == "virtual_key_required" {
        "Bifrost requires a virtual key. Add one in /connect, set BIFROST_API_KEY, or set the provider's identity.".to_string()
    } else if status == 401 {
        format!("Bifrost refused the request: {reason}. Check the virtual key in /connect, or the header or token set in the provider's headers.")
    } else {
        // Bifrost knows the key but won't let it make this request, such as a model outside its allow-list; a new key
        // or sign-in from the same team wouldn't help.
        format!("Bifrost denied the request: {reason}.")
    };
    Some(serde_json::json!({"type": kind, "error": {"message": message}}))
}

/// `pricing`: Bifrost prices per token as decimal strings; OpenCode per million. Without a cache price, cached tokens
/// are priced as input so a cost is never understated.
pub fn pricing(item: &Listed) -> Option<Cost> {
    let input = per_million(item.prompt.as_deref())?;
    let output = per_million(item.completion.as_deref())?;
    Some(Cost {
        tier: None,
        input,
        output,
        cache: CostCache {
            read: per_million(item.input_cache_read.as_deref()).unwrap_or(input),
            write: per_million(item.input_cache_write.as_deref()).unwrap_or(input),
        },
    })
}

/// `positive`: a positive count, rounded down.
fn positive(value: Option<f64>) -> Option<i64> {
    value.filter(|v| *v > 0.0).map(|v| v.floor() as i64)
}

/// `lookup`: the model's entry in its provider's models.dev catalog, else in its maker's.
pub fn lookup<'a>(editor: &'a ProviderEditor, prefix: Option<&str>, bare: &str) -> Option<&'a ModelInfo> {
    let own = prefix.map(|p| CATALOG_ALIASES.iter().find(|(k, _)| *k == p).map(|(_, v)| *v).unwrap_or(p));
    own.into_iter()
        .chain(MAKERS.into_iter().filter(|maker| Some(*maker) != own))
        .filter_map(|catalog| editor.get(catalog)?.models.get(bare))
        .find(|model| model.enabled)
}

/// What discovery found: the cache key it loaded under, the provider's base URL (`<root>/v1`) and the models.
#[derive(Debug, Clone, PartialEq)]
pub struct Discovery {
    pub key: String,
    pub base_url: String,
    pub models: Vec<Listed>,
}

/// The provider transform.
pub struct BifrostProviders {
    pub discovery: Option<std::sync::Arc<Discovery>>,
    /// Whether config lists models by hand: they need Bifrost's package even when discovery fails.
    pub configured: bool,
    /// The gateway's root from config or the environment, standing in until the first discovery ends.
    pub preset: Option<String>,
}

impl CatalogPlugin for BifrostProviders {
    fn providers(&mut self, editor: &mut ProviderEditor) {
        let state = self.discovery.as_deref();
        let models: &[Listed] = state.map(|s| s.models.as_slice()).unwrap_or_default();
        // Models listed in config need Bifrost's package before the first discovery ends, or after it fails, so the
        // URL from config or the environment stands in until then.
        let base_url = state.map(|s| s.base_url.clone()).or_else(|| self.preset.as_ref().map(|root| format!("{root}/v1")));
        let Some(base_url) = base_url else { return };
        if models.is_empty() && !self.configured {
            return;
        }
        editor.update(PROVIDER_ID, |provider| {
            provider.name = NAME.into();
            provider.integration_id = Some(INTEGRATION_ID.into());
            provider.package = PACKAGE.into();
            // Discovery succeeded, so the provider works without a stored key too, as a gateway without enforced
            // auth does.
            if !models.is_empty() {
                provider.activation = Activation::Enabled;
            }
            let mut settings = provider.settings.clone().unwrap_or_default();
            settings.insert("baseURL".into(), Value::String(base_url.clone()));
            settings.insert("provider".into(), Value::String(PROVIDER_ID.into()));
            provider.settings = Some(settings);
        });
        for item in models {
            let slash = item.id.find('/').filter(|s| *s > 0);
            let prefix = slash.map(|s| &item.id[..s]);
            let bare = slash.map(|s| &item.id[s + 1..]).unwrap_or(&item.id);
            let known = lookup(editor, prefix, bare).cloned();
            let skip = match &known {
                Some(known) => known.kind.as_deref().is_some_and(|kind| kind != "chat"),
                None => non_chat(bare) || item.output_modalities.as_ref().is_some_and(|outputs| !outputs.iter().any(|o| o == "text")),
            };
            if skip {
                continue;
            }
            let claude = bare.to_lowercase().contains("claude");
            let cost = pricing(item);
            editor.update_model(PROVIDER_ID, &item.id, |model| {
                model.model_id = item.id.clone();
                model.name = match (&known, prefix) {
                    (Some(known), Some(prefix)) => format!("{} ({prefix})", known.name),
                    _ => item.id.clone(),
                };
                // Without models.dev's word on a model, tools stay on so it can run an agent, and only the inputs
                // Bifrost reports are sent. Config can say otherwise.
                let mut input = vec!["text".to_string()];
                if item.input_modalities.as_ref().is_some_and(|m| m.iter().any(|x| x == "image")) {
                    input.push("image".into());
                }
                model.capabilities = Capabilities { tools: true, freeform: None, input, output: vec!["text".into()], temperature: None };
                if let Some(known) = &known {
                    if known.family.is_some() {
                        model.family = known.family.clone();
                    }
                    model.capabilities = Capabilities {
                        tools: known.capabilities.tools,
                        freeform: None,
                        input: known.capabilities.input.clone(),
                        output: known.capabilities.output.clone(),
                        temperature: known.capabilities.temperature,
                    };
                    model.limit = known.limit;
                    model.cost = known.cost.clone();
                    model.time = known.time.clone();
                    model.status = known.status;
                }
                // Bifrost's own limits and prices are the ones it routes and bills budgets by.
                if let Some(context) = positive(item.context_length).or_else(|| positive(item.max_input_tokens)) {
                    model.limit.context = context;
                }
                if let Some(input) = positive(item.max_input_tokens) {
                    model.limit.input = Some(input);
                }
                if let Some(output) = positive(item.max_output_tokens) {
                    model.limit.output = output;
                }
                if let Some(cost) = &cost {
                    model.cost = vec![cost.clone()];
                }
                // Bifrost passes Claude's `cache_control` breakpoints on to Anthropic, Bedrock and Vertex, and turns a
                // reasoning effort into each provider's own parameter.
                if claude {
                    let mut compatibility = model.compatibility.clone().unwrap_or_default();
                    if compatibility.cache_format.is_none() {
                        compatibility.cache_format = Some("anthropic".into());
                    }
                    model.compatibility = Some(compatibility);
                }
                if known.as_ref().is_some_and(|k| !k.variants.is_empty()) {
                    let mut resolved = model.clone();
                    resolved.package = Some(PACKAGE.into());
                    model.variants = variant::resolve(&resolved, &[Support::effort()]);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_the_gateway_and_its_list() {
        let root = |s: &str| resolve_root(Some(&json!(s)));
        assert_eq!(root("http://127.0.0.1:8080/v1/").as_deref(), Some("http://127.0.0.1:8080"));
        assert_eq!(root(" https://bifrost.example/base ").as_deref(), Some("https://bifrost.example/base"));
        assert_eq!(root("ftp://bifrost.example"), None);
        let body = json!({"data": [
            {"id": "openai/gpt-4o", "context_length": 128000, "max_input_tokens": 111616, "max_output_tokens": 16384,
             "pricing": {"prompt": "0.0000025000", "completion": "0.0000100000", "input_cache_read": "0.0000012500"}},
            {"id": "vllm/qwen-coder", "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]}},
            {"id": "bad", "context_length": "big"},
            {"object": "model"},
        ], "next_page_token": "4"});
        let page = page(&body).unwrap();
        assert_eq!(page.next.as_deref(), Some("4"));
        assert_eq!(page.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["openai/gpt-4o", "vllm/qwen-coder"]);
        let cost = pricing(&page.items[0]).unwrap();
        assert_eq!((cost.input, cost.output, cost.cache.read, cost.cache.write), (2.5, 10.0, 1.25, 2.5));
        assert_eq!(pricing(&page.items[1]), None);
        assert_eq!(super::page(&json!({"data": [], "next_page_token": ""})).unwrap().next, None);
        assert!(non_chat("sora-2-audio") && non_chat("bge-embed") && !non_chat("gpt-4o"));
    }

    #[test]
    fn rewrites_bifrosts_refusals() {
        let refusal = |kind: &str, message: &str| json!({"type": kind, "is_bifrost_error": false, "error": {"message": message}}).to_string();
        assert_eq!(
            response_body(401, &refusal("virtual_key_required", "virtual key is required.")),
            Some(json!({"type": "virtual_key_required", "error": {"message": "Bifrost requires a virtual key. Add one in /connect, set BIFROST_API_KEY, or set the provider's identity."}}))
        );
        assert_eq!(
            response_body(403, &refusal("model_blocked", "Model 'o3' is not allowed")).unwrap()["error"]["message"],
            json!("Bifrost denied the request: Model 'o3' is not allowed.")
        );
        assert_eq!(response_body(402, &refusal("budget_exceeded", "Budget exceeded")), None);
        assert_eq!(response_body(401, &json!({"error": {"message": "Incorrect API key provided"}}).to_string()), None);
        assert_eq!(rejected_message(401, Some("access not found")), "Bifrost rejected the virtual key (HTTP 401): access not found");
    }
}
