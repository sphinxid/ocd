//! The catalog half of the Kong AI Gateway provider plugin (`opencode.provider.kong`,
//! `packages/core/src/plugin/provider/kong.ts`, 2.6.4 #69097 #70099): the route's models, looked up in the catalogs
//! of the providers Kong's AI Proxy plugins route to, and the provider transform. Discovery itself (connection, key,
//! refresh) and the request and response hooks run in `oc_core::kong`.

use indexmap::IndexMap;
use serde_json::Value;

use super::registry::{CatalogPlugin, ProviderEditor};
use super::types::{Activation, Capabilities, ModelInfo};
use super::variant::{self, Support};

pub const PROVIDER_ID: &str = "kong";
pub const INTEGRATION_ID: &str = "kong";
pub const PLUGIN_ID: &str = "opencode.provider.kong";
/// The provider's name, and the integration's.
pub const NAME: &str = "Kong AI Gateway";
pub const PACKAGE: &str = "@opencode/ai/providers/openai-compatible";
pub const KEY_ENV: [&str; 1] = ["KONG_API_KEY"];
pub const BASE_URL_ENV: &str = "KONG_BASE_URL";
pub const KEY_LABEL: &str = "Kong API key";
/// Kong's key-auth plugin reads the key from an `apikey` header unless the route's `key_names` name another, which
/// goes in the provider's `headers` instead.
pub const KEY_HEADER: &str = "apikey";
/// Kong routes match by path prefix and the package appends `/chat/completions`, so the route's URL is used as
/// entered.
pub const CHAT_PATH: &str = "/chat/completions";
/// The catalogs of the providers Kong's AI Proxy plugins route to, in the order a bare model ID is looked up.
pub const CATALOGS: [&str; 12] =
    ["openai", "anthropic", "google", "mistral", "deepseek", "xai", "cohere", "cerebras", "alibaba", "amazon-bedrock", "azure", "huggingface"];
/// What AI Proxy answers for a body over its `max_request_body_size`, which a coding agent's first prompt exceeds on
/// Kong versions that default it to 8 KB.
pub const UNREAD_BODY: &str = "request body doesn't contain valid prompts";

/// `gatewayURL(input, "/chat/completions")`.
pub fn route_url(input: Option<&Value>) -> Option<String> {
    super::gateway::gateway_url(input, CHAT_PATH)
}

/// `Form.StringField` of the route's URL, asked by the key method when neither config nor the environment names one.
pub fn base_url_field() -> Value {
    serde_json::json!({
        "type": "string",
        "key": "baseURL",
        "title": "Kong route URL",
        "description": "The route's URL without /chat/completions",
        "placeholder": "e.g. https://kong.example.com/openai",
        "format": "uri",
        "required": true,
    })
}

/// `GET <route>/models`: Kong itself lists no models. A gateway that routes it to an OpenAI-style list, as Kong's own
/// guides set up for clients that need one, answers with the IDs of its `data` items, without duplicates.
pub fn listed(body: &Value) -> Option<Vec<String>> {
    let data = body.as_object()?.get("data")?.as_array()?;
    let mut out: Vec<String> = vec![];
    for item in data {
        if let Some(id) = item.as_object().and_then(|o| o.get("id")).and_then(Value::as_str).filter(|id| !id.is_empty())
            && !out.iter().any(|known| known == id)
        {
            out.push(id.to_string());
        }
    }
    Some(out)
}

/// Kong's own refusals (key-auth, ACL, OpenID Connect) carry a top-level message; AI Proxy's and upstreams' use
/// OpenAI's. `(message, error.message)`.
pub fn refusal(text: &str) -> Option<(Option<String>, Option<String>)> {
    let body: Value = serde_json::from_str(text).ok()?;
    let object = body.as_object()?;
    let message = match object.get("message") {
        None => None,
        Some(Value::String(m)) => Some(m.clone()),
        Some(_) => return None,
    };
    let error = match object.get("error") {
        None => None,
        Some(Value::Object(e)) => Some(e.get("message")?.as_str()?.to_string()),
        Some(_) => return None,
    };
    Some((message, error))
}

/// `Kong.Rejected`'s message.
pub fn rejected_message(status: u16, reason: Option<&str>) -> String {
    let reason = reason.map(|r| format!(": {r}")).unwrap_or_default();
    format!("Kong rejected the API key (HTTP {status}){reason}")
}

/// The `http.response` hook: what a 400, 401 or 403 from Kong says instead, if anything.
pub fn response_message(status: u16, text: &str) -> Option<String> {
    if status != 400 && status != 401 && status != 403 {
        return None;
    }
    let (message, error) = refusal(text).unwrap_or((None, None));
    if status == 400 {
        return (error.as_deref() == Some(UNREAD_BODY)).then(|| {
            format!(
                "Kong AI Gateway couldn't read the request ({UNREAD_BODY}). This usually means it was larger than the AI Proxy plugin's max_request_body_size, which older Kong versions set to 8 KB: raise it on the route."
            )
        });
    }
    let message = message.filter(|m| !m.is_empty())?;
    // Kong knows who is calling but won't let them use this model, such as an ACL on their groups; a new key or
    // sign-in wouldn't help.
    Some(if status == 403 {
        format!("Kong AI Gateway denied access to this model: {message}.")
    } else {
        format!("Kong AI Gateway refused the request: {message}. Check the key in /connect, or the header or token set in the provider's headers.")
    })
}

/// What discovery found.
#[derive(Debug, Clone, PartialEq)]
pub struct Discovery {
    pub key: String,
    pub base_url: String,
    pub discovered: Vec<String>,
}

/// `lookup`: a model ID Kong routes is usually the upstream's own, sometimes prefixed with its provider
/// (`openai/gpt-5.2`).
pub fn lookup<'a>(editor: &'a ProviderEditor, id: &str) -> Option<&'a ModelInfo> {
    let slash = id.find('/').filter(|i| *i > 0);
    let prefix = slash.map(|i| &id[..i]);
    let bare = slash.map(|i| &id[i + 1..]).unwrap_or(id);
    let order: Vec<&str> = match prefix.filter(|p| CATALOGS.contains(p)) {
        Some(prefix) => std::iter::once(prefix).chain(CATALOGS.iter().copied().filter(|c| *c != prefix)).collect(),
        None => CATALOGS.to_vec(),
    };
    [id, bare]
        .iter()
        .flat_map(|candidate| order.iter().map(move |catalog| (*catalog, *candidate)))
        .filter_map(|(catalog, candidate)| editor.get(catalog)?.models.get(candidate))
        .find(|model| model.enabled)
}

/// The provider transform.
pub struct KongProviders {
    pub discovery: Option<std::sync::Arc<Discovery>>,
    /// Config's models, with the model each one names.
    pub configured: IndexMap<String, String>,
    /// The route's URL from config or the environment, standing in until the first discovery ends.
    pub preset: Option<String>,
}

impl CatalogPlugin for KongProviders {
    fn providers(&mut self, editor: &mut ProviderEditor) {
        let state = self.discovery.as_deref();
        // Configured models need Kong's package before the first discovery ends, which takes a while for a route that
        // can't be reached, so the URL from config or the environment stands in until then.
        let Some(base_url) = state.map(|s| s.base_url.clone()).or_else(|| self.preset.clone()) else { return };
        let mut ids: IndexMap<String, String> = IndexMap::new();
        for id in state.map(|s| s.discovered.as_slice()).unwrap_or_default() {
            ids.insert(id.clone(), id.clone());
        }
        for (id, target) in &self.configured {
            ids.insert(id.clone(), target.clone());
        }
        if ids.is_empty() {
            return;
        }
        editor.update(PROVIDER_ID, |provider| {
            provider.name = NAME.into();
            provider.integration_id = Some(INTEGRATION_ID.into());
            provider.package = PACKAGE.into();
            // The gateway answered with its models, so it works without a stored key too, as a route without
            // key-auth does.
            if state.is_some_and(|s| !s.discovered.is_empty()) {
                provider.activation = Activation::Enabled;
            }
            let mut settings = provider.settings.clone().unwrap_or_default();
            settings.insert("baseURL".into(), Value::String(base_url.clone()));
            settings.insert("provider".into(), Value::String(PROVIDER_ID.into()));
            provider.settings = Some(settings);
        });
        for (id, target) in ids {
            let known = lookup(editor, &target).cloned();
            editor.update_model(PROVIDER_ID, &id, |model| {
                model.model_id = target.clone();
                model.name = known.as_ref().map(|k| k.name.clone()).unwrap_or_else(|| id.clone());
                let Some(known) = known else { return };
                model.kind = known.kind.clone();
                model.family = known.family.clone();
                model.time = known.time.clone();
                model.limit = known.limit.clone();
                // Kong speaks chat completions to every upstream, so only what that API carries is kept: no freeform
                // tools, and text and images in.
                model.capabilities = Capabilities {
                    tools: known.capabilities.tools,
                    freeform: None,
                    input: known.capabilities.input.iter().filter(|i| *i == "text" || *i == "image").cloned().collect(),
                    output: vec!["text".into()],
                    temperature: known.capabilities.temperature,
                };
                model.variants = if known.variants.is_empty() {
                    vec![]
                } else {
                    let mut resolved = model.clone();
                    resolved.package = Some(PACKAGE.into());
                    let values: Vec<String> = known.variants.iter().map(|v| v.id.clone()).collect();
                    variant::resolve(&resolved, &[Support::Effort { values: Some(values) }])
                };
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_the_route_and_its_list() {
        let url = |s: &str| route_url(Some(&json!(s)));
        assert_eq!(url("https://kong.example/openai/").as_deref(), Some("https://kong.example/openai"));
        assert_eq!(url("https://kong.example/openai/chat/completions").as_deref(), Some("https://kong.example/openai"));
        assert_eq!(url("ftp://kong.example"), None);
        assert_eq!(listed(&json!({"data": [{"id": "a"}, {"id": ""}, {"x": 1}, {"id": "a"}, {"id": "b"}]})), Some(vec!["a".to_string(), "b".into()]));
        assert_eq!(listed(&json!({"models": []})), None);
    }

    #[test]
    fn rewrites_refusals() {
        assert_eq!(response_message(500, "{}"), None);
        assert!(response_message(400, &json!({"error": {"message": UNREAD_BODY}}).to_string()).unwrap().contains("max_request_body_size"));
        assert_eq!(response_message(400, &json!({"error": {"message": "other"}}).to_string()), None);
        assert_eq!(
            response_message(403, &json!({"message": "You cannot consume this service"}).to_string()).as_deref(),
            Some("Kong AI Gateway denied access to this model: You cannot consume this service.")
        );
        assert!(response_message(401, &json!({"message": "No API key found in request"}).to_string()).unwrap().starts_with("Kong AI Gateway refused the request: No API key found in request."));
        assert_eq!(response_message(401, &json!({"error": {"message": "bad"}}).to_string()), None);
        assert_eq!(rejected_message(401, Some("Invalid authentication credentials")), "Kong rejected the API key (HTTP 401): Invalid authentication credentials");
    }
}
