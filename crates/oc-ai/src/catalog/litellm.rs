//! The catalog half of the LiteLLM provider plugin (`opencode.provider.litellm`,
//! `packages/core/src/plugin/provider/litellm.ts`, 2.5.1 #68347; on in every build since 2.6.4): what the proxy's model
//! routes answer, the models grouped from them, and the provider transform. The discovery itself (connection, key,
//! refresh) runs in `oc_core::litellm`; the browser sign-in is [`crate::credentials::flows::litellm`].
//!
//! The models come from `GET <root>/v1/model/info`, one entry per deployment; a model name can be several deployments
//! that LiteLLM balances between, so a request may reach any of them: the model gets the smallest limits and only the
//! capabilities all of them report. A key limited to inference routes can't read model info, and a gateway in front
//! of the proxy may answer every path with a plain model list, so `GET <root>/v1/models` stands in for both. Only chat
//! deployments are kept (`mode` `chat`, `responses` or none).

use serde_json::Value;

use super::registry::{CatalogPlugin, ProviderEditor};
use super::types::{Activation, Capabilities, Cost, CostCache, ModelInfo};
use super::variant::{self, Support};
use crate::json::Object;

/// The provider, its integration and the plugin.
pub const PROVIDER_ID: &str = "litellm";
pub const INTEGRATION_ID: &str = "litellm";
pub const PLUGIN_ID: &str = "opencode.provider.litellm";
/// The provider's name, and the integration's.
pub const NAME: &str = "LiteLLM";
/// The package every discovered model uses.
pub const PACKAGE: &str = "@opencode/ai/providers/openai-compatible";
/// LiteLLM's dashboard documents `LITELLM_API_KEY`; its own CLI and SDK read the `LITELLM_PROXY_*` names.
pub const KEY_ENV: [&str; 2] = ["LITELLM_API_KEY", "LITELLM_PROXY_API_KEY"];
pub const BASE_URL_ENV: [&str; 2] = ["LITELLM_BASE_URL", "LITELLM_PROXY_URL"];
/// LiteLLM omits `mode` for deployments it has no metadata for, which are usually custom chat models, and serves
/// chat completions for `responses` models through its Responses API bridge.
const CHAT_MODES: [&str; 2] = ["chat", "responses"];

/// `resolveRoot`: LiteLLM serves its OpenAI routes with and without `/v1`, so both spellings of the URL name the same
/// proxy. An http(s) URL's origin and path without trailing slashes and one `/v1`.
pub fn resolve_root(input: Option<&Value>) -> Option<String> {
    let url = url::Url::parse(input?.as_str()?.trim()).ok()?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    let joined = format!("{}{}", url.origin().ascii_serialization(), url.path());
    let trimmed = joined.trim_end_matches('/');
    Some(trimmed.strip_suffix("/v1").unwrap_or(trimmed).to_string())
}

/// [`resolve_root`] of a string.
pub fn resolve_root_str(input: Option<&str>) -> Option<String> {
    resolve_root(input.map(|s| Value::String(s.to_string())).as_ref())
}

/// The base URL the first of [`BASE_URL_ENV`] that is set and not empty names (`find(Boolean)`).
pub fn env_base_url(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    BASE_URL_ENV.iter().find_map(|name| env(name).filter(|v| !v.is_empty()))
}

/// `Form.StringField` of the proxy URL, asked by the sign-in and the key method when neither config nor the
/// environment names one.
pub fn base_url_field() -> Value {
    serde_json::json!({
        "type": "string",
        "key": "baseURL",
        "title": "LiteLLM proxy URL",
        "placeholder": "e.g. http://localhost:4000",
        "pattern": "^https?://\\S+$",
        "required": true,
    })
}

/// One deployment as `/v1/model/info` lists it (the fields the plugin reads).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Deployment {
    pub model_name: String,
    /// `litellm_params.model`: what the proxy calls.
    pub model: Option<String>,
    pub info: DeploymentInfo,
}

/// `model_info` of a deployment.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DeploymentInfo {
    pub mode: Option<String>,
    pub max_input_tokens: Option<f64>,
    pub max_output_tokens: Option<f64>,
    pub supports_function_calling: Option<bool>,
    pub supports_vision: Option<bool>,
    pub supports_pdf_input: Option<bool>,
    pub supports_reasoning: Option<bool>,
    pub input_cost_per_token: Option<f64>,
    pub output_cost_per_token: Option<f64>,
    pub cache_read_input_token_cost: Option<f64>,
    pub cache_creation_input_token_cost: Option<f64>,
}

/// `Schema.optional(Schema.NullOr(...))`: absent and `null` are `None`; a value of another type fails the entry.
fn optional<T>(object: &Object, key: &str, read: impl Fn(&Value) -> Option<T>) -> Result<Option<T>, ()> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => read(value).map(Some).ok_or(()),
    }
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64()
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(String::from)
}

fn non_empty(object: &Object, key: &str) -> Option<String> {
    object.get(key)?.as_str().filter(|s| !s.is_empty()).map(String::from)
}

/// Decodes a `/v1/model/info` entry; `None` when it doesn't match the schema (no `model_name`, a limit that isn't a
/// number, ...).
pub fn decode_deployment(raw: &Value) -> Option<Deployment> {
    let object = raw.as_object()?;
    let model_name = non_empty(object, "model_name")?;
    let model = match object.get("litellm_params") {
        None | Some(Value::Null) => None,
        Some(Value::Object(params)) => optional(params, "model", string).ok()?,
        Some(_) => return None,
    };
    let info = match object.get("model_info") {
        None | Some(Value::Null) => DeploymentInfo::default(),
        Some(Value::Object(info)) => DeploymentInfo {
            mode: optional(info, "mode", string).ok()?,
            max_input_tokens: optional(info, "max_input_tokens", number).ok()?,
            max_output_tokens: optional(info, "max_output_tokens", number).ok()?,
            supports_function_calling: optional(info, "supports_function_calling", Value::as_bool).ok()?,
            supports_vision: optional(info, "supports_vision", Value::as_bool).ok()?,
            supports_pdf_input: optional(info, "supports_pdf_input", Value::as_bool).ok()?,
            supports_reasoning: optional(info, "supports_reasoning", Value::as_bool).ok()?,
            input_cost_per_token: optional(info, "input_cost_per_token", number).ok()?,
            output_cost_per_token: optional(info, "output_cost_per_token", number).ok()?,
            cache_read_input_token_cost: optional(info, "cache_read_input_token_cost", number).ok()?,
            cache_creation_input_token_cost: optional(info, "cache_creation_input_token_cost", number).ok()?,
        },
        Some(_) => return None,
    };
    Some(Deployment { model_name, model, info })
}

/// Decodes a `/v1/models` entry as a deployment with only its mode and limits.
pub fn decode_listed(raw: &Value) -> Option<Deployment> {
    let object = raw.as_object()?;
    let id = non_empty(object, "id")?;
    Some(Deployment {
        model_name: id,
        model: None,
        info: DeploymentInfo {
            mode: optional(object, "mode", string).ok()?,
            max_input_tokens: optional(object, "max_input_tokens", number).ok()?,
            max_output_tokens: optional(object, "max_output_tokens", number).ok()?,
            ..Default::default()
        },
    })
}

/// The `{data: [...]}` list both routes answer with; `None` when the body isn't one.
pub fn list_data(body: &Value) -> Option<&Vec<Value>> {
    body.as_object()?.get("data")?.as_array()
}

/// A model the proxy serves, grouped from its deployments.
#[derive(Debug, Clone, PartialEq)]
pub struct Discovered {
    pub id: String,
    /// LiteLLM forwards Claude's `cache_control` breakpoints to Anthropic, Bedrock and Vertex.
    pub claude: bool,
    pub context: Option<i64>,
    pub output: Option<i64>,
    pub tools: bool,
    pub vision: bool,
    pub pdf: bool,
    pub reasoning: bool,
    pub cost: Option<Cost>,
}

/// `least`: the smallest positive value, rounded down.
fn least(values: impl Iterator<Item = Option<f64>>) -> Option<i64> {
    values.flatten().filter(|v| *v > 0.0).reduce(f64::min).map(|v| v.floor() as i64)
}

/// `Math.round`.
fn js_round(value: f64) -> f64 {
    let floor = value.floor();
    if value - floor >= 0.5 { floor + 1.0 } else { floor }
}

/// LiteLLM prices per token, OpenCode per million. Rounding drops the float noise of the conversion.
pub fn price(per_token: f64) -> f64 {
    js_round(per_token * 1e12) / 1e6
}

/// `group`: one model per name in the order the names first appear, without names that have a deployment of another
/// mode.
pub fn group(deployments: &[Deployment]) -> Vec<Discovered> {
    let mut names: Vec<&str> = vec![];
    for deployment in deployments {
        if !names.contains(&deployment.model_name.as_str()) {
            names.push(&deployment.model_name);
        }
    }
    names
        .into_iter()
        .filter_map(|id| {
            let items: Vec<&Deployment> = deployments.iter().filter(|d| d.model_name == id).collect();
            let infos: Vec<&DeploymentInfo> = items.iter().map(|d| &d.info).collect();
            if !infos.iter().all(|info| info.mode.as_deref().is_none_or(|mode| mode.is_empty() || CHAT_MODES.contains(&mode))) {
                return None;
            }
            let first = infos[0];
            let all = |supports: fn(&DeploymentInfo) -> Option<bool>| infos.iter().all(|info| supports(info) == Some(true));
            let cost = match (first.input_cost_per_token, first.output_cost_per_token) {
                (Some(input), Some(output)) => Some(Cost {
                    tier: None,
                    input: price(input),
                    output: price(output),
                    // Without a cache price, cached tokens are priced as input so a cost is never understated.
                    cache: CostCache {
                        read: price(first.cache_read_input_token_cost.unwrap_or(input)),
                        write: price(first.cache_creation_input_token_cost.unwrap_or(input)),
                    },
                }),
                _ => None,
            };
            Some(Discovered {
                id: id.to_string(),
                claude: items[0].model.as_deref().unwrap_or(id).to_lowercase().contains("claude"),
                context: least(infos.iter().map(|info| info.max_input_tokens)),
                output: least(infos.iter().map(|info| info.max_output_tokens)),
                tools: all(|info| info.supports_function_calling),
                vision: all(|info| info.supports_vision),
                pdf: all(|info| info.supports_pdf_input),
                reasoning: all(|info| info.supports_reasoning),
                cost,
            })
        })
        .collect()
}

/// What a discovery found at a proxy: the cache key it was loaded under, the provider's base URL (`<root>/v1`) and the
/// models.
#[derive(Debug, Clone, PartialEq)]
pub struct Discovery {
    pub key: String,
    pub base_url: String,
    pub models: Vec<Discovered>,
}

/// `ctx.provider.transform` of the plugin: a discovery with models makes the provider (enabled: it works without a
/// stored key, as a proxy without a master key does) and its models.
pub struct LiteLlmProviders {
    pub discovery: Option<std::sync::Arc<Discovery>>,
}

/// The provider transform.
pub fn apply(editor: &mut ProviderEditor, discovery: &Discovery) {
    if discovery.models.is_empty() {
        return;
    }
    editor.update(PROVIDER_ID, |provider| {
        provider.name = NAME.into();
        provider.integration_id = Some(INTEGRATION_ID.into());
        provider.package = PACKAGE.into();
        provider.activation = Activation::Enabled;
        let mut settings = provider.settings.clone().unwrap_or_default();
        settings.insert("baseURL".into(), Value::String(discovery.base_url.clone()));
        settings.insert("provider".into(), Value::String(PROVIDER_ID.into()));
        provider.settings = Some(settings);
    });
    for item in &discovery.models {
        editor.update_model(PROVIDER_ID, &item.id, |model| {
            model.model_id = item.id.clone();
            model.name = item.id.clone();
            // Tools and media stay off unless LiteLLM reports them, so a text-only model never receives an image.
            let mut input = vec!["text".to_string()];
            if item.vision {
                input.push("image".into());
            }
            if item.pdf {
                input.push("pdf".into());
            }
            model.capabilities = Capabilities { tools: item.tools, freeform: None, input, output: vec!["text".into()], temperature: None };
            if let Some(context) = item.context.filter(|c| *c != 0) {
                model.limit.context = context;
            }
            if let Some(output) = item.output.filter(|o| *o != 0) {
                model.limit.output = output;
            }
            if let Some(cost) = &item.cost {
                model.cost = vec![cost.clone()];
            }
            if item.claude {
                let mut compatibility = model.compatibility.clone().unwrap_or_default();
                if compatibility.cache_format.is_none() {
                    compatibility.cache_format = Some("anthropic".into());
                }
                model.compatibility = Some(compatibility);
            }
            if item.reasoning {
                let mut resolved: ModelInfo = model.clone();
                resolved.package = Some(PACKAGE.into());
                model.variants = variant::resolve(&resolved, &[Support::effort()]);
            }
        });
    }
}

impl CatalogPlugin for LiteLlmProviders {
    fn providers(&mut self, editor: &mut ProviderEditor) {
        if let Some(discovery) = &self.discovery {
            apply(editor, discovery);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_the_proxy_root() {
        let root = |s: &str| resolve_root_str(Some(s));
        assert_eq!(root("http://127.0.0.1:4000").as_deref(), Some("http://127.0.0.1:4000"));
        assert_eq!(root(" http://127.0.0.1:4000/v1/ ").as_deref(), Some("http://127.0.0.1:4000"));
        assert_eq!(root("https://proxy.example/litellm/v1").as_deref(), Some("https://proxy.example/litellm"));
        assert_eq!(root("https://proxy.example:443/x//").as_deref(), Some("https://proxy.example/x"));
        assert_eq!(root("http://h/v1/v1").as_deref(), Some("http://h/v1"));
        assert_eq!(root("http://h/a?b=1#c").as_deref(), Some("http://h/a"));
        assert_eq!(root("ftp://h"), None);
        assert_eq!(root("not a url"), None);
        assert_eq!(resolve_root(Some(&json!(4000))), None);
        assert_eq!(resolve_root(None), None);
    }

    #[test]
    fn prices_per_million_tokens() {
        assert_eq!(price(0.000003), 3.0);
        assert_eq!(price(3e-7), 0.3);
        assert_eq!(price(0.00000375), 3.75);
        assert_eq!(price(2e-8), 0.02);
    }

    #[test]
    fn decodes_deployments_like_the_schema() {
        assert!(decode_deployment(&json!({"litellm_params": {"model": "openai/nameless"}})).is_none());
        assert!(decode_deployment(&json!({"model_name": "bad-limit", "model_info": {"max_input_tokens": "lots"}})).is_none());
        assert!(decode_deployment(&json!({"model_name": ""})).is_none());
        let bare = decode_deployment(&json!({"model_name": "m", "litellm_params": null, "model_info": {"mode": null, "extra": 1}})).unwrap();
        assert_eq!(bare, Deployment { model_name: "m".into(), ..Default::default() });
        assert!(decode_listed(&json!({"id": "x", "mode": 3})).is_none());
        assert_eq!(decode_listed(&json!({"id": "x", "max_input_tokens": 5})).unwrap().info.max_input_tokens, Some(5.0));
    }

    #[test]
    fn groups_deployments_with_the_smallest_limits() {
        let deployments: Vec<Deployment> = [
            json!({"model_name": "a", "litellm_params": {"model": "openai/x"}, "model_info": {"max_input_tokens": 100, "max_output_tokens": 10, "supports_function_calling": true, "supports_vision": true}}),
            json!({"model_name": "emb", "model_info": {"mode": "embedding"}}),
            json!({"model_name": "a", "model_info": {"max_input_tokens": 50.7, "max_output_tokens": 0, "supports_function_calling": true}}),
            json!({"model_name": "Claude-ish", "litellm_params": {"model": null}, "model_info": {"mode": "responses"}}),
        ]
        .iter()
        .filter_map(decode_deployment)
        .collect();
        let grouped = group(&deployments);
        assert_eq!(grouped.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), ["a", "Claude-ish"]);
        assert_eq!((grouped[0].context, grouped[0].output), (Some(50), Some(10)));
        assert!(grouped[0].tools && !grouped[0].vision && !grouped[0].claude);
        assert!(grouped[1].claude);
        assert_eq!(grouped[1].cost, None);
    }
}
