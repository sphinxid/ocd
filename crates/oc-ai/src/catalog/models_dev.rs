//! models.dev catalog: fetch, cache, bundled snapshot and normalization
//! (`packages/core/src/models-dev.ts`, `packages/core/src/models-dev/v1.ts`,
//! `packages/core/src/plugin/models-dev.ts`). The catalog is models.dev's v2 API; v1 catalogs from
//! `OPENCODE_MODELS_PATH` or a custom mirror are converted first ([`super::models_dev_v1`]).

use super::config::{ConfigReasoning, ConfigReasoningBudget};
use super::models_dev_v1::{is_v1, to_v2};
use super::native::{native, NativeContext};
use super::types::{
    aisdk, headers_from_value, is_aisdk, package_name, supports_text, Activation, Capabilities, Cost, CostCache, CostTier,
    HeaderMap, Limit, ModelExperimental, ModelInfo, ModelPromotion, ModelSpeed, ModelStatus, ModelTime, ProviderInfo,
    Variant, CATALOG_PACKAGES,
};
use super::variant;
use crate::json::Object;
use crate::types::{Compatibility, FreeformFormat};
use async_trait::async_trait;
use indexmap::{IndexMap, IndexSet};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Default catalog source.
pub const DEFAULT_SOURCE: &str = "https://models.opencode.ai";
/// KV key for the default source. Versioned so an entry cached for another catalog query or format is never read: v1
/// was the v1 API, v2 had no realtime models, v3 no embedding or transcription models, v4 stored raw JSON bodies, v5 had
/// no speeds, v6 no promotions, v7 only stored subscription model IDs, v8 omitted declared effort defaults, v9 omitted
/// API-specific efforts.
pub const DEFAULT_CACHE_KEY: &str = "models-dev:v10:catalog";
/// Cache freshness and refresh interval.
pub const TTL: Duration = Duration::from_secs(5 * 60);
/// Fetch timeout (covers retries).
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// A raw snapshot of the catalog at [`CATALOG_PATH`] (2.6.4's `models-dev/snapshot.txt`, #70566), the input of the
/// normalization tests and parity scenarios. Upstream keeps such a text in its tree for development and tests too
/// (`models-dev/snapshot.txt`); the catalog ocd boots from is [`COMPILED`].
pub const SNAPSHOT: &str = include_str!("../../../../assets/models-dev/snapshot.txt");

/// The bundled catalog: the `ModelsDev.CompiledSnapshot` the 2.6.4 release binary embeds (#67369), as JSON. A release
/// build fetches models.dev, normalizes it and gzips the result, so boot skips normalization: `base` is the base64 of
/// the gzipped snapshots (each provider's models, and with #69456 its `speeds` list when it has one), and `dateCosts`
/// the dated prices and promotions, applied for the current UTC day.
pub const COMPILED: &str = include_str!("../../../../assets/models-dev/compiled.json");

/// One normalized provider (`ModelsDev.Snapshot`).
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub info: ProviderInfo,
    /// Shared, so the memoized catalog, its views and the bundled one hold one copy of each list.
    pub models: Arc<Vec<ModelInfo>>,
    /// The models when service tiers are offered as speeds of a model ("gpt-5.5-fast" marked as a speed of
    /// "gpt-5.5"), when that differs from `models` (2.5.1, #69456). Read through [`view`] with `speeds`.
    pub speeds: Option<Arc<Vec<ModelInfo>>>,
    pub environment: Vec<String>,
    /// On `openai` only: models and modes for each ChatGPT subscription sign-in (2.6.4, #70811: with their
    /// modalities); see [`OPENAI_SUBSCRIPTIONS`].
    pub subscriptions: Option<IndexMap<String, Vec<SubscriptionModel>>>,
}

/// One model (or mode, `<id>-<mode>`) of a ChatGPT subscription sign-in (`SubscriptionModel`, 2.6.4).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SubscriptionModel {
    pub id: String,
    /// The modalities the sign-in serves the model with, as broad kinds; unset when models.dev lists none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modalities: Option<Modalities>,
}

/// `Pick<Model.Capabilities, "input" | "output">`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Modalities {
    pub input: Vec<String>,
    pub output: Vec<String>,
}

impl Snapshot {
    /// The models models.dev lists for one OpenAI subscription sign-in (`openai-codex`, `openai-chatgpt`) in a
    /// catalog. `None` when the catalog has no list for it (a cache or bundled snapshot from before it was added, or
    /// a custom mirror) or the list is empty, so callers fall back to their own rules: an empty list is treated as
    /// missing, so a bad catalog edit can't hide every model (`OpenAISubscriptionModels.track`).
    pub fn subscription(data: &[Snapshot], list: &str) -> Option<Vec<SubscriptionModel>> {
        data.iter()
            .find(|s| s.info.id == "openai")
            .and_then(|s| s.subscriptions.as_ref())
            .and_then(|lists| lists.get(list))
            .filter(|ids| !ids.is_empty())
            .cloned()
    }
}

/// `cacheKey(source)`.
pub fn cache_key(source: &str) -> String {
    if source == DEFAULT_SOURCE {
        return DEFAULT_CACHE_KEY.to_string();
    }
    format!("models-dev:v10:catalog:{}", oc_util::hash::fast(source))
}

/// The keys earlier versions cached the catalog under: the unversioned v1 key and the v2 to v9 keys (removed at
/// startup, each with its `:meta` row). 2.6.4 freed `v7` and `v8`; 2.6.7 also frees `v9`, the key ocd used before.
pub fn legacy_cache_keys(key: &str) -> Vec<String> {
    ["", "v2:", "v3:", "v4:", "v5:", "v6:", "v7:", "v8:", "v9:"]
        .iter()
        .map(|version| key.replacen("models-dev:v10:", &format!("models-dev:{version}"), 1))
        .collect()
}

/// `bodyDigest(text)`: SHA-256 hex.
pub fn body_digest(text: &str) -> String {
    oc_util::hash::sha256(text)
}

// ---------------------------------------------------------------------------------------------
// Decoding: only the fields opencode reads are decoded. Unknown keys are ignored, and a model that
// doesn't match is skipped rather than failing the whole catalog.
// ---------------------------------------------------------------------------------------------

/// The model types opencode keeps (`TYPES`). Only chat models are offered for sessions; the others
/// are listed by type, realtime ones that answer in speech also as voice models.
pub const TYPES: &[&str] = &["chat", "decision", "image", "video", "realtime", "embedding", "transcription", "speech"];

/// Temporary stopgap until the official v2 models.dev API, which returns these by default: the ChatGPT subscription
/// sign-ins (Codex, Sign in with ChatGPT) serve a subset of OpenAI's models. models.dev lists each as a provider it
/// hides unless asked for. They never become providers here: their model IDs are attached to `openai`, for that
/// sign-in's plugin to read (`OPENAI_SUBSCRIPTIONS`).
pub const OPENAI_SUBSCRIPTIONS: &[&str] = &["openai-codex", "openai-chatgpt"];

/// `catalogPath`: the experimental v2 API, limited to the model types opencode keeps, with the hidden OpenAI
/// subscription lists included.
pub const CATALOG_PATH: &str = "/experimental/v2.0/api.json?type=chat,decision,image,video,realtime,embedding,transcription,speech&include=openai-codex,openai-chatgpt";

type Decoded<T> = Result<T, String>;

fn expected(path: &str, what: &str, actual: Option<&Value>) -> String {
    match actual {
        None => format!("Missing key\n  at {path}"),
        Some(value) => format!("Expected {what}, got {value}\n  at {path}"),
    }
}

fn d_object<'a>(value: &'a Value, path: &str) -> Decoded<&'a Object> {
    value.as_object().ok_or_else(|| expected(path, "object", Some(value)))
}

fn d_string(value: Option<&Value>, path: &str) -> Decoded<String> {
    match value {
        Some(Value::String(s)) => Ok(s.clone()),
        other => Err(expected(path, "string", other)),
    }
}

fn d_opt_string(value: Option<&Value>, path: &str) -> Decoded<Option<String>> {
    value.map(|v| d_string(Some(v), path)).transpose()
}

fn d_number(value: Option<&Value>, path: &str) -> Decoded<f64> {
    match value {
        Some(Value::Number(n)) => n.as_f64().ok_or_else(|| expected(path, "a finite number", value)),
        other => Err(expected(path, "a finite number", other)),
    }
}

fn d_opt_number(value: Option<&Value>, path: &str) -> Decoded<Option<f64>> {
    value.map(|v| d_number(Some(v), path)).transpose()
}

fn d_opt_int(value: Option<&Value>, path: &str) -> Decoded<Option<i64>> {
    match d_opt_number(value, path)? {
        Some(n) if n.fract() != 0.0 || n.abs() > 9_007_199_254_740_991.0 => Err(expected(path, "an integer", value)),
        other => Ok(other.map(|n| n as i64)),
    }
}

fn d_bool(value: Option<&Value>, path: &str) -> Decoded<bool> {
    match value {
        Some(Value::Bool(b)) => Ok(*b),
        other => Err(expected(path, "boolean", other)),
    }
}

fn d_opt_bool(value: Option<&Value>, path: &str) -> Decoded<Option<bool>> {
    value.map(|v| d_bool(Some(v), path)).transpose()
}

fn d_strings(value: Option<&Value>, path: &str) -> Decoded<Vec<String>> {
    match value {
        Some(Value::Array(items)) => {
            items.iter().enumerate().map(|(i, v)| d_string(Some(v), &format!("{path}[{i}]"))).collect()
        }
        other => Err(expected(path, "array", other)),
    }
}

fn d_record<'a>(value: Option<&'a Value>, path: &str) -> Decoded<&'a Object> {
    match value {
        Some(Value::Object(o)) => Ok(o),
        other => Err(expected(path, "object", other)),
    }
}

fn d_opt_record<'a>(value: Option<&'a Value>, path: &str) -> Decoded<Option<&'a Object>> {
    value.map(|v| d_record(Some(v), path)).transpose()
}

/// A cache write price: one price, or prices keyed by TTL (opencode keeps the first).
#[derive(Debug, Clone)]
enum CacheWrite {
    Price(f64),
    Ttl(Option<f64>),
}

impl CacheWrite {
    fn first(&self) -> Option<f64> {
        match self {
            CacheWrite::Price(p) => Some(*p),
            CacheWrite::Ttl(first) => *first,
        }
    }
}

fn d_cache_write(value: Option<&Value>, path: &str) -> Decoded<Option<CacheWrite>> {
    match value {
        None => Ok(None),
        Some(Value::Number(_)) => Ok(Some(CacheWrite::Price(d_number(value, path)?))),
        Some(Value::Object(o)) => {
            let mut first = None;
            for (i, (k, v)) in o.iter().enumerate() {
                let price = d_number(Some(v), &format!("{path}[\"{k}\"]"))?;
                if i == 0 {
                    first = Some(price);
                }
            }
            Ok(Some(CacheWrite::Ttl(first)))
        }
        other => Err(expected(path, "number | record", other)),
    }
}

#[derive(Debug, Clone, Default)]
struct CachePrices {
    read: Option<f64>,
    write: Option<CacheWrite>,
    explicit_write: Option<CacheWrite>,
}

fn d_cache_prices(value: Option<&Value>, path: &str) -> Decoded<Option<CachePrices>> {
    let Some(o) = d_opt_record(value, path)? else { return Ok(None) };
    let explicit_write = match d_opt_record(o.get("explicit"), &format!("{path}[\"explicit\"]"))? {
        Some(e) => d_cache_write(e.get("write"), &format!("{path}[\"explicit\"][\"write\"]"))?,
        None => None,
    };
    Ok(Some(CachePrices {
        read: d_opt_number(o.get("read"), &format!("{path}[\"read\"]"))?,
        write: d_cache_write(o.get("write"), &format!("{path}[\"write\"]"))?,
        explicit_write,
    }))
}

/// `cacheWrite(cache)`: the first TTL listed, else the explicit cache's.
fn cache_write(cache: Option<&CachePrices>) -> Option<f64> {
    let cache = cache?;
    cache.write.as_ref().and_then(CacheWrite::first).or_else(|| cache.explicit_write.as_ref().and_then(CacheWrite::first))
}

/// A number scales every price below it; an object scales only the prices it names.
#[derive(Debug, Clone)]
enum Factor {
    Num(f64),
    Map(Vec<(String, Factor)>),
}

fn d_factor(value: Option<&Value>, path: &str) -> Decoded<Factor> {
    match value {
        Some(Value::Number(_)) => Ok(Factor::Num(d_number(value, path)?)),
        Some(Value::Object(o)) => o
            .iter()
            .map(|(k, v)| Ok((k.clone(), d_factor(Some(v), &format!("{path}[\"{k}\"]"))?)))
            .collect::<Decoded<Vec<_>>>()
            .map(Factor::Map),
        other => Err(expected(path, "number | record", other)),
    }
}

#[derive(Debug, Clone)]
struct InputOverride {
    when: Object,
    price: Option<f64>,
    cache: Option<CachePrices>,
}

#[derive(Debug, Clone)]
struct SourceInput {
    unit: Option<String>,
    price: f64,
    cache: Option<CachePrices>,
    overrides: Vec<InputOverride>,
}

#[derive(Debug, Clone)]
struct OutputOverride {
    when: Object,
    price: Option<f64>,
}

#[derive(Debug, Clone)]
struct SourceOutput {
    unit: Option<String>,
    price: f64,
    overrides: Vec<OutputOverride>,
}

#[derive(Debug, Clone, Default)]
struct SourceCost {
    input: Option<SourceInput>,
    output: Option<SourceOutput>,
    multipliers: Vec<(Object, Factor)>,
}

fn d_array<'a>(value: Option<&'a Value>, path: &str) -> Decoded<Option<&'a Vec<Value>>> {
    match value {
        None => Ok(None),
        Some(Value::Array(items)) => Ok(Some(items)),
        other => Err(expected(path, "array", other)),
    }
}

fn d_cost(value: Option<&Value>, path: &str) -> Decoded<Option<SourceCost>> {
    let Some(o) = d_opt_record(value, path)? else { return Ok(None) };
    let mut out = SourceCost::default();
    let text_path = format!("{path}[\"text\"]");
    if let Some(text) = d_opt_record(o.get("text"), &text_path)? {
        let input_path = format!("{text_path}[\"input\"]");
        if let Some(input) = d_opt_record(text.get("input"), &input_path)? {
            let mut overrides = vec![];
            for (i, item) in d_array(input.get("overrides"), &format!("{input_path}[\"overrides\"]"))?.into_iter().flatten().enumerate() {
                let p = format!("{input_path}[\"overrides\"][{i}]");
                let item = d_object(item, &p)?;
                overrides.push(InputOverride {
                    when: d_record(item.get("when"), &format!("{p}[\"when\"]"))?.clone(),
                    price: d_opt_number(item.get("price"), &format!("{p}[\"price\"]"))?,
                    cache: d_cache_prices(item.get("cache"), &format!("{p}[\"cache\"]"))?,
                });
            }
            out.input = Some(SourceInput {
                unit: d_opt_string(input.get("unit"), &format!("{input_path}[\"unit\"]"))?,
                price: d_number(input.get("price"), &format!("{input_path}[\"price\"]"))?,
                cache: d_cache_prices(input.get("cache"), &format!("{input_path}[\"cache\"]"))?,
                overrides,
            });
        }
        let output_path = format!("{text_path}[\"output\"]");
        if let Some(output) = d_opt_record(text.get("output"), &output_path)? {
            let mut overrides = vec![];
            for (i, item) in d_array(output.get("overrides"), &format!("{output_path}[\"overrides\"]"))?.into_iter().flatten().enumerate() {
                let p = format!("{output_path}[\"overrides\"][{i}]");
                let item = d_object(item, &p)?;
                overrides.push(OutputOverride {
                    when: d_record(item.get("when"), &format!("{p}[\"when\"]"))?.clone(),
                    price: d_opt_number(item.get("price"), &format!("{p}[\"price\"]"))?,
                });
            }
            out.output = Some(SourceOutput {
                unit: d_opt_string(output.get("unit"), &format!("{output_path}[\"unit\"]"))?,
                price: d_number(output.get("price"), &format!("{output_path}[\"price\"]"))?,
                overrides,
            });
        }
    }
    for (i, item) in d_array(o.get("multipliers"), &format!("{path}[\"multipliers\"]"))?.into_iter().flatten().enumerate() {
        let p = format!("{path}[\"multipliers\"][{i}]");
        let item = d_object(item, &p)?;
        out.multipliers.push((
            d_record(item.get("when"), &format!("{p}[\"when\"]"))?.clone(),
            d_factor(item.get("factor"), &format!("{p}[\"factor\"]"))?,
        ));
    }
    Ok(Some(out))
}

/// `capabilities.reasoning.default` (2.6.4, #71509): the provider's default effort, read only when reasoning is
/// supported.
fn reasoning_default(reasoning: Option<&Value>) -> Option<Value> {
    reasoning.filter(|r| r.get("supported") == Some(&Value::Bool(true))).and_then(|r| r.get("default")).cloned()
}

/// `SourceReasoning` (2.6.7, #74258): a model's or an API's reasoning, with the declared default beside it.
#[derive(Debug, Clone, Default)]
struct SourceReasoning {
    reasoning: ConfigReasoning,
    default: Option<Value>,
}

/// `ConfigProvider.Reasoning`: `{supported: false}` or `{supported: true, toggle?, effort?, budget?}`.
fn d_reasoning(value: Option<&Value>, path: &str) -> Decoded<ConfigReasoning> {
    let o = d_record(value, path)?;
    match o.get("supported") {
        Some(Value::Bool(false)) => Ok(ConfigReasoning::default()),
        Some(Value::Bool(true)) => {
            let budget = match d_opt_record(o.get("budget"), &format!("{path}[\"budget\"]"))? {
                Some(b) => Some(ConfigReasoningBudget {
                    min: d_opt_int(b.get("min"), &format!("{path}[\"budget\"][\"min\"]"))?,
                    max: d_opt_int(b.get("max"), &format!("{path}[\"budget\"][\"max\"]"))?,
                }),
                None => None,
            };
            Ok(ConfigReasoning {
                supported: true,
                toggle: d_opt_bool(o.get("toggle"), &format!("{path}[\"toggle\"]"))?,
                effort: o.get("effort").map(|v| d_strings(Some(v), &format!("{path}[\"effort\"]"))).transpose()?,
                budget,
            })
        }
        other => Err(expected(&format!("{path}[\"supported\"]"), "boolean", other)),
    }
}

#[derive(Debug, Clone)]
struct SourceLimit {
    context: Option<f64>,
    input: Option<f64>,
    output: Option<f64>,
}

#[derive(Debug, Clone)]
struct SourceModel {
    id: String,
    kind: String,
    name: String,
    family: Option<String>,
    release_date: String,
    status: Option<String>,
    input: Vec<String>,
    output: Vec<String>,
    tools: bool,
    reasoning: ConfigReasoning,
    /// `capabilities.reasoning.default` (2.6.4, #71509): the provider's default effort, read only when reasoning is
    /// supported.
    reasoning_default: Option<Value>,
    temperature: Option<bool>,
    /// `capabilities.service_tier`: the faster and slower ways the provider serves the model, such as "priority" or
    /// "flex". A value that isn't a list of strings fails the model, as upstream's schema does.
    service_tier: Option<Vec<String>>,
    limit: Option<SourceLimit>,
    cost: Option<SourceCost>,
    /// Ordered: the first API is the model's default.
    api: Object,
    /// `recommended_api`: the API models.dev recommends; preferred when eligible (any provider but google-vertex).
    recommended_api: Option<Value>,
    modes: Option<Object>,
}

fn d_model(value: &Value) -> Decoded<SourceModel> {
    let o = d_object(value, "")?;
    let field = |key: &str| format!("[\"{key}\"]");
    let modalities = d_record(o.get("modalities"), &field("modalities"))?;
    let capabilities = d_record(o.get("capabilities"), &field("capabilities"))?;
    let tools = d_record(capabilities.get("tools"), "[\"capabilities\"][\"tools\"]")?;
    let limit = match d_opt_record(o.get("limit"), &field("limit"))? {
        Some(l) => Some(SourceLimit {
            context: d_opt_number(l.get("context"), "[\"limit\"][\"context\"]")?,
            input: d_opt_number(l.get("input"), "[\"limit\"][\"input\"]")?,
            output: d_opt_number(l.get("output"), "[\"limit\"][\"output\"]")?,
        }),
        None => None,
    };
    let modes = match d_opt_record(o.get("experimental"), &field("experimental"))? {
        Some(e) => d_opt_record(e.get("modes"), "[\"experimental\"][\"modes\"]")?.cloned(),
        None => None,
    };
    Ok(SourceModel {
        id: d_string(o.get("id"), &field("id"))?,
        kind: d_string(o.get("type"), &field("type"))?,
        name: d_string(o.get("name"), &field("name"))?,
        family: d_opt_string(o.get("family"), &field("family"))?,
        release_date: d_string(o.get("release_date"), &field("release_date"))?,
        status: d_opt_string(o.get("status"), &field("status"))?,
        input: d_strings(modalities.get("input"), "[\"modalities\"][\"input\"]")?,
        output: d_strings(modalities.get("output"), "[\"modalities\"][\"output\"]")?,
        tools: d_bool(tools.get("supported"), "[\"capabilities\"][\"tools\"][\"supported\"]")?,
        reasoning: d_reasoning(capabilities.get("reasoning"), "[\"capabilities\"][\"reasoning\"]")?,
        reasoning_default: reasoning_default(capabilities.get("reasoning")),
        temperature: d_opt_bool(capabilities.get("temperature"), "[\"capabilities\"][\"temperature\"]")?,
        service_tier: match capabilities.get("service_tier") {
            None => None,
            value => Some(d_strings(value, "[\"capabilities\"][\"service_tier\"]")?),
        },
        limit,
        cost: d_cost(o.get("cost"), &field("cost"))?,
        api: d_record(o.get("api"), &field("api"))?.clone(),
        recommended_api: o.get("recommended_api").cloned(),
        modes,
    })
}

/// One `api` entry (`SourceApi`); entries this version doesn't understand are skipped.
#[derive(Debug, Clone, Default)]
struct SourceApi {
    base_url: Option<String>,
    /// `capabilities.tools.freeform`: format names; those this version doesn't know are skipped when the route is built.
    freeform: Option<Vec<String>>,
    aisdk: Option<String>,
    opencodeai: Option<String>,
    reasoning_field: Option<String>,
    max_tokens_field: Option<String>,
    media_input: Option<String>,
    /// `capabilities.effort_updates` / `system_updates`: mid-conversation changes the API takes without breaking the
    /// prompt cache.
    effort_updates: Option<bool>,
    system_updates: Option<bool>,
    /// `capabilities.reasoning` (2.6.7, #74258): what this API offers, when it differs from the model's (a Responses
    /// route that takes `disabled` effort, a Chat Completions route without `max`).
    reasoning: Option<SourceReasoning>,
}

fn d_api(value: &Value) -> Option<SourceApi> {
    let decode = || -> Decoded<SourceApi> {
        let o = d_object(value, "")?;
        let mut out = SourceApi { base_url: d_opt_string(o.get("base_url"), "")?, ..Default::default() };
        if let Some(capabilities) = d_opt_record(o.get("capabilities"), "")? {
            if let Some(tools) = d_opt_record(capabilities.get("tools"), "")? {
                out.freeform = tools.get("freeform").map(|f| d_strings(Some(f), "")).transpose()?;
            }
            out.reasoning = match capabilities.get("reasoning") {
                None => None,
                Some(value) => Some(SourceReasoning { reasoning: d_reasoning(Some(value), "")?, default: reasoning_default(Some(value)) }),
            };
            out.effort_updates = d_opt_bool(capabilities.get("effort_updates"), "")?;
            out.system_updates = d_opt_bool(capabilities.get("system_updates"), "")?;
        }
        if let Some(sdk) = d_opt_record(o.get("sdk"), "")? {
            out.aisdk = d_opt_string(sdk.get("aisdk"), "")?;
            out.opencodeai = d_opt_string(sdk.get("opencodeai"), "")?;
        }
        if let Some(c) = d_opt_record(o.get("compatibility"), "")? {
            out.reasoning_field = d_opt_string(c.get("reasoning_field"), "")?;
            out.max_tokens_field = d_opt_string(c.get("max_tokens_field"), "")?;
            out.media_input = d_opt_string(c.get("media_input"), "")?;
        }
        Ok(out)
    };
    decode().ok()
}

/// One experimental mode (`SourceMode`).
#[derive(Debug, Clone, Default)]
struct SourceMode {
    service_tier: Option<String>,
    cost: Option<SourceCost>,
    body: Option<Object>,
    headers: Option<HeaderMap>,
}

fn d_mode(value: &Value) -> Option<SourceMode> {
    let decode = || -> Decoded<SourceMode> {
        let o = d_object(value, "")?;
        let headers = match d_opt_record(o.get("headers"), "")? {
            Some(h) => Some(headers_from_value(&Value::Object(h.clone())).ok_or_else(|| "headers".to_string())?),
            None => None,
        };
        Ok(SourceMode {
            service_tier: d_opt_string(o.get("service_tier"), "")?,
            cost: d_cost(o.get("cost"), "")?,
            body: d_opt_record(o.get("body"), "")?.cloned(),
            headers,
        })
    };
    decode().ok()
}

struct SourceProvider<'a> {
    id: String,
    name: String,
    env: Vec<String>,
    models: &'a Object,
}

fn d_provider(value: &Value) -> Option<SourceProvider<'_>> {
    let o = value.as_object()?;
    Some(SourceProvider {
        id: d_string(o.get("id"), "").ok()?,
        name: d_string(o.get("name"), "").ok()?,
        env: d_strings(o.get("env"), "").ok()?,
        models: d_record(o.get("models"), "").ok()?,
    })
}

// ---------------------------------------------------------------------------------------------
// Normalization
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Route {
    /// The API's name (`messages`, `responses`, `converse`…), which says where a service tier goes in a request.
    protocol: String,
    /// Unset for a realtime model: a voice session starts through its API, not a package.
    package: Option<String>,
    freeform: Option<Vec<FreeformFormat>>,
    base_url: Option<String>,
    compatibility: Option<Compatibility>,
    /// The route's own `capabilities.reasoning` (2.6.7, #74258), which wins over the model's.
    reasoning: Option<SourceReasoning>,
}

/// These packages build their URL from provider settings (region, resource, account, project…), which
/// only happens when no baseURL is set. The catalog's URL for them is a template or SDK default.
pub const BUILDS_OWN_URL: &[&str] = &[
    "@opencode/ai/providers/amazon-bedrock",
    "@opencode/ai/providers/azure/chat",
    // 2.6.7 (#74378): the Azure and Vertex decision entrypoints.
    "@opencode/ai/providers/azure/decisions",
    "@opencode/ai/providers/azure/images",
    "@opencode/ai/providers/azure/messages",
    "@opencode/ai/providers/azure/responses",
    "@opencode/ai/providers/cloudflare-ai-gateway",
    "@opencode/ai/providers/cloudflare-ai-gateway/decisions",
    "@opencode/ai/providers/cloudflare-workers-ai",
    "@opencode/ai/providers/cloudflare-workers-ai/decisions",
    "@opencode/ai/providers/cloudflare-workers-ai/images",
    "@opencode/ai/providers/google-vertex/decisions",
    "@opencode/ai/providers/google-vertex/gemini",
    "@opencode/ai/providers/google-vertex/images",
    "@opencode/ai/providers/google-vertex/interactions-images",
    "@opencode/ai/providers/google-vertex/messages",
    "aisdk:@jerome-benoit/sap-ai-provider-v2",
    "aisdk:@jerome-benoit/sap-ai-provider",
    "aisdk:watsonx-ai-provider",
];

/// The Interactions image entrypoints (2.6.4, #69944): an image model may name them instead of `…/images`.
const INTERACTIONS_IMAGE_PACKAGES: &[&str] =
    &["@opencode/ai/providers/google/interactions-images", "@opencode/ai/providers/google-vertex/interactions-images"];

/// Compatible packages are told the real host, so requests and saved provider state carry its ID.
const COMPATIBLE: &[&str] = &["@opencode/ai/providers/openai-compatible", "@opencode/ai/providers/anthropic-compatible"];

/// `loadable`: newer catalogs may name `@opencode/ai` entrypoints that older builds don't ship, so those
/// count as no package.
fn loadable(opencodeai: Option<&str>, unknown: &mut IndexSet<String>) -> Option<String> {
    let opencodeai = opencodeai?;
    let name = package_name(opencodeai);
    if !name.starts_with("@opencode/ai/") || CATALOG_PACKAGES.contains(&name.as_str()) {
        return Some(opencodeai.to_string());
    }
    unknown.insert(name);
    None
}

fn truthy(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(|v| !v.is_empty())
}

/// `route(providerID, model)`: a chat model uses its `recommended_api` when that API is usable (2.4.5; never on
/// `google-vertex`, whose Gemini models stay on generate-content), else its first API with a package. Other types
/// (image, decision…) only run through the opencode entrypoint for their type (`providers/<P>/images`, or for speech
/// `providers/<P>/speech`) that this build can load, and are skipped without one; an image model may also name an
/// Interactions image entrypoint (2.6.4). A realtime model keeps its first API with no package. A transcription model
/// prefers its `transcriptions` API's entrypoint and otherwise runs through a `chat-completions` one (2.6.4, #72688).
fn route(provider_id: &str, model: &SourceModel, unknown: &mut IndexSet<String>) -> Option<Route> {
    let apis: Vec<(String, SourceApi, Option<String>)> = model
        .api
        .iter()
        .filter_map(|(protocol, value)| d_api(value).map(|api| (protocol.clone(), api)))
        .map(|(protocol, api)| {
            let opencodeai = loadable(api.opencodeai.as_deref(), unknown);
            (protocol, api, opencodeai)
        })
        .collect();
    // An empty base_url is how models.dev says it has no URL for the API.
    let url = |package: &str, api: &SourceApi| {
        if BUILDS_OWN_URL.contains(&package) { None } else { api.base_url.clone().filter(|u| !u.is_empty()) }
    };
    // A voice session starts through the model's first API, by the API's name, with no package.
    if model.kind == "realtime" {
        let (protocol, api, _) = apis.first()?;
        return Some(Route {
            protocol: protocol.clone(),
            package: None,
            freeform: None,
            base_url: api.base_url.clone().filter(|u| !u.is_empty()),
            compatibility: None,
            reasoning: None,
        });
    }
    if model.kind == "transcription" {
        if let Some((_, api, Some(package))) = apis.iter().find(|(protocol, _, o)| protocol == "transcriptions" && truthy(o)) {
            return Some(Route {
                protocol: "transcriptions".into(),
                package: Some(package.clone()),
                freeform: None,
                base_url: api.base_url.clone().filter(|u| !u.is_empty()),
                compatibility: None,
                reasoning: None,
            });
        }
        let (_, api, package) = apis.iter().find(|(protocol, _, o)| protocol == "chat-completions" && truthy(o))?;
        let package = package.clone()?;
        return Some(Route {
            protocol: "chat-completions".into(),
            base_url: url(&package, api),
            package: Some(package),
            freeform: None,
            compatibility: route_compatibility(api),
            reasoning: None,
        });
    }
    // An entrypoint is named for its type's plural, but speech is its own plural (`providers/<P>/speech`).
    let suffix = if model.kind == "speech" { "/speech".to_string() } else { format!("/{}s", model.kind) };
    let eligible = |(_, api, opencodeai): &(String, SourceApi, Option<String>)| {
        if model.kind == "chat" {
            truthy(opencodeai) || truthy(&api.aisdk)
        } else {
            opencodeai.as_deref().is_some_and(|o| {
                o.ends_with(&suffix) || (model.kind == "image" && INTERACTIONS_IMAGE_PACKAGES.contains(&o))
            })
        }
    };
    // 2.4.5 (#67250): the model's `recommended_api` wins when eligible. Vertex needs separate handling for location
    // and Express Mode, so it keeps the first eligible API.
    let recommended = model.recommended_api.as_ref().and_then(Value::as_str).filter(|_| provider_id != "google-vertex");
    let preferred = recommended.and_then(|name| apis.iter().position(|entry| entry.0 == name && eligible(entry)));
    let index = preferred.or_else(|| apis.iter().position(eligible))?;
    let (protocol, api, opencodeai) = apis.into_iter().nth(index)?;
    let package = match opencodeai {
        Some(package) => package,
        None => {
            let sdk = api.aisdk.clone().filter(|a| !a.is_empty())?;
            let shape = match protocol.as_str() {
                "responses" => Some("responses"),
                "chat-completions" => Some("completions"),
                _ => None,
            };
            let context = NativeContext { provider_id, model_id: Some(&model.id), shape, ..Default::default() };
            native(&sdk, &context).unwrap_or_else(|| aisdk(&sdk))
        }
    };
    if package.is_empty() {
        return None;
    }
    let freeform = api.freeform.as_ref().map(|names| names.iter().filter_map(|name| FreeformFormat::parse(name)).collect());
    Some(Route {
        base_url: url(&package, &api),
        compatibility: route_compatibility(&api),
        reasoning: api.reasoning.clone(),
        protocol,
        package: Some(package),
        freeform,
    })
}

/// `routeCompatibility(api)`: what an API's `compatibility` and `capabilities` say about requests, when anything.
fn route_compatibility(api: &SourceApi) -> Option<Compatibility> {
    let compatibility = Compatibility {
        reasoning_field: api.reasoning_field.clone().filter(|f| !f.is_empty()),
        max_tokens_field: api
            .max_tokens_field
            .clone()
            .filter(|f| matches!(f.as_str(), "max_completion_tokens" | "max_tokens")),
        media_input: api.media_input.clone().filter(|m| matches!(m.as_str(), "assets" | "state" | "root")),
        // Only a tested yes on this API turns one on. Unset or false keeps the protocol's own model-ID detection, and
        // a model-wide flag isn't read: it can describe another API, such as Chat Completions developer messages.
        supports_effort_updates: (api.effort_updates == Some(true)).then_some(true),
        supports_system_updates: (api.system_updates == Some(true)).then_some(true),
        ..Default::default()
    };
    let any = compatibility.reasoning_field.is_some()
        || compatibility.max_tokens_field.is_some()
        || compatibility.media_input.is_some()
        || compatibility.supports_effort_updates.is_some()
        || compatibility.supports_system_updates.is_some();
    any.then_some(compatibility)
}

/// `mostCommon(values)`: the most frequent value, the first seen on ties.
fn most_common<T: Clone + Eq + std::hash::Hash>(values: &[T]) -> Option<T> {
    let mut counts: IndexMap<&T, usize> = IndexMap::new();
    for value in values {
        *counts.entry(value).or_insert(0) += 1;
    }
    let mut best: Option<(&T, usize)> = None;
    for (value, count) in counts {
        if best.is_none_or(|(_, n)| count > n) {
            best = Some((value, count));
        }
    }
    best.map(|(value, _)| value.clone())
}

/// `Date.parse(date)` for the formats models.dev uses; `0` when unparseable.
pub fn released(date: &str) -> f64 {
    use chrono::{NaiveDate, NaiveDateTime, TimeZone, Utc};
    let date = date.trim();
    let utc_date = |y: i32, m: u32, d: u32| {
        NaiveDate::from_ymd_opt(y, m, d).map(|nd| Utc.from_utc_datetime(&nd.and_hms_opt(0, 0, 0).unwrap()).timestamp_millis() as f64)
    };
    let parts: Vec<&str> = date.split('-').collect();
    let all_digits = |p: &str| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit());
    match parts.as_slice() {
        [y] if y.len() == 4 && all_digits(y) => return utc_date(y.parse().unwrap(), 1, 1).unwrap_or(0.0),
        [y, m] if y.len() == 4 && m.len() == 2 && all_digits(y) && all_digits(m) => {
            return utc_date(y.parse().unwrap(), m.parse().unwrap(), 1).unwrap_or(0.0);
        }
        [y, m, d] if y.len() == 4 && m.len() == 2 && d.len() == 2 && all_digits(y) && all_digits(m) && all_digits(d) => {
            return utc_date(y.parse().unwrap(), m.parse().unwrap(), d.parse().unwrap()).unwrap_or(0.0);
        }
        _ => {}
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(date) {
        return dt.timestamp_millis() as f64;
    }
    // Date-time forms without an offset are local time in JavaScript.
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(date, format) {
            if let Some(local) = chrono::Local.from_local_datetime(&naive).earliest() {
                return local.timestamp_millis() as f64;
            }
        }
    }
    0.0
}

fn zero_cost() -> Cost {
    Cost { tier: None, input: 0.0, output: 0.0, cache: CostCache { read: 0.0, write: 0.0 } }
}

/// `decodeContext(when.context)` read as its size: `gt`, else `gte` (`{gt?, gte?}` of finite numbers).
fn context_bound(context: Option<&Value>) -> Option<f64> {
    let context = context?.as_object()?;
    let gt = match context.get("gt") {
        None => None,
        Some(v) => Some(v.as_f64()?),
    };
    let gte = match context.get("gte") {
        None => None,
        Some(v) => Some(v.as_f64()?),
    };
    gt.or(gte)
}

/// `{context: {gt | gte}}` as the only condition: a context tier of that size.
fn context_size(when: &Object) -> Option<f64> {
    if when.len() != 1 {
        return None;
    }
    context_bound(when.get("context"))
}

/// `perTokenText(source)`: both text prices, when both are set and per token; otherwise opencode can't price the
/// model.
fn per_token_text(input: Option<&SourceCost>) -> Option<(&SourceInput, &SourceOutput)> {
    let per_token = |unit: &Option<String>| unit.as_deref().is_none_or(|u| u == "token");
    let (text_input, text_output) = (input?.input.as_ref()?, input?.output.as_ref()?);
    (per_token(&text_input.unit) && per_token(&text_output.unit)).then_some((text_input, text_output))
}

/// `cost(input)`: only per-token text prices are kept: per-image, per-second and similar prices have no
/// place in opencode's cost yet. Context overrides become tiers; other conditions (service tier, time of
/// day…) are left out.
fn cost(input: Option<&SourceCost>) -> Vec<Cost> {
    let Some((text_input, text_output)) = per_token_text(input) else {
        return vec![zero_cost()];
    };
    let base = Cost {
        tier: None,
        input: text_input.price,
        output: text_output.price,
        cache: CostCache {
            read: text_input.cache.as_ref().and_then(|c| c.read).unwrap_or(0.0),
            write: cache_write(text_input.cache.as_ref()).unwrap_or(0.0),
        },
    };
    // An override merges field by field, so a tier keeps every base price it doesn't set.
    let mut tiers: IndexMap<u64, Cost> = IndexMap::new();
    let tier = |when: &Object, tiers: &mut IndexMap<u64, Cost>| -> Option<u64> {
        let size = context_size(when)?;
        let key = size.to_bits();
        tiers.entry(key).or_insert_with(|| Cost { tier: Some(CostTier::context(size as i64)), ..base.clone() });
        Some(key)
    };
    for o in &text_input.overrides {
        let Some(key) = tier(&o.when, &mut tiers) else { continue };
        let entry = tiers.get_mut(&key).unwrap();
        entry.input = o.price.unwrap_or(entry.input);
        entry.cache = CostCache {
            read: o.cache.as_ref().and_then(|c| c.read).unwrap_or(entry.cache.read),
            write: cache_write(o.cache.as_ref()).unwrap_or(entry.cache.write),
        };
    }
    for o in &text_output.overrides {
        let Some(key) = tier(&o.when, &mut tiers) else { continue };
        let entry = tiers.get_mut(&key).unwrap();
        entry.output = o.price.unwrap_or(entry.output);
    }
    let mut out = vec![base];
    out.extend(tiers.into_values());
    out
}

/// `factorAt(factor, path)`: prices an object factor doesn't name keep factor 1.
fn factor_at(factor: &Factor, path: &[&str]) -> f64 {
    let mut node = Some(factor);
    for key in path {
        node = match node {
            Some(Factor::Map(entries)) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            other => other,
        };
    }
    match node {
        None => 1.0,
        Some(Factor::Num(n)) => *n,
        // A cache write factor is keyed by TTL; opencode keeps the first one.
        Some(Factor::Map(entries)) => match entries.first() {
            Some((_, Factor::Num(n))) => *n,
            _ => 1.0,
        },
    }
}

/// `Math.round(x)`: rounds half up.
fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// `scaleModeCost`: the base prices scaled by a multiplier's factor; the context tiers are kept as they are.
fn scale_mode_cost(base: &[Cost], factor: &Factor) -> Vec<Cost> {
    let Some(default) = base.first() else { return base.to_vec() };
    let scale = |price: f64, path: &[&str]| js_round(price * factor_at(factor, path) * 1e10) / 1e10;
    let scaled = Cost {
        tier: None,
        input: scale(default.input, &["text", "input", "price"]),
        output: scale(default.output, &["text", "output", "price"]),
        cache: CostCache {
            read: scale(default.cache.read, &["text", "input", "cache", "read"]),
            write: scale(default.cache.write, &["text", "input", "cache", "write"]),
        },
    };
    std::iter::once(scaled).chain(base.iter().skip(1).cloned()).collect()
}

/// A model's price and, while it is below the regular price, its promotion (`Priced`).
struct Priced {
    cost: Vec<Cost>,
    promotion: Option<ModelPromotion>,
}

impl Priced {
    fn cost(cost: Vec<Cost>) -> Self {
        Self { cost, promotion: None }
    }
}

/// `modeCost`: a mode (a speed, or a mode listed as its own model) without its own cost takes the base prices scaled
/// by its service tier's multiplier (the mode name by default), or else the tier's own prices, context tiers included.
/// The base context tiers are otherwise kept as they are. A multiplier may only hold for some dates (an introductory
/// price): the price for `today` is used, with its promotion (2.5.1), unless `date_costs` collects the cases (a
/// compiled or cached snapshot keeps the fallback, and the day's price is applied when it is read).
#[allow(clippy::too_many_arguments)]
fn mode_cost(
    provider_id: &str,
    model_id: &str,
    model: &SourceModel,
    base: &[Cost],
    name: &str,
    mode: &SourceMode,
    today: &str,
    date_costs: Option<&mut Vec<DateCost>>,
) -> Priced {
    if let Some(cost_) = &mode.cost {
        return Priced::cost(std::iter::once(cost(Some(cost_)).remove(0)).chain(base.iter().skip(1).cloned()).collect());
    }
    if base.is_empty() {
        return Priced::cost(vec![]);
    }
    let tier = mode.service_tier.as_deref().unwrap_or(name);
    let mut cases: Vec<DateCase> = vec![];
    let mut dated = false;
    for (when, factor) in model.cost.iter().flat_map(|c| c.multipliers.iter()) {
        if !when.keys().all(|key| key == "service_tier" || key == "date") || service_tier_equals(when) != Some(tier) {
            continue;
        }
        let Some(date) = when.get("date") else {
            cases.push(DateCase { date: None, cost: scale_mode_cost(base, factor), promotion: None });
            break;
        };
        let Some(date) = decode_date(date) else { continue };
        dated = true;
        cases.push(DateCase { date: Some(date), cost: scale_mode_cost(base, factor), promotion: None });
    }
    let fallback = match cases.last() {
        Some(last) if last.date.is_none() => last.cost.clone(),
        _ => base.iter().map(|prices| tier_prices(model.cost.as_ref(), prices, tier)).collect(),
    };
    if cases.last().is_none_or(|last| last.date.is_some()) {
        cases.push(DateCase { date: None, cost: fallback.clone(), promotion: None });
    }
    let priced = with_promotions(cases);
    if dated && let Some(date_costs) = date_costs {
        date_costs.push(DateCost { provider_id: provider_id.into(), model_id: model_id.into(), cases: priced });
        // Deterministic placeholder in compiled snapshots; the dated prices are applied for the current UTC day.
        return Priced::cost(fallback);
    }
    match priced.into_iter().find(|case| case.date.as_ref().is_none_or(|d| d.matches(today))) {
        Some(now) => Priced { cost: now.cost, promotion: now.promotion },
        None => Priced::cost(fallback),
    }
}

/// `withPromotions(cases)`: a price for a while that is below the price on the day it ends is a promotion: what it
/// costs against that price (rounded to hundredths), until that day.
fn with_promotions(cases: Vec<DateCase>) -> Vec<DateCase> {
    let price = |item: &DateCase| item.cost.first().map(|c| c.input);
    let promotions: Vec<Option<ModelPromotion>> = cases
        .iter()
        .map(|item| {
            let date = item.date.as_ref()?;
            // `date.lt ?? (date.lte && nextDay(date.lte))`: an empty bound is no end.
            let until = match (&date.lt, &date.lte) {
                (Some(lt), _) => lt.clone(),
                (None, Some(lte)) if !lte.is_empty() => next_day(lte)?,
                _ => return None,
            };
            if until.is_empty() {
                return None;
            }
            let now = price(item)?;
            let after = cases.iter().find(|other| other.date.as_ref().is_none_or(|d| d.matches(&until))).and_then(price)?;
            // `!after`: a regular price of 0 (or none) makes no promotion.
            if after == 0.0 || after.is_nan() || now >= after {
                return None;
            }
            Some(ModelPromotion { factor: js_round(now / after * 100.0) / 100.0, until })
        })
        .collect();
    cases
        .into_iter()
        .zip(promotions)
        .map(|(item, promotion)| match promotion {
            Some(promotion) => DateCase { promotion: Some(promotion), ..item },
            None => item,
        })
        .collect()
}

/// `nextDay(day)`: the UTC day after an ISO day (`YYYY-MM-DD`). `None` for a day that isn't one: upstream's
/// `toISOString` throws on it, which fails the whole catalog; here that bound just makes no promotion.
fn next_day(day: &str) -> Option<String> {
    let bytes = day.as_bytes();
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' || !digits(0..4) || !digits(5..7) || !digits(8..10) {
        return None;
    }
    let date = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    Some(date.succ_opt()?.format("%Y-%m-%d").to_string())
}

/// `basePromotion`: a model's own price for a while ("half price until December"), from multipliers whose only
/// condition is a date. Its price stays the base price, as it always has; the promotion says what models.dev charges
/// against it, and until when. With `date_costs` the cases are collected (each at the base price) and applied for the
/// day a compiled or cached snapshot is read.
fn base_promotion(
    provider_id: &str,
    model_id: &str,
    model: &SourceModel,
    base: &[Cost],
    today: &str,
    date_costs: Option<&mut Vec<DateCost>>,
) -> Option<ModelPromotion> {
    let mut cases: Vec<DateCase> = model
        .cost
        .iter()
        .flat_map(|c| c.multipliers.iter())
        .filter_map(|(when, factor)| {
            if when.len() != 1 {
                return None;
            }
            let date = decode_date(when.get("date")?)?;
            Some(DateCase { date: Some(date), cost: scale_mode_cost(base, factor), promotion: None })
        })
        .collect();
    if cases.is_empty() {
        return None;
    }
    cases.push(DateCase { date: None, cost: base.to_vec(), promotion: None });
    let priced: Vec<DateCase> =
        with_promotions(cases).into_iter().map(|case| DateCase { cost: base.to_vec(), ..case }).collect();
    if let Some(date_costs) = date_costs {
        date_costs.push(DateCost { provider_id: provider_id.into(), model_id: model_id.into(), cases: priced });
        return None;
    }
    priced.into_iter().find(|case| case.date.as_ref().is_none_or(|d| d.matches(today))).and_then(|case| case.promotion)
}

/// `tierPrices`: hosts such as DigitalOcean list a tier's prices instead of a multiplier, as overrides of the base
/// prices. A context tier takes the overrides for both the service tier and its context size.
fn tier_prices(source: Option<&SourceCost>, base: &Cost, tier: &str) -> Cost {
    let matches = |when: &Object| {
        let service_tier = match when.get("service_tier") {
            // `Schema.Struct({ equals: Schema.optional(Schema.String) })`.
            Some(Value::Object(condition)) => match condition.get("equals") {
                Some(Value::String(equals)) => Some(equals.as_str()),
                _ => None,
            },
            _ => None,
        };
        when.len() == if base.tier.is_some() { 2 } else { 1 }
            && service_tier == Some(tier)
            && base.tier.as_ref().is_none_or(|t| context_bound(when.get("context")) == Some(t.size as f64))
    };
    // The base is free when its prices aren't per token, and so is every tier.
    let Some((text_input, text_output)) = per_token_text(source) else { return base.clone() };
    let input = text_input.overrides.iter().find(|o| matches(&o.when));
    let output = text_output.overrides.iter().find(|o| matches(&o.when));
    Cost {
        tier: base.tier.clone(),
        input: input.and_then(|o| o.price).unwrap_or(base.input),
        output: output.and_then(|o| o.price).unwrap_or(base.output),
        cache: CostCache {
            read: input.and_then(|o| o.cache.as_ref()).and_then(|c| c.read).unwrap_or(base.cache.read),
            write: cache_write(input.and_then(|o| o.cache.as_ref())).unwrap_or(base.cache.write),
        },
    }
}

/// A multiplier condition's `service_tier.equals` (`Schema.Struct({ equals: Schema.optional(Schema.String) })`).
fn service_tier_equals(when: &Object) -> Option<&str> {
    match when.get("service_tier") {
        Some(Value::Object(condition)) => match condition.get("equals") {
            Some(Value::String(equals)) => Some(equals.as_str()),
            _ => None,
        },
        _ => None,
    }
}

/// `DateCondition`: an ISO `date` range whose bounds are strings, or `None`.
fn decode_date(value: &Value) -> Option<DateRange> {
    let range = value.as_object()?;
    let bound = |key: &str| match range.get(key) {
        None => Some(None),
        Some(Value::String(value)) => Some(Some(value.clone())),
        Some(_) => None,
    };
    Some(DateRange { lt: bound("lt")?, lte: bound("lte")?, gt: bound("gt")?, gte: bound("gte")? })
}

/// v2 lists exact MIME types; opencode's capabilities use the broad kind.
fn modality(value: &str) -> String {
    if value == "application/pdf" {
        return "pdf".into();
    }
    let kind = value.split('/').next().unwrap_or("");
    if matches!(kind, "text" | "image" | "audio" | "video") { kind.into() } else { value.into() }
}

/// `modelModalities(values)`: both lists as broad kinds.
fn model_modalities(input: &[String], output: &[String]) -> Modalities {
    Modalities { input: modalities(input), output: modalities(output) }
}

fn modalities(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for value in values.iter().map(|v| modality(v)) {
        if !out.contains(&value) {
            out.push(value);
        }
    }
    out
}

struct ProviderDefaults<'a> {
    package: &'a str,
    base_url: Option<&'a str>,
}

#[derive(Default)]
struct ModelInput {
    name: Option<String>,
    cost: Option<Vec<Cost>>,
    /// Request settings, over the per-model ones (`request.settings`).
    settings: Option<Object>,
    headers: Option<HeaderMap>,
    body: Option<Object>,
    variants: Option<Vec<Variant>>,
    speed: Option<ModelSpeed>,
    promotion: Option<ModelPromotion>,
}

/// `defaultVariant(reasoning, variants)` (2.6.4, #71509): a catalog can declare a default the selected API doesn't
/// expose, so only a variant the model offers is advertised. An effort default names its variant; a toggle default is
/// `thinking` or `none`.
fn default_variant(reasoning: &ConfigReasoning, default: Option<&Value>, variants: &[Variant]) -> Option<String> {
    if !reasoning.supported {
        return None;
    }
    let default = default?.as_object()?;
    let id = match (default.get("type").and_then(Value::as_str)?, default.get("value")?) {
        ("effort", Value::String(value)) => value.as_str(),
        ("toggle", Value::Bool(true)) => "thinking",
        ("toggle", Value::Bool(false)) => "none",
        _ => return None,
    };
    variants.iter().find(|variant| variant.id == id).map(|variant| variant.id.clone())
}

fn model_info(provider_id: &str, provider: &ProviderDefaults<'_>, id: String, model: &SourceModel, route: &Route, input: ModelInput) -> ModelInfo {
    // Per model, so it never merges into a model that overrides to a different package.
    let mut settings = Object::new();
    if let Some(url) = &route.base_url
        && Some(url.as_str()) != provider.base_url
    {
        settings.insert("baseURL".into(), json!(url));
    }
    if route.package.as_deref().is_some_and(|p| COMPATIBLE.contains(&p)) {
        settings.insert("provider".into(), json!(provider_id));
    }
    for (key, value) in input.settings.into_iter().flatten() {
        settings.insert(key, value);
    }
    let limit = model.limit.as_ref();
    let mut info = ModelInfo {
        id,
        model_id: model.id.clone(),
        provider_id: provider_id.to_string(),
        canonical: None,
        kind: Some(model.kind.clone()),
        family: model.family.clone().filter(|f| !f.is_empty()),
        name: input.name.unwrap_or_else(|| model.name.clone()),
        compatibility: route.compatibility.clone(),
        package: route.package.clone().filter(|p| p != provider.package),
        realtime: None,
        settings: if settings.is_empty() { None } else { Some(settings) },
        headers: input.headers,
        body: input.body,
        capabilities: Capabilities {
            tools: model.tools,
            freeform: route.freeform.clone(),
            input: modalities(&model.input),
            output: modalities(&model.output),
            temperature: model.temperature,
        },
        variants: vec![],
        experimental: None,
        time: ModelTime { released: released(&model.release_date) },
        cost: input.cost.unwrap_or_else(|| cost(model.cost.as_ref())),
        status: match model.status.as_deref() {
            Some("alpha") => ModelStatus::Alpha,
            Some("beta") => ModelStatus::Beta,
            Some("deprecated") => ModelStatus::Deprecated,
            _ => ModelStatus::Active,
        },
        enabled: true,
        limit: Limit {
            context: limit.and_then(|l| l.context).unwrap_or(0.0) as i64,
            input: limit.and_then(|l| l.input).map(|v| v as i64),
            output: limit.and_then(|l| l.output).unwrap_or(0.0) as i64,
        },
    };
    let experimental = |default_variant| {
        let experimental = ModelExperimental { speed: input.speed, promotion: input.promotion, default_variant };
        (!experimental.is_empty()).then(|| Box::new(experimental))
    };
    let Some(package) = &route.package else {
        info.experimental = experimental(None);
        return info;
    };
    // A model with a package has variants: the ones it was given (a speed or mode takes its base model's), else those
    // its reasoning resolves to for that package. The route's own reasoning wins over the model's (2.6.7, #74258).
    let (reasoning, default) = match &route.reasoning {
        Some(own) => (&own.reasoning, own.default.as_ref()),
        None => (&model.reasoning, model.reasoning_default.as_ref()),
    };
    info.variants = match input.variants {
        Some(variants) => variants,
        None => {
            let own = std::mem::replace(&mut info.package, Some(package.clone()));
            let variants = variant::resolve(&info, &variant::supports(reasoning));
            info.package = own;
            variants
        }
    };
    info.experimental = experimental(default_variant(reasoning, default, &info.variants));
    info
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// The service tiers models.dev names, slowest first. Any other tier counts as faster than the standard one.
const TIERS: [&str; 5] = ["standby", "flex", "priority", "fast", "ultrafast"];
const SLOWER: [&str; 2] = ["standby", "flex"];

fn tier_rank(tier: &str) -> usize {
    TIERS.iter().position(|t| *t == tier).unwrap_or(TIERS.len())
}

/// `tierRequest`: how a model is asked for a service tier. The request code of each API puts the `serviceTier`
/// setting where that API reads it; the Messages API calls its fast tier a speed, and Converse only names Bedrock's
/// own tiers, read as one of a model's request fields.
fn tier_request(protocol: &str, tier: &str) -> (Option<Object>, Option<Object>) {
    let object = |value: Value| value.as_object().cloned();
    if protocol == "messages" && tier == "fast" {
        return (object(json!({"speed": "fast"})), None);
    }
    if protocol == "converse" && tier != "priority" && tier != "flex" {
        return (None, object(json!({"additionalModelRequestFields": {"service_tier": tier}})));
    }
    (object(json!({"serviceTier": tier})), None)
}

/// What one provider's model lists are built from.
struct BuildContext<'a> {
    provider_id: &'a str,
    defaults: &'a ProviderDefaults<'a>,
    sources: &'a [(SourceModel, Route)],
    /// Every model ID the provider lists: a tier never takes the ID of a real model.
    ids: &'a IndexSet<&'a str>,
    today: &'a str,
}

/// `build(speeds)` of `normalize`: one provider's models. Without `speeds` a model's modes are models of their own
/// and its service tiers add nothing (the list a release shows); with `speeds` each service tier is also a model of
/// its own ("gpt-5.5-fast"), marked as a speed of the model (the `model_speeds` list). The base models' dated cases
/// are collected once, with the first list: the speeds list has the same base models.
fn build_models(context: &BuildContext<'_>, speeds: bool, mut date_costs: Option<&mut Vec<DateCost>>) -> Vec<ModelInfo> {
    let BuildContext { provider_id, defaults, today, .. } = *context;
    let mut models = vec![];
    for (model, route) in context.sources {
        let base_cost = cost(model.cost.as_ref());
        let promotion = if speeds && date_costs.is_some() {
            None
        } else {
            base_promotion(provider_id, &model.id, model, &base_cost, today, date_costs.as_deref_mut())
        };
        let base = model_info(
            provider_id,
            defaults,
            model.id.clone(),
            model,
            route,
            ModelInput { cost: Some(base_cost.clone()), promotion, ..Default::default() },
        );
        if route.package.is_none() {
            models.push(base);
            continue;
        }
        let variants = base.variants.clone();
        models.push(base);
        let modes: Vec<(&String, SourceMode)> =
            model.modes.iter().flatten().filter_map(|(k, v)| d_mode(v).map(|m| (k, m))).collect();
        // Each service tier is a model of its own ("gpt-5.5-fast"), marked as a speed of this one. Only the request
        // code of an @opencode/ai package knows where a tier goes in the request.
        let mut tiers: Vec<&str> = if speeds && !is_aisdk(route.package.as_deref()) {
            model.service_tier.iter().flatten().map(String::as_str).collect()
        } else {
            vec![]
        };
        tiers.sort_by_key(|tier| tier_rank(tier));
        let speed = |name: &str, tier: &str| {
            speeds.then(|| ModelSpeed { base: model.id.clone(), id: name.to_string(), faster: !SLOWER.contains(&tier) })
        };
        for tier in &tiers {
            // A mode the catalog already lists for the tier keeps its ID ("oci-priority"), so saved IDs still work.
            // Otherwise "priority" is named for what people know it as: fast.
            let mode = modes.iter().find(|(key, options)| options.service_tier.as_deref().unwrap_or(key) == *tier);
            let name = match mode {
                Some((key, _)) => key.as_str(),
                None if *tier == "priority" && !tiers.contains(&"fast") => "fast",
                None => tier,
            };
            let speed_id = format!("{}-{name}", model.id);
            if context.ids.contains(speed_id.as_str()) {
                continue;
            }
            let priced = SourceMode { cost: mode.and_then(|(_, m)| m.cost.clone()), ..Default::default() };
            let Priced { cost, promotion } =
                mode_cost(provider_id, &speed_id, model, &base_cost, tier, &priced, today, date_costs.as_deref_mut());
            let (settings, body) = tier_request(&route.protocol, tier);
            models.push(model_info(
                provider_id,
                defaults,
                speed_id,
                model,
                route,
                ModelInput {
                    name: Some(format!("{} {}", model.name, capitalized(name))),
                    cost: Some(cost),
                    settings,
                    body,
                    variants: Some(variants.clone()),
                    speed: speed(name, tier),
                    promotion,
                    ..Default::default()
                },
            ));
        }
        // A mode says how to ask for it itself. models.dev keeps the modes of a service tier for versions that don't
        // read the tiers, so here they only add what the tiers don't cover, such as OpenAI's "pro".
        for (mode, options) in modes.iter().filter(|(mode, options)| !tiers.contains(&options.service_tier.as_deref().unwrap_or(mode))) {
            let mode_id = format!("{}-{mode}", model.id);
            let Priced { cost, promotion } =
                mode_cost(provider_id, &mode_id, model, &base_cost, mode, options, today, date_costs.as_deref_mut());
            models.push(model_info(
                provider_id,
                defaults,
                mode_id,
                model,
                route,
                ModelInput {
                    name: Some(format!("{} {}", model.name, capitalized(mode))),
                    cost: Some(cost),
                    headers: options.headers.clone(),
                    body: options.body.clone(),
                    variants: Some(variants.clone()),
                    speed: if TIERS.contains(&mode.as_str()) { speed(mode, mode) } else { None },
                    promotion,
                    ..Default::default()
                },
            ));
        }
    }
    models
}

/// `normalize(catalog)`: models.dev v2 (or v1, converted) providers → catalog snapshots, priced for today.
pub fn normalize(input: &Object) -> Vec<Snapshot> {
    normalize_at(input, &utc_day(), None)
}

/// `normalize(catalog, dateCosts)`: [`normalize`], with the prices that depend on the day left at their fallback and
/// collected in `date_costs` (applied for a day by [`apply_date_costs`]).
fn normalize_at(input: &Object, today: &str, mut date_costs: Option<&mut Vec<DateCost>>) -> Vec<Snapshot> {
    let converted;
    let catalog = if is_v1(input) {
        converted = to_v2(input);
        &converted
    } else {
        input
    };
    let mut failed: Vec<(String, String)> = vec![];
    let mut unknown: IndexSet<String> = IndexSet::new();
    let mut snapshots = vec![];
    let subscriptions: IndexMap<String, Vec<SubscriptionModel>> = OPENAI_SUBSCRIPTIONS
        .iter()
        .filter_map(|id| catalog.get(*id).and_then(subscription_models).map(|models| (id.to_string(), models)))
        .collect();
    for value in catalog.values() {
        let Some(item) = d_provider(value) else { continue };
        if OPENAI_SUBSCRIPTIONS.contains(&item.id.as_str()) {
            continue;
        }
        let provider_id = item.id.clone();
        let mut sources: Vec<(SourceModel, Route)> = vec![];
        for (key, value) in item.models {
            let model = match d_model(value) {
                Ok(model) => model,
                Err(issue) => {
                    failed.push((format!("{}/{key}", item.id), issue));
                    continue;
                }
            };
            // The fetch already asks for these types, but custom files and v1 catalogs may hold any type.
            if !TYPES.contains(&model.kind.as_str()) {
                continue;
            }
            if let Some(target) = route(&provider_id, &model, &mut unknown) {
                sources.push((model, target));
            }
        }
        if sources.is_empty() {
            continue;
        }
        // v2 lists APIs per model, so the provider defaults are what most of its models use. A model that
        // builds its own URL would inherit a provider baseURL, so then every model carries its own instead.
        let packaged: Vec<&Route> = sources.iter().map(|(_, r)| r).filter(|r| r.package.is_some()).collect();
        let packages: Vec<String> = packaged.iter().filter_map(|r| r.package.clone()).collect();
        let Some(package) = most_common(&packages) else { continue };
        let urls: Vec<Option<String>> = packaged.iter().map(|r| r.base_url.clone()).collect();
        let base_url = if urls.iter().all(Option::is_some) { most_common(&urls).flatten() } else { None };
        let info = ProviderInfo {
            id: provider_id.clone(),
            canonical: None,
            integration_id: None,
            name: item.name.clone(),
            activation: Activation::Auto,
            package: package.clone(),
            compatibility: None,
            settings: base_url.as_ref().map(|url| {
                let mut o = Object::new();
                o.insert("baseURL".into(), json!(url));
                o
            }),
            headers: None,
            body: None,
            experimental: None,
        };
        let defaults = ProviderDefaults { package: &package, base_url: base_url.as_deref() };
        let ids: IndexSet<&str> = sources.iter().map(|(model, _)| model.id.as_str()).collect();
        let context = BuildContext { provider_id: &provider_id, defaults: &defaults, sources: &sources, ids: &ids, today };
        let models = build_models(&context, false, date_costs.as_deref_mut());
        let speeds = build_models(&context, true, date_costs.as_deref_mut());
        // Only providers with a model served at other speeds carry the second list.
        let speeds = speeds.iter().any(|m| m.experimental.as_ref().is_some_and(|e| e.speed.is_some())).then_some(speeds);
        let subscriptions = (provider_id == "openai" && !subscriptions.is_empty()).then(|| subscriptions.clone());
        let (models, speeds) = (Arc::new(models), speeds.map(Arc::new));
        snapshots.push(Snapshot { info, models, speeds, environment: item.env.clone(), subscriptions });
    }
    if !failed.is_empty() {
        let models: Vec<&str> = failed.iter().take(10).map(|(m, _)| m.as_str()).collect();
        tracing::warn!(count = failed.len(), models = ?models, issue = %failed[0].1, "Skipped models.dev models that failed to parse");
    }
    if !unknown.is_empty() {
        tracing::debug!(entrypoints = ?unknown, "Skipped models.dev APIs with entrypoints this build doesn't have");
    }
    snapshots
}

/// One hidden subscription provider's models (`Subscription`): each listed model, then `<id>-<mode>` for its modes,
/// each with the model's modalities when they decode (2.6.4, #70811). `None` when the list doesn't decode.
fn subscription_models(value: &Value) -> Option<Vec<SubscriptionModel>> {
    let models = value.as_object()?.get("models")?.as_object()?;
    let mut out = vec![];
    for model in models.values() {
        let model = model.as_object()?;
        let id = model.get("id")?.as_str()?;
        let modes = match model.get("experimental") {
            None => None,
            Some(Value::Object(experimental)) => match experimental.get("modes") {
                None => None,
                Some(Value::Object(modes)) => Some(modes),
                Some(_) => return None,
            },
            Some(_) => return None,
        };
        // `decodeModalities`: both lists of strings, else none.
        let modalities = model.get("modalities").and_then(Value::as_object).and_then(|m| {
            let list = |key: &str| -> Option<Vec<String>> {
                m.get(key)?.as_array()?.iter().map(|v| v.as_str().map(String::from)).collect()
            };
            Some(model_modalities(&list("input")?, &list("output")?))
        });
        out.push(SubscriptionModel { id: id.to_string(), modalities: modalities.clone() });
        out.extend(
            modes.into_iter().flat_map(|m| m.keys()).map(|mode| SubscriptionModel { id: format!("{id}-{mode}"), modalities: modalities.clone() }),
        );
    }
    Some(out)
}

/// Decode `api.json` text as a JSON record.
pub fn decode_catalog(text: &str) -> Result<Object, String> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(o)) => Ok(o),
        Ok(_) => Err("Expected an object".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// `decodeSnapshot(text)`: decode and normalize a catalog text.
pub fn decode_snapshot(text: &str) -> Result<Vec<Snapshot>, String> {
    decode_catalog(text).map(|catalog| normalize(&catalog))
}

/// `decodeSnapshotForCompile(text)`: the normalized snapshots with the prices that depend on the day left at their
/// fallback, and those prices (`dateCosts`), as a compiled or cached snapshot stores them.
pub fn decode_snapshot_for_compile(text: &str) -> Result<(Vec<Snapshot>, Vec<DateCost>), String> {
    decode_catalog(text).map(|catalog| normalize_for_compile(&catalog))
}

/// [`normalize`] for a compiled or cached snapshot (`normalize(catalog, dateCosts)`).
pub fn normalize_for_compile(catalog: &Object) -> (Vec<Snapshot>, Vec<DateCost>) {
    let mut date_costs = vec![];
    let snapshots = normalize_at(catalog, &utc_day(), Some(&mut date_costs));
    (snapshots, date_costs)
}

/// Bedrock entries that require inference profiles on Bedrock Runtime.
pub const BEDROCK_PROFILE_ONLY_IDS: &[&str] = &[
    "amazon.nova-2-lite-v1:0",
    "anthropic.claude-fable-5",
    "anthropic.claude-fable-5-1",
    "anthropic.claude-haiku-4-5-20251001-v1:0",
    "anthropic.claude-haiku-5-5",
    "anthropic.claude-opus-4-1-20250805-v1:0",
    "anthropic.claude-opus-4-5-20251101-v1:0",
    "anthropic.claude-opus-4-7",
    "anthropic.claude-opus-4-8",
    "anthropic.claude-opus-5",
    "anthropic.claude-sonnet-4-5-20250929-v1:0",
    "anthropic.claude-sonnet-5",
    "anthropic.claude-sonnet-5-5",
    "deepseek.r1-v1:0",
    "meta.llama4-maverick-17b-instruct-v1:0",
    "meta.llama4-scout-17b-instruct-v1:0",
    "mistral.pixtral-large-2502-v1:0",
    "writer.palmyra-x4-v1:0",
    "writer.palmyra-x5-v1:0",
];

/// Providers replaced by canonical Azure / Google Vertex.
pub const DROPPED_PROVIDERS: &[&str] = &["azure-cognitive-services", "google-vertex-anthropic"];

/// `snapshots(data)` of the models.dev plugin: drop legacy aliases, deprecated and Bedrock profile-only
/// models, and chat models without text. Non-chat models are kept for lookups; the model service never
/// offers them for sessions.
pub fn filter_snapshots(data: &[Snapshot]) -> Vec<Snapshot> {
    data.iter()
        .filter(|p| !DROPPED_PROVIDERS.contains(&p.info.id.as_str()))
        .map(|p| Snapshot {
            info: p.info.clone(),
            environment: p.environment.clone(),
            subscriptions: p.subscriptions.clone(),
            // Read through [`view`] first, which leaves no second list.
            speeds: None,
            models: {
                let keep = |m: &ModelInfo| {
                    m.status != ModelStatus::Deprecated
                        && (m.kind.as_deref().unwrap_or("chat") != "chat" || supports_text(&m.capabilities))
                        && !(p.info.id == "amazon-bedrock" && BEDROCK_PROFILE_ONLY_IDS.contains(&m.model_id.as_str()))
                };
                // A list that loses nothing is shared rather than copied.
                if p.models.iter().all(keep) {
                    p.models.clone()
                } else {
                    Arc::new(p.models.iter().filter(|m| keep(m)).cloned().collect())
                }
            },
        })
        .collect()
}

/// `ModelsDev.CompiledSnapshot`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct CompiledSnapshot {
    /// Base64 of the gzipped JSON of the normalized snapshots.
    pub base: String,
    /// The prices that depend on the day.
    #[serde(rename = "dateCosts")]
    pub date_costs: Vec<DateCost>,
}

/// `ModelsDev.DateCost`: a model whose price depends on the day. Its compiled cost is the fallback; the first case
/// with no date, or whose dates hold today, replaces it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DateCost {
    #[serde(rename = "providerID")]
    pub provider_id: String,
    #[serde(rename = "modelID")]
    pub model_id: String,
    pub cases: Vec<DateCase>,
}

/// One case of a [`DateCost`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DateCase {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<DateRange>,
    pub cost: Vec<Cost>,
    /// The promotion while this case holds (2.5.1): its price against the regular one, and until when.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promotion: Option<ModelPromotion>,
}

/// ISO dates (`YYYY-MM-DD`), which compare as strings.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DateRange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lte: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gte: Option<String>,
}

impl DateRange {
    /// `matchesDate(date, today)`.
    fn matches(&self, today: &str) -> bool {
        self.lt.as_deref().is_none_or(|d| today < d)
            && self.lte.as_deref().is_none_or(|d| today <= d)
            && self.gt.as_deref().is_none_or(|d| today > d)
            && self.gte.as_deref().is_none_or(|d| today >= d)
    }
}

/// A normalized snapshot as JSON (`ModelsDev.Snapshot`).
#[derive(serde::Serialize, serde::Deserialize)]
struct SnapshotJson {
    info: ProviderInfo,
    models: Arc<Vec<ModelInfo>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    speeds: Option<Arc<Vec<ModelInfo>>>,
    environment: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subscriptions: Option<IndexMap<String, Vec<SubscriptionModel>>>,
}

/// `gzipJson(snapshots)`: the base64 of the gzipped JSON of normalized snapshots.
pub fn gzip_snapshots(snapshots: &[Snapshot]) -> Result<String, String> {
    use base64::Engine;
    use std::io::Write;
    let items: Vec<SnapshotJson> = snapshots
        .iter()
        .map(|s| SnapshotJson {
            info: s.info.clone(),
            models: s.models.clone(),
            speeds: s.speeds.clone(),
            environment: s.environment.clone(),
            subscriptions: s.subscriptions.clone(),
        })
        .collect();
    let text = serde_json::to_vec(&items).map_err(|e| e.to_string())?;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&text).map_err(|e| e.to_string())?;
    let bytes = encoder.finish().map_err(|e| e.to_string())?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// `gunzipJson(base)`: the normalized snapshots gzipped in `base`. An error when it isn't base64, gzip, or the JSON of
/// snapshots (`isSnapshotArray`, which ocd checks down to each model).
pub fn gunzip_snapshots(input: &str) -> Result<Vec<Snapshot>, String> {
    use base64::Engine;
    use std::io::Read;
    // `Buffer.from(input, "base64")` (#68761) skips what isn't base64; the payloads ocd reads are padded base64.
    let bytes = base64::engine::general_purpose::STANDARD.decode(input).map_err(|e| e.to_string())?;
    let mut text = String::new();
    flate2::read::GzDecoder::new(bytes.as_slice()).read_to_string(&mut text).map_err(|e| e.to_string())?;
    let items: Vec<SnapshotJson> = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(items
        .into_iter()
        .map(|s| Snapshot {
            info: s.info,
            models: compact(s.models),
            speeds: s.speeds.map(compact),
            environment: s.environment,
            subscriptions: s.subscriptions,
        })
        .collect())
}

/// A decoded list without the spare capacity JSON decoding leaves in it, which is a large part of the catalog.
fn compact(mut models: Arc<Vec<ModelInfo>>) -> Arc<Vec<ModelInfo>> {
    if let Some(list) = Arc::get_mut(&mut models) {
        list.shrink_to_fit();
        for model in list.iter_mut() {
            model.variants.shrink_to_fit();
            model.cost.shrink_to_fit();
        }
    }
    models
}

/// `promoted(experimental, promotion)`: the day's promotion, if any, in place of the one a model had.
fn promoted(experimental: Option<Box<ModelExperimental>>, promotion: Option<ModelPromotion>) -> Option<Box<ModelExperimental>> {
    let mut next = experimental.unwrap_or_default();
    next.promotion = promotion;
    (!next.is_empty()).then_some(next)
}

/// `applyDateCosts(snapshots, overrides, today)`: each dated model's price and promotion for `today`, in both lists.
/// The last override listed for a model wins.
pub fn apply_date_costs(mut snapshots: Vec<Snapshot>, overrides: &[DateCost], today: &str) -> Vec<Snapshot> {
    let mut by_provider: IndexMap<&str, IndexMap<&str, &DateCase>> = IndexMap::new();
    for item in overrides {
        let Some(matched) = item.cases.iter().find(|c| c.date.as_ref().is_none_or(|d| d.matches(today))) else { continue };
        by_provider.entry(item.provider_id.as_str()).or_default().insert(item.model_id.as_str(), matched);
    }
    for snapshot in &mut snapshots {
        let Some(models) = by_provider.get(snapshot.info.id.as_str()) else { continue };
        let priced = |list: &mut Vec<ModelInfo>| {
            for model in list.iter_mut() {
                if let Some(updated) = models.get(model.id.as_str()) {
                    model.cost = updated.cost.clone();
                    model.experimental = promoted(model.experimental.take(), updated.promotion.clone());
                }
            }
        };
        priced(Arc::make_mut(&mut snapshot.models));
        if let Some(speeds) = snapshot.speeds.as_mut() {
            priced(Arc::make_mut(speeds));
        }
    }
    snapshots
}

/// `view(snapshots, speeds, promotions)`: one cached catalog serves every view. With `speeds` (`model_speeds`) a
/// provider's models are the list that offers its service tiers as speeds of a model; without `promotions`
/// (`model_promotions`) no model says it is on offer. The second list is dropped either way.
pub fn view(snapshots: &[Snapshot], speeds: bool, promotions: bool) -> Vec<Snapshot> {
    snapshots
        .iter()
        .map(|snapshot| {
            let listed = match (&snapshot.speeds, speeds) {
                (Some(models), true) => models,
                _ => &snapshot.models,
            };
            let on_offer = |model: &ModelInfo| model.experimental.as_ref().is_some_and(|e| e.promotion.is_some());
            // The view shares the catalog's list unless a promotion has to be taken off a model.
            let models = if promotions || !listed.iter().any(on_offer) {
                listed.clone()
            } else {
                Arc::new(
                    listed
                        .iter()
                        .map(|model| {
                            let mut model = model.clone();
                            if on_offer(&model) {
                                model.experimental = promoted(model.experimental.take(), None);
                            }
                            model
                        })
                        .collect(),
                )
            };
            Snapshot {
                info: snapshot.info.clone(),
                models,
                speeds: None,
                environment: snapshot.environment.clone(),
                subscriptions: snapshot.subscriptions.clone(),
            }
        })
        .collect()
}

/// `decodeCompiledSnapshot(compiled, today)`: the snapshots with the dated prices for `today` (`YYYY-MM-DD`).
pub fn decode_compiled_snapshot(compiled: &CompiledSnapshot, today: &str) -> Result<Vec<Snapshot>, String> {
    Ok(apply_date_costs(gunzip_snapshots(&compiled.base)?, &compiled.date_costs, today))
}

/// The current UTC day (`utcDay()`).
pub fn utc_day() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

/// The decoded bundled catalog, for one UTC day (dated prices change at midnight UTC).
static BUNDLED: std::sync::Mutex<Option<(String, Arc<Vec<Snapshot>>)>> = std::sync::Mutex::new(None);

/// The bundled catalog ([`COMPILED`]), decoded once per UTC day (`bundledSnapshot`).
pub fn bundled() -> Arc<Vec<Snapshot>> {
    let day = utc_day();
    // Decoded under the lock: callers that race wait for the one decode rather than each holding a copy of the
    // catalog. Callers are on the blocking pool ([`off_worker`]).
    let mut cache = BUNDLED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cached_day, value)) = cache.as_ref()
        && *cached_day == day
    {
        return value.clone();
    }
    let decoded = Arc::new(
        serde_json::from_str::<CompiledSnapshot>(COMPILED)
            .map_err(|e| e.to_string())
            .and_then(|compiled| decode_compiled_snapshot(&compiled, &day))
            .unwrap_or_else(|e| {
                tracing::warn!(cause = %e, "Failed to decode the bundled models.dev catalog");
                vec![]
            }),
    );
    *cache = Some((day, decoded.clone()));
    decoded
}

/// Runs catalog decoding or normalizing on the blocking pool. The catalog is megabytes of JSON: on a runtime
/// worker that work (seconds in a debug build) stalls the server's other requests, such as a TUI's first reads of
/// the session it opens, until a location's boot has its models. `None` when the runtime shuts down meanwhile.
async fn off_worker<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let span = tracing::Span::current();
    match tokio::task::spawn_blocking(move || span.in_scope(work)).await {
        Ok(value) => Some(value),
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(_) => None,
    }
}

const CANCELLED: &str = "models.dev catalog work cancelled";

/// [`decode_catalog`] off the runtime's workers.
async fn decode_off_worker(text: String) -> Result<Object, ModelsDevError> {
    off_worker(move || decode_catalog(&text)).await.unwrap_or_else(|| Err(CANCELLED.into())).map_err(ModelsDevError)
}


// ---------------------------------------------------------------------------------------------
// Cache + HTTP abstractions
// ---------------------------------------------------------------------------------------------

/// KV storage for the cached catalog (`KV.Service`; SQLite `kv` table in production).
#[async_trait]
pub trait CatalogCache: Send + Sync {
    async fn get(&self, key: &str) -> Option<Value>;
    async fn set(&self, key: &str, value: Value) -> Result<(), String>;
    async fn remove(&self, key: &str);
}

/// In-memory cache.
#[derive(Default)]
pub struct MemoryCache {
    pub values: parking_lot::Mutex<IndexMap<String, Value>>,
}

#[async_trait]
impl CatalogCache for MemoryCache {
    async fn get(&self, key: &str) -> Option<Value> {
        self.values.lock().get(key).cloned()
    }
    async fn set(&self, key: &str, value: Value) -> Result<(), String> {
        self.values.lock().insert(key.to_string(), value);
        Ok(())
    }
    async fn remove(&self, key: &str) {
        self.values.lock().shift_remove(key);
    }
}

/// A raw HTTP response.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
    /// The `ETag` response header.
    pub etag: Option<String>,
}

/// `GET url` with a `User-Agent` header and, when given, `If-None-Match` (one attempt; retries are
/// applied by [`ModelsDev`]).
#[async_trait]
pub trait HttpGet: Send + Sync {
    async fn get(&self, url: &str, user_agent: &str, if_none_match: Option<&str>) -> Result<HttpResponse, String>;
}

/// reqwest-backed [`HttpGet`].
pub struct ReqwestGet(pub reqwest::Client);

impl Default for ReqwestGet {
    fn default() -> Self {
        Self(oc_util::http::client())
    }
}

#[async_trait]
impl HttpGet for ReqwestGet {
    async fn get(&self, url: &str, user_agent: &str, if_none_match: Option<&str>) -> Result<HttpResponse, String> {
        let mut request = self.0.get(url).header("User-Agent", user_agent);
        if let Some(etag) = if_none_match {
            request = request.header("If-None-Match", etag);
        }
        for (k, v) in oc_util::trace::headers() {
            request = request.header(k, v);
        }
        let response = request.send().await.map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        let etag = response.headers().get("etag").and_then(|v| v.to_str().ok()).map(String::from);
        let body = response.text().await.map_err(|e| e.to_string())?;
        Ok(HttpResponse { status, body, etag })
    }
}

/// `ModelsDev.Options`.
#[derive(Debug, Clone)]
pub struct ModelsDevOptions {
    /// Source origin (`OPENCODE_MODELS_URL`); empty → default.
    pub url: Option<String>,
    /// Local `api.json` override (`OPENCODE_MODELS_PATH`).
    pub file: Option<PathBuf>,
    /// Network fetch enabled (`!OPENCODE_DISABLE_MODELS_FETCH`).
    pub fetch: bool,
    /// Use the bundled snapshot as boot floor.
    pub snapshot: bool,
    /// `opencode/<channel>/<version>/<name>`.
    pub user_agent: String,
    /// `App.version`, written with the cached catalog (2.4.6, #68631): a row or meta written by another version is
    /// evicted or ignored, since its normalization may differ. `"unknown"` as in upstream's tests.
    pub version: String,
}

impl Default for ModelsDevOptions {
    fn default() -> Self {
        Self {
            url: None,
            file: None,
            fetch: true,
            snapshot: true,
            user_agent: "opencode/unknown/unknown/opencode".into(),
            version: "unknown".into(),
        }
    }
}

fn env_truthy(value: Option<String>) -> bool {
    value.map(|v| v == "1" || v.to_lowercase() == "true").unwrap_or(false)
}

impl ModelsDevOptions {
    /// Options from `OPENCODE_MODELS_URL`, `OPENCODE_MODELS_PATH`, `OPENCODE_DISABLE_MODELS_FETCH`.
    pub fn from_env(user_agent: impl Into<String>) -> Self {
        Self {
            url: std::env::var("OPENCODE_MODELS_URL").ok(),
            file: std::env::var("OPENCODE_MODELS_PATH").ok().map(PathBuf::from),
            fetch: !env_truthy(std::env::var("OPENCODE_DISABLE_MODELS_FETCH").ok()),
            snapshot: true,
            user_agent: user_agent.into(),
            version: "unknown".into(),
        }
    }

    /// The version the cached catalog is fenced by ([`ModelsDevOptions::version`]).
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    pub fn source(&self) -> &str {
        match self.url.as_deref() {
            Some(u) if !u.is_empty() => u,
            _ => DEFAULT_SOURCE,
        }
    }
}

/// `App.useragent`.
pub fn user_agent(channel: &str, version: &str, name: &str) -> String {
    format!("opencode/{channel}/{version}/{name}")
}

/// Fetch / populate failure.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct ModelsDevError(pub String);

/// The stored check state (`CacheMeta`): when the catalog was last checked, its digest, `ETag` and the version that
/// wrote it.
#[derive(Debug, Clone)]
struct Meta {
    updated_at: f64,
    digest: Option<String>,
    etag: Option<String>,
    version: Option<String>,
}

fn decode_meta(value: &Value) -> Option<Meta> {
    let o = value.as_object()?;
    let text = |key: &str| match o.get(key) {
        None => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        Some(_) => None,
    };
    Some(Meta { updated_at: o.get("updatedAt")?.as_f64()?, digest: text("digest")?, etag: text("etag")?, version: text("version")? })
}

/// `metaEntry(updatedAt, version, digest, etag)`.
fn meta_value(meta: &Meta) -> Value {
    let mut value = Object::new();
    value.insert("updatedAt".into(), crate::json::num(meta.updated_at));
    if let Some(version) = &meta.version {
        value.insert("version".into(), json!(version));
    }
    if let Some(digest) = meta.digest.as_deref().filter(|d| !d.is_empty()) {
        value.insert("digest".into(), json!(digest));
    }
    if let Some(etag) = meta.etag.as_deref().filter(|e| !e.is_empty()) {
        value.insert("etag".into(), json!(etag));
    }
    Value::Object(value)
}

/// A cached catalog row (`Cache`, 2.4.6): `{updatedAt, digest?, etag?, version, base, dateCosts}`, `base` the base64 of
/// the gzipped normalized snapshots.
struct CacheRow {
    version: String,
    base: String,
    date_costs: Vec<DateCost>,
}

fn decode_row(value: &Value) -> Option<CacheRow> {
    let meta = decode_meta(value)?;
    let o = value.as_object()?;
    Some(CacheRow {
        version: meta.version?,
        base: o.get("base")?.as_str()?.to_string(),
        date_costs: serde_json::from_value(o.get("dateCosts")?.clone()).ok()?,
    })
}

/// A catalog normalized for the cache: the snapshots and their dated prices, and `base` to store.
type Compiled = (Vec<Snapshot>, Vec<DateCost>, Result<String, String>);

/// [`normalize_for_compile`] and [`gzip_snapshots`] off the runtime's workers.
async fn compile_off_worker(catalog: Object) -> Result<Compiled, ModelsDevError> {
    off_worker(move || {
        let (snapshots, date_costs) = normalize_for_compile(&catalog);
        let base = gzip_snapshots(&snapshots);
        (snapshots, date_costs, base)
    })
    .await
    .ok_or_else(|| ModelsDevError(CANCELLED.into()))
}

fn now_ms() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64
}

/// Transient statuses retried by `HttpClient.retryTransient`.
fn transient(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}

/// A failed fetch: the non-2xx status when the server answered.
struct FetchError {
    status: Option<u16>,
    message: String,
}

impl From<FetchError> for ModelsDevError {
    fn from(error: FetchError) -> Self {
        ModelsDevError(error.message)
    }
}

/// The models.dev service: memoized catalog, cache, refresh.
pub struct ModelsDev {
    options: ModelsDevOptions,
    cache: Arc<dyn CatalogCache>,
    http: Arc<dyn HttpGet>,
    key: String,
    meta_key: String,
    memo: parking_lot::Mutex<Option<Arc<Vec<Snapshot>>>>,
    /// The views read from the memoized catalog ([`view`]), by `speeds * 2 + promotions`, each with the catalog it was
    /// made from.
    views: parking_lot::Mutex<[Option<(Arc<Vec<Snapshot>>, Arc<Vec<Snapshot>>)>; 4]>,
    /// A refreshed catalog handed straight to the next read, without rereading KV or normalizing again
    /// (`memory.pending`): its snapshots and dated prices.
    pending: parking_lot::Mutex<Option<(Vec<Snapshot>, Vec<DateCost>)>>,
    /// The check state while KV rejects the catalog (`memory.meta`), so refreshes keep working.
    meta: parking_lot::Mutex<Option<Meta>>,
    /// Bumped (under `memo`) by every [`ModelsDev::invalidate`], so a read that began before one is not memoized.
    generation: std::sync::atomic::AtomicU64,
    populating: tokio::sync::Mutex<()>,
    lock: tokio::sync::Mutex<()>,
    /// The startup cleanup of the cache rows of earlier formats (done once, before the first read).
    started: tokio::sync::OnceCell<()>,
    events: tokio::sync::broadcast::Sender<()>,
    /// Set by [`ModelsDev::refresh_on_first_use`]: the service starts its refresh loop when it is first used.
    lazy_refresh: parking_lot::Mutex<Option<std::sync::Weak<ModelsDev>>>,
    /// Milliseconds added to the clock the cache's check times are read and written with (tests only, like upstream's
    /// `TestClock.adjust`).
    skew: std::sync::atomic::AtomicU64,
    /// The service itself, once shared ([`ModelsDev::refresh_on_first_use`], [`ModelsDev::spawn_refresh_loop`]), so a
    /// cache repair can start a refresh of its own.
    this: parking_lot::Mutex<Option<std::sync::Weak<ModelsDev>>>,
    /// A cache repair waiting for the read that found the malformed row to serve the bundled catalog first.
    repair: std::sync::atomic::AtomicBool,
}

impl ModelsDev {
    pub fn new(options: ModelsDevOptions, cache: Arc<dyn CatalogCache>, http: Arc<dyn HttpGet>) -> Self {
        let key = cache_key(options.source());
        let meta_key = format!("{key}:meta");
        let (events, _) = tokio::sync::broadcast::channel(16);
        Self {
            options,
            cache,
            http,
            key,
            meta_key,
            memo: parking_lot::Mutex::new(None),
            views: parking_lot::Mutex::new([None, None, None, None]),
            pending: parking_lot::Mutex::new(None),
            meta: parking_lot::Mutex::new(None),
            generation: std::sync::atomic::AtomicU64::new(0),
            populating: tokio::sync::Mutex::new(()),
            lock: tokio::sync::Mutex::new(()),
            started: tokio::sync::OnceCell::new(),
            events,
            lazy_refresh: parking_lot::Mutex::new(None),
            skew: std::sync::atomic::AtomicU64::new(0),
            this: parking_lot::Mutex::new(None),
            repair: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Production service with the reqwest client.
    pub fn with_reqwest(options: ModelsDevOptions, cache: Arc<dyn CatalogCache>) -> Self {
        Self::new(options, cache, Arc::new(ReqwestGet::default()))
    }

    pub fn cache_key(&self) -> &str {
        &self.key
    }

    /// Move the service's clock forward (tests only, like upstream's `TestClock.adjust`).
    #[doc(hidden)]
    pub fn advance_clock(&self, by: Duration) {
        self.skew.fetch_add(by.as_millis() as u64, std::sync::atomic::Ordering::SeqCst);
    }

    /// `Clock.currentTimeMillis`.
    fn now(&self) -> f64 {
        now_ms() + self.skew.load(std::sync::atomic::Ordering::SeqCst) as f64
    }

    pub fn options(&self) -> &ModelsDevOptions {
        &self.options
    }

    /// `ModelsDev.Event.Refreshed` notifications.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.events.subscribe()
    }

    /// Free the multi-MB rows cached under earlier keys (done when the service is built upstream, here before its
    /// first use).
    async fn start(&self) {
        self.started
            .get_or_init(|| async {
                for legacy in legacy_cache_keys(&self.key) {
                    self.cache.remove(&legacy).await;
                    self.cache.remove(&format!("{legacy}:meta")).await;
                }
            })
            .await;
    }

    /// `evictCache`.
    async fn evict(&self) {
        self.cache.remove(&self.key).await;
        self.cache.remove(&self.meta_key).await;
    }

    /// `consumePending`: the refreshed catalog, priced for today.
    fn consume_pending(&self) -> Option<Vec<Snapshot>> {
        let (snapshots, date_costs) = self.pending.lock().take()?;
        Some(apply_date_costs(snapshots, &date_costs, &utc_day()))
    }

    /// `loadFromCache`: the cached snapshots priced for today. A row this version didn't write, or one that doesn't
    /// decode, gunzip or hold snapshots, is evicted. 2.6.4 (#70271): a row that isn't a catalog at all (missing or not
    /// JSON) while check metadata is stored is evicted with that metadata, and a forced refresh repairs it while the
    /// bundled catalog is served, since the startup refresh may already have trusted that metadata.
    async fn load_from_cache(&self) -> Option<Vec<Snapshot>> {
        enum Loaded {
            Snapshots(Vec<Snapshot>),
            /// Another version's row, or one whose snapshots don't gunzip or decode.
            Stale,
            /// No catalog row at all (missing, not JSON, not a cache row).
            Invalid { present: bool },
        }
        let value = self.cache.get(&self.key).await;
        let version = self.options.version.clone();
        let loaded = off_worker(move || {
            let Some(row) = value.as_ref().and_then(decode_row) else { return Loaded::Invalid { present: value.is_some() } };
            if row.version != version {
                return Loaded::Stale;
            }
            match gunzip_snapshots(&row.base) {
                Ok(snapshots) => Loaded::Snapshots(apply_date_costs(snapshots, &row.date_costs, &utc_day())),
                Err(_) => Loaded::Stale,
            }
        })
        .await?;
        match loaded {
            Loaded::Snapshots(snapshots) => Some(snapshots),
            Loaded::Stale => {
                self.evict().await;
                None
            }
            Loaded::Invalid { present } => {
                let meta = self.cache.get(&self.meta_key).await;
                if !present && meta.is_none() {
                    return None;
                }
                self.evict().await;
                if meta.is_some() && self.options.fetch && self.options.snapshot {
                    self.repair.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                None
            }
        }
    }

    /// `GET <source><path>`: 2 retries on transport errors / transient statuses (jittered exponential
    /// backoff from 200 ms), non-2xx fails, everything within 10 s.
    async fn fetch_path(&self, path: &str, etag: Option<&str>) -> Result<HttpResponse, FetchError> {
        let url = format!("{}{path}", self.options.source());
        let attempt = async {
            let mut delay = 200.0f64;
            let mut retries = 0;
            loop {
                let result = self.http.get(&url, &self.options.user_agent, etag).await;
                let retry = match &result {
                    Err(_) => true,
                    Ok(r) => transient(r.status),
                };
                if retry && retries < 2 {
                    retries += 1;
                    let jitter = 0.8 + rand::random::<f64>() * 0.4;
                    tokio::time::sleep(Duration::from_millis((delay * jitter) as u64)).await;
                    delay *= 2.0;
                    continue;
                }
                let response = result.map_err(|message| FetchError { status: None, message })?;
                if !(200..300).contains(&response.status) {
                    return Err(FetchError {
                        status: Some(response.status),
                        message: format!("StatusCode: non 2xx status code ({} GET {url})", response.status),
                    });
                }
                return Ok(response);
            }
        };
        tokio::time::timeout(FETCH_TIMEOUT, attempt)
            .await
            .map_err(|_| FetchError { status: None, message: "Request timed out".into() })?
    }

    /// `fetchApi(etag)`: the v2 catalog; a custom mirror that has none (404) may serve the v1 catalog,
    /// which is converted when decoded.
    async fn fetch_api(&self, etag: Option<&str>) -> Result<HttpResponse, FetchError> {
        match self.fetch_path(CATALOG_PATH, etag).await {
            Err(FetchError { status: Some(404), .. }) if self.options.source() != DEFAULT_SOURCE => {
                self.fetch_path("/api.json", etag).await
            }
            other => other,
        }
    }

    /// `writeCache`. Best-effort: a cache-write failure never fails the catalog; the check state is then kept in memory
    /// and a boot without a cache hit just refetches.
    async fn write_cache(&self, base: Result<String, String>, date_costs: &[DateCost], etag: Option<&str>, digest: &str) {
        let entry = Meta {
            updated_at: self.now(),
            digest: Some(digest.to_string()),
            etag: etag.map(String::from),
            version: Some(self.options.version.clone()),
        };
        let result = async {
            let row = json!({
                "updatedAt": crate::json::num(entry.updated_at),
                "digest": digest,
                "version": self.options.version,
                "base": base?,
                "dateCosts": date_costs,
            });
            self.cache.set(&self.key, row).await?;
            self.cache.set(&self.meta_key, meta_value(&entry)).await
        }
        .await;
        *self.meta.lock() = match result {
            Ok(()) => None,
            Err(cause) => {
                tracing::warn!(cause = %cause, "Failed to cache models.dev catalog");
                Some(entry)
            }
        };
    }

    async fn populate(&self) -> Result<Arc<Vec<Snapshot>>, ModelsDevError> {
        if let Some(file) = &self.options.file {
            if let Ok(text) = tokio::fs::read_to_string(file).await {
                if let Some(Ok(snapshots)) = off_worker(move || decode_snapshot(&text)).await {
                    return Ok(Arc::new(snapshots));
                }
            }
        }
        let use_kv = self.options.file.is_none();
        if use_kv {
            if let Some(pending) = self.consume_pending() {
                return Ok(Arc::new(pending));
            }
            if let Some(cached) = self.load_from_cache().await {
                return Ok(Arc::new(cached));
            }
        }
        if self.options.snapshot {
            // Shared with the bundled catalog's own cache rather than copied.
            return off_worker(bundled).await.ok_or_else(|| ModelsDevError(CANCELLED.into()));
        }
        if !self.options.fetch {
            return Ok(Arc::new(vec![]));
        }
        let _guard = self.lock.lock().await;
        if use_kv {
            if let Some(stored) = self.consume_pending() {
                return Ok(Arc::new(stored));
            }
            if let Some(stored) = self.load_from_cache().await {
                return Ok(Arc::new(stored));
            }
        }
        let response = self.fetch_api(None).await?;
        let catalog = decode_off_worker(response.body.clone()).await?;
        // 2.4.5 (#67387): an empty catalog is never cached.
        if catalog.is_empty() {
            return Ok(Arc::new(vec![]));
        }
        let digest = body_digest(&response.body);
        let (snapshots, date_costs, base) = compile_off_worker(catalog).await?;
        self.write_cache(base, &date_costs, response.etag.as_deref(), &digest).await;
        Ok(Arc::new(apply_date_costs(snapshots, &date_costs, &utc_day())))
    }

    /// The catalog as a release shows it (`get()`): without speeds or promotions.
    pub async fn get(&self) -> Result<Arc<Vec<Snapshot>>, ModelsDevError> {
        self.get_view(false, false).await
    }

    /// `get(speeds, promotions)`: the memoized catalog read through [`view`]. `speeds` (`model_speeds`) also lists each
    /// of a model's service tiers as a model of its own, marked as a speed of it; `promotions` (`model_promotions`)
    /// keeps what models.dev says a model is on offer at.
    pub async fn get_view(&self, speeds: bool, promotions: bool) -> Result<Arc<Vec<Snapshot>>, ModelsDevError> {
        let catalog = self.catalog().await?;
        let index = usize::from(speeds) * 2 + usize::from(promotions);
        if let Some((source, value)) = &self.views.lock()[index]
            && Arc::ptr_eq(source, &catalog)
        {
            return Ok(value.clone());
        }
        let source = catalog.clone();
        let value = off_worker(move || Arc::new(view(&source, speeds, promotions)))
            .await
            .ok_or_else(|| ModelsDevError(CANCELLED.into()))?;
        self.views.lock()[index] = Some((catalog, value.clone()));
        Ok(value)
    }

    /// The memoized catalog with both lists (single-flight; failures are not memoized).
    pub async fn catalog(&self) -> Result<Arc<Vec<Snapshot>>, ModelsDevError> {
        self.start().await;
        self.start_pending_refresh();
        if let Some(value) = self.memo.lock().clone() {
            return Ok(value);
        }
        let _flight = self.populating.lock().await;
        loop {
            if let Some(value) = self.memo.lock().clone() {
                return Ok(value);
            }
            let generation = self.generation.load(std::sync::atomic::Ordering::SeqCst);
            let value = self.populate().await;
            // The repair's forced refresh starts once the bundled catalog serves (2.6.4, #70271).
            let repair = self.repair.swap(false, std::sync::atomic::Ordering::SeqCst);
            let value = match value {
                Ok(value) => value,
                Err(error) => {
                    self.start_repair(repair);
                    return Err(error);
                }
            };
            let mut memo = self.memo.lock();
            if self.generation.load(std::sync::atomic::Ordering::SeqCst) == generation {
                *memo = Some(value.clone());
                drop(memo);
                self.start_repair(repair);
                return Ok(value);
            }
            drop(memo);
            self.start_repair(repair);
            // A refresh replaced the catalog while this read decoded the previous one: read it again.
        }
    }

    /// Drop the memoized catalog.
    pub fn invalidate(&self) {
        let mut memo = self.memo.lock();
        *memo = None;
        self.generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// `refresh(force)`: skip a fresh check (< 5 min) unless forced, revalidate with the stored `ETag`,
    /// and treat a 304 or a byte-identical body as unchanged (only the check time is recorded). The check state of
    /// another version is ignored. Errors are logged (`"Failed to fetch models.dev"`) and ignored. Returns whether
    /// the catalog changed.
    pub async fn refresh(&self, force: bool) -> bool {
        self.start().await;
        let _guard = self.lock.lock().await;
        let result: Result<bool, ModelsDevError> = async {
            let memory = self.meta.lock().clone();
            let stored = match memory {
                Some(meta) => Some(meta),
                None => {
                    let kv = match self.cache.get(&self.meta_key).await {
                        Some(meta) => decode_meta(&meta),
                        None => self.cache.get(&self.key).await.as_ref().and_then(decode_meta),
                    };
                    kv.filter(|meta| meta.version.as_deref() == Some(self.options.version.as_str()))
                }
            };
            if !force
                && let Some(stored) = &stored
                && self.now() - stored.updated_at < TTL.as_millis() as f64
            {
                return Ok(false);
            }
            // Only revalidate with the ETag when a digest backs the cached body, so a 304 can't preserve an empty
            // cache (2.4.5).
            let etag = if force { None } else { stored.as_ref().filter(|s| s.digest.is_some()).and_then(|s| s.etag.as_deref()) };
            let response = match self.fetch_api(etag).await {
                Ok(response) => Some(response),
                Err(FetchError { status: Some(304), .. }) => None,
                Err(error) => return Err(error.into()),
            };
            let digest = response.as_ref().map(|r| body_digest(&r.body));
            // models.dev rarely changes between polls; skip invalidation and the Refreshed event for an
            // unchanged catalog so downstream provider/model update listeners stay quiet.
            if !force
                && let Some(stored) = &stored
                && (response.is_none() || stored.digest == digest)
            {
                *self.pending.lock() = None;
                let entry = Meta {
                    updated_at: self.now(),
                    digest: stored.digest.clone(),
                    etag: response.as_ref().and_then(|r| r.etag.clone()).or_else(|| stored.etag.clone()),
                    version: Some(self.options.version.clone()),
                };
                {
                    let mut memory = self.meta.lock();
                    if memory.is_some() {
                        *memory = Some(entry);
                        return Ok(false);
                    }
                }
                if let Err(cause) = self.cache.set(&self.meta_key, meta_value(&entry)).await {
                    tracing::warn!(cause = %cause, "Failed to cache models.dev metadata");
                }
                return Ok(false);
            }
            let (Some(response), Some(digest)) = (response, digest) else { return Ok(false) };
            let catalog = decode_off_worker(response.body.clone()).await?;
            if catalog.is_empty() {
                tracing::warn!("Ignored empty models.dev catalog");
                return Ok(false);
            }
            let (snapshots, date_costs, base) = compile_off_worker(catalog).await?;
            self.write_cache(base, &date_costs, response.etag.as_deref(), &digest).await;
            *self.pending.lock() = Some((snapshots, date_costs));
            self.invalidate();
            let _ = self.events.send(());
            Ok(true)
        }
        .await;
        match result {
            Ok(changed) => changed,
            Err(cause) => {
                tracing::error!(cause = %cause, "Failed to fetch models.dev");
                false
            }
        }
    }

    /// Start the refresh loop when the service is first used, like upstream's lazily built `ModelsDev`
    /// layer, which forks its refresh when the first location needs the catalog.
    pub fn refresh_on_first_use(self: &Arc<Self>) {
        *self.lazy_refresh.lock() = Some(Arc::downgrade(self));
        *self.this.lock() = Some(Arc::downgrade(self));
    }

    /// A malformed row's forced refresh (`repair`), once its read has served.
    fn start_repair(&self, repair: bool) {
        if !repair {
            return;
        }
        let this = self.this.lock().as_ref().and_then(std::sync::Weak::upgrade);
        if let Some(this) = this {
            tokio::spawn(async move {
                this.refresh(true).await;
            });
        }
    }

    /// Start the refresh loop set up by [`ModelsDev::refresh_on_first_use`], if it has not started yet.
    pub fn start_pending_refresh(&self) {
        let lazy = self.lazy_refresh.lock().take();
        if let Some(this) = lazy.and_then(|w| w.upgrade()) {
            this.spawn_refresh_loop();
        }
    }

    /// Start the refresh loop (immediately, then every 5 minutes) when fetching is enabled.
    pub fn spawn_refresh_loop(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        *self.this.lock() = Some(Arc::downgrade(self));
        if !self.options.fetch {
            return None;
        }
        let this = self.clone();
        Some(tokio::spawn(async move {
            loop {
                this.refresh(false).await;
                tokio::time::sleep(TTL).await;
            }
        }))
    }
}

// ---------------------------------------------------------------------------------------------
// Integrations
// ---------------------------------------------------------------------------------------------

/// An integration auth method registered by catalog plugins.
#[derive(Debug, Clone, PartialEq)]
pub enum IntegrationMethod {
    /// `{type: "key", label?}`.
    Key { label: Option<String> },
    /// `{type: "env", names}`.
    Env { names: Vec<String> },
}

/// Integration registration (`integrations.update` + `integrations.method.update`).
#[derive(Debug, Clone, PartialEq)]
pub struct IntegrationSpec {
    pub id: String,
    pub name: Option<String>,
    pub methods: Vec<IntegrationMethod>,
}

/// Integrations registered by the models.dev plugin: providers with env vars get a key method and an
/// env method listing every variable.
pub fn integrations(data: &[Snapshot]) -> Vec<IntegrationSpec> {
    // The models.dev plugin registers integrations from its filtered snapshots, so the deprecated alias
    // providers never become integrations (core/src/plugin/models-dev.ts `snapshots`).
    data.iter()
        .filter(|p| !p.environment.is_empty() && !DROPPED_PROVIDERS.contains(&p.info.id.as_str()))
        .map(|p| IntegrationSpec {
            id: p.info.id.clone(),
            name: Some(p.info.name.clone()),
            methods: vec![IntegrationMethod::Key { label: None }, IntegrationMethod::Env { names: p.environment.clone() }],
        })
        .collect()
}
