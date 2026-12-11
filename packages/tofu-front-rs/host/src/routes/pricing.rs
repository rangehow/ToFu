//! Native Rust handlers for pricing data & single cost-engine calculations
//! (mirrors `packages/tofu-front-rs/host/src/routes/mod.rs:{pricing_data,pricing_refresh}`, `packages/tofu-core-utils/src/pricing/*`,
//! and `packages/tofu-core-utils/src/cost_engine.rs`):
//! - `GET` / `HEAD` `/api/v4/pricing`
//! - `GET` / `HEAD` `/api/v4/pricing/data`
//! - `POST` `/api/v4/pricing/refresh`
//!
//! Also exports the shared `load_pricing_data`, `build_rate_card`, and
//! `compute_cost` engine consumed by `billing.rs` (`GET /api/v4/billing/pricing`)
//! and `logs.rs` (`POST /api/v4/messages/cost{,/batch}`).

use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, require_owner_id, v4_conditional_read_response, v4_json_response, v4_unauthorized,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

const PRICING_TABLES_JSON: &str = include_str!("pricing_tables.json");
pub(crate) const DEFAULT_USD_CNY_RATE: f64 = 7.24;
const ANTHROPIC_CACHE_WRITE_1H_MUL: f64 = 2.0;

pub(crate) fn pricing_tables() -> &'static Value {
    static TABLES: OnceLock<Value> = OnceLock::new();
    TABLES.get_or_init(|| serde_json::from_str(PRICING_TABLES_JSON).unwrap_or_else(|_| json!({})))
}

fn default_pricing_data() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("model".to_owned(), Value::String(String::new()));
    m.insert("inputPrice".to_owned(), json!(15.0));
    m.insert("outputPrice".to_owned(), json!(75.0));
    m.insert("cacheWriteMul".to_owned(), json!(1.25));
    m.insert("cacheReadMul".to_owned(), json!(0.1));
    m.insert("usdToCny".to_owned(), json!(DEFAULT_USD_CNY_RATE));
    m.insert(
        "usdRates".to_owned(),
        json!({"USD": 1.0, "CNY": 7.24, "JPY": 159.0, "KRW": 1385.0}),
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

/// Load persisted `pricing_cache/pricing` merged over defaults
/// (mirrors `packages/tofu-core-utils/src/pricing`).
pub(crate) async fn load_pricing_data(routes: &NativeRoutes) -> Map<String, Value> {
    let mut out = default_pricing_data();
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String("pricing_cache".to_owned()),
    );
    payload.insert("key".to_owned(), Value::String("pricing".to_owned()));
    if let Ok(Value::Object(record)) = routes.query("record.get", payload).await {
        let saved = record
            .get("value")
            .and_then(Value::as_object)
            .unwrap_or(&record);
        for key in [
            "model",
            "inputPrice",
            "outputPrice",
            "cacheWriteMul",
            "cacheReadMul",
            "usdToCny",
            "usdRates",
            "exchangeRateUpdated",
            "pricingUpdated",
            "pricingSource",
            "exchangeRateSource",
            "onlineMatchedModel",
        ] {
            if let Some(val) = saved.get(key) {
                out.insert(key.to_owned(), val.clone());
            }
        }
    }
    out
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == "/api/v4/pricing/refresh"
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/pricing" | "/api/v4/pricing/data") => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            let data = Value::Object(load_pricing_data(routes).await);
            Some(v4_conditional_read_response(
                method, headers, &data, request_id,
            ))
        }
        (&Method::POST, "/api/v4/pricing/refresh") => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            let data = Value::Object(load_pricing_data(routes).await);
            Some(v4_json_response(method, StatusCode::OK, &data, request_id))
        }
        _ => None,
    }
}

// ── Rate card & cost engine (packages/tofu-core-utils/src/pricing + packages/tofu-core-utils/src/cost_engine.rs) ──

fn strip_dated_suffix(model_id: &str) -> &str {
    if let Some((prefix, suffix)) = model_id.rsplit_once('-') {
        if (suffix.len() == 8 || suffix.len() == 4) && suffix.bytes().all(|b| b.is_ascii_digit()) {
            return prefix;
        }
    }
    model_id
}

pub(crate) fn pricing_for_model(model_id: &str) -> Option<&'static Map<String, Value>> {
    let canonical = if model_id == "deepseek-v4-1-flash" {
        "deepseek-v4.1-flash"
    } else {
        model_id
    };
    let table = pricing_tables().get("model_pricing")?.as_object()?;
    if let Some(row) = table.get(canonical).and_then(Value::as_object) {
        return Some(row);
    }
    let folded = strip_dated_suffix(canonical);
    if folded != canonical {
        if let Some(row) = table.get(folded).and_then(Value::as_object) {
            return Some(row);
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
    let row = qwen_table
        .get(model_id)
        .and_then(Value::as_object)
        .or_else(|| {
            if model_id.to_ascii_lowercase().contains("qwen") {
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

/// Mirror `packages/tofu-core-utils/src/pricing`.
pub(crate) fn build_rate_card() -> Value {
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

fn lookup_pricing(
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

fn value_as_i64_lossy(val: &Value) -> Option<i64> {
    match val {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::Bool(b) => Some(i64::from(*b)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_is_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn first_truthy_int(usage: &Map<String, Value>, keys: &[&str]) -> i64 {
    for key in keys {
        if let Some(v) = usage.get(*key) {
            if value_is_truthy(v) {
                return value_as_i64_lossy(v).unwrap_or(0);
            }
        }
    }
    0
}

fn nested_cached(usage: &Map<String, Value>) -> i64 {
    for k in [
        "cached_tokens",
        "effectiveCachedTokens",
        "prompt_cache_hit_tokens",
        "cached_content_token_count",
    ] {
        if let Some(v) = usage.get(k) {
            if value_is_truthy(v) {
                if let Some(n) = value_as_i64_lossy(v) {
                    return n;
                }
            }
        }
    }
    if let Some(details) = usage
        .get("prompt_tokens_details")
        .and_then(Value::as_object)
    {
        if let Some(v) = details.get("cached_tokens") {
            return value_as_i64_lossy(v).unwrap_or(0);
        }
    }
    0
}

fn normalize_usage(usage: &Map<String, Value>) -> (i64, i64, i64, i64, i64) {
    let inp = first_truthy_int(usage, &["prompt_tokens", "input_tokens"]);
    let out = first_truthy_int(usage, &["completion_tokens", "output_tokens"]);
    let cw = first_truthy_int(
        usage,
        &["cache_write_tokens", "cache_creation_input_tokens"],
    );
    let mut cr = first_truthy_int(
        usage,
        &[
            "cache_read_tokens",
            "cache_read_input_tokens",
            "cached_tokens",
            "effectiveCachedTokens",
            "prompt_cache_hit_tokens",
            "cached_content_token_count",
        ],
    );
    if cr == 0 {
        if let Some(details) = usage
            .get("prompt_tokens_details")
            .and_then(Value::as_object)
        {
            if let Some(v) = details.get("cached_tokens").filter(|v| value_is_truthy(v)) {
                cr = value_as_i64_lossy(v).unwrap_or(0);
            }
        }
    }
    let mut think = first_truthy_int(usage, &["reasoning_tokens", "thinking_tokens"]);
    if think == 0 {
        if let Some(details) = usage
            .get("completion_tokens_details")
            .and_then(Value::as_object)
        {
            if let Some(v) = details
                .get("reasoning_tokens")
                .filter(|v| value_is_truthy(v))
            {
                think = value_as_i64_lossy(v).unwrap_or(0);
            }
        }
    }
    (inp, out, cw, cr, think)
}

fn usage_cache_convention(usage: &Map<String, Value>) -> &'static str {
    if usage
        .get("cache_read_input_tokens")
        .is_some_and(|v| !v.is_null())
        || usage
            .get("cache_creation_input_tokens")
            .is_some_and(|v| !v.is_null())
    {
        return "anthropic";
    }
    if usage.get("prompt_tokens").is_some_and(|v| !v.is_null()) {
        let cached = usage
            .get("cache_read_tokens")
            .and_then(value_as_i64_lossy)
            .filter(|&v| v != 0)
            .unwrap_or_else(|| nested_cached(usage));
        let written = usage
            .get("cache_write_tokens")
            .and_then(value_as_i64_lossy)
            .unwrap_or(0);
        let prompt = usage
            .get("prompt_tokens")
            .and_then(value_as_i64_lossy)
            .unwrap_or(0);
        if cached + written > prompt {
            return "anthropic";
        }
        return "openai";
    }
    if usage.get("input_tokens").is_some_and(|v| !v.is_null()) {
        return "anthropic";
    }
    "openai"
}

fn split_input_tokens(usage: &Map<String, Value>) -> (i64, i64) {
    let (inp, _, cw, cr, _) = normalize_usage(usage);
    if cw == 0 && cr == 0 {
        return (inp, inp);
    }
    if usage_cache_convention(usage) == "anthropic" {
        let residual = usage
            .get("input_tokens")
            .filter(|v| !v.is_null())
            .and_then(value_as_i64_lossy)
            .unwrap_or(inp);
        return (residual, residual + cw + cr);
    }
    let uncached = (inp - cw - cr).max(0);
    let total = if inp == 0 { cw + cr } else { inp };
    (uncached, total)
}

fn py_round(value: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    // Python round() uses round-half-to-even (banker's rounding); std f64::round_ties_even (MSRV 1.77).
    (value * factor).round_ties_even() / factor
}

fn is_claude_model(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    lower.contains("claude")
        || lower.starts_with("anthropic/")
        || lower.starts_with("opus")
        || lower.starts_with("sonnet")
        || lower.starts_with("haiku")
}

fn cache_write_1h_tokens(usage: &Map<String, Value>, cache_write: i64) -> i64 {
    let Some(detail) = usage.get("cache_creation").and_then(Value::as_object) else {
        return 0;
    };
    let Some(val) = detail.get("ephemeral_1h_input_tokens") else {
        return 0;
    };
    let n = match val {
        Value::Number(num) => num
            .as_i64()
            .or_else(|| num.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        _ => None,
    };
    n.unwrap_or(0).clamp(0, cache_write.max(0))
}

/// Mirror `packages/tofu-core-utils/src/cost_engine.rs`. Returns `None` when nothing to charge.
pub(crate) fn compute_cost(
    usage: &Map<String, Value>,
    model_id: &str,
    provider_id: Option<&str>,
    pricing_data: &Map<String, Value>,
) -> Option<Value> {
    if usage.is_empty() {
        return None;
    }
    let (inp, mut out, cache_write, cache_read, think_tok) = normalize_usage(usage);
    if think_tok > 0 && out == 0 {
        out = think_tok;
    }
    if inp == 0 && out == 0 && cache_write == 0 && cache_read == 0 {
        return None;
    }
    let rate = pricing_data
        .get("usdToCny")
        .and_then(Value::as_f64)
        .filter(|&v| v > 0.0 && v.is_finite())
        .unwrap_or(DEFAULT_USD_CNY_RATE);
    let (_, total_input_initial) = split_input_tokens(usage);
    let mp = if !model_id.is_empty() {
        lookup_pricing(model_id, provider_id, total_input_initial, now_seconds())
    } else {
        None
    };

    let (base_in, out_p, cw_mul, cr_mul, peak_mul, pricing_source, currency, selected_tier) =
        if let Some(ref m) = mp {
            (
                m.get("input").and_then(Value::as_f64).unwrap_or(0.0),
                m.get("output").and_then(Value::as_f64).unwrap_or(0.0),
                m.get("cacheWriteMul")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.25),
                m.get("cacheReadMul")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.10),
                m.get("peakMul").and_then(Value::as_f64),
                m.get("_pricingSource")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("resolved_price")
                    .to_owned(),
                m.get("currency")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("USD")
                    .to_ascii_uppercase(),
                m.get("selectedTier").and_then(Value::as_object).cloned(),
            )
        } else {
            (
                pricing_data
                    .get("inputPrice")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                pricing_data
                    .get("outputPrice")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                pricing_data
                    .get("cacheWriteMul")
                    .and_then(Value::as_f64)
                    .filter(|&v| v != 0.0)
                    .unwrap_or(1.25),
                pricing_data
                    .get("cacheReadMul")
                    .and_then(Value::as_f64)
                    .filter(|&v| v != 0.0)
                    .unwrap_or(0.10),
                None,
                "default_estimate".to_owned(),
                "USD".to_owned(),
                None,
            )
        };

    let cache_write_1h = cache_write_1h_tokens(usage, cache_write);
    let cw_1h_mul = if cache_write_1h > 0 {
        let explicit = mp
            .as_ref()
            .and_then(|m| m.get("cacheWrite1hMul"))
            .and_then(Value::as_f64);
        Some(match explicit {
            Some(v) => v,
            None => {
                let official_schedule = (cw_mul - 1.25).abs() <= 1e-9;
                if official_schedule && !model_id.is_empty() && is_claude_model(model_id) {
                    ANTHROPIC_CACHE_WRITE_1H_MUL
                } else {
                    cw_mul
                }
            }
        })
    } else {
        None
    };

    let unit_to_usd = if currency == "CNY" { 1.0 / rate } else { 1.0 };
    let base_in_usd = base_in * unit_to_usd;
    let out_p_usd = out_p * unit_to_usd;
    let output_cost_usd = (out as f64 * out_p_usd) / 1e6;

    let (uncached, total_input, input_cost_usd, cw_cost_usd, cr_cost_usd) =
        if cache_write > 0 || cache_read > 0 {
            let (u, t) = split_input_tokens(usage);
            let ic = (u as f64 * base_in_usd) / 1e6;
            let cwc = (((cache_write - cache_write_1h) as f64) * base_in_usd * cw_mul
                + (cache_write_1h as f64) * base_in_usd * cw_1h_mul.unwrap_or(0.0))
                / 1e6;
            let crc = (cache_read as f64 * base_in_usd * cr_mul) / 1e6;
            (u, t, ic, cwc, crc)
        } else {
            (inp, inp, (inp as f64 * base_in_usd) / 1e6, 0.0, 0.0)
        };

    let cost_usd = input_cost_usd + cw_cost_usd + cr_cost_usd + output_cost_usd;
    let no_cache_input_usd = (total_input as f64 * base_in_usd) / 1e6;
    let cache_savings_usd = no_cache_input_usd - (input_cost_usd + cw_cost_usd + cr_cost_usd);

    let mut rates = Map::new();
    rates.insert("input".to_owned(), json!(base_in));
    rates.insert("output".to_owned(), json!(out_p));
    rates.insert("cacheWriteMul".to_owned(), json!(cw_mul));
    rates.insert("cacheReadMul".to_owned(), json!(cr_mul));
    if let Some(m1h) = cw_1h_mul {
        rates.insert("cacheWrite1hMul".to_owned(), json!(m1h));
    }

    let mut result = Map::new();
    result.insert("costUsd".to_owned(), json!(py_round(cost_usd, 4)));
    result.insert("costCny".to_owned(), json!(py_round(cost_usd * rate, 4)));
    result.insert(
        "pricingSource".to_owned(),
        Value::String(pricing_source.clone()),
    );
    result.insert(
        "pricingSnapshot".to_owned(),
        json!({
            "model": model_id,
            "provider": provider_id,
            "source": pricing_source,
            "currency": currency,
            "selectedPromptTokens": total_input,
            "tierId": selected_tier.as_ref().and_then(|t| t.get("id")).cloned().unwrap_or(Value::Null),
            "maxPromptTokens": selected_tier.as_ref().and_then(|t| t.get("maxPromptTokens")).cloned().unwrap_or(Value::Null),
            "rates": Value::Object(rates),
        }),
    );
    result.insert("inputTokens".to_owned(), Value::from(uncached));
    result.insert("outputTokens".to_owned(), Value::from(out));
    result.insert("totalInputTokens".to_owned(), Value::from(total_input));
    result.insert("cacheWriteTokens".to_owned(), Value::from(cache_write));
    if cache_write_1h > 0 {
        result.insert("cacheWrite1hTokens".to_owned(), Value::from(cache_write_1h));
    }
    result.insert("cacheReadTokens".to_owned(), Value::from(cache_read));
    result.insert("thinkingTokens".to_owned(), Value::from(think_tok));
    result.insert(
        "inputCostCny".to_owned(),
        json!(py_round(input_cost_usd * rate, 6)),
    );
    result.insert(
        "outputCostCny".to_owned(),
        json!(py_round(output_cost_usd * rate, 6)),
    );
    result.insert(
        "cacheWriteCostCny".to_owned(),
        json!(py_round(cw_cost_usd * rate, 6)),
    );
    result.insert(
        "cacheReadCostCny".to_owned(),
        json!(py_round(cr_cost_usd * rate, 6)),
    );
    result.insert(
        "inputCostUsd".to_owned(),
        json!(py_round(input_cost_usd, 9)),
    );
    result.insert(
        "outputCostUsd".to_owned(),
        json!(py_round(output_cost_usd, 9)),
    );
    result.insert(
        "cacheWriteCostUsd".to_owned(),
        json!(py_round(cw_cost_usd, 9)),
    );
    result.insert(
        "cacheReadCostUsd".to_owned(),
        json!(py_round(cr_cost_usd, 9)),
    );
    result.insert(
        "cacheSavingsCny".to_owned(),
        json!(py_round(
            if cache_savings_usd > 0.0 {
                cache_savings_usd * rate
            } else {
                0.0
            },
            6
        )),
    );
    result.insert(
        "cacheSavingsUsd".to_owned(),
        json!(py_round(
            if cache_savings_usd > 0.0 {
                cache_savings_usd
            } else {
                0.0
            },
            6
        )),
    );
    if let Some(pm) = peak_mul {
        result.insert("peakMultiplier".to_owned(), json!(pm));
    }
    Some(Value::Object(result))
}
