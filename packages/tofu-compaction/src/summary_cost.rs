//! Summary-call pricing validation & aggregation (`_summary_cost.py`).

use serde_json::{json, Map, Value};

use crate::common::{nonneg_finite, py_round, strict_int};

pub const COST_BASIS: &str = "metered_api_equivalent";
const ESTIMATED_SOURCES: &[&str] = &["default_estimate", "qwen_default_estimate"];

pub fn unknown_cost(reason: &str) -> Value {
    json!({
        "costUsd": null,
        "known": false,
        "reason": reason,
        "costBasis": COST_BASIS,
    })
}

/// Exact port of `_summary_cost._verified_rates`.
pub fn verified_rates(pricing: &Value, usd_to_cny: Option<&Value>) -> Result<Value, String> {
    let Some(pobj) = pricing.as_object() else {
        return Err("pricing_unavailable".into());
    };
    if pobj.is_empty() {
        return Err("pricing_unavailable".into());
    }
    let source = match pobj.get("_pricingSource") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(v) if !v.is_null() && crate::common::py_is_truthy(v) => v.to_string(),
        _ => "resolved_price".to_owned(),
    };
    let currency = match pobj.get("currency") {
        Some(Value::String(s)) if !s.is_empty() => s.to_uppercase(),
        Some(v) if !v.is_null() && crate::common::py_is_truthy(v) => v.to_string().to_uppercase(),
        _ => "USD".to_owned(),
    };
    let unit = pobj
        .get("unit")
        .and_then(Value::as_str)
        .unwrap_or("per_million_tokens");
    if ESTIMATED_SOURCES.contains(&source.as_str())
        || (currency != "USD" && currency != "CNY")
        || unit != "per_million_tokens"
    {
        return Err("pricing_unavailable".into());
    }
    let input = nonneg_finite(pobj.get("input")).ok_or_else(|| "pricing_unavailable".to_owned())?;
    let output =
        nonneg_finite(pobj.get("output")).ok_or_else(|| "pricing_unavailable".to_owned())?;
    let cache_read_mul = match pobj.get("cacheReadMul") {
        Some(v) => nonneg_finite(Some(v)).ok_or_else(|| "pricing_unavailable".to_owned())?,
        None => 0.10,
    };
    let cache_write_mul = match pobj.get("cacheWriteMul") {
        Some(v) => nonneg_finite(Some(v)).ok_or_else(|| "pricing_unavailable".to_owned())?,
        None => 1.25,
    };
    if let Some(v) = pobj.get("cacheWrite1hMul") {
        if nonneg_finite(Some(v)).is_none() {
            return Err("pricing_unavailable".into());
        }
    }
    let exchange_rate = nonneg_finite(usd_to_cny);
    if currency == "CNY" && !exchange_rate.is_some_and(|r| r > 0.0) {
        return Err("exchange_rate_unavailable".into());
    }
    Ok(json!({
        "input": input,
        "output": output,
        "cacheReadMul": cache_read_mul,
        "cacheWriteMul": cache_write_mul,
        "currency": currency,
        "source": source,
        "usdToCny": if currency == "CNY" { exchange_rate.map(|v| json!(v)).unwrap_or(Value::Null) } else { Value::Null },
    }))
}

fn math_isclose_default(a: f64, b: f64) -> bool {
    let rel_tol = 1e-9_f64;
    let abs_tol = 0.0_f64;
    if a == b {
        return true;
    }
    if a.is_infinite() || b.is_infinite() || a.is_nan() || b.is_nan() {
        return false;
    }
    (a - b).abs() <= (rel_tol * a.abs().max(b.abs())).max(abs_tol)
}

/// Pure-Rust validation for `_lookup_verified_pricing` given the raw pricing row.
pub fn validate_raw_pricing(raw: &Value, prompt_tokens: i64) -> Result<(), String> {
    let Some(robj) = raw.as_object() else {
        return Err("pricing_unavailable".into());
    };
    if robj.is_empty() {
        return Err("pricing_unavailable".into());
    }
    let tiers_val = robj.get("contextTiers");
    let tiers: Vec<&Map<String, Value>> = match tiers_val {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(tobj) = item.as_object() else {
                    return Err("invalid_context_tiers".into());
                };
                out.push(tobj);
            }
            out
        }
        Some(_) => return Err("invalid_context_tiers".into()),
    };

    let mut limits: Vec<i64> = Vec::new();
    let check_rows: Vec<&Map<String, Value>> = if tiers.is_empty() {
        vec![robj]
    } else {
        tiers.clone()
    };
    for row in &check_rows {
        if nonneg_finite(row.get("input")).is_none() || nonneg_finite(row.get("output")).is_none() {
            return Err("pricing_unavailable".into());
        }
        if !tiers.is_empty() {
            let lim_val = row.get("maxPromptTokens").or_else(|| row.get("threshold"));
            let Some(lim) = lim_val.and_then(strict_int) else {
                return Err("invalid_context_tiers".into());
            };
            if lim <= 0 {
                return Err("invalid_context_tiers".into());
            }
            limits.push(lim);
        }
    }
    if !limits.is_empty() {
        let mut uniq = limits.clone();
        uniq.sort_unstable();
        uniq.dedup();
        let max_lim = *limits.iter().max().unwrap_or(&0);
        if uniq.len() != limits.len() || prompt_tokens > max_lim {
            return Err("unqualified_context_tier".into());
        }
    }

    let raw_currency = robj
        .get("currency")
        .and_then(Value::as_str)
        .unwrap_or("USD");
    let raw_unit = robj
        .get("unit")
        .and_then(Value::as_str)
        .unwrap_or("per_million_tokens");

    let mut all_rows: Vec<&Map<String, Value>> = Vec::with_capacity(1 + tiers.len());
    all_rows.push(robj);
    all_rows.extend(tiers);

    for row in all_rows {
        let cur = row
            .get("currency")
            .and_then(Value::as_str)
            .unwrap_or(raw_currency)
            .to_uppercase();
        let unit = row.get("unit").and_then(Value::as_str).unwrap_or(raw_unit);
        if (cur != "USD" && cur != "CNY") || unit != "per_million_tokens" {
            return Err("pricing_unavailable".into());
        }
        for key in [
            "input",
            "output",
            "cacheReadMul",
            "cacheWriteMul",
            "cache_read",
            "cache_write",
        ] {
            if let Some(v) = row.get(key) {
                if nonneg_finite(Some(v)).is_none() {
                    return Err("pricing_unavailable".into());
                }
            }
        }
        for (abs_key, mul_key, def_mul) in [
            ("cache_read", "cacheReadMul", 0.1_f64),
            ("cache_write", "cacheWriteMul", 1.25_f64),
        ] {
            if let Some(abs_val) = row.get(abs_key) {
                let abs_num = nonneg_finite(Some(abs_val))
                    .ok_or_else(|| "unresolved_cache_rate".to_owned())?;
                let input_rate = nonneg_finite(row.get("input").or_else(|| robj.get("input")));
                let mul = match row.get(mul_key).or_else(|| robj.get(mul_key)) {
                    Some(v) => nonneg_finite(Some(v)),
                    None => Some(def_mul),
                };
                match (input_rate, mul) {
                    (Some(ir), Some(m)) if math_isclose_default(abs_num, ir * m) => {}
                    _ => return Err("unresolved_cache_rate".into()),
                }
            }
        }
    }
    Ok(())
}

/// Validate a pre-recorded summary call cost row (`_recorded_cost`).
pub fn validate_recorded_cost(
    cost: &Value,
    model: &str,
    provider: &str,
    expected_prompt_tokens: i64,
    expected_1h_tokens: i64,
) -> Value {
    let Some(cobj) = cost.as_object() else {
        return unknown_cost("invalid_cost");
    };
    if cobj.get("costUsd").is_none() || cobj.get("costUsd") == Some(&Value::Null) {
        let reason = cobj
            .get("reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("pricing_unavailable");
        return unknown_cost(reason);
    }
    let amount = nonneg_finite(cobj.get("costUsd"));
    let snapshot = cobj.get("pricingSnapshot").and_then(Value::as_object);
    let src = cobj
        .get("pricingSource")
        .and_then(Value::as_str)
        .unwrap_or("");
    let valid_src = matches!(
        src,
        "provider_override" | "model_table" | "admitted_offering_price"
    );
    let Some(amount) = amount else {
        return unknown_cost("invalid_cost");
    };
    let Some(snap) = snapshot else {
        return unknown_cost("invalid_cost");
    };
    let snap_provider = snap
        .get("provider")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let req_provider = if provider.is_empty() {
        None
    } else {
        Some(provider)
    };
    if cobj.get("known") == Some(&Value::Bool(false))
        || cobj.get("costBasis").and_then(Value::as_str) != Some(COST_BASIS)
        || !valid_src
        || provider.is_empty()
        || snap.get("source").and_then(Value::as_str) != Some(src)
        || !matches!(
            snap.get("currency").and_then(Value::as_str),
            Some("USD" | "CNY")
        )
        || model.is_empty()
        || snap.get("model").and_then(Value::as_str) != Some(model)
        || snap_provider != req_provider
    {
        return unknown_cost("invalid_cost");
    }
    let Some(pt) = snap.get("selectedPromptTokens").and_then(strict_int) else {
        return unknown_cost("invalid_cost");
    };
    if pt != expected_prompt_tokens {
        return unknown_cost("invalid_cost");
    }
    let one_hour = cobj.get("cacheWrite1hTokens");
    let mut one_hour_val: Option<i64> = None;
    if let Some(oh) = one_hour {
        if !oh.is_null() {
            let Some(n) = strict_int(oh) else {
                return unknown_cost("invalid_cost");
            };
            if n != expected_1h_tokens {
                return unknown_cost("invalid_cost");
            }
            if n != 0 {
                one_hour_val = Some(n);
            }
        }
    }
    let mut rate_check = snap
        .get("rates")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(c) = snap.get("currency") {
        rate_check.insert("currency".into(), c.clone());
    }
    rate_check.insert("_pricingSource".into(), Value::String(src.to_owned()));
    if verified_rates(&Value::Object(rate_check), snap.get("usdToCny")).is_err() {
        return unknown_cost("invalid_cost");
    }
    let mut out = Map::new();
    out.insert("costUsd".into(), json!(amount));
    out.insert("known".into(), Value::Bool(true));
    out.insert("costBasis".into(), Value::String(COST_BASIS.into()));
    out.insert("pricingSource".into(), Value::String(src.to_owned()));
    out.insert("pricingSnapshot".into(), Value::Object(snap.clone()));
    if let Some(n) = one_hour_val {
        out.insert("cacheWrite1hTokens".into(), Value::from(n));
    }
    Value::Object(out)
}

/// Aggregate per-call priced entries into bounded `summary_cost_details` output.
pub fn aggregate_summary_cost_calls(call_rows: &[Value]) -> Value {
    let mut identities: Vec<Value> = Vec::new();
    let mut amounts: Vec<f64> = Vec::new();
    let mut unknown_count: usize = 0;

    for item in call_rows {
        let Some(iobj) = item.as_object() else {
            unknown_count += 1;
            continue;
        };
        let model = iobj
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let provider = iobj
            .get("providerId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let cost = iobj.get("cost").and_then(Value::as_object);
        let amount = cost
            .and_then(|c| c.get("costUsd"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite());
        if let Some(a) = amount {
            amounts.push(a);
        } else {
            unknown_count += 1;
        }
        if identities.len() < 16 {
            let mut row = Map::new();
            row.insert("model".into(), Value::String(model));
            row.insert("providerId".into(), Value::String(provider));
            if let Some(c) = cost {
                for (k, v) in c {
                    row.insert(k.clone(), v.clone());
                }
            }
            identities.push(Value::Object(row));
        }
    }

    // Compensated (Neumaier) summation for accuracy comparable to Python math.fsum.
    let mut sum = 0.0_f64;
    let mut comp = 0.0_f64;
    for &x in &amounts {
        let t = sum + x;
        if sum.abs() >= x.abs() {
            comp += (sum - t) + x;
        } else {
            comp += (x - t) + sum;
        }
        sum = t;
    }
    let total = sum + comp;
    let total_valid = total.is_finite();
    let known = unknown_count == 0 && total_valid;
    json!({
        "costUsd": if known { json!(py_round(total, 9)) } else { Value::Null },
        "knownCostUsd": if !amounts.is_empty() && total_valid { json!(py_round(total, 9)) } else { Value::Null },
        "costBasis": COST_BASIS,
        "calls": identities,
        "known": known,
        "callCount": call_rows.len(),
        "unknownCallCount": unknown_count,
    })
}
