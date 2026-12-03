//! Cache rewrite/payback economics (`_cache_economics.py`).

use serde_json::{json, Map, Value};

use crate::cache_evidence::{
    current_cache_read, current_route_cache_cold, current_warm_prefix_tokens,
};
use crate::common::{nonneg_finite, py_is_truthy};

pub fn main_route(task: &Value) -> (String, Option<String>) {
    let Some(t) = task.as_object() else {
        return (String::new(), None);
    };
    let config = t.get("config").and_then(Value::as_object);
    let model = first_str(t.get("model"), config.and_then(|c| c.get("model"))).unwrap_or_default();
    let provider = first_str(
        t.get("provider_id"),
        first_str_val(
            config.and_then(|c| c.get("provider_id")),
            config.and_then(|c| c.get("providerId")),
        ),
    );
    (model, provider)
}

fn first_str_val<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if let Some(v) = a {
        if py_is_truthy(v) {
            return Some(v);
        }
    }
    if let Some(v) = b {
        if py_is_truthy(v) {
            return Some(v);
        }
    }
    None
}

fn first_str(a: Option<&Value>, b: Option<&Value>) -> Option<String> {
    let v = first_str_val(a, b)?;
    match v {
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// Pure arithmetic for `sent_step_rewrite_economics`.
pub fn sent_step_rewrite_economics(
    tokens_before: i64,
    tokens_after: i64,
    rates: Option<&Value>,
) -> Value {
    let before = tokens_before.max(0);
    let after = tokens_after.max(0);
    let mut res = Map::new();
    res.insert("admitted".into(), Value::Bool(false));
    res.insert("pricing_known".into(), Value::Bool(false));
    res.insert("tokens_before".into(), Value::from(before));
    res.insert("tokens_after".into(), Value::from(after));
    res.insert("cache_read_mul".into(), Value::Null);
    res.insert("cache_write_mul".into(), Value::Null);
    res.insert("keep_cost_tokens".into(), Value::Null);
    res.insert("rewrite_cost_tokens".into(), Value::Null);
    res.insert("reason".into(), Value::String("pricing_unverified".into()));

    if let Some(r) = rates.and_then(Value::as_object) {
        if let (Some(read_mul), Some(write_mul)) = (
            r.get("cacheReadMul").and_then(Value::as_f64),
            r.get("cacheWriteMul").and_then(Value::as_f64),
        ) {
            let keep = (before as f64) * read_mul;
            let rewrite = (after as f64) * write_mul;
            let admitted = rewrite < keep;
            res.insert("admitted".into(), Value::Bool(admitted));
            res.insert("pricing_known".into(), Value::Bool(true));
            res.insert("cache_read_mul".into(), json!(read_mul));
            res.insert("cache_write_mul".into(), json!(write_mul));
            res.insert("keep_cost_tokens".into(), json!(keep));
            res.insert("rewrite_cost_tokens".into(), json!(rewrite));
            res.insert(
                "reason".into(),
                Value::String(
                    if admitted {
                        "cheaper_next_request"
                    } else {
                        "rewrite_not_cheaper"
                    }
                    .into(),
                ),
            );
        }
    }
    Value::Object(res)
}

/// Pure arithmetic for `_proactive_cache_economics`.
///
/// Notice `payback_rounds_infinite` is returned as a boolean sentinel because JSON
/// rejects `Infinity`; Python maps `None` + `payback_rounds_infinite: true` -> `float('inf')`.
#[allow(clippy::too_many_arguments)]
pub fn proactive_cache_economics(
    task: &Value,
    tokens_before: i64,
    candidate_tokens: i64,
    rewrite_from_tokens: i64,
    actual_summary_cost: Option<&Value>,
    before_pricing: Option<&Value>,
    before_rates: Option<&Value>,
    after_pricing: Option<&Value>,
    after_rates: Option<&Value>,
    cache_read_override: Option<i64>,
    warm_prefix_override: Option<i64>,
    route_cold_override: Option<bool>,
) -> Value {
    proactive_cache_economics_full(
        task,
        tokens_before,
        candidate_tokens,
        rewrite_from_tokens,
        actual_summary_cost,
        None,
        before_pricing,
        before_rates,
        after_pricing,
        after_rates,
        cache_read_override,
        warm_prefix_override,
        route_cold_override,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn proactive_cache_economics_full(
    task: &Value,
    tokens_before: i64,
    candidate_tokens: i64,
    rewrite_from_tokens: i64,
    actual_summary_cost: Option<&Value>,
    summary_usage_tokens: Option<i64>,
    before_pricing: Option<&Value>,
    before_rates: Option<&Value>,
    after_pricing: Option<&Value>,
    after_rates: Option<&Value>,
    cache_read_override: Option<i64>,
    warm_prefix_override: Option<i64>,
    route_cold_override: Option<bool>,
) -> Value {
    let (model, provider_id) = main_route(task);

    let default_cost_val;
    let effective_summary_cost: Option<&Value> = match actual_summary_cost {
        Some(v) if !v.is_null() => Some(v),
        _ => {
            if summary_usage_tokens.unwrap_or(0) != 0 {
                default_cost_val = json!({"costUsd": Value::Null, "reason": "usage_unavailable"});
            } else {
                default_cost_val = json!({"costUsd": 0.0, "known": true});
            }
            Some(&default_cost_val)
        }
    };

    let mut summary_usd = effective_summary_cost
        .and_then(Value::as_object)
        .and_then(|m| nonneg_finite(m.get("costUsd")));
    if let Some(asc) = effective_summary_cost.and_then(Value::as_object) {
        let known_false = asc.get("known") == Some(&Value::Bool(false));
        let basis_bad = asc
            .get("costBasis")
            .and_then(Value::as_str)
            .unwrap_or("metered_api_equivalent")
            != "metered_api_equivalent";
        if known_false || basis_bad {
            summary_usd = None;
        }
    }

    let cache_read = cache_read_override
        .unwrap_or_else(|| current_cache_read(task))
        .max(0);
    let warm_prefix = warm_prefix_override
        .unwrap_or_else(|| current_warm_prefix_tokens(task))
        .max(0);
    let total_before = tokens_before.max(0);
    let total_after = candidate_tokens.max(0);
    let dropped = (total_before - total_after).max(0);
    let stable_prefix = rewrite_from_tokens
        .min(total_before)
        .min(total_after)
        .max(0);
    let cache_replay_before = total_before.min(warm_prefix);
    let cache_replay_after = total_after.min(warm_prefix);
    let rewrite_tokens = (cache_replay_after - stable_prefix).max(0);
    let route_cold = route_cold_override.unwrap_or_else(|| current_route_cache_cold(task));
    let uncached_dropped = if route_cold || warm_prefix == 0 {
        ((total_before - cache_replay_before) - (total_after - cache_replay_after)).max(0)
    } else {
        0
    };

    let mut res = Map::new();
    res.insert("cache_read_tokens".into(), Value::from(cache_read));
    res.insert("warm_prefix_tokens".into(), Value::from(warm_prefix));
    res.insert("route_cache_cold".into(), Value::Bool(route_cold));
    res.insert(
        "uncached_dropped_tokens".into(),
        Value::from(uncached_dropped),
    );
    res.insert(
        "cache_replay_tokens_before".into(),
        Value::from(cache_replay_before),
    );
    res.insert(
        "cache_replay_tokens_after".into(),
        Value::from(cache_replay_after),
    );
    res.insert("cache_rewrite_tokens".into(), Value::from(rewrite_tokens));
    res.insert("dropped_tokens".into(), Value::from(dropped));
    res.insert("cache_write_mul".into(), json!(1.0));
    res.insert("cache_read_mul".into(), json!(1.0));
    res.insert("marginal_savings_per_dropped_token".into(), json!(1.0));
    res.insert("rewrite_cost_tokens".into(), Value::from(rewrite_tokens));
    res.insert("summary_cost_tokens".into(), Value::Null);
    res.insert(
        "savings_per_round_tokens".into(),
        Value::from((cache_replay_before - cache_replay_after).max(0) + uncached_dropped),
    );
    res.insert("rewrite_cost_usd".into(), Value::Null);
    res.insert(
        "summary_cost_usd".into(),
        summary_usd.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    res.insert(
        "summary_cost_known".into(),
        Value::Bool(summary_usd.is_some()),
    );
    res.insert(
        "summary_cost_basis".into(),
        Value::String("metered_api_equivalent".into()),
    );
    res.insert("savings_per_round_usd".into(), Value::Null);
    res.insert("total_cost_usd".into(), Value::Null);
    res.insert("payback_rounds".into(), Value::Null);
    res.insert("payback_rounds_infinite".into(), Value::Bool(true));
    res.insert(
        "pricing_source".into(),
        Value::String("conservative_default".into()),
    );
    res.insert("pricing_known".into(), Value::Bool(false));

    let priced = (|| -> Option<()> {
        let bp = before_pricing?.as_object()?;
        let br = before_rates?.as_object()?;
        let ap = after_pricing?.as_object()?;
        let ar = after_rates?.as_object()?;

        let br_input = br.get("input")?.as_f64()?;
        let br_read_mul = br.get("cacheReadMul")?.as_f64()?;
        let br_currency = br.get("currency")?.as_str()?;
        let br_source = br.get("source")?.as_str()?;
        let br_fx = br.get("usdToCny").and_then(Value::as_f64);

        let ar_input = ar.get("input")?.as_f64()?;
        let ar_read_mul = ar.get("cacheReadMul")?.as_f64()?;
        let ar_write_mul = ar.get("cacheWriteMul")?.as_f64()?;
        let ar_currency = ar.get("currency")?.as_str()?;
        let ar_fx = ar.get("usdToCny").and_then(Value::as_f64);

        let before_input_usd = if br_currency == "CNY" {
            br_input / br_fx?
        } else {
            br_input
        };
        let after_input_usd = if ar_currency == "CNY" {
            ar_input / ar_fx?
        } else {
            ar_input
        };
        let replay_before_usd =
            (cache_replay_before as f64) * before_input_usd * br_read_mul / 1_000_000.0;
        let replay_after_usd =
            (cache_replay_after as f64) * after_input_usd * ar_read_mul / 1_000_000.0;
        let savings_usd = (replay_before_usd - replay_after_usd).max(0.0)
            + (uncached_dropped as f64) * after_input_usd / 1_000_000.0;
        let rewrite_usd = (rewrite_tokens as f64) * after_input_usd * ar_write_mul / 1_000_000.0;
        let total_usd = summary_usd.map(|s| rewrite_usd + s);

        if ![
            before_input_usd,
            after_input_usd,
            replay_before_usd,
            replay_after_usd,
            rewrite_usd,
            savings_usd,
        ]
        .iter()
        .all(|v| v.is_finite())
        {
            return None;
        }
        if let Some(t) = total_usd {
            if !t.is_finite() {
                return None;
            }
        }
        let reference_input_usd = if after_input_usd != 0.0 {
            after_input_usd
        } else {
            before_input_usd
        };
        let token_scale = if reference_input_usd > 0.0 {
            Some(1_000_000.0 / reference_input_usd)
        } else {
            None
        };
        let before_tier_id = bp
            .get("selectedTier")
            .and_then(Value::as_object)
            .and_then(|t| t.get("id"))
            .cloned()
            .unwrap_or(Value::Null);
        let after_tier_id = ap
            .get("selectedTier")
            .and_then(Value::as_object)
            .and_then(|t| t.get("id"))
            .cloned()
            .unwrap_or(Value::Null);

        res.insert("cache_write_mul".into(), json!(ar_write_mul));
        res.insert("cache_read_mul".into(), json!(br_read_mul));
        res.insert(
            "marginal_savings_per_dropped_token".into(),
            json!(if reference_input_usd > 0.0 {
                before_input_usd * br_read_mul / reference_input_usd
            } else {
                0.0
            }),
        );
        res.insert(
            "rewrite_cost_tokens".into(),
            json!(token_scale.map(|s| rewrite_usd * s).unwrap_or(0.0)),
        );
        res.insert(
            "summary_cost_tokens".into(),
            match (summary_usd, token_scale) {
                (Some(s), Some(sc)) => json!(s * sc),
                _ => Value::Null,
            },
        );
        res.insert(
            "savings_per_round_tokens".into(),
            json!(token_scale.map(|s| savings_usd * s).unwrap_or(0.0)),
        );
        res.insert("rewrite_cost_usd".into(), json!(rewrite_usd));
        res.insert("savings_per_round_usd".into(), json!(savings_usd));
        res.insert(
            "total_cost_usd".into(),
            total_usd.map(|t| json!(t)).unwrap_or(Value::Null),
        );
        if let Some(t) = total_usd {
            if savings_usd > 0.0 {
                let pr = t / savings_usd;
                if pr.is_finite() {
                    res.insert("payback_rounds".into(), json!(pr));
                    res.insert("payback_rounds_infinite".into(), Value::Bool(false));
                }
            }
        }
        res.insert("pricing_source".into(), Value::String(br_source.to_owned()));
        res.insert("pricing_known".into(), Value::Bool(true));

        let ar_source = ar.get("source").and_then(Value::as_str).unwrap_or("");
        res.insert(
            "pricing_before".into(),
            json!({
                "model": model,
                "provider_id": provider_id,
                "pricing_source": br_source,
                "currency": br_currency,
                "usd_to_cny": br_fx,
                "tier_id": before_tier_id,
                "input_rate_usd": before_input_usd,
                "cache_read_mul": br_read_mul,
            }),
        );
        res.insert(
            "pricing_after".into(),
            json!({
                "model": model,
                "provider_id": provider_id,
                "pricing_source": ar_source,
                "currency": ar_currency,
                "usd_to_cny": ar_fx,
                "tier_id": after_tier_id,
                "input_rate_usd": after_input_usd,
                "cache_read_mul": ar_read_mul,
                "cache_write_mul": ar_write_mul,
            }),
        );
        res.insert(
            "crosses_pricing_tier".into(),
            Value::Bool(before_tier_id != after_tier_id),
        );
        Some(())
    })();
    let _ = priced;

    Value::Object(res)
}

pub fn proactive_payback_policy(min_payback_rounds: f64, horizon: f64) -> (f64, &'static str) {
    let minimum = min_payback_rounds.max(0.0);
    if horizon > minimum {
        (horizon, "observed_compaction_cadence")
    } else {
        (minimum, "one_round")
    }
}
