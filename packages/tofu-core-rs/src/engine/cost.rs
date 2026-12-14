//! Token normalization and USD cost accounting for `tofu-engine serve`.
//!
//! Normalizes per-round usage across OpenAI Chat, OpenAI Responses, Anthropic
//! Messages, Google Gemini, DeepSeek, Kimi, MiniMax, and Qwen, delegates cost
//! arithmetic to the single authority (`tofu_core_utils::cost_engine` +
//! `tofu_core_utils::pricing` + canonical `pricing_tables.json`), emits
//! contracted `round_usage` event payloads, and tracks cumulative Turn totals
//! (with `"SUMMARY"` compaction usage cleanly separated into `compactionUsage`).

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::{json, Map, Value};
use tofu_core_utils::cost_engine::{
    compute_cost, py_round, split_input_tokens, ANTHROPIC_CACHE_WRITE_1H_MUL,
};
use tofu_core_utils::pricing::model_lookup_keys;

const PRICING_TABLES_JSON: &str =
    include_str!("../../../tofu-front-rs/host/src/routes/pricing_tables.json");

struct PricingCatalog {
    exact: Map<String, Value>,
    lowercase: HashMap<String, String>,
}

fn pricing_catalog() -> &'static PricingCatalog {
    static CATALOG: OnceLock<PricingCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let root: Value = serde_json::from_str(PRICING_TABLES_JSON).unwrap_or_else(|_| json!({}));
        let exact = root
            .get("model_pricing")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut lowercase = HashMap::with_capacity(exact.len());
        for key in exact.keys() {
            lowercase
                .entry(key.to_ascii_lowercase())
                .or_insert_with(|| key.clone());
        }
        PricingCatalog { exact, lowercase }
    })
}

fn lookup_catalog_row(model: &str) -> Option<&'static Map<String, Value>> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return None;
    }
    let catalog = pricing_catalog();
    let mut bases: Vec<&str> = Vec::with_capacity(6);
    bases.push(trimmed);
    if let Some((_, suffix)) = trimmed.rsplit_once('/') {
        if !suffix.is_empty() {
            bases.push(suffix);
        }
    }
    for base in bases.clone() {
        if let Some((prefix, rest)) = base.split_once('.') {
            if !rest.is_empty() && prefix.chars().all(|c| c.is_ascii_alphabetic()) {
                bases.push(rest);
            }
        }
        if let Some(rest) = base.strip_prefix("us.anthropic.") {
            if let Some(core) = rest.strip_suffix("-v1:0") {
                bases.push(core);
            }
            bases.push(rest);
        }
    }
    for base in bases {
        let mut expanded = model_lookup_keys(base);
        // Also try matching dot/hyphen minor-version variants (e.g. claude-sonnet-4-5 <-> 4.5).
        let base_lower = base.to_ascii_lowercase();
        if base_lower != base {
            expanded.extend(model_lookup_keys(&base_lower));
        }
        for key in expanded {
            if let Some(row) = catalog.exact.get(&key).and_then(Value::as_object) {
                return Some(row);
            }
            if let Some(canon_key) = catalog.lowercase.get(&key.to_ascii_lowercase()) {
                if let Some(row) = catalog.exact.get(canon_key).and_then(Value::as_object) {
                    return Some(row);
                }
            }
        }
    }
    None
}

fn select_tier_row(
    row: &Map<String, Value>,
    total_prompt_tokens: Option<u64>,
) -> Map<String, Value> {
    if let (Some(prompt_tokens), Some(tiers)) = (
        total_prompt_tokens,
        row.get("contextTiers").and_then(Value::as_array),
    ) {
        if !tiers.is_empty() {
            let prompt_i64 = i64::try_from(prompt_tokens).unwrap_or(i64::MAX);
            let chosen = tiers
                .iter()
                .filter_map(Value::as_object)
                .find(|tier| {
                    tier.get("maxPromptTokens")
                        .and_then(Value::as_i64)
                        .is_some_and(|max_p| prompt_i64 <= max_p)
                })
                .or_else(|| tiers.last().and_then(Value::as_object));
            if let Some(tier) = chosen {
                let mut merged = row.clone();
                for key in [
                    "input",
                    "output",
                    "cacheWriteMul",
                    "cacheReadMul",
                    "currency",
                ] {
                    if let Some(val) = tier.get(key) {
                        merged.insert(key.to_owned(), val.clone());
                    }
                }
                merged.insert("selectedTier".to_owned(), Value::Object(tier.clone()));
                return merged;
            }
        }
    }
    row.clone()
}

/// Per-1M-token USD pricing table entry (`input`, `output`, `cache_read`, `cache_write`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPricing {
    pub input_per_million: f64,
    pub output_per_million: f64,
    pub cache_read_per_million: f64,
    pub cache_write_per_million: f64,
}

impl ModelPricing {
    pub const ZERO: Self = Self {
        input_per_million: 0.0,
        output_per_million: 0.0,
        cache_read_per_million: 0.0,
        cache_write_per_million: 0.0,
    };

    /// Resolve USD per-1M-token pricing from the single authoritative pricing table.
    pub fn for_model(model: &str) -> Self {
        lookup_model_pricing(model, None).unwrap_or(Self::ZERO)
    }

    /// Resolve USD per-1M-token pricing at a specific prompt size (honoring >272K / >200K tiers).
    pub fn for_model_with_prompt_tokens(model: &str, prompt_tokens: u64) -> Self {
        lookup_model_pricing(model, Some(prompt_tokens)).unwrap_or(Self::ZERO)
    }
}

/// Lookup USD per-1M-token pricing for `model` from the single authoritative
/// pricing catalog (`tofu_core_utils::pricing` lookup keys + `pricing_tables.json`).
/// Returns `None` when the model is not in the catalog (so callers can distinguish
/// unpriced models from explicitly free $0 models).
pub fn lookup_model_pricing(model: &str, total_prompt_tokens: Option<u64>) -> Option<ModelPricing> {
    let row = lookup_catalog_row(model)?;
    let selected = select_tier_row(row, total_prompt_tokens);
    let input = selected.get("input").and_then(Value::as_f64)?.max(0.0);
    let output = selected.get("output").and_then(Value::as_f64)?.max(0.0);
    let cr_mul = selected
        .get("cacheReadMul")
        .and_then(Value::as_f64)
        .unwrap_or(0.1)
        .max(0.0);
    let cw_mul = selected
        .get("cacheWriteMul")
        .and_then(Value::as_f64)
        .unwrap_or(1.0)
        .max(0.0);
    Some(ModelPricing {
        input_per_million: input,
        output_per_million: output,
        cache_read_per_million: input * cr_mul,
        cache_write_per_million: input * cw_mul,
    })
}

/// Normalized token counts extracted from one provider round's usage object.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RoundTokenCounts {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub thinking_tokens: u64,
}

fn read_u64(map: &Map<String, Value>, keys: &[&str]) -> u64 {
    for &key in keys {
        if let Some(val) = map.get(key) {
            if let Some(n) = val.as_u64() {
                if n > 0 {
                    return n;
                }
            } else if let Some(n) = val.as_i64() {
                if n > 0 {
                    return n as u64;
                }
            }
        }
    }
    0
}

fn read_nested_u64(map: &Map<String, Value>, parents: &[&str], keys: &[&str]) -> u64 {
    for &parent in parents {
        if let Some(details) = map.get(parent).and_then(Value::as_object) {
            let v = read_u64(details, keys);
            if v > 0 {
                return v;
            }
        }
    }
    0
}

/// Extract canonical token counts from any provider's usage payload
/// (OpenAI Chat, OpenAI Responses, Anthropic Messages, Google Gemini, DeepSeek, Kimi, Qwen, MiniMax).
pub fn extract_usage_counts(usage: &Value) -> RoundTokenCounts {
    let Some(map) = usage.as_object() else {
        return RoundTokenCounts::default();
    };
    let input_tokens = read_u64(map, &["prompt_tokens", "input_tokens", "promptTokenCount"]);
    let output_tokens = read_u64(
        map,
        &["completion_tokens", "output_tokens", "candidatesTokenCount"],
    );
    let mut cache_read_tokens = read_u64(
        map,
        &[
            "cache_read_tokens",
            "cache_read_input_tokens",
            "cached_tokens",
            "prompt_cache_hit_tokens",
            "cached_content_token_count",
            "cachedContentTokenCount",
        ],
    );
    if cache_read_tokens == 0 {
        cache_read_tokens = read_nested_u64(
            map,
            &["prompt_tokens_details", "input_tokens_details"],
            &["cached_tokens", "cache_read_tokens"],
        );
    }
    let mut cache_write_tokens =
        read_u64(map, &["cache_write_tokens", "cache_creation_input_tokens"]);
    if cache_write_tokens == 0 {
        cache_write_tokens = read_nested_u64(
            map,
            &["prompt_tokens_details", "input_tokens_details"],
            &["cache_write_tokens", "cache_creation_input_tokens"],
        );
    }
    let mut thinking_tokens = read_u64(
        map,
        &["thinking_tokens", "reasoning_tokens", "thoughtsTokenCount"],
    );
    if thinking_tokens == 0 {
        thinking_tokens = read_nested_u64(
            map,
            &["completion_tokens_details", "output_tokens_details"],
            &["reasoning_tokens", "thinking_tokens"],
        );
    }
    RoundTokenCounts {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        thinking_tokens,
    }
}

/// Build a `tofu_core_utils::cost_engine`-ready usage payload preserving Anthropic
/// residual/1h cache-creation fields while lifting Responses (`input_tokens_details`,
/// `output_tokens_details`), `prompt_tokens_details.cache_write_tokens`, and Gemini
/// camelCase counters.
fn canonicalize_for_cost_engine(usage: &Value) -> Value {
    let Some(map) = usage.as_object() else {
        return Value::Object(Map::new());
    };
    let mut out = map.clone();
    let counts = extract_usage_counts(usage);
    if !out.contains_key("prompt_tokens")
        && !out.contains_key("input_tokens")
        && counts.input_tokens > 0
    {
        out.insert("prompt_tokens".into(), json!(counts.input_tokens));
    }
    if !out.contains_key("completion_tokens")
        && !out.contains_key("output_tokens")
        && counts.output_tokens > 0
    {
        out.insert("completion_tokens".into(), json!(counts.output_tokens));
    }
    if counts.cache_read_tokens > 0
        && !out.contains_key("cache_read_tokens")
        && !out.contains_key("cache_read_input_tokens")
        && !out.contains_key("cached_tokens")
        && !out.contains_key("prompt_cache_hit_tokens")
        && !out.contains_key("cached_content_token_count")
    {
        out.insert("cached_tokens".into(), json!(counts.cache_read_tokens));
    }
    if counts.cache_write_tokens > 0
        && !out.contains_key("cache_write_tokens")
        && !out.contains_key("cache_creation_input_tokens")
    {
        out.insert(
            "cache_write_tokens".into(),
            json!(counts.cache_write_tokens),
        );
    }
    if counts.thinking_tokens > 0
        && !out.contains_key("reasoning_tokens")
        && !out.contains_key("thinking_tokens")
    {
        out.insert("reasoning_tokens".into(), json!(counts.thinking_tokens));
    }
    Value::Object(out)
}

/// Compute exact estimated USD cost for one raw provider usage payload via
/// `tofu_core_utils::cost_engine::compute_cost`, honoring Anthropic 5m vs 1h
/// cache writes, >272K/>200K context tiers, Responses details, and Gemini usage.
pub fn estimate_raw_usage_cost_usd(model: &str, raw_usage: &Value) -> f64 {
    let canonical = canonicalize_for_cost_engine(raw_usage);
    let Some(base_row) = lookup_catalog_row(model) else {
        return 0.0;
    };
    let (_, total_prompt_i64) = split_input_tokens(&canonical);
    let total_prompt = u64::try_from(total_prompt_i64).unwrap_or(0);
    let resolved = select_tier_row(base_row, Some(total_prompt));
    let empty_defaults = Map::new();
    let is_claude = crate::route::is_claude(model);
    let Some(quote) = compute_cost(
        &canonical,
        model,
        None,
        Some(&resolved),
        &empty_defaults,
        is_claude,
        false,
    ) else {
        return 0.0;
    };
    quote
        .get("costUsd")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0)
}

/// Compute estimated USD cost for one round from normalized counts and model pricing.
pub fn estimate_round_cost_usd(model: &str, counts: RoundTokenCounts) -> f64 {
    let synthetic = json!({
        "prompt_tokens": counts.input_tokens,
        "completion_tokens": counts.output_tokens,
        "cached_tokens": counts.cache_read_tokens,
        "cache_write_tokens": counts.cache_write_tokens,
        "reasoning_tokens": counts.thinking_tokens,
    });
    let from_engine = estimate_raw_usage_cost_usd(model, &synthetic);
    if from_engine > 0.0 || lookup_catalog_row(model).is_some() {
        return from_engine;
    }
    // Keep explicit zero for uncatalogued models (never invent prices).
    let _ = ANTHROPIC_CACHE_WRITE_1H_MUL;
    0.0
}

/// Separate cumulative usage & cost accumulator for `"SUMMARY"` compaction rounds.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompactionUsageTotals {
    pub rounds: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub thinking_tokens: u64,
    pub estimated_cost_usd: f64,
}

impl CompactionUsageTotals {
    pub fn record(&mut self, counts: RoundTokenCounts, round_cost: f64) {
        self.rounds = self.rounds.saturating_add(1);
        self.input_tokens = self.input_tokens.saturating_add(counts.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(counts.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(counts.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(counts.cache_write_tokens);
        self.thinking_tokens = self.thinking_tokens.saturating_add(counts.thinking_tokens);
        self.estimated_cost_usd = py_round(self.estimated_cost_usd + round_cost, 6);
    }

    pub fn to_projection_json(&self) -> Value {
        json!({
            "rounds": self.rounds,
            "inputTokens": self.input_tokens,
            "outputTokens": self.output_tokens,
            "totalTokens": self.input_tokens.saturating_add(self.output_tokens),
            "cacheReadTokens": self.cache_read_tokens,
            "cacheWriteTokens": self.cache_write_tokens,
            "thinkingTokens": self.thinking_tokens,
            "estimatedCostUsd": self.estimated_cost_usd,
        })
    }
}

/// Cumulative usage & cost accumulator for one Turn attempt.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnUsageTotals {
    pub rounds: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub thinking_tokens: u64,
    pub estimated_cost_usd: f64,
    /// Separate accumulator for `"SUMMARY"` compaction rounds so compaction
    /// spend is metered without distorting main turn prompt/round counters.
    pub compaction: CompactionUsageTotals,
}

impl TurnUsageTotals {
    /// Whether either main rounds or compaction rounds have recorded usage.
    pub fn has_any_rounds(&self) -> bool {
        self.rounds > 0 || self.compaction.rounds > 0
    }

    /// Record one accepted model round and return the contracted `round_usage`
    /// event payload (`tofu_contracts::generated_events_v1::RoundUsageEvent`).
    pub fn record_round(
        &mut self,
        round_num: u32,
        model: &str,
        tag: &str,
        raw_usage: &Value,
    ) -> Value {
        let counts = extract_usage_counts(raw_usage);
        let round_cost = estimate_raw_usage_cost_usd(model, raw_usage);
        self.rounds = self.rounds.saturating_add(1);
        self.input_tokens = self.input_tokens.saturating_add(counts.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(counts.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(counts.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(counts.cache_write_tokens);
        self.thinking_tokens = self.thinking_tokens.saturating_add(counts.thinking_tokens);
        self.estimated_cost_usd = py_round(self.estimated_cost_usd + round_cost, 6);
        if tag.eq_ignore_ascii_case("SUMMARY") {
            self.compaction.record(counts, round_cost);
        }

        let mut usage_map = raw_usage.as_object().cloned().unwrap_or_default();
        usage_map.insert("estimated_cost_usd".into(), json!(round_cost));
        usage_map
            .entry("prompt_tokens".to_owned())
            .or_insert_with(|| json!(counts.input_tokens));
        usage_map
            .entry("completion_tokens".to_owned())
            .or_insert_with(|| json!(counts.output_tokens));

        json!({
            "usage": Value::Object(usage_map),
            "roundNum": i64::from(round_num),
            "model": model,
            "tag": tag,
            "turn": "",
            "tokensIn": counts.input_tokens as i64,
            "tokensOut": counts.output_tokens as i64,
        })
    }

    pub fn to_projection_json(&self) -> Value {
        let mut obj = json!({
            "rounds": self.rounds,
            "inputTokens": self.input_tokens,
            "outputTokens": self.output_tokens,
            "totalTokens": self.input_tokens.saturating_add(self.output_tokens),
            "cacheReadTokens": self.cache_read_tokens,
            "cacheWriteTokens": self.cache_write_tokens,
            "thinkingTokens": self.thinking_tokens,
            "estimatedCostUsd": self.estimated_cost_usd,
        });
        if self.compaction.rounds > 0 {
            obj["compactionUsage"] = self.compaction.to_projection_json();
        }
        obj
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accumulates_usage_and_cost_across_providers() {
        let mut tracker = TurnUsageTotals::default();
        let ev1 = tracker.record_round(
            1,
            "claude-sonnet-4",
            "R1",
            &json!({
                "prompt_tokens": 1000,
                "completion_tokens": 200,
                "cache_read_input_tokens": 400,
                "cache_creation_input_tokens": 100,
            }),
        );
        assert_eq!(ev1["tokensIn"], 1000);
        assert_eq!(ev1["tokensOut"], 200);
        assert!(tracker.estimated_cost_usd > 0.0);

        let ev2 = tracker.record_round(
            2,
            "gemini-2.5-pro",
            "R2",
            &json!({
                "prompt_tokens": 500,
                "completion_tokens": 150,
                "thoughtsTokenCount": 80,
                "cached_content_token_count": 100,
            }),
        );
        assert_eq!(ev2["roundNum"], 2);
        assert_eq!(tracker.rounds, 2);
        assert_eq!(tracker.input_tokens, 1500);
        assert_eq!(tracker.output_tokens, 350);
        assert_eq!(tracker.cache_read_tokens, 500);
        assert_eq!(tracker.thinking_tokens, 80);
        assert_eq!(tracker.to_projection_json()["totalTokens"], 1850);
    }

    #[test]
    fn prices_anthropic_1h_cache_writes_and_gt_272k_tiers_and_responses_details() {
        // Anthropic 5m vs 1h cache write billing via tofu_core_utils::cost_engine
        let usage_5m = json!({
            "input_tokens": 0,
            "output_tokens": 0,
            "cache_creation_input_tokens": 1_000_000,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 1_000_000,
                "ephemeral_1h_input_tokens": 0
            }
        });
        let usage_1h = json!({
            "input_tokens": 0,
            "output_tokens": 0,
            "cache_creation_input_tokens": 1_000_000,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 0,
                "ephemeral_1h_input_tokens": 1_000_000
            }
        });
        let cost_5m = estimate_raw_usage_cost_usd("claude-sonnet-4", &usage_5m);
        let cost_1h = estimate_raw_usage_cost_usd("claude-sonnet-4", &usage_1h);
        assert!(
            (cost_5m - 3.75).abs() < 1e-6,
            "expected $3.75, got {cost_5m}"
        );
        assert!(
            (cost_1h - 6.0).abs() < 1e-6,
            "expected $6.00, got {cost_1h}"
        );

        // >272K context tier on gpt-5.5 ($5/$30 <= 272K, $10/$45 > 272K)
        let small_tier = estimate_raw_usage_cost_usd(
            "gpt-5.5",
            &json!({"prompt_tokens": 100_000, "completion_tokens": 0}),
        );
        let large_tier = estimate_raw_usage_cost_usd(
            "gpt-5.5",
            &json!({"prompt_tokens": 300_000, "completion_tokens": 0}),
        );
        assert!((small_tier - 0.5).abs() < 1e-6, "small={small_tier}");
        assert!((large_tier - 3.0).abs() < 1e-6, "large={large_tier}");

        // OpenAI Responses nested details + prompt_tokens_details.cache_write_tokens
        let counts = extract_usage_counts(&json!({
            "input_tokens": 1200,
            "output_tokens": 300,
            "input_tokens_details": {"cached_tokens": 800},
            "prompt_tokens_details": {"cache_write_tokens": 150},
            "output_tokens_details": {"reasoning_tokens": 90}
        }));
        assert_eq!(counts.input_tokens, 1200);
        assert_eq!(counts.output_tokens, 300);
        assert_eq!(counts.cache_read_tokens, 800);
        assert_eq!(counts.cache_write_tokens, 150);
        assert_eq!(counts.thinking_tokens, 90);
    }

    #[test]
    fn splits_summary_compaction_usage_from_main_turn_totals() {
        let mut tracker = TurnUsageTotals::default();
        tracker.record_round(
            1,
            "claude-sonnet-4",
            "R1",
            &json!({"prompt_tokens": 2000, "completion_tokens": 400}),
        );
        tracker.record_round(
            1,
            "deepseek-v4.1-flash",
            "SUMMARY",
            &json!({
                "prompt_tokens": 8000,
                "completion_tokens": 500,
                "prompt_cache_hit_tokens": 2000,
            }),
        );
        assert_eq!(tracker.rounds, 2);
        assert_eq!(tracker.input_tokens, 10_000);
        assert_eq!(tracker.output_tokens, 900);
        assert_eq!(tracker.compaction.rounds, 1);
        assert_eq!(tracker.compaction.input_tokens, 8000);
        assert_eq!(tracker.compaction.output_tokens, 500);
        assert_eq!(tracker.compaction.cache_read_tokens, 2000);
        assert!(tracker.compaction.estimated_cost_usd > 0.0);

        let proj = tracker.to_projection_json();
        assert_eq!(proj["rounds"], 2);
        assert_eq!(proj["totalTokens"], 10_900);
        assert_eq!(proj["compactionUsage"]["rounds"], 1);
        assert_eq!(proj["compactionUsage"]["inputTokens"], 8000);
        assert_eq!(proj["compactionUsage"]["cacheReadTokens"], 2000);
    }
}
