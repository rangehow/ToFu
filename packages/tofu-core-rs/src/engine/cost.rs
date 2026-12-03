//! Token normalization and USD cost accounting for `tofu-engine serve`.
//!
//! Normalizes per-round usage across OpenAI Chat, OpenAI Responses, Anthropic
//! Messages, Google Gemini, DeepSeek, Kimi, MiniMax, and Qwen, emits contracted
//! `round_usage` event payloads, and tracks cumulative Turn totals persisted
//! into the Turn projection and terminal settlement.

#![forbid(unsafe_code)]

use serde_json::{json, Map, Value};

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

    /// Resolve indicative USD per-1M-token pricing by model family.
    pub fn for_model(model: &str) -> Self {
        let m = model.trim().to_ascii_lowercase();
        if m.contains("claude-opus") {
            Self {
                input_per_million: 15.0,
                output_per_million: 75.0,
                cache_read_per_million: 1.5,
                cache_write_per_million: 18.75,
            }
        } else if m.contains("claude-sonnet") {
            Self {
                input_per_million: 3.0,
                output_per_million: 15.0,
                cache_read_per_million: 0.30,
                cache_write_per_million: 3.75,
            }
        } else if m.contains("claude-haiku") {
            Self {
                input_per_million: 0.80,
                output_per_million: 4.0,
                cache_read_per_million: 0.08,
                cache_write_per_million: 1.0,
            }
        } else if m.contains("gpt-5") || m.contains("gpt-4.1") {
            Self {
                input_per_million: 2.0,
                output_per_million: 8.0,
                cache_read_per_million: 0.50,
                cache_write_per_million: 2.0,
            }
        } else if m.contains("gpt-4o-mini") || m.contains("o3-mini") || m.contains("o4-mini") {
            Self {
                input_per_million: 0.15,
                output_per_million: 0.60,
                cache_read_per_million: 0.075,
                cache_write_per_million: 0.15,
            }
        } else if m.contains("o3") || m.contains("o1") {
            Self {
                input_per_million: 2.0,
                output_per_million: 8.0,
                cache_read_per_million: 0.50,
                cache_write_per_million: 2.0,
            }
        } else if m.contains("gemini") && m.contains("pro") {
            Self {
                input_per_million: 1.25,
                output_per_million: 10.0,
                cache_read_per_million: 0.3125,
                cache_write_per_million: 1.25,
            }
        } else if m.contains("gemini") && m.contains("flash") {
            Self {
                input_per_million: 0.15,
                output_per_million: 0.60,
                cache_read_per_million: 0.0375,
                cache_write_per_million: 0.15,
            }
        } else if m.contains("deepseek") {
            Self {
                input_per_million: 0.27,
                output_per_million: 1.10,
                cache_read_per_million: 0.07,
                cache_write_per_million: 0.27,
            }
        } else if m.contains("kimi") || m.contains("moonshot") {
            Self {
                input_per_million: 0.60,
                output_per_million: 2.50,
                cache_read_per_million: 0.15,
                cache_write_per_million: 0.60,
            }
        } else if m.contains("qwen") {
            Self {
                input_per_million: 0.40,
                output_per_million: 1.20,
                cache_read_per_million: 0.10,
                cache_write_per_million: 0.40,
            }
        } else if m.contains("minimax") {
            Self {
                input_per_million: 0.30,
                output_per_million: 1.20,
                cache_read_per_million: 0.06,
                cache_write_per_million: 0.30,
            }
        } else {
            Self::ZERO
        }
    }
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

/// Extract canonical token counts from any provider's usage payload.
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
        if let Some(details) = map.get("prompt_tokens_details").and_then(Value::as_object) {
            cache_read_tokens = read_u64(details, &["cached_tokens"]);
        }
    }
    let cache_write_tokens = read_u64(map, &["cache_write_tokens", "cache_creation_input_tokens"]);
    let mut thinking_tokens = read_u64(
        map,
        &["thinking_tokens", "reasoning_tokens", "thoughtsTokenCount"],
    );
    if thinking_tokens == 0 {
        if let Some(details) = map
            .get("completion_tokens_details")
            .and_then(Value::as_object)
        {
            thinking_tokens = read_u64(details, &["reasoning_tokens"]);
        }
    }
    RoundTokenCounts {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        thinking_tokens,
    }
}

/// Compute estimated USD cost for one round from normalized counts and model pricing.
pub fn estimate_round_cost_usd(model: &str, counts: RoundTokenCounts) -> f64 {
    let pricing = ModelPricing::for_model(model);
    let uncached_input = counts
        .input_tokens
        .saturating_sub(counts.cache_read_tokens)
        .saturating_sub(counts.cache_write_tokens);
    let cost = (uncached_input as f64 * pricing.input_per_million
        + counts.cache_read_tokens as f64 * pricing.cache_read_per_million
        + counts.cache_write_tokens as f64 * pricing.cache_write_per_million
        + counts.output_tokens as f64 * pricing.output_per_million)
        / 1_000_000.0;
    (cost * 1_000_000.0).round() / 1_000_000.0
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
}

impl TurnUsageTotals {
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
        let round_cost = estimate_round_cost_usd(model, counts);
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
        self.estimated_cost_usd =
            ((self.estimated_cost_usd + round_cost) * 1_000_000.0).round() / 1_000_000.0;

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
}
