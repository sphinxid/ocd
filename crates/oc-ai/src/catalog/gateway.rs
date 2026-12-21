//! The catalog half of gateway discovery (2.6.4, `packages/core/src/plugin/provider/discovery.ts` and `gateway.ts`,
//! #70197 #71756): what a gateway's model list answers in each `discovery.format`, the models read from it, and the
//! provider transform that publishes them. Every provider config gives `discovery: {format, path?}` lists its
//! gateway's models; the bifrost, kong, litellm and portkey providers discover in their own plugins. The loading
//! (credentials, cache, refresh) runs in `oc_core::gateway`.
//!
//! - `openai`: an OpenAI-style `{data: [{id}], has_more, last_id}` list, paged with `after`.
//! - `openrouter`: OpenRouter's list, paged with `page_token`, with limits, modalities, tool and reasoning support,
//!   supported efforts and prices.
//! - `litellm`: LiteLLM's `/v1/model/info`, or its plain `/models` list when the key can't read model info.

use serde_json::Value;

use super::registry::{CatalogPlugin, ProviderEditor};
use super::types::{Capabilities, Cost, CostCache, ModelInfo};
use super::variant::{self, Support};
use crate::json::Object;

/// The providers that discover their models in their own plugins.
pub const OWNED: [&str; 4] = ["bifrost", "kong", "litellm", "portkey"];
/// The package a gateway's models fall back to.
pub const OPENAI_COMPATIBLE: &str = "@opencode/ai/providers/openai-compatible";
/// LiteLLM omits `mode` for deployments it has no metadata for, and serves "responses" models through chat
/// completions.
pub const CHAT_MODES: [&str; 2] = ["chat", "responses"];
/// The most pages one list is followed for.
pub const MAX_PAGES: usize = 50;
/// models.dev's IDs for the provider names gateways put before a model ID, where they differ.
pub const CATALOG_ALIASES: [(&str, &str); 5] = [
    ("bedrock", "amazon-bedrock"),
    ("fireworks", "fireworks-ai"),
    ("gemini", "google"),
    ("opencode-zen", "opencode"),
    ("vertex", "google-vertex"),
];
/// When the catalog a model ID names doesn't know it, its maker's entry has the limits and capabilities.
pub const MAKERS: [&str; 6] = ["openai", "anthropic", "google", "xai", "mistral", "deepseek"];

/// `Config.Provider.DiscoveryFormat`: how to read the gateway's model list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    Openai,
    Openrouter,
    Litellm,
}

impl Format {
    pub fn parse(value: &str) -> Option<Format> {
        match value {
            "openai" => Some(Format::Openai),
            "openrouter" => Some(Format::Openrouter),
            "litellm" => Some(Format::Litellm),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Format::Openai => "openai",
            Format::Openrouter => "openrouter",
            Format::Litellm => "litellm",
        }
    }
}

/// `Config.Provider.Discovery`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Source {
    pub format: Format,
    /// The list's URL path on the base URL's host.
    pub path: Option<String>,
}

impl Source {
    /// The source as config spells it (`{format, path?}`), for change keys.
    pub fn to_json(&self) -> Value {
        let mut out = serde_json::json!({"format": self.format.as_str()});
        if let Some(path) = &self.path {
            out["path"] = Value::String(path.clone());
        }
        out
    }
}

/// A model a gateway lists, with what it reports about it. Anything unset is unknown, not false.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Listed {
    pub id: String,
    /// The model the gateway sends it to, when the gateway says.
    pub upstream: Option<String>,
    /// From a plain list that reports no capabilities, such as LiteLLM's `/v1/models` fallback.
    pub plain: bool,
    pub chat: Option<bool>,
    pub context: Option<i64>,
    pub input: Option<i64>,
    pub output: Option<i64>,
    /// `text`, then `image` and `pdf` when reported.
    pub modalities: Option<Vec<String>>,
    pub tools: Option<bool>,
    pub reasoning: Option<bool>,
    pub efforts: Option<Vec<String>>,
    pub cost: Option<Cost>,
}

impl Listed {
    pub fn new(id: impl Into<String>) -> Self {
        Listed { id: id.into(), ..Default::default() }
    }

    /// Whether the gateway reports this input modality.
    pub fn has_modality(&self, modality: &str) -> bool {
        self.modalities.as_ref().is_some_and(|m| m.iter().any(|x| x == modality))
    }
}

/// `gatewayURL`: a gateway's URL as entered, for comparing and building request URLs: http(s) only, without its query,
/// hash or trailing slashes, and without `suffix`, the path its clients add to it.
pub fn gateway_url(input: Option<&Value>, suffix: &str) -> Option<String> {
    gateway_url_str(input?.as_str()?, suffix)
}

/// [`gateway_url`] of a string.
pub fn gateway_url_str(input: &str, suffix: &str) -> Option<String> {
    let url = url::Url::parse(input.trim()).ok()?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    let joined = format!("{}{}", url.origin().ascii_serialization(), url.path());
    let trimmed = joined.trim_end_matches('/');
    Some(trimmed.strip_suffix(suffix).unwrap_or(trimmed).to_string())
}

/// `listURL`: `path` names the list on the base URL's host; without one, the format's usual place next to the base
/// URL. A path that would leave the host, such as `/\other.example`, which URL parsing reads as `//other.example`,
/// names no list: discovery sends the provider's credential, so it never goes anywhere chat doesn't.
pub fn list_url(source: &Source, base_url: &url::Url) -> Option<String> {
    let base = base_url.path().trim_end_matches('/');
    let path = match &source.path {
        Some(path) => path.clone(),
        None if source.format == Format::Litellm => format!("{}/v1/model/info", base.strip_suffix("/v1").unwrap_or(base)),
        None => format!("{base}/models"),
    };
    let origin = base_url.origin().ascii_serialization();
    let url = url::Url::parse(&origin).ok()?.join(&path).ok()?;
    (url.origin().ascii_serialization() == origin).then(|| url.to_string())
}

/// The plain list LiteLLM falls back to: `<base URL>/models`, the base URL without trailing slashes.
pub fn plain_list_url(base_url: &url::Url) -> String {
    format!("{}{}/models", base_url.origin().ascii_serialization(), base_url.path().trim_end_matches('/'))
}

/// `Schema.optional(Schema.NullOr(...))`: absent and `null` are `None`; a value of another type fails the entry.
fn optional<T>(object: &Object, key: &str, read: impl Fn(&Value) -> Option<T>) -> Result<Option<T>, ()> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => read(value).map(Some).ok_or(()),
    }
}

fn non_empty_id(raw: &Value) -> Option<String> {
    raw.as_object()?.get("id")?.as_str().filter(|s| !s.is_empty()).map(String::from)
}

fn strings(value: &Value) -> Option<Vec<String>> {
    value.as_array()?.iter().map(|v| v.as_str().map(String::from)).collect()
}

/// `positive`: a positive count, rounded down.
fn positive(value: Option<f64>) -> Option<i64> {
    value.filter(|v| *v > 0.0).map(|v| v.floor() as i64)
}

/// `Math.round`.
fn js_round(value: f64) -> f64 {
    let floor = value.floor();
    if value - floor >= 0.5 { floor + 1.0 } else { floor }
}

/// `perToken`: gateways price per token; OpenCode per million. Rounding drops the float noise of the conversion.
pub fn per_token(value: f64) -> f64 {
    js_round(value * 1e12) / 1e6
}

/// `perMillion`: a price string per token (`Number(value)`), when it is a finite non-negative number.
pub fn per_million(value: Option<&str>) -> Option<f64> {
    let value = value.filter(|v| !v.is_empty())?;
    let trimmed = value.trim();
    let parsed = if trimmed.is_empty() { 0.0 } else { trimmed.parse::<f64>().ok()? };
    (parsed.is_finite() && parsed >= 0.0).then(|| per_token(parsed))
}

/// `least`: the smallest positive value.
fn least(values: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    values.flatten().filter(|v| *v > 0.0).reduce(f64::min)
}

/// One page of a list: its models and the cursor of the next page.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Page {
    pub items: Vec<Listed>,
    pub next: Option<String>,
}

/// An OpenAI-style page (`{data, has_more?, last_id?}`); `None` when the body isn't one.
pub fn openai_page(body: &Value) -> Option<Page> {
    let object = body.as_object()?;
    let data = object.get("data")?.as_array()?;
    let has_more = optional(object, "has_more", Value::as_bool).ok()?;
    let last_id = optional(object, "last_id", |v| v.as_str().map(String::from)).ok()?;
    let items: Vec<Listed> = data.iter().filter_map(non_empty_id).map(Listed::new).collect();
    let next = if has_more == Some(true) { last_id.or_else(|| items.last().map(|i| i.id.clone())) } else { None };
    Some(Page { items, next })
}

/// An OpenRouter page (`{data, next_page_token?}`); `None` when the body isn't one.
pub fn openrouter_page(body: &Value) -> Option<Page> {
    let object = body.as_object()?;
    let data = object.get("data")?.as_array()?;
    let next = optional(object, "next_page_token", |v| v.as_str().map(String::from)).ok()?.filter(|t| !t.is_empty());
    Some(Page { items: data.iter().filter_map(openrouter_model).collect(), next })
}

/// Decodes an OpenRouter model; `None` when it doesn't match the schema.
pub fn openrouter_model(raw: &Value) -> Option<Listed> {
    let object = raw.as_object()?;
    let id = object.get("id")?.as_str().filter(|s| !s.is_empty())?.to_string();
    let count = |key: &str| optional(object, key, Value::as_f64);
    let context_length = count("context_length").ok()?;
    let max_input = count("max_input_tokens").ok()?;
    let max_output = count("max_output_tokens").ok()?;
    let top_completion = match object.get("top_provider") {
        None | Some(Value::Null) => None,
        Some(Value::Object(top)) => optional(top, "max_completion_tokens", Value::as_f64).ok()?,
        Some(_) => return None,
    };
    let (inputs, outputs) = match object.get("architecture") {
        None | Some(Value::Null) => (None, None),
        Some(Value::Object(architecture)) => (
            optional(architecture, "input_modalities", strings).ok()?,
            optional(architecture, "output_modalities", strings).ok()?,
        ),
        Some(_) => return None,
    };
    let parameters = optional(object, "supported_parameters", strings).ok()?;
    // A `reasoning` that doesn't decode is left out (`catchDecoding`), not the model.
    let efforts = object
        .get("reasoning")
        .and_then(Value::as_object)
        .and_then(|r| r.get("supported_efforts"))
        .and_then(|e| e.as_array())
        .and_then(|e| e.iter().map(|v| v.as_str().filter(|s| !s.is_empty()).map(String::from)).collect::<Option<Vec<_>>>());
    let (prompt, completion, cache_read, cache_write) = match object.get("pricing") {
        None | Some(Value::Null) => (None, None, None, None),
        Some(Value::Object(pricing)) => {
            let price = |key: &str| optional(pricing, key, |v| v.as_str().map(String::from));
            (price("prompt").ok()?, price("completion").ok()?, price("input_cache_read").ok()?, price("input_cache_write").ok()?)
        }
        Some(_) => return None,
    };
    let input = per_million(prompt.as_deref());
    let output = per_million(completion.as_deref());
    Some(Listed {
        id,
        chat: outputs.as_ref().map(|o| o.iter().any(|m| m == "text")),
        context: positive(context_length.or(max_input)),
        input: positive(max_input),
        output: positive(max_output.or(top_completion)),
        modalities: inputs.as_deref().map(modalities),
        efforts,
        tools: parameters.as_ref().map(|p| p.iter().any(|x| x == "tools")),
        reasoning: parameters.as_ref().map(|p| p.iter().any(|x| x == "reasoning" || x == "reasoning_effort")),
        // Without a cache price, cached tokens are priced as input so a cost is never understated.
        cost: match (input, output) {
            (Some(input), Some(output)) => Some(Cost {
                tier: None,
                input,
                output,
                cache: CostCache {
                    read: per_million(cache_read.as_deref()).unwrap_or(input),
                    write: per_million(cache_write.as_deref()).unwrap_or(input),
                },
            }),
            _ => None,
        },
        ..Default::default()
    })
}

fn modalities(inputs: &[String]) -> Vec<String> {
    let mut out = vec!["text".to_string()];
    if inputs.iter().any(|i| i == "image") {
        out.push("image".into());
    }
    if inputs.iter().any(|i| i == "file" || i == "pdf") {
        out.push("pdf".into());
    }
    out
}

/// The `{data: [...]}` list LiteLLM's routes answer with; `None` when the body isn't one.
pub fn litellm_list(body: &Value) -> Option<&Vec<Value>> {
    body.as_object()?.get("data")?.as_array()
}

/// A `/models` entry of LiteLLM's plain list: its ID, mode and limits.
pub fn litellm_listed(raw: &Value) -> Option<Listed> {
    let object = raw.as_object()?;
    let id = object.get("id")?.as_str().filter(|s| !s.is_empty())?.to_string();
    let mode = optional(object, "mode", |v| v.as_str().map(String::from)).ok()?;
    let max_input = optional(object, "max_input_tokens", Value::as_f64).ok()?;
    let max_output = optional(object, "max_output_tokens", Value::as_f64).ok()?;
    Some(Listed {
        id,
        plain: true,
        chat: mode.filter(|m| !m.is_empty()).map(|m| CHAT_MODES.contains(&m.as_str())),
        context: positive(max_input),
        output: positive(max_output),
        ..Default::default()
    })
}

/// `litellm`: one model per name, in the order the names first appear. One model name can be several deployments
/// LiteLLM balances between, so a request may reach any of them: the model gets the smallest limits and only the
/// capabilities all of them report.
pub fn litellm_group(deployments: &[super::litellm::Deployment]) -> Vec<Listed> {
    use super::litellm::DeploymentInfo;
    let mut names: Vec<&str> = vec![];
    for deployment in deployments {
        if !names.contains(&deployment.model_name.as_str()) {
            names.push(&deployment.model_name);
        }
    }
    names
        .into_iter()
        .map(|id| {
            let items: Vec<&super::litellm::Deployment> = deployments.iter().filter(|d| d.model_name == id).collect();
            let infos: Vec<&DeploymentInfo> = items.iter().map(|d| &d.info).collect();
            let first = infos[0];
            let all = |supports: fn(&DeploymentInfo) -> Option<bool>| {
                let reported: Vec<bool> = infos.iter().filter_map(|info| supports(info)).collect();
                if reported.is_empty() { None } else { Some(reported.len() == infos.len() && reported.iter().all(|r| *r)) }
            };
            let vision = all(|info| info.supports_vision);
            let pdf = all(|info| info.supports_pdf_input);
            let cost = match (first.input_cost_per_token, first.output_cost_per_token) {
                (Some(input), Some(output)) => Some(Cost {
                    tier: None,
                    input: per_token(input),
                    output: per_token(output),
                    cache: CostCache {
                        read: per_token(first.cache_read_input_token_cost.unwrap_or(input)),
                        write: per_token(first.cache_creation_input_token_cost.unwrap_or(input)),
                    },
                }),
                _ => None,
            };
            Listed {
                id: id.to_string(),
                upstream: items[0].model.clone(),
                plain: false,
                chat: Some(infos.iter().all(|info| info.mode.as_deref().is_none_or(|m| m.is_empty() || CHAT_MODES.contains(&m)))),
                context: positive(least(infos.iter().map(|info| info.max_input_tokens))),
                input: None,
                output: positive(least(infos.iter().map(|info| info.max_output_tokens))),
                modalities: if vision.is_none() && pdf.is_none() {
                    None
                } else {
                    let mut out = vec!["text".to_string()];
                    if vision == Some(true) {
                        out.push("image".into());
                    }
                    if pdf == Some(true) {
                        out.push("pdf".into());
                    }
                    Some(out)
                },
                tools: all(|info| info.supports_function_calling),
                reasoning: all(|info| info.supports_reasoning),
                efforts: None,
                cost,
            }
        })
        .collect()
}

/// `catalogModel`: a gateway's model ID's entry on models.dev, from the catalog a `<provider>/` prefix names, then the
/// model makers'. A Portkey-style `@<slug>/` prefix names no catalog. `own`, the gateway's own provider, is never
/// looked in.
pub fn catalog_model<'a>(editor: &'a ProviderEditor, id: &str, own: &str) -> Option<&'a ModelInfo> {
    let slash = id.find('/').filter(|s| *s > 0);
    let prefix = slash.filter(|_| !id.starts_with('@')).map(|s| &id[..s]);
    let bare = slash.map(|s| &id[s + 1..]).unwrap_or(id);
    let named = prefix.map(|p| CATALOG_ALIASES.iter().find(|(k, _)| *k == p).map(|(_, v)| *v).unwrap_or(p));
    let catalogs: Vec<&str> =
        named.into_iter().chain(MAKERS.into_iter().filter(|maker| Some(*maker) != named)).filter(|c| *c != own).collect();
    [id, bare]
        .into_iter()
        .flat_map(|candidate| catalogs.iter().map(move |catalog| (*catalog, candidate)))
        .find_map(|(catalog, candidate)| editor.get(catalog)?.models.get(candidate).filter(|m| m.enabled))
}

/// What discovery found for one provider: the cache key it loaded under and the models.
#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub key: String,
    pub models: Vec<Listed>,
}

/// `ctx.provider.transform` of `opencode.provider.discovery`: each provider's discovered models, matched to
/// models.dev.
pub struct GatewayModels {
    pub states: Vec<(String, std::sync::Arc<State>)>,
}

impl CatalogPlugin for GatewayModels {
    fn providers(&mut self, editor: &mut ProviderEditor) {
        for (provider_id, state) in &self.states {
            apply(editor, provider_id, state);
        }
    }
}

/// Publishes one provider's discovered models.
pub fn apply(editor: &mut ProviderEditor, provider_id: &str, state: &State) {
    let Some(record) = editor.get(provider_id) else { return };
    let provider_package = Some(record.provider.package.clone()).filter(|p| !p.is_empty());
    for item in &state.models {
        let known = catalog_model(editor, &item.id, provider_id).cloned();
        if item.chat == Some(false) || known.as_ref().and_then(|k| k.kind.as_deref()).is_some_and(|kind| kind != "chat") {
            continue;
        }
        editor.update_model(provider_id, &item.id, |model| {
            model.model_id = item.id.clone();
            model.name = known.as_ref().map(|k| k.name.clone()).unwrap_or_else(|| item.id.clone());
            let reported: Vec<String> =
                item.modalities.iter().flatten().filter(|input| input.as_str() != "text").cloned().collect();
            // models.dev knows the model's inputs, but an OpenAI-compatible gateway carries text and images, and PDFs
            // only when it says so.
            let package = model.package.clone().or_else(|| provider_package.clone()).unwrap_or_else(|| OPENAI_COMPATIBLE.into());
            let inputs: Vec<String> = match &known {
                Some(known) => known
                    .capabilities
                    .input
                    .iter()
                    .filter(|input| {
                        !package.ends_with("openai-compatible")
                            || *input == "text"
                            || *input == "image"
                            || (*input == "pdf" && reported.iter().any(|r| r == "pdf"))
                    })
                    .cloned()
                    .collect(),
                None => vec!["text".into()],
            };
            // Without anyone's word on a model, tools stay on so it can run an agent, and images stay off so a
            // text-only model never receives one. Config can say otherwise.
            model.capabilities = Capabilities {
                tools: item.tools.or(known.as_ref().map(|k| k.capabilities.tools)).unwrap_or(true),
                freeform: None,
                input: if item.modalities.is_some() {
                    std::iter::once("text".to_string()).chain(reported.iter().cloned()).collect()
                } else {
                    inputs
                },
                output: vec!["text".into()],
                temperature: known.as_ref().and_then(|k| k.capabilities.temperature),
            };
            if let Some(known) = &known {
                if known.family.is_some() {
                    model.family = known.family.clone();
                }
                model.limit = known.limit;
                model.time = known.time.clone();
                model.status = known.status;
            }
            if let Some(context) = item.context {
                model.limit.context = context;
            }
            if let Some(input) = item.input {
                model.limit.input = Some(input);
            }
            if let Some(output) = item.output {
                model.limit.output = output;
            }
            // Only the gateway's own prices: it may charge more or less than the model's maker.
            model.cost = item.cost.iter().cloned().collect();
            let mut spelled = model.clone();
            if spelled.package.is_none() {
                spelled.package = provider_package.clone();
            }
            let effort: Option<Vec<String>> = item.efforts.clone().or_else(|| {
                known.as_ref().filter(|k| !k.variants.is_empty()).map(|k| k.variants.iter().map(|v| v.id.clone()).collect())
            });
            let reasoning = item.reasoning.unwrap_or(effort.is_some());
            model.variants = if !reasoning {
                vec![]
            } else {
                match effort {
                    Some(values) => variant::resolve(
                        &spelled,
                        &[Support::Effort { values: Some(values.into_iter().filter(|v| v != "default").collect()) }],
                    ),
                    None => variant::resolve(&spelled, &[Support::effort()]),
                }
            };
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gateway_urls() {
        let url = |s: &str, suffix: &str| gateway_url_str(s, suffix);
        assert_eq!(url(" http://127.0.0.1:4000/v1/ ", "/v1").as_deref(), Some("http://127.0.0.1:4000"));
        assert_eq!(url("https://kong.example/openai/chat/completions", "/chat/completions").as_deref(), Some("https://kong.example/openai"));
        assert_eq!(url("https://h:443/x//?a=1#b", "/v1").as_deref(), Some("https://h/x"));
        assert_eq!(url("ftp://h", ""), None);
        assert_eq!(gateway_url(Some(&json!(4)), ""), None);
    }

    #[test]
    fn list_urls_stay_on_the_host() {
        let base = url::Url::parse("http://127.0.0.1:5000/v1/").unwrap();
        let source = |format: Format, path: Option<&str>| Source { format, path: path.map(String::from) };
        assert_eq!(list_url(&source(Format::Openai, None), &base).as_deref(), Some("http://127.0.0.1:5000/v1/models"));
        assert_eq!(list_url(&source(Format::Litellm, None), &base).as_deref(), Some("http://127.0.0.1:5000/v1/model/info"));
        assert_eq!(
            list_url(&source(Format::Openai, Some("/internal/catalog?team=platform")), &base).as_deref(),
            Some("http://127.0.0.1:5000/internal/catalog?team=platform")
        );
        for path in ["//other.test/v1/models", "/\\other.test/v1/models", "/\t/other.test/v1/models"] {
            assert_eq!(list_url(&source(Format::Openai, Some(path)), &base), None, "{path:?}");
        }
        assert_eq!(plain_list_url(&base), "http://127.0.0.1:5000/v1/models");
    }

    #[test]
    fn reads_openai_and_openrouter_pages() {
        let page = openai_page(&json!({"data": [{"id": "a"}, {"id": ""}, {"object": "model"}, {"id": "b"}], "has_more": true})).unwrap();
        assert_eq!(page.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(page.next.as_deref(), Some("b"));
        assert_eq!(openai_page(&json!({"data": [], "has_more": true, "last_id": "z"})).unwrap().next.as_deref(), Some("z"));
        assert_eq!(openai_page(&json!({"data": [{"id": "a"}], "has_more": false})).unwrap().next, None);
        assert!(openai_page(&json!({"data": 3})).is_none());
        assert!(openai_page(&json!({"data": [], "has_more": "yes"})).is_none());

        let model = openrouter_model(&json!({
            "id": "acme/vision-coder",
            "context_length": 200_000,
            "max_output_tokens": 32_000,
            "architecture": {"input_modalities": ["text", "image", "file"], "output_modalities": ["text"]},
            "supported_parameters": ["tools", "reasoning"],
            "reasoning": {"supported_efforts": null},
            "pricing": {"prompt": "0.000002", "completion": "0.000008", "input_cache_read": "0.0000005"},
        }))
        .unwrap();
        assert_eq!(model.modalities.as_deref(), Some(&["text".to_string(), "image".into(), "pdf".into()][..]));
        assert_eq!((model.context, model.output, model.tools, model.reasoning, model.chat), (Some(200_000), Some(32_000), Some(true), Some(true), Some(true)));
        assert_eq!(model.efforts, None);
        assert_eq!(serde_json::to_value(model.cost).unwrap(), json!({"input": 2, "output": 8, "cache": {"read": 0.5, "write": 2}}));
        let plain = openrouter_model(&json!({"id": "acme/plain", "supported_parameters": ["temperature"]})).unwrap();
        assert_eq!((plain.tools, plain.reasoning), (Some(false), Some(false)));
        assert_eq!(openrouter_model(&json!({"id": "x", "reasoning": {"supported_efforts": ["xhigh"]}})).unwrap().efforts, Some(vec!["xhigh".into()]));
        assert_eq!(openrouter_model(&json!({"id": "x", "architecture": {"output_modalities": ["image"]}})).unwrap().chat, Some(false));
        assert!(openrouter_model(&json!({"id": "x", "context_length": "big"})).is_none());
        assert_eq!(openrouter_page(&json!({"data": [], "next_page_token": ""})).unwrap().next, None);
    }

    #[test]
    fn groups_litellm_deployments() {
        use super::super::litellm::decode_deployment;
        let info = |name: &str, info: Value| json!({"model_name": name, "model_info": info});
        let deployments: Vec<_> = [
            info("coder", json!({"mode": "chat", "max_input_tokens": 200_000, "max_output_tokens": 64_000, "supports_function_calling": true, "supports_vision": true, "input_cost_per_token": 0.000003, "output_cost_per_token": 0.000015})),
            info("coder", json!({"mode": "chat", "max_input_tokens": 128_000, "supports_function_calling": true, "supports_vision": false})),
            info("openai/gpt-6-astra", json!({"mode": "chat", "supports_reasoning": true})),
            info("openai/gpt-6-astra", json!({"mode": "chat", "supports_reasoning": false})),
            info("embedder", json!({"mode": "embedding"})),
        ]
        .iter()
        .filter_map(decode_deployment)
        .collect();
        let grouped = litellm_group(&deployments);
        assert_eq!(grouped.iter().map(|g| (g.id.as_str(), g.chat)).collect::<Vec<_>>(), [("coder", Some(true)), ("openai/gpt-6-astra", Some(true)), ("embedder", Some(false))]);
        let coder = &grouped[0];
        assert_eq!((coder.context, coder.output, coder.tools), (Some(128_000), Some(64_000), Some(true)));
        assert_eq!(coder.modalities.as_deref(), Some(&["text".to_string()][..]));
        assert_eq!(serde_json::to_value(&coder.cost).unwrap(), json!({"input": 3, "output": 15, "cache": {"read": 3, "write": 3}}));
        assert_eq!((grouped[1].reasoning, grouped[1].modalities.as_ref()), (Some(false), None));
        assert_eq!(litellm_listed(&json!({"id": "x", "mode": "embedding", "max_input_tokens": 5})).unwrap().chat, Some(false));
    }
}
