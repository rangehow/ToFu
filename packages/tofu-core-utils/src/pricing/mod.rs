//! Pure-Rust `pricing` domain module — single authority for model rate cards,
//! dated-checkpoint folding, peak/tier resolution, and model cost calculation.
//!
//! Shared by both `tofu-core-rs` (engine per-round & settled Turn cost
//! accounting) and `tofu-front-host` (`/api/v4/pricing`, `/api/v4/billing/pricing`,
//! `/api/v4/messages/cost{,/batch}`, daily report, and office payroll).

mod tables;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::cost_engine;

// Read-boundary consumers (the Rust front host and engine) resolve a document
// model id through the same canonical/dated-pin keys the pricing engine uses.
pub use tables::{canonical_model_id, fold_dated_model_id, model_lookup_keys};

pub const PRICING_TABLES_JSON: &str = include_str!("pricing_tables.json");
pub const DEFAULT_USD_CNY_RATE: f64 = 7.24;

pub fn pricing_tables() -> &'static Value {
    static TABLES: OnceLock<Value> = OnceLock::new();
    TABLES.get_or_init(|| serde_json::from_str(PRICING_TABLES_JSON).unwrap_or_else(|_| json!({})))
}

pub fn default_pricing_data() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("model".to_owned(), Value::String(String::new()));
    m.insert("inputPrice".to_owned(), json!(15.0));
    m.insert("outputPrice".to_owned(), json!(75.0));
    m.insert("cacheWriteMul".to_owned(), json!(1.25));
    m.insert("cacheReadMul".to_owned(), json!(0.1));
    m.insert("usdToCny".to_owned(), json!(DEFAULT_USD_CNY_RATE));
    m.insert(
        "usdRates".to_owned(),
        json!({"USD": 1.0, "CNY": DEFAULT_USD_CNY_RATE, "JPY": 159.0, "KRW": 1385.0}),
    );
    m.insert("exchangeRateUpdated".to_owned(), json!(0));
    m.insert("pricingUpdated".to_owned(), json!(0));
    m.insert(
        "pricingSource".to_owned(),
        Value::String("default".to_owned()),
    );
    m.insert(
        "exchangeRateSource".to_owned(),
        Value::String("default".to_owned()),
    );
    m.insert("onlineMatchedModel".to_owned(), Value::Null);
    m
}

pub fn is_claude_model(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    lower.contains("claude")
        || lower.starts_with("anthropic/")
        || lower.starts_with("opus")
        || lower.starts_with("sonnet")
        || lower.starts_with("haiku")
}

pub fn is_free_tier_model_id(model_id: &str) -> bool {
    let lower = model_id.trim().to_ascii_lowercase();
    lower.ends_with("-free") || lower.ends_with(":free")
}

fn lookup_table_entry<'a>(
    table: &'a Map<String, Value>,
    candidate: &str,
) -> Option<&'a Map<String, Value>> {
    let canonical = canonical_model_id(candidate);
    if let Some(row) = table.get(canonical).and_then(Value::as_object) {
        return Some(row);
    }
    let folded = fold_dated_model_id(canonical);
    if folded != canonical {
        if let Some(row) = table.get(folded).and_then(Value::as_object) {
            return Some(row);
        }
    }
    None
}

pub fn pricing_for_model(model_id: &str) -> Option<&'static Map<String, Value>> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let table = pricing_tables().get("model_pricing")?.as_object()?;
    if let Some(row) = lookup_table_entry(table, trimmed) {
        return Some(row);
    }
    // Support provider-prefixed model ids such as `anthropic/claude-opus-4.8`
    // or `deepseek/deepseek-v4.1-flash-1017` without masking free-tier suffixes.
    if !is_free_tier_model_id(trimmed) {
        if let Some((_, suffix)) = trimmed.split_once('/') {
            if !suffix.is_empty() {
                if let Some(row) = lookup_table_entry(table, suffix) {
                    return Some(row);
                }
            }
        }
    }
    None
}

fn legacy_context_tiers(model_id: &str) -> Vec<Value> {
    let Some(qwen_table) = pricing_tables()
        .get("qwen_pricing_cny")
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let lookup_id = model_id
        .split_once('/')
        .map_or(model_id, |(_, suffix)| suffix);
    let row = qwen_table
        .get(model_id)
        .and_then(Value::as_object)
        .or_else(|| qwen_table.get(lookup_id).and_then(Value::as_object))
        .or_else(|| {
            if !is_free_tier_model_id(model_id) && lookup_id.to_ascii_lowercase().contains("qwen") {
                qwen_table.get("_default").and_then(Value::as_object)
            } else {
                None
            }
        });
    let Some(row) = row else {
        return Vec::new();
    };
    let mut by_limit: BTreeMap<i64, (Option<f64>, Option<f64>)> = BTreeMap::new();
    for (is_output, side) in [(false, "input"), (true, "output")] {
        if let Some(pairs) = row.get(side).and_then(Value::as_array) {
            for pair in pairs {
                if let Some(arr) = pair.as_array() {
                    if arr.len() == 2 {
                        if let (Some(limit), Some(price)) = (arr[0].as_i64(), arr[1].as_f64()) {
                            let entry = by_limit.entry(limit).or_insert((None, None));
                            if is_output {
                                entry.1 = Some(price);
                            } else {
                                entry.0 = Some(price);
                            }
                        }
                    }
                }
            }
        }
    }
    let cw_declared = row.get("cacheWriteMul").and_then(Value::as_f64);
    let cr_declared = row.get("cacheReadMul").and_then(Value::as_f64);
    let mut last_in = 0.0f64;
    let mut last_out = 0.0f64;
    let mut tiers = Vec::with_capacity(by_limit.len());
    for (order, (limit, (inp, out))) in by_limit.into_iter().enumerate() {
        if let Some(v) = inp {
            last_in = v;
        }
        if let Some(v) = out {
            last_out = v;
        }
        let mut t = Map::new();
        t.insert("id".to_owned(), Value::String(format!("ctx_{limit}")));
        t.insert("maxPromptTokens".to_owned(), Value::from(limit));
        t.insert("input".to_owned(), json!(last_in));
        t.insert("output".to_owned(), json!(last_out));
        t.insert("currency".to_owned(), Value::String("CNY".to_owned()));
        if let Some(cw) = cw_declared {
            t.insert("cacheWriteMul".to_owned(), json!(cw));
        }
        if let Some(cr) = cr_declared {
            t.insert("cacheReadMul".to_owned(), json!(cr));
        }
        t.insert("order".to_owned(), Value::from(order as i64));
        tiers.push(Value::Object(t));
    }
    tiers
}

fn normalize_pricing(model_id: &str, info: Option<&Map<String, Value>>) -> Map<String, Value> {
    let mut row = info.cloned().unwrap_or_default();
    let raw_tiers: Vec<Value> = match row.get("contextTiers").and_then(Value::as_array) {
        Some(arr) if !arr.is_empty() => arr.clone(),
        _ => legacy_context_tiers(model_id),
    };
    let row_currency = row
        .get("currency")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("USD")
        .to_ascii_uppercase();
    let row_cw = row
        .get("cacheWriteMul")
        .and_then(Value::as_f64)
        .unwrap_or(1.25);
    let row_cr = row
        .get("cacheReadMul")
        .and_then(Value::as_f64)
        .unwrap_or(0.10);

    let mut normalized: Vec<(i64, Value)> = Vec::new();
    for (index, raw) in raw_tiers.iter().enumerate() {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let limit_val = obj.get("maxPromptTokens").or_else(|| obj.get("threshold"));
        let Some(limit) = limit_val.and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f as i64))
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        }) else {
            continue;
        };
        if limit <= 0 {
            continue;
        }
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("ctx_{limit}"));
        let inp = obj.get("input").and_then(Value::as_f64).unwrap_or(0.0);
        let out = obj.get("output").and_then(Value::as_f64).unwrap_or(0.0);
        let currency = obj
            .get("currency")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_uppercase)
            .unwrap_or_else(|| row_currency.clone());
        let cw = obj
            .get("cacheWriteMul")
            .and_then(Value::as_f64)
            .unwrap_or(row_cw);
        let cr = obj
            .get("cacheReadMul")
            .and_then(Value::as_f64)
            .unwrap_or(row_cr);
        let mut t = Map::new();
        t.insert("id".to_owned(), Value::String(id));
        t.insert("maxPromptTokens".to_owned(), Value::from(limit));
        t.insert("input".to_owned(), json!(inp));
        t.insert("output".to_owned(), json!(out));
        t.insert("currency".to_owned(), Value::String(currency));
        t.insert("cacheWriteMul".to_owned(), json!(cw));
        t.insert("cacheReadMul".to_owned(), json!(cr));
        t.insert("order".to_owned(), Value::from(index as i64));
        normalized.push((limit, Value::Object(t)));
    }
    if !normalized.is_empty() {
        normalized.sort_by_key(|(limit, _)| *limit);
        row.insert(
            "contextTiers".to_owned(),
            Value::Array(normalized.into_iter().map(|(_, v)| v).collect()),
        );
    }
    row
}

pub fn build_rate_card() -> Value {
    let tables = pricing_tables();
    let model_table = tables.get("model_pricing").and_then(Value::as_object);
    let qwen_table = tables.get("qwen_pricing_cny").and_then(Value::as_object);
    let provider_table = tables.get("provider_pricing").and_then(Value::as_object);

    let mut all_ids = BTreeSet::new();
    if let Some(m) = model_table {
        for k in m.keys() {
            all_ids.insert(k.clone());
        }
    }
    if let Some(q) = qwen_table {
        for k in q.keys() {
            if k != "_default" {
                all_ids.insert(k.clone());
            }
        }
    }

    let mut models = Map::new();
    for model_id in all_ids {
        let base = model_table
            .and_then(|m| m.get(&model_id))
            .and_then(Value::as_object);
        let row = normalize_pricing(&model_id, base);
        let name = row
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&model_id)
            .to_owned();
        if let Some(tiers) = row.get("contextTiers").and_then(Value::as_array) {
            if !tiers.is_empty() {
                models.insert(
                    model_id,
                    json!({
                        "name": name,
                        "kind": "tiered",
                        "contextTiers": tiers,
                    }),
                );
                continue;
            }
        }
        let currency = row
            .get("currency")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("USD")
            .to_ascii_uppercase();
        models.insert(
            model_id,
            json!({
                "name": name,
                "kind": "flat",
                "currency": currency,
                "input": row.get("input").and_then(Value::as_f64).unwrap_or(0.0),
                "output": row.get("output").and_then(Value::as_f64).unwrap_or(0.0),
                "cacheWriteMul": row.get("cacheWriteMul").and_then(Value::as_f64).unwrap_or(1.25),
                "cacheReadMul": row.get("cacheReadMul").and_then(Value::as_f64).unwrap_or(0.10),
            }),
        );
    }

    let mut providers = Map::new();
    if let Some(pt) = provider_table {
        for (pid, rows_val) in pt {
            let Some(rows_map) = rows_val.as_object() else {
                continue;
            };
            let mut pout = Map::new();
            let mut sorted_mids: Vec<&String> = rows_map.keys().collect();
            sorted_mids.sort();
            for mid in sorted_mids {
                let raw = rows_map.get(mid).and_then(Value::as_object);
                let row = normalize_pricing(mid, raw);
                if let Some(tiers) = row.get("contextTiers").and_then(Value::as_array) {
                    if !tiers.is_empty() {
                        pout.insert(
                            mid.clone(),
                            json!({"kind": "tiered", "contextTiers": tiers}),
                        );
                        continue;
                    }
                }
                let currency = row
                    .get("currency")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("USD")
                    .to_ascii_uppercase();
                pout.insert(
                    mid.clone(),
                    json!({
                        "kind": "flat",
                        "currency": currency,
                        "input": row.get("input").and_then(Value::as_f64).unwrap_or(0.0),
                        "output": row.get("output").and_then(Value::as_f64).unwrap_or(0.0),
                        "cacheWriteMul": row.get("cacheWriteMul").and_then(Value::as_f64).unwrap_or(1.25),
                        "cacheReadMul": row.get("cacheReadMul").and_then(Value::as_f64).unwrap_or(0.10),
                    }),
                );
            }
            providers.insert(pid.clone(), Value::Object(pout));
        }
    }

    json!({"models": models, "providers": providers})
}

fn peak_multiplier(info: &Map<String, Value>, at: f64) -> f64 {
    let Some(peak) = info.get("peak").and_then(Value::as_object) else {
        return 1.0;
    };
    let effective_from = peak
        .get("effective_from")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if effective_from == 0.0 || at < effective_from {
        return 1.0;
    }
    let tz_offset = peak.get("tz_offset").and_then(Value::as_f64).unwrap_or(0.0);
    let local = at + tz_offset * 3600.0;
    if let Some(weekdays) = peak.get("weekdays").and_then(Value::as_array) {
        // Unix epoch 1970-01-01 was Thursday (weekday 3 in Python Mon=0..Sun=6).
        let days = (local / 86400.0).floor() as i64;
        let weekday = (days + 3).rem_euclid(7);
        let allowed = weekdays
            .iter()
            .filter_map(Value::as_i64)
            .any(|d| d == weekday);
        if !allowed {
            return 1.0;
        }
    }
    let local_hour = local.rem_euclid(86400.0) / 3600.0;
    if let Some(windows) = peak.get("windows").and_then(Value::as_array) {
        for win in windows {
            if let Some(arr) = win.as_array() {
                if arr.len() == 2 {
                    if let (Some(start), Some(end)) = (arr[0].as_f64(), arr[1].as_f64()) {
                        if start <= local_hour && local_hour < end {
                            let mul = peak.get("mul").and_then(Value::as_f64).unwrap_or(1.0);
                            return if mul == 0.0 { 1.0 } else { mul };
                        }
                    }
                }
            }
        }
    }
    1.0
}

pub fn lookup_pricing(
    model_id: &str,
    provider_id: Option<&str>,
    prompt_tokens: i64,
    at: f64,
) -> Option<Map<String, Value>> {
    let mut info: Option<Map<String, Value>> = None;
    let mut source = "";
    if let Some(pid) = provider_id.filter(|s| !s.is_empty()) {
        if let Some(row) = pricing_tables()
            .get("provider_pricing")
            .and_then(Value::as_object)
            .and_then(|pt| pt.get(pid))
            .and_then(Value::as_object)
            .and_then(|pm| pm.get(model_id))
            .and_then(Value::as_object)
        {
            info = Some(row.clone());
            source = "provider_override";
        }
    }
    if info.is_none() {
        if let Some(row) = pricing_for_model(model_id) {
            info = Some(row.clone());
            source = "model_table";
        }
    }
    if info.is_none() && is_free_tier_model_id(model_id) {
        let mut free_row = Map::new();
        free_row.insert("input".to_owned(), json!(0.0));
        free_row.insert("output".to_owned(), json!(0.0));
        free_row.insert("cacheWriteMul".to_owned(), json!(1.0));
        free_row.insert("cacheReadMul".to_owned(), json!(0.0));
        free_row.insert("currency".to_owned(), Value::String("USD".to_owned()));
        info = Some(free_row);
        source = "free_tier";
    }
    if info.is_none() && !legacy_context_tiers(model_id).is_empty() {
        info = Some(Map::new());
        let in_qwen = pricing_tables()
            .get("qwen_pricing_cny")
            .and_then(Value::as_object)
            .is_some_and(|q| q.contains_key(model_id));
        source = if in_qwen {
            "model_table"
        } else {
            "qwen_default_estimate"
        };
    }
    let mut resolved = normalize_pricing(model_id, info.as_ref());
    info.as_ref()?;
    if let Some(tiers) = resolved.get("contextTiers").and_then(Value::as_array) {
        if !tiers.is_empty() {
            let prompt = prompt_tokens.max(0);
            let chosen = tiers
                .iter()
                .find(|t| {
                    t.get("maxPromptTokens")
                        .and_then(Value::as_i64)
                        .is_some_and(|lim| prompt <= lim)
                })
                .or_else(|| tiers.last())
                .cloned();
            if let Some(tier_val) = chosen {
                if let Some(tier_obj) = tier_val.as_object() {
                    for k in [
                        "input",
                        "output",
                        "cacheWriteMul",
                        "cacheReadMul",
                        "currency",
                    ] {
                        if let Some(v) = tier_obj.get(k) {
                            resolved.insert(k.to_owned(), v.clone());
                        }
                    }
                }
                resolved.insert("selectedTier".to_owned(), tier_val);
            }
        }
    }
    resolved.insert(
        "_pricingSource".to_owned(),
        Value::String(source.to_owned()),
    );
    let mult = peak_multiplier(&resolved, at);
    if (mult - 1.0).abs() > f64::EPSILON {
        let inp = resolved.get("input").and_then(Value::as_f64).unwrap_or(0.0);
        let out = resolved
            .get("output")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        resolved.insert("input".to_owned(), json!(inp * mult));
        resolved.insert("output".to_owned(), json!(out * mult));
        resolved.insert("peakMul".to_owned(), json!(mult));
    }
    Some(resolved)
}

/// Compute authoritative USD/CNY cost breakdown for one usage object using
/// `pricing_tables` + `cost_engine::compute_cost`.
///
/// When `allow_default_estimate` is `false` (engine-side accounting for
/// unregistered or zero-cost local models), returns a zero-rate breakdown only
/// if the model matched a table or explicit reported cost exists, rather than
/// billing unknown models at the legacy $15/$75 default estimate.
pub fn compute_model_cost(
    usage: &Map<String, Value>,
    model_id: &str,
    provider_id: Option<&str>,
    pricing_data: &Map<String, Value>,
    at_secs: f64,
    allow_default_estimate: bool,
) -> Option<Value> {
    if usage.is_empty() {
        return None;
    }
    let usage_val = Value::Object(usage.clone());
    let (_, total_input_initial) = cost_engine::split_input_tokens(&usage_val);
    let resolved = if !model_id.is_empty() {
        lookup_pricing(model_id, provider_id, total_input_initial, at_secs)
    } else {
        None
    };

    if resolved.is_none() && !allow_default_estimate {
        // Check if the provider or external runtime reported an explicit USD cost
        // (e.g. Claude Code `total_cost_usd` or OpenRouter `cost_usd`).
        let reported_usd = usage
            .get("cost_usd")
            .or_else(|| usage.get("costUsd"))
            .or_else(|| usage.get("total_cost_usd"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0);
        if let Some(usd) = reported_usd {
            let rate = pricing_data
                .get("usdToCny")
                .and_then(Value::as_f64)
                .filter(|&v| v > 0.0 && v.is_finite())
                .unwrap_or(DEFAULT_USD_CNY_RATE);
            let norm = cost_engine::normalize_usage(&usage_val);
            let (uncached, total_input) = cost_engine::split_input_tokens(&usage_val);
            let out = norm.get("output").and_then(Value::as_i64).unwrap_or(0);
            let cw = norm.get("cache_write").and_then(Value::as_i64).unwrap_or(0);
            let cr = norm.get("cache_read").and_then(Value::as_i64).unwrap_or(0);
            let thk = norm.get("thinking").and_then(Value::as_i64).unwrap_or(0);
            return Some(json!({
                "costUsd": cost_engine::py_round(usd, 4),
                "costCny": cost_engine::py_round(usd * rate, 4),
                "pricingSource": "provider_reported",
                "pricingSnapshot": {
                    "model": model_id,
                    "provider": provider_id,
                    "source": "provider_reported",
                    "currency": "USD",
                    "selectedPromptTokens": total_input,
                },
                "inputTokens": uncached,
                "outputTokens": out,
                "totalInputTokens": total_input,
                "cacheWriteTokens": cw,
                "cacheReadTokens": cr,
                "thinkingTokens": thk,
                "inputCostCny": 0.0,
                "outputCostCny": 0.0,
                "cacheWriteCostCny": 0.0,
                "cacheReadCostCny": 0.0,
                "inputCostUsd": 0.0,
                "outputCostUsd": 0.0,
                "cacheWriteCostUsd": 0.0,
                "cacheReadCostUsd": 0.0,
                "cacheSavingsCny": 0.0,
                "cacheSavingsUsd": 0.0,
            }));
        }
        return None;
    }

    let mut effective_pricing_data = pricing_data.clone();
    if !effective_pricing_data
        .get("usdToCny")
        .and_then(Value::as_f64)
        .is_some_and(|v| v > 0.0 && v.is_finite())
    {
        effective_pricing_data.insert("usdToCny".to_owned(), json!(DEFAULT_USD_CNY_RATE));
    }

    cost_engine::compute_cost(
        &usage_val,
        model_id,
        provider_id,
        resolved.as_ref(),
        &effective_pricing_data,
        is_claude_model(model_id),
        false,
    )
    .map(Value::Object)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_tables_and_lookup_keys() {
        let tables = tables::static_tables_json(None).expect("tables");
        assert_eq!(tables["default_usd_cny_rate"], json!(7.24));

        let keys = model_lookup_keys("deepseek-v4-pro-0813");
        assert_eq!(keys, vec!["deepseek-v4-pro-0813", "deepseek-v4-pro"]);
    }

    #[test]
    fn compute_model_cost_handles_dated_prefixed_camel_case_and_free_models() {
        let pdata = default_pricing_data();
        // Dated DeepSeek V4.1 Flash with camelCase usage from Rust Turn projection.
        let camel_usage: Map<String, Value> = serde_json::from_value(json!({
            "inputTokens": 1_363_174,
            "outputTokens": 15_388,
            "cacheReadTokens": 1_293_568,
            "cacheWriteTokens": 0,
            "thinkingTokens": 9_829,
        }))
        .unwrap();
        let cost = compute_model_cost(
            &camel_usage,
            "deepseek-v4.1-flash-1017",
            None,
            &pdata,
            0.0,
            false,
        )
        .expect("deepseek cost");
        assert_eq!(cost["pricingSource"], json!("model_table"));
        assert_eq!(cost["totalInputTokens"], json!(1_363_174));
        assert_eq!(cost["inputTokens"], json!(69_606));
        assert_eq!(cost["cacheReadTokens"], json!(1_293_568));
        assert_eq!(cost["outputTokens"], json!(15_388));
        assert!(cost["costCny"].as_f64().unwrap() > 0.0);
        assert!(cost["cacheSavingsCny"].as_f64().unwrap() > 0.0);

        // Provider-prefixed Anthropic model with Anthropic residual convention.
        let anthropic_usage: Map<String, Value> = serde_json::from_value(json!({
            "input_tokens": 500,
            "output_tokens": 200,
            "cache_read_input_tokens": 100_000,
            "cache_creation_input_tokens": 2_000,
        }))
        .unwrap();
        let claude_cost = compute_model_cost(
            &anthropic_usage,
            "anthropic/claude-opus-4.8",
            None,
            &pdata,
            0.0,
            false,
        )
        .expect("claude cost");
        assert_eq!(claude_cost["pricingSource"], json!("model_table"));
        assert_eq!(claude_cost["inputTokens"], json!(500));
        assert_eq!(claude_cost["totalInputTokens"], json!(102_500));
        assert!(claude_cost["costUsd"].as_f64().unwrap() > 0.0);

        // Free-tier model must price at $0 instead of legacy $15/$75 default estimate.
        let free_cost = compute_model_cost(
            &camel_usage,
            "opencode/muse-ember-1.1-free",
            None,
            &pdata,
            0.0,
            true,
        )
        .expect("free cost");
        assert_eq!(free_cost["pricingSource"], json!("free_tier"));
        assert_eq!(free_cost["costUsd"], json!(0.0));
        assert_eq!(free_cost["costCny"], json!(0.0));
    }
}
