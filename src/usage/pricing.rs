//! Pricing resolution: configured endpoint prices > bundled LiteLLM snapshot > unknown.
//!
//! Unknown pricing is represented as `None` (never `0.0`).

use crate::api::Usage;
use crate::config::models::{ModelEndpoint, ModelPricing};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;

const SNAPSHOT_JSON: &str = include_str!("pricing_snapshot.json");

/// Where a recorded call's price came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PricingSource {
    Config,
    Builtin,
    Unknown,
}

impl PricingSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Builtin => "builtin",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "config" => Self::Config,
            "builtin" => Self::Builtin,
            _ => Self::Unknown,
        }
    }
}

/// Resolved cost and its source for a single call.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PricingQuote {
    pub cost_usd: Option<f64>,
    pub source: PricingSource,
}

/// Snapshot price stored as USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SnapshotPrice {
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

impl SnapshotPrice {
    fn to_model_pricing(self) -> ModelPricing {
        ModelPricing {
            input: self.input,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
            output: self.output,
        }
    }
}

struct SnapshotIndex {
    by_provider_model: HashMap<(String, String), SnapshotPrice>,
    by_model: HashMap<String, Vec<(String, SnapshotPrice)>>,
}

#[derive(Deserialize)]
struct SnapshotFile {
    models: HashMap<String, [serde_json::Value; 5]>,
}

fn parse_entry(raw: &[serde_json::Value; 5]) -> Option<(String, SnapshotPrice)> {
    let provider = raw[0].as_str()?.trim().to_ascii_lowercase();
    let input = raw[1].as_f64()?;
    let output = raw[2].as_f64()?;
    let cache_read = raw[3].as_f64();
    let cache_write = raw[4].as_f64();
    Some((
        provider,
        SnapshotPrice {
            input,
            output,
            cache_read,
            cache_write,
        },
    ))
}

fn key_model_candidates(key: &str) -> Vec<String> {
    let key = key.trim().to_ascii_lowercase();
    let mut out = vec![key.clone()];
    if let Some((_, tail)) = key.split_once('/') {
        if !tail.is_empty() && tail != key {
            out.push(tail.to_string());
        }
    }
    if let Some((_, tail)) = key.rsplit_once('/') {
        if !tail.is_empty() && !out.contains(&tail.to_string()) {
            out.push(tail.to_string());
        }
    }
    out
}

fn build_index() -> SnapshotIndex {
    let parsed: SnapshotFile = serde_json::from_str(SNAPSHOT_JSON).unwrap_or(SnapshotFile {
        models: HashMap::new(),
    });
    let mut by_provider_model = HashMap::new();
    let mut by_model: HashMap<String, Vec<(String, SnapshotPrice)>> = HashMap::new();

    for (key, raw) in &parsed.models {
        let Some((provider, price)) = parse_entry(raw) else {
            continue;
        };
        let provider = normalize_provider(&provider);
        let mut candidates = key_model_candidates(key);
        // Also index by the model portion when the key is provider-prefixed.
        for candidate in candidates.drain(..) {
            by_provider_model
                .entry((provider.clone(), candidate.clone()))
                .or_insert(price);
            by_model
                .entry(candidate)
                .or_default()
                .push((provider.clone(), price));
        }
    }

    SnapshotIndex {
        by_provider_model,
        by_model,
    }
}

fn snapshot_index() -> &'static SnapshotIndex {
    static INDEX: OnceLock<SnapshotIndex> = OnceLock::new();
    INDEX.get_or_init(build_index)
}

/// Normalize provider aliases used by LiteLLM and wgenty endpoints.
pub fn normalize_provider(provider: &str) -> String {
    let p = provider.trim().to_ascii_lowercase().replace('_', "-");
    match p.as_str() {
        "" => String::new(),
        "openai-compatible" | "openai-compat" => "openai".to_string(),
        "zhipu" | "zhipuai" | "glm" | "bigmodel" => "zai".to_string(),
        "kimi" | "moonshotai" | "moonshot-ai" => "moonshot".to_string(),
        "google" | "google-ai-studio" | "google-vertex" => "gemini".to_string(),
        "ali" | "aliyun" | "dashscope" => "dashscope".to_string(),
        "aws-bedrock" | "bedrock" => "bedrock".to_string(),
        "open-router" => "openrouter".to_string(),
        other => other.to_string(),
    }
}

/// Normalize a model name for matching.
pub fn normalize_model(model: &str) -> String {
    model.trim().to_ascii_lowercase()
}

/// Normalize model candidates: full name plus tail after a provider prefix.
fn model_candidates(model: &str) -> Vec<String> {
    let model = normalize_model(model);
    let mut out = vec![model.clone()];
    if let Some((_, tail)) = model.split_once('/') {
        if !tail.is_empty() && !out.contains(&tail.to_string()) {
            out.push(tail.to_string());
        }
    }
    if let Some((_, tail)) = model.rsplit_once('/') {
        if !tail.is_empty() && !out.contains(&tail.to_string()) {
            out.push(tail.to_string());
        }
    }
    out
}

/// Look up a snapshot price for (provider, model). Returns `None` when no
/// unambiguous match exists. Kept for callers that have no endpoint context
/// and therefore allow the unique-model fallback.
pub fn lookup_snapshot(provider: &str, model: &str) -> Option<SnapshotPrice> {
    lookup_snapshot_inner(provider, model, true)
}

fn lookup_snapshot_inner(
    provider: &str,
    model: &str,
    allow_unique_fallback: bool,
) -> Option<SnapshotPrice> {
    let idx = snapshot_index();
    let provider = normalize_provider(provider);
    let candidates = model_candidates(model);

    if !provider.is_empty() {
        for candidate in &candidates {
            if let Some(price) = idx
                .by_provider_model
                .get(&(provider.clone(), candidate.clone()))
            {
                return Some(*price);
            }
        }
    }

    if !allow_unique_fallback {
        return None;
    }

    // Unique-model fallback across providers (for relays that declare no
    // provider): only accept a single distinct price.
    let mut matches: Vec<SnapshotPrice> = Vec::new();
    for candidate in &candidates {
        if let Some(entries) = idx.by_model.get(candidate) {
            for (_, price) in entries {
                if !matches.contains(price) {
                    matches.push(*price);
                }
            }
        }
        if !matches.is_empty() {
            break;
        }
    }
    if matches.len() == 1 {
        return Some(matches[0]);
    }
    None
}

/// Token split derived from provider usage reporting. `prompt_tokens` is
/// inclusive of cache read/write tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenSplit {
    pub input_tokens: u64,
    pub uncached_input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

pub fn token_split(usage: &Usage) -> TokenSplit {
    let (normalized_prompt, normalized_total) = usage.normalized_totals();
    let input = normalized_prompt as u64;
    let cache_read = usage.cached_tokens().unwrap_or(0) as u64;
    let cache_read = cache_read.min(input);
    let cache_write =
        (usage.cache_creation_tokens.unwrap_or(0) as u64).min(input.saturating_sub(cache_read));
    let uncached = input.saturating_sub(cache_read + cache_write);
    TokenSplit {
        input_tokens: input,
        uncached_input_tokens: uncached,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        output_tokens: usage.completion_tokens as u64,
        total_tokens: normalized_total as u64,
    }
}

fn calculate(pricing: &ModelPricing, split: &TokenSplit) -> f64 {
    pricing.call_cost(
        split.uncached_input_tokens as usize,
        split.cache_read_tokens as usize,
        split.cache_write_tokens as usize,
        split.output_tokens as usize,
    )
}

/// True when a missing cache price falls back to input — handled inside
/// [`ModelPricing::cache_read_price`]/[`ModelPricing::cache_write_price`].
pub fn resolve_quote(
    endpoint_pricing: Option<&ModelPricing>,
    provider: &str,
    model: &str,
    split: &TokenSplit,
) -> PricingQuote {
    if let Some(pricing) = endpoint_pricing {
        return PricingQuote {
            cost_usd: Some(calculate(pricing, split)),
            source: PricingSource::Config,
        };
    }
    if let Some(price) = lookup_snapshot(provider, model) {
        let pricing = price.to_model_pricing();
        return PricingQuote {
            cost_usd: Some(calculate(&pricing, split)),
            source: PricingSource::Builtin,
        };
    }
    PricingQuote {
        cost_usd: None,
        source: PricingSource::Unknown,
    }
}

/// Resolve pricing with endpoint context. The unique-model fallback is only
/// allowed when the endpoint did not explicitly declare a provider; with a
/// declared provider a miss means unknown rather than a cross-provider guess.
pub fn resolve_quote_for_endpoint(
    endpoint: &ModelEndpoint,
    provider: &str,
    model: &str,
    split: &TokenSplit,
) -> PricingQuote {
    if let Some(pricing) = endpoint.pricing.as_ref() {
        return PricingQuote {
            cost_usd: Some(calculate(pricing, split)),
            source: PricingSource::Config,
        };
    }
    if let Some(price) = lookup_snapshot_inner(provider, model, endpoint.provider.is_none()) {
        let pricing = price.to_model_pricing();
        return PricingQuote {
            cost_usd: Some(calculate(&pricing, split)),
            source: PricingSource::Builtin,
        };
    }
    PricingQuote {
        cost_usd: None,
        source: PricingSource::Unknown,
    }
}

/// Convenience wrapper used at record time.
pub fn quote_usage(
    endpoint: &ModelEndpoint,
    provider: &str,
    model: &str,
    usage: &Usage,
) -> PricingQuote {
    let split = token_split(usage);
    resolve_quote_for_endpoint(endpoint, provider, model, &split)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::PromptTokensDetails;

    fn usage(input: usize, output: usize, cached: Option<usize>, write: Option<usize>) -> Usage {
        Usage {
            prompt_tokens: input,
            completion_tokens: output,
            total_tokens: input + output,
            prompt_tokens_details: cached.map(|c| PromptTokensDetails {
                cached_tokens: Some(c),
            }),
            cache_creation_tokens: write,
            prompt_cache_hit_tokens: None,
            prompt_cache_miss_tokens: None,
        }
    }

    #[test]
    fn snapshot_loads_and_finds_common_models() {
        assert!(!snapshot_index().by_provider_model.is_empty());
        assert!(lookup_snapshot("openai", "gpt-4o").is_some());
        assert!(lookup_snapshot("ANTHROPIC", "claude-sonnet-4-5").is_some());
        assert!(lookup_snapshot("deepseek", "deepseek-chat").is_some());
        assert!(lookup_snapshot("openai", "sample_spec").is_none());
    }

    #[test]
    fn provider_and_model_normalization_matches_prefixes() {
        assert_eq!(normalize_provider("OpenAI-Compat"), "openai");
        let a = lookup_snapshot("openai", "openai/gpt-4o");
        let b = lookup_snapshot("openai", "gpt-4o");
        assert_eq!(a, b);
        assert!(a.is_some());
        // Ambiguous/unknown model stays None.
        assert!(lookup_snapshot("openai", "totally-made-up-model-xyz").is_none());
    }

    #[test]
    fn unique_model_fallback_accepts_identical_prices_from_multiple_providers() {
        // This model appears under several provider aliases with the same price.
        assert!(lookup_snapshot("unknown-relay", "gemini-3.1-pro-preview-customtools").is_some());
    }

    #[test]
    fn declared_provider_does_not_use_cross_provider_fallback() {
        // `openai` does not list this Gemini-only model. Because the endpoint
        // declared a provider, a miss must stay unknown rather than borrowing
        // another provider's price.
        let endpoint = ModelEndpoint {
            name: "gemini-3.1-pro-preview-customtools".into(),
            provider: Some("openai".into()),
            ..Default::default()
        };
        let split = token_split(&usage(1_000, 100, None, None));
        let quote = resolve_quote_for_endpoint(
            &endpoint,
            "openai",
            "gemini-3.1-pro-preview-customtools",
            &split,
        );
        assert_eq!(quote.cost_usd, None);
        assert_eq!(quote.source, PricingSource::Unknown);

        // Without a declared provider the relay fallback still applies.
        let relay = ModelEndpoint {
            name: "gemini-3.1-pro-preview-customtools".into(),
            provider: None,
            ..Default::default()
        };
        let quote = resolve_quote_for_endpoint(
            &relay,
            "openai-compatible",
            "gemini-3.1-pro-preview-customtools",
            &split,
        );
        assert!(quote.cost_usd.is_some());
        assert_eq!(quote.source, PricingSource::Builtin);
    }

    #[test]
    fn deepseek_cache_hit_tokens_feed_the_cache_split() {
        let usage: Usage = serde_json::from_str(
            r#"{"prompt_tokens":1000,"completion_tokens":100,"total_tokens":1100,
                "prompt_cache_hit_tokens":600,"prompt_cache_miss_tokens":400}"#,
        )
        .expect("parse DeepSeek usage");
        let split = token_split(&usage);
        assert_eq!(split.cache_read_tokens, 600);
        assert_eq!(split.uncached_input_tokens, 400);
        assert_eq!(split.input_tokens, 1_000);
    }

    #[test]
    fn config_pricing_wins_and_uses_four_classes() {
        let pricing = ModelPricing {
            input: 2.0,
            cache_read: Some(0.5),
            cache_write: Some(4.0),
            output: 10.0,
        };
        let split = token_split(&usage(1_000_000, 100_000, Some(200_000), Some(100_000)));
        assert_eq!(split.uncached_input_tokens, 700_000);
        let quote = resolve_quote(Some(&pricing), "openai", "gpt-4o", &split);
        assert_eq!(quote.source, PricingSource::Config);
        let cost = quote.cost_usd.unwrap();
        assert!((cost - 2.9).abs() < 1e-9, "cost {cost}");
    }

    #[test]
    fn builtin_cache_prices_fall_back_to_input_when_missing() {
        let split = token_split(&usage(1_000_000, 0, Some(500_000), Some(0)));
        let price = lookup_snapshot("openai", "gpt-4o").unwrap();
        let quote = resolve_quote(None, "openai", "gpt-4o", &split);
        assert_eq!(quote.source, PricingSource::Builtin);
        let expected = if let Some(cr) = price.cache_read {
            500_000.0 * price.input / 1_000_000.0 + 500_000.0 * cr / 1_000_000.0
        } else {
            1_000_000.0 * price.input / 1_000_000.0
        };
        assert!((quote.cost_usd.unwrap() - expected).abs() < 1e-9);
    }

    #[test]
    fn unknown_pricing_is_null_never_zero() {
        let split = token_split(&usage(100, 50, None, None));
        let quote = resolve_quote(None, "nope", "no-such-model-123", &split);
        assert_eq!(quote.source, PricingSource::Unknown);
        assert_eq!(quote.cost_usd, None);
    }
}
