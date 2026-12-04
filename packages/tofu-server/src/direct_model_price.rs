//! Freeze the exact USD offering used by a single direct provider exchange.

use serde_json::{json, Value};
use tofu_business_domains::billing::core_ops::cost_breakdown_op;
use tofu_core_lib::cost_engine::{
    billable_usage_evidence, normalize_usage, validate_reported_usage_counters,
};
use tofu_core_rs::engine::provider_routing::ProviderDialect;

pub(crate) struct DirectModelPrice {
    rates: [f64; 4],
}

impl DirectModelPrice {
    pub(crate) fn from_offering(pricing: &Value) -> Option<Self> {
        if pricing["currency"] != "USD" || pricing["unit"] != "per_million_tokens" {
            return None;
        }
        let rate = |key: &str| {
            pricing[key]
                .as_f64()
                .filter(|rate| rate.is_finite() && *rate >= 0.0)
        };
        Some(Self {
            rates: [
                rate("input")?,
                rate("output")?,
                rate("cache_read")?,
                rate("cache_write")?,
            ],
        })
    }

    pub(crate) fn is_free(&self) -> bool {
        self.rates == [0.0; 4]
    }

    pub(crate) fn reserve(&self, context_window: u64, output: u64, margin: f64) -> Option<i64> {
        let [input, output_rate, read, write] = self.rates;
        // Every input token is covered at the most expensive applicable rate.
        // Reserve for the route window, since local prompt estimates can differ.
        let input_ceiling = (context_window as f64 * input.max(read).max(write)).ceil();
        let output_ceiling = (output as f64 * output_rate).ceil();
        let base = input_ceiling + output_ceiling;
        // Independently rounded input/cache buckets can add at most one microcredit
        // relative to the rounded combined amount.
        let rounding = f64::from(input_ceiling > 0.0 && (read > 0.0 || write > 0.0));
        let funded = base + rounding;
        let held = funded + (funded * margin).ceil();
        (held.is_finite() && held > 0.0 && held < i64::MAX as f64).then(|| held as i64)
    }

    pub(crate) fn quote(
        &self,
        model: &str,
        provider: &str,
        usage: &Value,
        margin: f64,
        dialect: ProviderDialect,
    ) -> Option<Value> {
        validate_reported_usage_counters(usage).ok()?;
        let counts = normalize_usage(usage);
        let count = |key: &str| counts[key].as_i64().unwrap_or_default();
        let (input, output, read, write, thinking) = (
            count("input"),
            count("output"),
            count("cache_read"),
            count("cache_write"),
            count("thinking"),
        );
        // Validate bounds before using the common cache partition arithmetic.
        input
            .checked_add(output)?
            .checked_add(read)?
            .checked_add(write)?
            .checked_add(thinking)?;
        // The resolved provider protocol decides cache accounting. Inference
        // from the counters alone can misclassify impossible Chat counters.
        let uncached = if dialect == ProviderDialect::Anthropic {
            usage["input_tokens"].as_i64().unwrap_or(input)
        } else {
            input.checked_sub(read)?.checked_sub(write)?
        };
        if uncached < 0 {
            return None;
        }
        let output = if output == 0 { thinking } else { output };
        let [input_rate, output_rate, read_rate, write_rate] = self.rates;
        let usd = |tokens: i64, rate: f64| -> Option<f64> {
            let price = (tokens as f64 / 1_000_000.0) * rate;
            (price.is_finite() && price >= 0.0).then_some(price)
        };
        let breakdown = cost_breakdown_op(&json!({
            "model":model,"margin":margin,"cc":{
                "inputCostUsd":usd(uncached,input_rate)?,
                "outputCostUsd":usd(output,output_rate)?,
                "cacheReadCostUsd":usd(read,read_rate)?,
                "cacheWriteCostUsd":usd(write,write_rate)?,
                "pricingSnapshot":{
                    "source":"model_routing_actual_pricing","currency":"USD","unit":"per_million_tokens",
                    "rates":{"input":input_rate,"output":output_rate,"cache_read":read_rate,"cache_write":write_rate}
                }
            }
        })).ok()?;
        Some(json!({
            "model":model,"provider_id":provider,"usage":billable_usage_evidence(usage),
            "cost_micro":breakdown["micro"],"snapshot":breakdown["snapshot"],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_offer_prices_cache_tokens_without_charging_them_as_uncached() {
        let prices = DirectModelPrice::from_offering(&json!({
            "currency":"USD","unit":"per_million_tokens","input":2,"output":8,"cache_read":0.25,"cache_write":3,
        })).unwrap();
        let usage = json!({
            "prompt_tokens":100,"completion_tokens":10,"prompt_tokens_details":{"cached_tokens":40},
        });
        let quote = prices
            .quote("model", "provider", &usage, 0.2, ProviderDialect::Chat)
            .unwrap();
        assert_eq!(quote["cost_micro"], 252);
        assert_eq!(quote["snapshot"]["componentsMicro"]["cache_read"], 10);
        assert!(prices
            .quote(
                "model",
                "provider",
                &json!({"prompt_tokens":100}),
                0.2,
                ProviderDialect::Chat
            )
            .is_none());
        assert!(prices.quote("model","provider",&json!({
            "prompt_tokens":3,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":4},
        }),0.2, ProviderDialect::Chat).is_none());
        assert_eq!(prices.reserve(100, 10, 0.2), Some(458));
    }
}
