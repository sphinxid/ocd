//! The catalog half of the LiteLLM provider plugin (`opencode.provider.litellm`,
//! `packages/core/src/plugin/provider/litellm.ts`, 2.5.1 #68347; on in every build since 2.6.4): the deployments the
//! proxy's `/v1/model/info` lists, and the provider transform. Since 2.6.4 (#71652) the list is read by gateway
//! discovery's `litellm` format ([`super::gateway`]); the discovery itself (connection, key, refresh) runs in
//! `oc_core::litellm`, the browser sign-in in [`crate::credentials::flows::litellm`].

use serde_json::Value;

use super::gateway::Listed;
use super::registry::{CatalogPlugin, ProviderEditor};
use super::types::{Activation, Capabilities, ModelInfo};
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

/// `gatewayURL(input, "/v1")`: LiteLLM serves its OpenAI routes with and without `/v1`, so both spellings of the URL
/// name the same proxy. An http(s) URL's origin and path without trailing slashes and one `/v1`.
pub fn resolve_root(input: Option<&Value>) -> Option<String> {
    super::gateway::gateway_url(input, "/v1")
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

/// What a discovery found at a proxy: the cache key it was loaded under, the provider's base URL (`<root>/v1`) and the
/// chat models.
#[derive(Debug, Clone, PartialEq)]
pub struct Discovery {
    pub key: String,
    pub base_url: String,
    pub models: Vec<Listed>,
}

/// `ctx.provider.transform` of the plugin: a discovery with models makes the provider (enabled: it works without a
/// stored key, as a proxy without a master key does) and its models. `configured` names the models config writes, and
/// the ones they point at.
pub struct LiteLlmProviders {
    pub discovery: Option<std::sync::Arc<Discovery>>,
    pub configured: std::collections::HashSet<String>,
}

/// The provider transform.
pub fn apply(editor: &mut ProviderEditor, discovery: &Discovery, configured: &std::collections::HashSet<String>) {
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
        let vision = item.has_modality("image");
        let pdf = item.has_modality("pdf");
        editor.update_model(PROVIDER_ID, &item.id, |model| {
            model.model_id = item.id.clone();
            model.name = item.id.clone();
            // Tools and media stay off unless LiteLLM reports them, so a text-only model never receives an image. A
            // model written in config keeps its own when LiteLLM can't report any, as it did before LiteLLM was built
            // in.
            if !item.plain || !configured.contains(&item.id) {
                let mut input = vec!["text".to_string()];
                if vision {
                    input.push("image".into());
                }
                if pdf {
                    input.push("pdf".into());
                }
                model.capabilities =
                    Capabilities { tools: item.tools.unwrap_or(false), freeform: None, input, output: vec!["text".into()], temperature: None };
            }
            if let Some(context) = item.context.filter(|c| *c != 0) {
                model.limit.context = context;
            }
            if let Some(output) = item.output.filter(|o| *o != 0) {
                model.limit.output = output;
            }
            if let Some(cost) = &item.cost {
                model.cost = vec![cost.clone()];
            }
            // LiteLLM forwards Claude's `cache_control` breakpoints to Anthropic, Bedrock and Vertex.
            if item.upstream.as_deref().unwrap_or(&item.id).to_lowercase().contains("claude") {
                let mut compatibility = model.compatibility.clone().unwrap_or_default();
                if compatibility.cache_format.is_none() {
                    compatibility.cache_format = Some("anthropic".into());
                }
                model.compatibility = Some(compatibility);
            }
            if item.reasoning == Some(true) {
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
            apply(editor, discovery, &self.configured);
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
    fn decodes_deployments_like_the_schema() {
        assert!(decode_deployment(&json!({"litellm_params": {"model": "openai/nameless"}})).is_none());
        assert!(decode_deployment(&json!({"model_name": "bad-limit", "model_info": {"max_input_tokens": "lots"}})).is_none());
        assert!(decode_deployment(&json!({"model_name": ""})).is_none());
        let bare = decode_deployment(&json!({"model_name": "m", "litellm_params": null, "model_info": {"mode": null, "extra": 1}})).unwrap();
        assert_eq!(bare, Deployment { model_name: "m".into(), ..Default::default() });
    }
}
