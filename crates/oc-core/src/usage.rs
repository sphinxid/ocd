//! Usage and cost (`core/session/usage.ts`).

use oc_schema::types::{CacheUsage, TokenUsage};

#[derive(Debug, Clone, Default)]
pub struct RawUsage {
    pub non_cached_input: Option<f64>,
    pub visible_output: Option<f64>,
    pub reasoning: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

/// `cacheTTL(usage, key)` (2.6.4, #71266): the lifetime of the cache writes a response reports in its raw provider usage,
/// for idle compaction. Providers report the lifetime of new writes, not an absolute expiry or the TTL of reads.
pub fn cache_ttl(usage: Option<&oc_ai::Usage>, key: &str) -> Option<&'static str> {
    let raw = usage?.provider_metadata.as_ref()?.get(key)?;
    let positive = |v: Option<&serde_json::Value>| v.and_then(serde_json::Value::as_f64).is_some_and(|n| n > 0.0);
    if let Some(creation) = raw.get("cache_creation").filter(|c| c.is_object()) {
        if positive(creation.get("ephemeral_1h_input_tokens")) {
            return Some("1h");
        }
        if positive(creation.get("ephemeral_5m_input_tokens")) {
            return Some("5m");
        }
    }
    let details = raw.get("input_tokens_details").filter(|d| !d.is_null()).or_else(|| raw.get("prompt_tokens_details"))?;
    let writes = details.get("cache_write_tokens_details").filter(|w| w.is_object())?;
    // A long-lived prefix can be followed by shorter-lived conversation history.
    if positive(writes.get("ttl_30m_tokens")) {
        return Some("30m");
    }
    if positive(writes.get("ttl_12h_tokens")) {
        return Some("12h");
    }
    None
}

fn safe(x: Option<f64>) -> u64 {
    match x {
        Some(v) if v.is_finite() && v > 0.0 => v as u64,
        _ => 0,
    }
}

pub fn tokens(u: &RawUsage) -> TokenUsage {
    TokenUsage {
        input: safe(u.non_cached_input),
        output: safe(u.visible_output),
        reasoning: safe(u.reasoning),
        cache: CacheUsage { read: safe(u.cache_read), write: safe(u.cache_write) },
    }
}

/// One cost entry (USD per 1M tokens); `tier_size` set for context tiers.
#[derive(Debug, Clone, Default)]
pub struct Cost {
    pub tier_size: Option<u64>,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

/// A resolved model's cost entries (`model.cost`).
pub fn costs(model: &oc_ai::catalog::ResolvedModel) -> Vec<Cost> {
    model
        .cost()
        .iter()
        .map(|c| Cost {
            tier_size: c.tier.as_ref().map(|t| t.size.max(0) as u64),
            input: c.input,
            output: c.output,
            cache_read: c.cache.read,
            cache_write: c.cache.write,
        })
        .collect()
}

/// `calculateCost(costs, usage, contextTokens)`: the catalog price of the billed tokens; the context tier is picked by
/// the prompt size the provider reported (`contextTokens`, 2.4.5), else by the billed prompt.
pub fn calculate_cost(costs: &[Cost], t: &TokenUsage, context_tokens: Option<u64>) -> f64 {
    let ctx = context_tokens.unwrap_or(t.input + t.cache.read + t.cache.write);
    let tier = costs
        .iter()
        .filter(|c| c.tier_size.is_some_and(|s| ctx > s))
        .max_by_key(|c| c.tier_size.unwrap())
        .or_else(|| costs.iter().find(|c| c.tier_size.is_none()));
    let Some(c) = tier else { return 0.0 };
    (t.input as f64 * c.input
        + (t.output + t.reasoning) as f64 * c.output
        + t.cache.read as f64 * c.cache_read
        + t.cache.write as f64 * c.cache_write)
        / 1_000_000.0
}

/// `SessionUsage.record`: the session tokens and cost of one response. What an endpoint says it charged
/// (`Usage.cost`) beats the catalog, which can't see its peak pricing, subscriptions or routing; a reported zero is
/// authoritative.
///
/// 2.4.5 (#67758, #67833): the stored tokens are context-sized, so they add up to the prompt the provider reported
/// (`contextTokens`: one iteration of an Anthropic server-side fallback, Interactions' raw prompt), while the cost is
/// still priced on the billed tokens.
pub fn record(usage: Option<&oc_ai::Usage>, costs: &[Cost]) -> (f64, TokenUsage) {
    let billed = crate::publisher::tokens(usage);
    let context = usage.and_then(|u| u.context_tokens);
    let cost = usage.and_then(|u| u.cost).unwrap_or_else(|| calculate_cost(costs, &billed, context));
    (cost, context_sized(billed, context))
}

/// `contextSizedTokens`: the billed tokens scaled to the reported prompt size. A larger prompt adds to the input and
/// keeps the cache breakdown; a smaller one scales every part in proportion.
pub fn context_sized(billed: TokenUsage, context: Option<u64>) -> TokenUsage {
    let prompt = billed.input + billed.cache.read + billed.cache.write;
    let Some(context) = context.filter(|c| *c != prompt) else { return billed };
    if context > prompt {
        return TokenUsage { input: billed.input + (context - prompt), ..billed };
    }
    let ratio = context as f64 / prompt as f64;
    let read = (billed.cache.read as f64 * ratio).round() as u64;
    let write = (context - read).min((billed.cache.write as f64 * ratio).round() as u64);
    TokenUsage { input: context.saturating_sub(read + write), cache: CacheUsage { read, write }, ..billed }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tiers() {
        let costs = vec![
            Cost { input: 3.0, output: 15.0, ..Default::default() },
            Cost { tier_size: Some(200_000), input: 6.0, output: 22.5, ..Default::default() },
        ];
        let small = TokenUsage { input: 1000, output: 100, reasoning: 0, cache: CacheUsage::default() };
        assert!((calculate_cost(&costs, &small, None) - 0.0045).abs() < 1e-12);
        let big = TokenUsage { input: 300_000, output: 0, reasoning: 0, cache: CacheUsage::default() };
        assert!((calculate_cost(&costs, &big, None) - 1.8).abs() < 1e-12);
    }

    // session-usage.test.ts: the reported cost beats the catalog price, a reported zero included.
    #[test]
    fn record_prefers_the_reported_cost() {
        let costs = vec![Cost { input: 3.0, output: 15.0, ..Default::default() }];
        let usage = |cost: Option<f64>| oc_ai::Usage {
            input_tokens: Some(1000),
            non_cached_input_tokens: Some(1000),
            output_tokens: Some(100),
            cost,
            ..Default::default()
        };
        let (cost, tokens) = record(Some(&usage(None)), &costs);
        assert!((cost - 0.0045).abs() < 1e-12);
        assert_eq!((tokens.input, tokens.output), (1000, 100));
        assert_eq!(record(Some(&usage(Some(0.25))), &costs).0, 0.25);
        assert_eq!(record(Some(&usage(Some(0.0))), &costs).0, 0.0);
        assert_eq!(record(None, &costs).0, 0.0);
    }

    // session-usage.test.ts: "records billed-accurate cost while storing context-sized tokens for fallback,
    // compaction, and raw_prompt_token" (2.4.5)
    #[test]
    fn records_billed_cost_with_context_sized_tokens() {
        let tiered = vec![
            Cost { input: 3.0, output: 15.0, cache_read: 0.3, cache_write: 3.75, ..Default::default() },
            Cost { tier_size: Some(200_000), input: 6.0, output: 22.5, cache_read: 0.6, cache_write: 7.5 },
        ];
        let usage = |input: u64, read: u64, context: Option<u64>| oc_ai::Usage {
            non_cached_input_tokens: Some(input),
            cache_read_input_tokens: Some(read),
            output_tokens: Some(1_000),
            context_tokens: context,
            ..Default::default()
        };
        let tokens = |input, read| TokenUsage { input, output: 1_000, reasoning: 0, cache: CacheUsage { read, write: 0 } };
        // Anthropic server-side fallback: two 120k iterations bill 240k of input; the context is 120k.
        let (cost, fallback) = record(Some(&usage(40_000, 200_000, Some(120_000))), &tiered);
        assert_eq!(fallback, tokens(20_000, 100_000));
        assert!((cost - 0.195).abs() < 1e-10);
        // Interactions' raw prompt is larger than the billed prompt: the input grows, the cache stays.
        let (cost, google) = record(Some(&usage(10_000, 50_000, Some(250_000))), &tiered);
        assert_eq!(google, tokens(200_000, 50_000));
        assert!((cost - 0.1125).abs() < 1e-10);
        // Without contextTokens the billed 240k picks the long-context tier.
        let (cost, long) = record(Some(&usage(40_000, 200_000, None)), &tiered);
        assert_eq!(long, tokens(40_000, 200_000));
        assert!((cost - 0.3825).abs() < 1e-10);
    }
}
