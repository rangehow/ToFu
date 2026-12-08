//! Freeze the exact USD offering used by a single direct provider exchange.

use serde_json::Value;
use tofu_core_rs::engine::provider_routing::ProviderDialect;
use tofu_core_utils::cost_engine::{
    billable_usage_evidence, normalize_usage, validate_reported_usage_counters,
};
use tofu_front_host::routes::execution::direct_model_pricing::{
    direct_request_quote, hold_micro, usd_rates,
};

pub(crate) struct DirectModelPrice {
    rates: [f64; 4],
}

impl DirectModelPrice {
    pub(crate) fn from_offering(pricing: &Value) -> Option<Self> {
        Some(Self {
            rates: usd_rates(pricing)?,
        })
    }

    pub(crate) fn is_free(&self) -> bool {
        self.rates == [0.0; 4]
    }

    pub(crate) fn reserve(&self, context_window: u64, output: u64, margin: f64) -> Option<i64> {
        hold_micro(self.rates, context_window, output, margin)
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
        direct_request_quote(
            self.rates,
            model,
            provider,
            margin,
            [uncached, output, read, write],
            Value::Object(billable_usage_evidence(usage)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tofu_business_domains::billing::core_ops::cost_breakdown_op;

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

    #[test]
    fn direct_quote_matches_wallet_component_and_margin_rounding() {
        let quote = direct_request_quote(
            [0.5, 1.5, 0.5, 1.5],
            "model",
            "provider",
            0.37,
            [1, 1, 1, 1],
            json!({"prompt_tokens":3,"completion_tokens":1}),
        )
        .unwrap();
        let wallet = cost_breakdown_op(&json!({
            "model":"model","margin":0.37,"cc":{
                "inputCostUsd":0.0000005,"outputCostUsd":0.0000015,
                "cacheReadCostUsd":0.0000005,"cacheWriteCostUsd":0.0000015,
            },
        }))
        .unwrap();
        assert_eq!(quote["snapshot"]["componentsMicro"], wallet["components"]);
        assert_eq!(quote["snapshot"]["marginMicro"], wallet["margin_micro"]);
        assert_eq!(quote["cost_micro"], wallet["micro"]);
    }
}
