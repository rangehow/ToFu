//! Token normalization and authoritative USD/CNY cost accounting for `tofu-engine serve`.
//!
//! Normalizes per-round usage across OpenAI Chat, OpenAI Responses, Anthropic
//! Messages, Google Gemini, DeepSeek, Kimi, MiniMax, Qwen, and external
//! runtimes via the single `tofu_core_utils::{cost_engine, pricing}` authority,
//! emits contracted `round_usage` event payloads, and tracks cumulative Turn
//! totals (with `"SUMMARY"` compaction usage separated into `compactionUsage`),
//! `apiRounds`, `lastRoundUsage`, and settled `cost` persisted into the Turn
//! projection and terminal settlement.

#![forbid(unsafe_code)]

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_core_utils::cost_engine::{
    fold_stored_quotes, normalize_usage, py_round, split_input_tokens,
};
use tofu_core_utils::pricing::{compute_model_cost, default_pricing_data, lookup_pricing};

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
/// `tofu_core_utils::pricing` catalog.
/// Returns `None` when the model is not in the catalog.
pub fn lookup_model_pricing(model: &str, total_prompt_tokens: Option<u64>) -> Option<ModelPricing> {
    let prompt_i64 = total_prompt_tokens
        .and_then(|v| i64::try_from(v).ok())
        .unwrap_or(0);
    let selected = lookup_pricing(model, None, prompt_i64, now_unix_secs())?;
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

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn non_empty_str<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_compaction_tag(tag: &str) -> bool {
    let upper = tag.trim().to_ascii_uppercase();
    upper == "SUMMARY" || upper.contains("COMPACTION")
}

fn is_discarded_tag(tag: &str) -> bool {
    tag.trim().to_ascii_uppercase().contains("DISCARDED")
}

/// Extract canonical token counts from any provider's usage payload via the
/// shared `tofu_core_utils::cost_engine` normalizer and cache-convention split.
///
/// `input_tokens` represents the total prompt size sent on the round (uncached
/// plus cached tokens for both OpenAI-inclusive and Anthropic-residual layouts).
pub fn extract_usage_counts(usage: &Value) -> RoundTokenCounts {
    if !usage.is_object() {
        return RoundTokenCounts::default();
    }
    let norm = normalize_usage(usage);
    let (_, total_input) = split_input_tokens(usage);
    let input_tokens = total_input.max(0) as u64;
    let output_tokens = norm
        .get("output")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0) as u64;
    let cache_read_tokens = norm
        .get("cache_read")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0) as u64;
    let cache_write_tokens = norm
        .get("cache_write")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0) as u64;
    let thinking_tokens = norm
        .get("thinking")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0) as u64;
    RoundTokenCounts {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        thinking_tokens,
    }
}

/// Compute exact estimated USD cost for one raw provider usage payload via
/// the single `tofu_core_utils::pricing` authority, honoring Anthropic 5m vs 1h
/// cache writes, >272K/>200K context tiers, Responses details, and Gemini usage.
pub fn estimate_raw_usage_cost_usd(model: &str, raw_usage: &Value) -> f64 {
    let Some(usage_map) = raw_usage.as_object() else {
        return 0.0;
    };
    let pdata = default_pricing_data();
    compute_model_cost(usage_map, model, None, &pdata, now_unix_secs(), false)
        .and_then(|c| c.get("costUsd").and_then(Value::as_f64))
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0)
}

/// Compute authoritative USD cost for one round from normalized counts and
/// model pricing via `tofu_core_utils::pricing`.
pub fn estimate_round_cost_usd(model: &str, counts: RoundTokenCounts) -> f64 {
    let mut usage_map = Map::new();
    usage_map.insert("prompt_tokens".into(), json!(counts.input_tokens));
    usage_map.insert("completion_tokens".into(), json!(counts.output_tokens));
    if counts.cache_read_tokens > 0 {
        usage_map.insert("cache_read_tokens".into(), json!(counts.cache_read_tokens));
    }
    if counts.cache_write_tokens > 0 {
        usage_map.insert(
            "cache_write_tokens".into(),
            json!(counts.cache_write_tokens),
        );
    }
    if counts.thinking_tokens > 0 {
        usage_map.insert("reasoning_tokens".into(), json!(counts.thinking_tokens));
    }
    let pdata = default_pricing_data();
    compute_model_cost(&usage_map, model, None, &pdata, now_unix_secs(), false)
        .and_then(|c| c.get("costUsd").and_then(Value::as_f64))
        .unwrap_or(0.0)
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

/// Cumulative usage, per-round ledger, and authoritative cost accumulator for
/// one Turn attempt.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnUsageTotals {
    pub rounds: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub thinking_tokens: u64,
    pub estimated_cost_usd: f64,
    pub llm_elapsed_ms: u64,
    pub first_ttft_ms: Option<u64>,
    pub api_rounds: Vec<Value>,
    pub last_round_usage: Option<Value>,
    pub last_model: Option<String>,
    pub last_provider_id: Option<String>,
    pub estimated: bool,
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
        let mut usage_map = raw_usage.as_object().cloned().unwrap_or_default();

        let dispatch = usage_map
            .get("_dispatch")
            .and_then(Value::as_object)
            .cloned();
        let resolved_model = dispatch
            .as_ref()
            .and_then(|d| non_empty_str(d, "model"))
            .unwrap_or(model)
            .to_owned();
        let effective_provider = dispatch
            .as_ref()
            .and_then(|d| {
                non_empty_str(d, "provider_id").or_else(|| non_empty_str(d, "providerId"))
            })
            .map(str::to_owned);
        let key_name = dispatch
            .as_ref()
            .and_then(|d| non_empty_str(d, "key"))
            .map(str::to_owned);
        let key_tail = dispatch
            .as_ref()
            .and_then(|d| non_empty_str(d, "key_tail"))
            .map(str::to_owned);
        let subscription_provider = dispatch
            .as_ref()
            .and_then(|d| {
                non_empty_str(d, "subscription_provider")
                    .or_else(|| non_empty_str(d, "subscriptionProvider"))
            })
            .map(str::to_owned);
        let account_id = dispatch
            .as_ref()
            .and_then(|d| {
                non_empty_str(d, "account_id").or_else(|| non_empty_str(d, "accountId"))
            })
            .map(str::to_owned);

        if let Some(elapsed) = usage_map.get("stream_elapsed_ms").and_then(Value::as_u64) {
            self.llm_elapsed_ms = self.llm_elapsed_ms.saturating_add(elapsed);
        }
        if self.first_ttft_ms.is_none() {
            if let Some(ttft) = usage_map
                .get("ttft_ms")
                .or_else(|| usage_map.get("ttftMs"))
                .and_then(Value::as_u64)
            {
                self.first_ttft_ms = Some(ttft);
            }
        }

        // Preserve Anthropic's native residual `input_tokens` untouched while
        // ensuring canonical OpenAI-style totals are populated for downstream
        // consumers (`cost_engine`, `normalizeTokenUsage`, billing, payroll).
        usage_map
            .entry("prompt_tokens".to_owned())
            .or_insert_with(|| json!(counts.input_tokens));
        usage_map
            .entry("completion_tokens".to_owned())
            .or_insert_with(|| json!(counts.output_tokens));
        usage_map
            .entry("total_tokens".to_owned())
            .or_insert_with(|| json!(counts.input_tokens.saturating_add(counts.output_tokens)));
        if counts.cache_read_tokens > 0 {
            usage_map
                .entry("cache_read_tokens".to_owned())
                .or_insert_with(|| json!(counts.cache_read_tokens));
        }
        if counts.cache_write_tokens > 0 {
            usage_map
                .entry("cache_write_tokens".to_owned())
                .or_insert_with(|| json!(counts.cache_write_tokens));
        }
        if counts.thinking_tokens > 0 {
            usage_map
                .entry("reasoning_tokens".to_owned())
                .or_insert_with(|| json!(counts.thinking_tokens));
        }

        let pricing_model = if !model.trim().is_empty() {
            model.trim()
        } else {
            resolved_model.as_str()
        };
        let pdata = default_pricing_data();
        let now_secs = now_unix_secs();
        let round_cost_obj = compute_model_cost(
            &usage_map,
            pricing_model,
            effective_provider.as_deref(),
            &pdata,
            now_secs,
            false,
        )
        .or_else(|| {
            if !resolved_model.is_empty() && resolved_model != pricing_model {
                compute_model_cost(
                    &usage_map,
                    &resolved_model,
                    effective_provider.as_deref(),
                    &pdata,
                    now_secs,
                    false,
                )
            } else {
                None
            }
        });

        let round_cost_usd = round_cost_obj
            .as_ref()
            .and_then(|c| c.get("costUsd").and_then(Value::as_f64))
            .or_else(|| {
                usage_map
                    .get("cost_usd")
                    .or_else(|| usage_map.get("costUsd"))
                    .or_else(|| usage_map.get("total_cost_usd"))
                    .or_else(|| usage_map.get("estimated_cost_usd"))
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v >= 0.0)
            })
            .unwrap_or(0.0);

        self.rounds = self.rounds.saturating_add(1);
        if usage_map.get("estimated") == Some(&Value::Bool(true)) {
            self.estimated = true;
        }
        self.input_tokens = self.input_tokens.saturating_add(counts.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(counts.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(counts.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(counts.cache_write_tokens);
        self.thinking_tokens = self.thinking_tokens.saturating_add(counts.thinking_tokens);
        self.estimated_cost_usd = py_round(self.estimated_cost_usd + round_cost_usd, 6);
        if tag.eq_ignore_ascii_case("SUMMARY") {
            self.compaction.record(counts, round_cost_usd);
        }

        usage_map.insert("estimated_cost_usd".into(), json!(round_cost_usd));

        let compaction = is_compaction_tag(tag);
        let discarded = is_discarded_tag(tag);
        let has_measured_usage = counts.input_tokens > 0
            || counts.output_tokens > 0
            || counts.cache_read_tokens > 0
            || counts.cache_write_tokens > 0
            || counts.thinking_tokens > 0
            || round_cost_obj.is_some();

        if has_measured_usage {
            let mut round_row = Map::new();
            round_row.insert("round".into(), json!(round_num));
            round_row.insert("tag".into(), json!(tag));
            round_row.insert(
                "kind".into(),
                json!(if compaction { "compaction" } else { "agent" }),
            );
            if !pricing_model.is_empty() {
                round_row.insert("model".into(), json!(pricing_model));
            }
            if let Some(ref pid) = effective_provider {
                round_row.insert("providerId".into(), json!(pid));
            }
            if let Some(ref sub) = subscription_provider {
                round_row.insert("subscriptionProvider".into(), json!(sub));
            }
            if let Some(ref acct) = account_id {
                round_row.insert("accountId".into(), json!(acct));
            }
            round_row.insert("requestTimestampMs".into(), json!(now_unix_ms()));
            round_row.insert("usage".into(), Value::Object(usage_map.clone()));
            if let Some(cost_val) = round_cost_obj {
                round_row.insert("cost".into(), cost_val);
            }
            self.api_rounds.push(Value::Object(round_row));
        }

        // Only response-authoring agent rounds update the serving route and
        // live context gauge (`TurnLastRoundUsage`, strict schema).
        if !compaction && !discarded {
            if !pricing_model.is_empty() {
                self.last_model = Some(pricing_model.to_owned());
            } else if !resolved_model.is_empty() {
                self.last_model = Some(resolved_model.clone());
            }
            if let Some(ref pid) = effective_provider {
                self.last_provider_id = Some(pid.clone());
            }

            let mut lru = Map::new();
            lru.insert("round".into(), json!(round_num));
            if !pricing_model.is_empty() {
                lru.insert("model".into(), json!(pricing_model));
            }
            if !resolved_model.is_empty() {
                lru.insert("resolvedModel".into(), json!(resolved_model));
            }
            if let Some(ref pid) = effective_provider {
                lru.insert("providerId".into(), json!(pid));
            }
            if let Some(ref kn) = key_name {
                lru.insert("keyName".into(), json!(kn));
            }
            if let Some(ref kt) = key_tail {
                lru.insert("keyTail".into(), json!(kt));
            }
            if !tag.trim().is_empty() {
                lru.insert("tag".into(), json!(tag.trim()));
            }
            if let Some(rr) = usage_map
                .get("_reasoning_resolution")
                .filter(|v| v.is_object())
            {
                lru.insert("reasoningResolution".into(), rr.clone());
            }
            lru.insert("tokensIn".into(), json!(counts.input_tokens));
            lru.insert("tokensOut".into(), json!(counts.output_tokens));
            self.last_round_usage = Some(Value::Object(lru));
        }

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

    /// Compute the authoritative settled-cost object for `TurnProjection.cost`
    /// using the single `tofu_core_utils::{cost_engine, pricing}` authority.
    pub fn settled_cost(
        &self,
        fallback_model: Option<&str>,
        fallback_provider: Option<&str>,
    ) -> Option<Value> {
        let model = self
            .last_model
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| fallback_model.filter(|s| !s.is_empty()))
            .unwrap_or("");
        let provider = self
            .last_provider_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| fallback_provider.filter(|s| !s.is_empty()));

        let priced_rounds: Vec<&Value> = self
            .api_rounds
            .iter()
            .filter(|row| row.get("cost").is_some_and(Value::is_object))
            .collect();

        if priced_rounds.len() == 1 && self.api_rounds.len() == 1 {
            return priced_rounds[0].get("cost").cloned();
        }
        if !priced_rounds.is_empty() {
            let rounds_val = Value::Array(self.api_rounds.clone());
            let usage_val = self.to_projection_json();
            if let Ok(folded) = fold_stored_quotes(&rounds_val, &usage_val, model, provider) {
                if folded.is_object() {
                    return Some(folded);
                }
            }
        }
        if self.input_tokens == 0
            && self.output_tokens == 0
            && self.cache_read_tokens == 0
            && self.cache_write_tokens == 0
            && self.estimated_cost_usd <= 0.0
        {
            return None;
        }
        let proj_usage = self.to_projection_json();
        let usage_map = proj_usage.as_object()?;
        let pdata = default_pricing_data();
        compute_model_cost(usage_map, model, provider, &pdata, now_unix_secs(), false)
    }

    /// Project cumulative Turn usage carrying both camelCase fields (consumed
    /// by Rust tests & Turn runtime) and canonical snake_case fields (consumed
    /// by `cost_engine`, `normalizeTokenUsage`, billing, and office payroll).
    pub fn to_projection_json(&self) -> Value {
        let total = self.input_tokens.saturating_add(self.output_tokens);
        let mut obj = Map::new();
        obj.insert("rounds".into(), json!(self.rounds));
        obj.insert("inputTokens".into(), json!(self.input_tokens));
        obj.insert("outputTokens".into(), json!(self.output_tokens));
        obj.insert("totalTokens".into(), json!(total));
        obj.insert("cacheReadTokens".into(), json!(self.cache_read_tokens));
        obj.insert("cacheWriteTokens".into(), json!(self.cache_write_tokens));
        obj.insert("thinkingTokens".into(), json!(self.thinking_tokens));
        obj.insert("estimatedCostUsd".into(), json!(self.estimated_cost_usd));
        // Canonical OpenAI/billing snake_case fields keep every downstream
        // consumer (`normalizeTokenUsage`, `cost_engine`, billing) in lock-step.
        obj.insert("prompt_tokens".into(), json!(self.input_tokens));
        obj.insert("completion_tokens".into(), json!(self.output_tokens));
        obj.insert("total_tokens".into(), json!(total));
        obj.insert("cache_read_tokens".into(), json!(self.cache_read_tokens));
        obj.insert("cache_write_tokens".into(), json!(self.cache_write_tokens));
        if self.thinking_tokens > 0 {
            obj.insert("reasoning_tokens".into(), json!(self.thinking_tokens));
        }
        if self.estimated_cost_usd > 0.0 {
            obj.insert("cost_usd".into(), json!(self.estimated_cost_usd));
        }
        if self.estimated {
            obj.insert("estimated".into(), json!(true));
        }
        if self.llm_elapsed_ms > 0 {
            obj.insert("stream_elapsed_ms".into(), json!(self.llm_elapsed_ms));
        }
        if self.compaction.rounds > 0 {
            obj.insert(
                "compactionUsage".into(),
                self.compaction.to_projection_json(),
            );
        }
        Value::Object(obj)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accumulates_usage_and_cost_across_providers() {
        let mut tracker = TurnUsageTotals::default();
        // Anthropic translated usage carries full `prompt_tokens` alongside
        // residual `input_tokens` + cache read/write counts.
        let ev1 = tracker.record_round(
            1,
            "claude-sonnet-4",
            "R1",
            &json!({
                "prompt_tokens": 1000,
                "input_tokens": 500,
                "completion_tokens": 200,
                "cache_read_input_tokens": 400,
                "cache_creation_input_tokens": 100,
                "_dispatch": {
                    "model": "claude-sonnet-4",
                    "provider_id": "anthropic",
                    "key": "primary",
                    "key_tail": "abcd"
                },
                "stream_elapsed_ms": 1250
            }),
        );
        assert_eq!(ev1["tokensIn"], 1000);
        assert_eq!(ev1["tokensOut"], 200);
        assert!(tracker.estimated_cost_usd > 0.0);
        assert_eq!(tracker.api_rounds.len(), 1);
        assert_eq!(
            tracker.last_round_usage.as_ref().unwrap()["providerId"],
            json!("anthropic")
        );
        assert_eq!(
            tracker.last_round_usage.as_ref().unwrap()["keyTail"],
            json!("abcd")
        );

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
        assert_eq!(tracker.cache_write_tokens, 100);
        assert_eq!(tracker.thinking_tokens, 80);
        let proj = tracker.to_projection_json();
        assert_eq!(proj["totalTokens"], 1850);
        assert_eq!(proj["prompt_tokens"], 1500);
        assert_eq!(proj["completion_tokens"], 350);
        assert_eq!(proj["cache_read_tokens"], 500);
        assert_eq!(proj["reasoning_tokens"], 80);
        assert_eq!(proj["stream_elapsed_ms"], 1250);

        let settled = tracker
            .settled_cost(Some("claude-sonnet-4"), Some("anthropic"))
            .expect("multi-round settled cost");
        assert_eq!(settled["pricingSource"], json!("api_round_aggregate"));
        assert!(settled["costCny"].as_f64().unwrap() > 0.0);
        assert!(settled["costUsd"].as_f64().unwrap() > 0.0);
        assert_eq!(settled["totalInputTokens"], json!(1500));
        assert_eq!(settled["outputTokens"], json!(350));
    }

    #[test]
    fn extracts_openai_responses_nested_cache_and_reasoning_and_deepseek_real_rates() {
        let mut tracker = TurnUsageTotals::default();
        tracker.record_round(
            1,
            "gpt-5.6-sol",
            "R1",
            &json!({
                "input_tokens": 10_000,
                "output_tokens": 1_000,
                "input_tokens_details": {"cached_tokens": 8_000},
                "output_tokens_details": {"reasoning_tokens": 600},
            }),
        );
        assert_eq!(tracker.input_tokens, 10_000);
        assert_eq!(tracker.cache_read_tokens, 8_000);
        assert_eq!(tracker.thinking_tokens, 600);
        let cost = tracker
            .settled_cost(Some("gpt-5.6-sol"), None)
            .expect("gpt-5.6-sol cost");
        // GPT-5.6 Sol: $5/M uncached (2000 -> $0.01), $0.5/M cached (8000 -> $0.004),
        // $30/M output (1000 -> $0.03) => $0.044 USD.
        assert_eq!(cost["costUsd"], json!(0.044));
        assert_eq!(cost["inputTokens"], json!(2_000));
        assert_eq!(cost["totalInputTokens"], json!(10_000));

        // Compaction summary rounds must not overwrite serving route lastRoundUsage.
        tracker.record_round(
            2,
            "deepseek-v4.1-flash-1017",
            "SUMMARY",
            &json!({"prompt_tokens": 5000, "completion_tokens": 300}),
        );
        assert_eq!(
            tracker.last_round_usage.as_ref().unwrap()["model"],
            json!("gpt-5.6-sol")
        );
        assert_eq!(tracker.api_rounds[1]["kind"], json!("compaction"));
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
