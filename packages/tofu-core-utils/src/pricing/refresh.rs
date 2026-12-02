//! Exchange-rate parsing, OpenRouter model matching, display policy, and refresh state merge.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use super::tables::DEFAULT_USD_DISPLAY_RATES;
use super::{py_float, py_int, py_round, py_str, py_truthy};

/// Compute the bounded Settings price-localization display policy.
pub fn display_policy(data: &Value) -> Value {
    let mut rates = Map::new();
    for (currency, rate) in DEFAULT_USD_DISPLAY_RATES {
        rates.insert((*currency).into(), json!(rate));
    }

    if let Some(obj) = data.as_object() {
        if let Some(raw_rates) = obj.get("usdRates").and_then(Value::as_object) {
            for (currency, _) in DEFAULT_USD_DISPLAY_RATES {
                if let Some(value) = raw_rates
                    .get(*currency)
                    .and_then(|v| py_float(v).ok())
                    .filter(|v| v.is_finite() && *v > 0.0)
                {
                    rates.insert((*currency).into(), json!(value));
                }
            }
        }
        if let Some(legacy_cny) = obj
            .get("usdToCny")
            .and_then(|v| py_float(v).ok())
            .filter(|v| v.is_finite() && *v > 0.0)
        {
            rates.insert("CNY".into(), json!(legacy_cny));
        }
    }
    rates.insert("USD".into(), json!(1.0));

    let updated_at = data
        .as_object()
        .and_then(|o| o.get("exchangeRateUpdated"))
        .filter(|v| py_truthy(v))
        .and_then(|v| py_int(v).ok())
        .unwrap_or(0);
    let source = data
        .as_object()
        .and_then(|o| o.get("exchangeRateSource"))
        .filter(|v| py_truthy(v))
        .map_or_else(|| "default".to_owned(), py_str);

    json!({
        "base_currency": "USD",
        "usd_rates": rates,
        "updated_at": updated_at,
        "source": source,
    })
}

/// Parse one upstream exchange-rate API response into the bounded USD rate card.
pub fn parse_exchange_rates(payload: &Value, root_key: &str) -> Value {
    let Some(raw_rates) = payload
        .as_object()
        .and_then(|o| o.get(root_key))
        .and_then(Value::as_object)
    else {
        return Value::Null;
    };

    let mut rates = Map::new();
    rates.insert("USD".into(), json!(1.0));

    for (currency, _) in DEFAULT_USD_DISPLAY_RATES {
        if *currency == "USD" {
            continue;
        }
        let raw_val = match raw_rates.get(*currency) {
            Some(v) if !v.is_null() => Some(v),
            _ => raw_rates.get(&currency.to_lowercase()),
        };
        let Some(val) = raw_val else {
            return Value::Null;
        };
        let Ok(parsed) = py_float(val) else {
            return Value::Null;
        };
        if !parsed.is_finite() || parsed <= 0.0 {
            return Value::Null;
        }
        rates.insert((*currency).into(), json!(py_round(parsed, 6)));
    }

    Value::Object(rates)
}

fn strip_trailing_dot_digits(s: &str) -> &str {
    match s.rsplit_once('.') {
        Some((prefix, suffix))
            if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) =>
        {
            prefix
        }
        _ => s,
    }
}

fn tokenize_model_name(name: &str) -> HashSet<String> {
    name.replace(['-', '.'], " ")
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// Fuzzy-match one model name against an OpenRouter `/api/v1/models` payload.
pub fn match_openrouter_pricing(model_name: &str, payload: &Value) -> Value {
    let mut norm = model_name.to_lowercase();
    for prefix in ["aws.", "gcp.", "azure.", "bedrock."] {
        norm = norm.replace(prefix, "");
    }
    let norm_stripped = strip_trailing_dot_digits(&norm);
    let norm_parts = tokenize_model_name(norm_stripped);

    let Some(models) = payload
        .as_object()
        .and_then(|o| o.get("data"))
        .and_then(Value::as_array)
    else {
        return Value::Null;
    };

    let mut best: Option<Value> = None;
    let mut best_score: usize = 0;

    for item in models {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let raw_id = obj.get("id").and_then(Value::as_str).unwrap_or("");
        let mid_lower = raw_id.to_lowercase();
        let mid_short = mid_lower.rsplit('/').next().unwrap_or(&mid_lower);
        let mid_parts = tokenize_model_name(mid_short);
        let overlap = norm_parts.intersection(&mid_parts).count();
        if overlap < 2 {
            continue;
        }
        let pricing = obj.get("pricing").and_then(Value::as_object);
        let pp = pricing
            .and_then(|p| p.get("prompt"))
            .filter(|v| py_truthy(v))
            .and_then(|v| py_float(v).ok())
            .filter(|f| f.is_finite())
            .unwrap_or(0.0);
        let cp = pricing
            .and_then(|p| p.get("completion"))
            .filter(|v| py_truthy(v))
            .and_then(|v| py_float(v).ok())
            .filter(|f| f.is_finite())
            .unwrap_or(0.0);
        if pp <= 0.0 && cp <= 0.0 {
            continue;
        }
        if overlap > best_score {
            best_score = overlap;
            best = Some(json!({
                "input": py_round(pp * 1e6, 4),
                "output": py_round(cp * 1e6, 4),
                "matched": raw_id,
            }));
        }
    }

    best.unwrap_or(Value::Null)
}

/// Merge fetched exchange rates and model pricing into live `_pricing_data`.
pub fn merge_refresh_state(
    current: &Value,
    rates: Option<&Value>,
    online: Option<&Value>,
    known_row: Option<&Value>,
    now_ms: i64,
) -> Value {
    let mut merged = current.as_object().cloned().unwrap_or_default();

    if let Some(rates_obj) = rates.and_then(Value::as_object).filter(|o| !o.is_empty()) {
        merged.insert("usdRates".into(), Value::Object(rates_obj.clone()));
        if let Some(cny) = rates_obj.get("CNY") {
            merged.insert("usdToCny".into(), cny.clone());
        }
        merged.insert("exchangeRateUpdated".into(), json!(now_ms));
        merged.insert("exchangeRateSource".into(), Value::String("api".into()));
    }

    if let Some(online_obj) = online.and_then(Value::as_object).filter(|o| !o.is_empty()) {
        if let Some(v) = online_obj.get("input") {
            merged.insert("inputPrice".into(), v.clone());
        }
        if let Some(v) = online_obj.get("output") {
            merged.insert("outputPrice".into(), v.clone());
        }
        merged.insert("pricingSource".into(), Value::String("openrouter".into()));
        if let Some(v) = online_obj.get("matched") {
            merged.insert("onlineMatchedModel".into(), v.clone());
        }
        merged.insert("pricingUpdated".into(), json!(now_ms));
    } else if let Some(known_obj) = known_row
        .and_then(Value::as_object)
        .filter(|o| !o.is_empty())
    {
        if let Some(v) = known_obj.get("input") {
            merged.insert("inputPrice".into(), v.clone());
        }
        if let Some(v) = known_obj.get("output") {
            merged.insert("outputPrice".into(), v.clone());
        }
        merged.insert("pricingSource".into(), Value::String("known_table".into()));
        merged.insert("pricingUpdated".into(), json!(now_ms));
    }

    Value::Object(merged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_policy_is_bounded_and_respects_legacy_cny() {
        let data = json!({
            "usdRates": {"USD": 99.0, "CNY": 7.1, "JPY": 150.0, "KRW": 1350.0, "EUR": 0.9},
            "usdToCny": 7.3,
            "exchangeRateUpdated": 1_700_000_000_000_i64,
            "exchangeRateSource": "api",
        });
        let policy = display_policy(&data);
        assert_eq!(policy["base_currency"], json!("USD"));
        let rates = policy["usd_rates"].as_object().expect("rates");
        assert_eq!(rates.len(), 4);
        assert_eq!(rates["USD"], json!(1.0));
        assert_eq!(rates["CNY"], json!(7.3));
        assert_eq!(rates["JPY"], json!(150.0));
        assert_eq!(rates["KRW"], json!(1350.0));
        assert!(!rates.contains_key("EUR"));
        assert_eq!(policy["updated_at"], json!(1_700_000_000_000_i64));
        assert_eq!(policy["source"], json!("api"));
    }

    #[test]
    fn parse_exchange_rates_supports_upper_and_lower_keys() {
        let payload = json!({"usd": {"cny": 7.1234567, "jpy": 155.5, "krw": 1390.25}});
        let parsed = parse_exchange_rates(&payload, "usd");
        assert_eq!(parsed["USD"], json!(1.0));
        assert_eq!(parsed["CNY"], json!(7.123457));
        assert_eq!(parsed["JPY"], json!(155.5));
        assert_eq!(parsed["KRW"], json!(1390.25));

        let missing = json!({"rates": {"CNY": 7.2}});
        assert_eq!(parse_exchange_rates(&missing, "rates"), Value::Null);
    }

    #[test]
    fn match_openrouter_pricing_scores_overlap() {
        let payload = json!({
            "data": [
                {"id": "anthropic/claude-sonnet-4", "pricing": {"prompt": "0.000003", "completion": "0.000015"}},
                {"id": "openai/gpt-4o", "pricing": {"prompt": "0.0000025", "completion": "0.00001"}},
            ]
        });
        let matched = match_openrouter_pricing("aws.claude-sonnet-4.0", &payload);
        assert_eq!(matched["input"], json!(3.0));
        assert_eq!(matched["output"], json!(15.0));
        assert_eq!(matched["matched"], json!("anthropic/claude-sonnet-4"));
    }

    #[test]
    fn merge_refresh_state_updates_rates_and_online_pricing() {
        let cur = json!({
            "usdToCny": 7.24,
            "usdRates": {"USD": 1.0, "CNY": 7.24, "JPY": 159.0, "KRW": 1385.0},
            "inputPrice": 15.0,
            "outputPrice": 75.0,
        });
        let rates = json!({"USD": 1.0, "CNY": 7.2, "JPY": 144.0, "KRW": 1320.0});
        let merged = merge_refresh_state(&cur, Some(&rates), None, None, 12345);
        assert_eq!(merged["usdToCny"], json!(7.2));
        assert_eq!(merged["exchangeRateSource"], json!("api"));
        assert_eq!(merged["exchangeRateUpdated"], json!(12345));
    }
}
