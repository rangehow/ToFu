//! Pure-Rust day token-cost bucket accumulation, 6dp banker's rounding summary,
//! and catalog standard-tier model reprice planning.

use crate::daily_report::request_quotes::{Population, PriceQuote};
use crate::daily_report::todos::is_truthy;
use crate::error::StudioResult;
use crate::util::py_round;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

#[derive(Debug, Default, Clone)]
pub struct TokenCostState {
    pub input_tokens: f64,
    pub input_cost_cny: f64,
    pub output_tokens: f64,
    pub output_cost_cny: f64,
    pub cache_read_tokens: f64,
    pub cache_read_cost_cny: f64,
    pub cache_write_tokens: f64,
    pub cache_write_cost_cny: f64,
    pub cache_write_1h: f64,
    pub partial: bool,
    pub used_fallback_rates: bool,
}

fn num_or_zero(val: Option<&Value>) -> f64 {
    match val {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(true)) => 1.0,
        _ => 0.0,
    }
}

pub fn f64_as_token_value(v: f64) -> Value {
    if v.is_finite() && v.fract() == 0.0 && v >= (i64::MIN as f64) && v <= (i64::MAX as f64) {
        Value::from(v as i64)
    } else {
        json!(v)
    }
}

impl TokenCostState {
    pub fn from_json(val: &Value) -> Self {
        let Some(obj) = val.as_object() else {
            return Self::default();
        };
        let buckets = obj.get("buckets").and_then(Value::as_object);
        let read_bucket = |name: &str| -> (f64, f64) {
            let Some(b) = buckets.and_then(|m| m.get(name)).and_then(Value::as_object) else {
                return (0.0, 0.0);
            };
            (num_or_zero(b.get("tokens")), num_or_zero(b.get("cost_cny")))
        };
        let (input_tokens, input_cost_cny) = read_bucket("input");
        let (output_tokens, output_cost_cny) = read_bucket("output");
        let (cache_read_tokens, cache_read_cost_cny) = read_bucket("cache_read");
        let (cache_write_tokens, cache_write_cost_cny) = read_bucket("cache_write");
        Self {
            input_tokens,
            input_cost_cny,
            output_tokens,
            output_cost_cny,
            cache_read_tokens,
            cache_read_cost_cny,
            cache_write_tokens,
            cache_write_cost_cny,
            cache_write_1h: num_or_zero(obj.get("cache_write_1h")),
            partial: is_truthy(obj.get("partial")),
            used_fallback_rates: is_truthy(obj.get("used_fallback_rates")),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "buckets": {
                "input": { "tokens": f64_as_token_value(self.input_tokens), "cost_cny": self.input_cost_cny },
                "output": { "tokens": f64_as_token_value(self.output_tokens), "cost_cny": self.output_cost_cny },
                "cache_read": { "tokens": f64_as_token_value(self.cache_read_tokens), "cost_cny": self.cache_read_cost_cny },
                "cache_write": { "tokens": f64_as_token_value(self.cache_write_tokens), "cost_cny": self.cache_write_cost_cny },
            },
            "cache_write_1h": f64_as_token_value(self.cache_write_1h),
            "partial": self.partial,
            "used_fallback_rates": self.used_fallback_rates,
        })
    }

    pub fn add_population(
        &mut self,
        population: Option<&Population>,
        quote: Option<&PriceQuote>,
    ) -> (f64, f64) {
        let mut amount_cny = 0.0f64;
        let mut token_count = 0.0f64;

        let in_tok = population.and_then(|p| p.input).unwrap_or(0.0);
        let out_tok = population.and_then(|p| p.output).unwrap_or(0.0);
        let cr_tok = population.and_then(|p| p.cache_read).unwrap_or(0.0);
        let cw_tok = population.and_then(|p| p.cache_write).unwrap_or(0.0);

        self.input_tokens += in_tok;
        self.output_tokens += out_tok;
        self.cache_read_tokens += cr_tok;
        self.cache_write_tokens += cw_tok;
        token_count += in_tok + out_tok + cr_tok + cw_tok;

        if let Some(p) = population {
            self.cache_write_1h += p.cache_write_1h.unwrap_or(0.0);
        }

        if let Some(q) = quote {
            self.input_cost_cny += q.input_cost_cny;
            self.output_cost_cny += q.output_cost_cny;
            self.cache_read_cost_cny += q.cache_read_cost_cny;
            self.cache_write_cost_cny += q.cache_write_cost_cny;
            amount_cny += q.input_cost_cny
                + q.output_cost_cny
                + q.cache_read_cost_cny
                + q.cache_write_cost_cny;
            if matches!(
                q.pricing_source.as_str(),
                "default_estimate" | "qwen_default_estimate"
            ) {
                self.used_fallback_rates = true;
            }
        }
        (amount_cny, token_count)
    }

    pub fn add_json_population(
        &mut self,
        population: Option<&Map<String, Value>>,
        quote: Option<&Map<String, Value>>,
    ) -> (f64, f64) {
        let mut amount_cny = 0.0f64;
        let mut token_count = 0.0f64;

        let in_tok = population.map_or(0.0, |p| num_or_zero(p.get("inputTokens")));
        let out_tok = population.map_or(0.0, |p| num_or_zero(p.get("outputTokens")));
        let cr_tok = population.map_or(0.0, |p| num_or_zero(p.get("cacheReadTokens")));
        let cw_tok = population.map_or(0.0, |p| num_or_zero(p.get("cacheWriteTokens")));

        self.input_tokens += in_tok;
        self.output_tokens += out_tok;
        self.cache_read_tokens += cr_tok;
        self.cache_write_tokens += cw_tok;
        token_count += in_tok + out_tok + cr_tok + cw_tok;

        if let Some(p) = population {
            self.cache_write_1h += num_or_zero(p.get("cacheWrite1hTokens"));
        }

        if let Some(q) = quote {
            let in_c = num_or_zero(q.get("inputCostCny"));
            let out_c = num_or_zero(q.get("outputCostCny"));
            let cr_c = num_or_zero(q.get("cacheReadCostCny"));
            let cw_c = num_or_zero(q.get("cacheWriteCostCny"));
            self.input_cost_cny += in_c;
            self.output_cost_cny += out_c;
            self.cache_read_cost_cny += cr_c;
            self.cache_write_cost_cny += cw_c;
            amount_cny += in_c + out_c + cr_c + cw_c;
            if matches!(
                q.get("pricingSource").and_then(Value::as_str),
                Some("default_estimate" | "qwen_default_estimate")
            ) {
                self.used_fallback_rates = true;
            }
        }
        (amount_cny, token_count)
    }

    pub fn reprice_usage(&self) -> Option<Value> {
        if self.input_tokens == 0.0
            && self.output_tokens == 0.0
            && self.cache_read_tokens == 0.0
            && self.cache_write_tokens == 0.0
        {
            return None;
        }
        Some(json!({
            "input_tokens": f64_as_token_value(self.input_tokens),
            "output_tokens": f64_as_token_value(self.output_tokens),
            "cache_read_input_tokens": f64_as_token_value(self.cache_read_tokens),
            "cache_creation_input_tokens": f64_as_token_value(self.cache_write_tokens),
            "cache_creation": {
                "ephemeral_1h_input_tokens": f64_as_token_value(self.cache_write_1h),
            },
        }))
    }

    pub fn finish(&self, date_iso: &str, models: Vec<Value>) -> Value {
        let total_raw = self.input_cost_cny
            + self.output_cost_cny
            + self.cache_read_cost_cny
            + self.cache_write_cost_cny;
        json!({
            "date": date_iso,
            "buckets": {
                "input": {
                    "tokens": f64_as_token_value(self.input_tokens),
                    "cost_cny": py_round(self.input_cost_cny, 6),
                },
                "output": {
                    "tokens": f64_as_token_value(self.output_tokens),
                    "cost_cny": py_round(self.output_cost_cny, 6),
                },
                "cache_read": {
                    "tokens": f64_as_token_value(self.cache_read_tokens),
                    "cost_cny": py_round(self.cache_read_cost_cny, 6),
                },
                "cache_write": {
                    "tokens": f64_as_token_value(self.cache_write_tokens),
                    "cost_cny": py_round(self.cache_write_cost_cny, 6),
                },
            },
            "total_cny": py_round(total_raw, 6),
            "models": models,
            "partial": self.partial,
            "used_fallback_rates": self.used_fallback_rates,
        })
    }
}

pub fn plan_catalog_model_ids(
    model_pricing_keys: &[Value],
    qwen_pricing_keys: &[Value],
) -> Vec<String> {
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for v in model_pricing_keys.iter().chain(qwen_pricing_keys.iter()) {
        if let Some(s) = v.as_str() {
            if s != "_default" {
                ids.insert(s.to_owned());
            }
        }
    }
    ids.into_iter().collect()
}

pub fn round_model_estimate_cost(quote: &Map<String, Value>) -> f64 {
    let sum = num_or_zero(quote.get("inputCostCny"))
        + num_or_zero(quote.get("outputCostCny"))
        + num_or_zero(quote.get("cacheReadCostCny"))
        + num_or_zero(quote.get("cacheWriteCostCny"));
    py_round(sum, 6)
}

// ── RPC Handlers ──────────────────────────────────────────────────────────

pub fn op_token_costs_add_population(payload: &Value) -> StudioResult<Value> {
    let mut state = TokenCostState::from_json(payload.get("state").unwrap_or(&Value::Null));
    let pop = payload.get("population").and_then(Value::as_object);
    let quote = payload.get("quote").and_then(Value::as_object);
    let (amount_cny, token_count) = state.add_json_population(pop, quote);
    Ok(json!({
        "state": state.to_json(),
        "amount_cny": amount_cny,
        "token_count": f64_as_token_value(token_count),
    }))
}

pub fn op_token_costs_reprice_plan(payload: &Value) -> StudioResult<Value> {
    let state = TokenCostState::from_json(payload.get("state").unwrap_or(&Value::Null));
    let Some(usage) = state.reprice_usage() else {
        return Ok(json!({ "usage": Value::Null, "model_ids": [] }));
    };
    let mp_keys = payload
        .get("model_pricing_keys")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let qp_keys = payload
        .get("qwen_pricing_keys")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let model_ids = plan_catalog_model_ids(mp_keys, qp_keys);
    Ok(json!({
        "usage": usage,
        "model_ids": model_ids,
    }))
}

pub fn op_token_costs_finish(payload: &Value) -> StudioResult<Value> {
    let state = TokenCostState::from_json(payload.get("state").unwrap_or(&Value::Null));
    let date_iso = payload.get("date").and_then(Value::as_str).unwrap_or("");
    let model_quotes = payload
        .get("model_quotes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut estimates: Vec<Value> = Vec::with_capacity(model_quotes.len());
    for entry in model_quotes {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let cost_cny = obj
            .get("quote")
            .and_then(Value::as_object)
            .map_or(0.0, round_model_estimate_cost);
        estimates.push(json!({
            "id": id,
            "name": name,
            "cost_cny": cost_cny,
        }));
    }
    Ok(state.finish(date_iso, estimates))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_token_costs_accumulate_and_finish() {
        let mut st = TokenCostState::default();
        let q = json!({
            "inputTokens": 3000, "outputTokens": 2500,
            "cacheReadTokens": 8000, "cacheWriteTokens": 2000,
            "cacheWrite1hTokens": 1000,
            "inputCostCny": 0.0, "outputCostCny": 0.01,
            "cacheReadCostCny": 0.0008, "cacheWriteCostCny": 0.00325,
            "pricingSource": "resolved_price"
        });
        let (amt, toks) = st.add_json_population(q.as_object(), q.as_object());
        assert!((amt - 0.01405).abs() < 1e-12);
        assert_eq!(toks, 15500.0);
        assert!(!st.used_fallback_rates);
        let summary = st.finish("2026-11-18", vec![]);
        assert_eq!(summary["total_cny"], 0.01405);
        assert_eq!(summary["buckets"]["input"]["tokens"], 3000);
        assert_eq!(summary["buckets"]["cache_write"]["cost_cny"], 0.00325);
    }
}
