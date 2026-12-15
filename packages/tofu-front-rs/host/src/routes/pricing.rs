//! Native Rust handlers for pricing data & single cost-engine calculations
//! delegating pricing tables, rate-card resolution, and cost arithmetic to the
//! single shared `tofu_core_utils::pricing` authority:
//! - `GET` / `HEAD` `/api/v4/pricing`
//! - `GET` / `HEAD` `/api/v4/pricing/data`
//! - `POST` `/api/v4/pricing/refresh`
//!
//! Also re-exports `load_pricing_data`, `pricing_tables`, `pricing_for_model`,
//! `build_rate_card`, and `compute_cost` consumed by `billing.rs`, `logs.rs`,
//! `daily_report.rs`, `model_routing.rs`, and `router/office_payroll.rs`.

use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, require_owner_id, v4_conditional_read_response, v4_json_response, v4_unauthorized,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, OnceLock, RwLock};

pub(crate) use tofu_core_utils::cost_engine::ANTHROPIC_CACHE_WRITE_1H_MUL;
pub(crate) use tofu_core_utils::pricing::{
    default_pricing_data, effective_pricing_tables, effective_pricing_tables_digest,
    DEFAULT_USD_CNY_RATE,
};

/// Exact SHA-256 fingerprint of the active pricing tables (built-in + verified
/// cloud overlay) combined with owner/global pricing overrides
/// (`pricing_cache/pricing`). Any hot-reloaded pricing change produces a
/// distinct digest so durable cost projections invalidate immediately.
pub(crate) fn pricing_config_hash(pricing_data: &Map<String, Value>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(effective_pricing_tables_digest());
    for key in [
        "inputPrice",
        "outputPrice",
        "cacheWriteMul",
        "cacheReadMul",
        "usdToCny",
    ] {
        hasher.update(b"\0");
        hasher.update(key.as_bytes());
        hasher.update(b"=");
        if let Some(val) = pricing_data.get(key) {
            if let Some(f) = val.as_f64().filter(|f| f.is_finite()) {
                hasher.update(f.to_bits().to_le_bytes());
            } else {
                hasher.update(val.to_string().as_bytes());
            }
        }
    }
    hex::encode(hasher.finalize())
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

fn legacy_context_tiers(model_id: &str) -> Vec<Value> {
    let tables = effective_pricing_tables();
    let Some(qwen_table) = tables.get("qwen_pricing_cny").and_then(Value::as_object) else {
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
/// Exact-invalidation cache keyed by `effective_pricing_tables_digest()` so
/// cloud catalog hot-updates immediately refresh billing rate cards.
pub(crate) fn build_rate_card() -> Arc<Value> {
    static RATE_CARD: OnceLock<RwLock<Option<([u8; 32], Arc<Value>)>>> = OnceLock::new();
    let digest = effective_pricing_tables_digest();
    let cell = RATE_CARD.get_or_init(|| RwLock::new(None));
    if let Some((cached_digest, card)) = cell.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if *cached_digest == digest {
            return Arc::clone(card);
        }
    }
    let built = Arc::new(build_rate_card_uncached());
    *cell.write().unwrap_or_else(|e| e.into_inner()) = Some((digest, Arc::clone(&built)));
    built
}

fn build_rate_card_uncached() -> Value {
    let tables = effective_pricing_tables();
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

#[derive(Clone, Debug)]
struct CompiledTier {
    id: String,
    max_prompt_tokens: i64,
    input: f64,
    output: f64,
    currency: String,
    is_cny: bool,
    cache_write_mul: Option<f64>,
    cache_read_mul: Option<f64>,
}

#[derive(Clone, Debug)]
struct CompiledPeak {
    effective_from: f64,
    tz_offset_secs: f64,
    weekday_mask: Option<u8>,
    windows: Vec<(f64, f64)>,
    mul: f64,
}

impl CompiledPeak {
    fn from_value(peak: &Map<String, Value>) -> Self {
        let effective_from = peak
            .get("effective_from")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let tz_offset_secs = peak.get("tz_offset").and_then(Value::as_f64).unwrap_or(0.0) * 3600.0;
        let weekday_mask = peak.get("weekdays").and_then(Value::as_array).map(|arr| {
            let mut mask = 0u8;
            for d in arr.iter().filter_map(Value::as_i64) {
                if (0..7).contains(&d) {
                    mask |= 1u8 << (d as u8);
                }
            }
            mask
        });
        let mut windows = Vec::new();
        if let Some(arr) = peak.get("windows").and_then(Value::as_array) {
            for win in arr {
                if let Some(pair) = win.as_array() {
                    if pair.len() == 2 {
                        if let (Some(start), Some(end)) = (pair[0].as_f64(), pair[1].as_f64()) {
                            windows.push((start, end));
                        }
                    }
                }
            }
        }
        let raw_mul = peak.get("mul").and_then(Value::as_f64).unwrap_or(1.0);
        let mul = if raw_mul == 0.0 { 1.0 } else { raw_mul };
        Self {
            effective_from,
            tz_offset_secs,
            weekday_mask,
            windows,
            mul,
        }
    }

    fn multiplier(&self, at: f64) -> f64 {
        if self.effective_from == 0.0 || at < self.effective_from {
            return 1.0;
        }
        let local = at + self.tz_offset_secs;
        if let Some(mask) = self.weekday_mask {
            let days = (local / 86400.0).floor() as i64;
            let weekday = (days + 3).rem_euclid(7) as u8;
            if (mask & (1u8 << weekday)) == 0 {
                return 1.0;
            }
        }
        let local_hour = local.rem_euclid(86400.0) / 3600.0;
        for &(start, end) in &self.windows {
            if start <= local_hour && local_hour < end {
                return self.mul;
            }
        }
        1.0
    }
}

#[derive(Clone, Debug)]
struct CompiledModelRow {
    input: f64,
    output: f64,
    is_cny: bool,
    cache_write_mul: f64,
    cache_read_mul: f64,
    cache_write_1h_mul: Option<f64>,
    peak: Option<CompiledPeak>,
    /// Context tiers declared directly on this row, pre-sorted by `max_prompt_tokens`.
    own_tiers: Vec<CompiledTier>,
    /// Effective tiers for an exact `model_id` hit (either `own_tiers` or pre-baked
    /// legacy Qwen CNY tiers).
    exact_tiers: Vec<CompiledTier>,
}

struct CompiledPricingTable {
    models: HashMap<String, CompiledModelRow>,
    models_lower: HashMap<String, String>,
    providers: HashMap<String, HashMap<String, CompiledModelRow>>,
    qwen_tiers: HashMap<String, Vec<CompiledTier>>,
    qwen_default_tiers: Vec<CompiledTier>,
}

fn contains_ascii_ignore_case(haystack: &str, needle: &[u8]) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn starts_with_ascii_ignore_case(haystack: &str, prefix: &[u8]) -> bool {
    haystack.len() >= prefix.len()
        && haystack.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn compile_qwen_row(row: &Map<String, Value>) -> Vec<CompiledTier> {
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
    for (limit, (inp, out)) in by_limit {
        if let Some(v) = inp {
            last_in = v;
        }
        if let Some(v) = out {
            last_out = v;
        }
        if limit <= 0 {
            continue;
        }
        tiers.push(CompiledTier {
            id: format!("ctx_{limit}"),
            max_prompt_tokens: limit,
            input: last_in,
            output: last_out,
            currency: "CNY".to_owned(),
            is_cny: true,
            cache_write_mul: cw_declared,
            cache_read_mul: cr_declared,
        });
    }
    tiers
}

fn compile_model_row(
    model_id: &str,
    row: &Map<String, Value>,
    qwen_tiers: &HashMap<String, Vec<CompiledTier>>,
    qwen_default_tiers: &[CompiledTier],
) -> CompiledModelRow {
    let currency = row
        .get("currency")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("USD")
        .to_ascii_uppercase();
    let is_cny = currency == "CNY";
    let input = row.get("input").and_then(Value::as_f64).unwrap_or(0.0);
    let output = row.get("output").and_then(Value::as_f64).unwrap_or(0.0);
    let cache_write_mul = row
        .get("cacheWriteMul")
        .and_then(Value::as_f64)
        .unwrap_or(1.25);
    let cache_read_mul = row
        .get("cacheReadMul")
        .and_then(Value::as_f64)
        .unwrap_or(0.10);
    let cache_write_1h_mul = row.get("cacheWrite1hMul").and_then(Value::as_f64);
    let peak = row
        .get("peak")
        .and_then(Value::as_object)
        .map(CompiledPeak::from_value);

    let mut own_tiers: Vec<CompiledTier> = Vec::new();
    if let Some(arr) = row.get("contextTiers").and_then(Value::as_array) {
        for raw in arr {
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
            let tier_currency = obj
                .get("currency")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_uppercase)
                .unwrap_or_else(|| currency.clone());
            let tier_is_cny = tier_currency == "CNY";
            own_tiers.push(CompiledTier {
                id,
                max_prompt_tokens: limit,
                input: obj.get("input").and_then(Value::as_f64).unwrap_or(0.0),
                output: obj.get("output").and_then(Value::as_f64).unwrap_or(0.0),
                currency: tier_currency,
                is_cny: tier_is_cny,
                cache_write_mul: Some(
                    obj.get("cacheWriteMul")
                        .and_then(Value::as_f64)
                        .unwrap_or(cache_write_mul),
                ),
                cache_read_mul: Some(
                    obj.get("cacheReadMul")
                        .and_then(Value::as_f64)
                        .unwrap_or(cache_read_mul),
                ),
            });
        }
        own_tiers.sort_by_key(|t| t.max_prompt_tokens);
    }

    let exact_tiers = if !own_tiers.is_empty() {
        own_tiers.clone()
    } else {
        let legacy = qwen_tiers.get(model_id).map(Vec::as_slice).or_else(|| {
            if contains_ascii_ignore_case(model_id, b"qwen") {
                Some(qwen_default_tiers)
            } else {
                None
            }
        });
        match legacy {
            Some(tiers) if !tiers.is_empty() => tiers
                .iter()
                .map(|t| CompiledTier {
                    id: t.id.clone(),
                    max_prompt_tokens: t.max_prompt_tokens,
                    input: t.input,
                    output: t.output,
                    currency: t.currency.clone(),
                    is_cny: t.is_cny,
                    cache_write_mul: Some(t.cache_write_mul.unwrap_or(cache_write_mul)),
                    cache_read_mul: Some(t.cache_read_mul.unwrap_or(cache_read_mul)),
                })
                .collect(),
            _ => Vec::new(),
        }
    };

    CompiledModelRow {
        input,
        output,
        is_cny,
        cache_write_mul,
        cache_read_mul,
        cache_write_1h_mul,
        peak,
        own_tiers,
        exact_tiers,
    }
}

fn compiled_pricing_table() -> Arc<CompiledPricingTable> {
    static COMPILED: OnceLock<RwLock<Option<([u8; 32], Arc<CompiledPricingTable>)>>> =
        OnceLock::new();
    let digest = effective_pricing_tables_digest();
    let cell = COMPILED.get_or_init(|| RwLock::new(None));
    if let Some((cached_digest, table)) = cell.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if *cached_digest == digest {
            return Arc::clone(table);
        }
    }
    let built = Arc::new(build_compiled_pricing_table());
    *cell.write().unwrap_or_else(|e| e.into_inner()) = Some((digest, Arc::clone(&built)));
    built
}

fn build_compiled_pricing_table() -> CompiledPricingTable {
    let tables = effective_pricing_tables();
    let mut qwen_tiers = HashMap::new();
    let mut qwen_default_tiers = Vec::new();
    if let Some(qt) = tables.get("qwen_pricing_cny").and_then(Value::as_object) {
        for (k, v) in qt {
            if let Some(obj) = v.as_object() {
                let compiled = compile_qwen_row(obj);
                if k == "_default" {
                    qwen_default_tiers = compiled;
                } else {
                    qwen_tiers.insert(k.clone(), compiled);
                }
            }
        }
    }
    let mut models = HashMap::new();
    let mut models_lower = HashMap::new();
    if let Some(mt) = tables.get("model_pricing").and_then(Value::as_object) {
        models.reserve(mt.len());
        models_lower.reserve(mt.len());
        for (mid, v) in mt {
            if let Some(obj) = v.as_object() {
                models.insert(
                    mid.clone(),
                    compile_model_row(mid, obj, &qwen_tiers, &qwen_default_tiers),
                );
                models_lower
                    .entry(mid.to_ascii_lowercase())
                    .or_insert_with(|| mid.clone());
            }
        }
    }
    let mut providers = HashMap::new();
    if let Some(pt) = tables.get("provider_pricing").and_then(Value::as_object) {
        providers.reserve(pt.len());
        for (pid, rows_val) in pt {
            if let Some(rows_map) = rows_val.as_object() {
                let mut pmap = HashMap::with_capacity(rows_map.len());
                for (mid, v) in rows_map {
                    if let Some(obj) = v.as_object() {
                        pmap.insert(
                            mid.clone(),
                            compile_model_row(mid, obj, &qwen_tiers, &qwen_default_tiers),
                        );
                    }
                }
                providers.insert(pid.clone(), pmap);
            }
        }
    }
    CompiledPricingTable {
        models,
        models_lower,
        providers,
        qwen_tiers,
        qwen_default_tiers,
    }
}

struct ResolvedPricing<'a> {
    base_in: f64,
    out_p: f64,
    cw_mul: f64,
    cr_mul: f64,
    cw_1h_mul_explicit: Option<f64>,
    peak_mul: Option<f64>,
    pricing_source: &'static str,
    is_cny: bool,
    selected_tier: Option<&'a CompiledTier>,
}

fn select_tier(tiers: &[CompiledTier], prompt_tokens: i64) -> Option<&CompiledTier> {
    if tiers.is_empty() {
        return None;
    }
    let prompt = prompt_tokens.max(0);
    tiers
        .iter()
        .find(|t| prompt <= t.max_prompt_tokens)
        .or_else(|| tiers.last())
}

fn lookup_compiled_pricing<'a>(
    table: &'a CompiledPricingTable,
    model_id: &str,
    provider_id: Option<&str>,
    prompt_tokens: i64,
    at: f64,
) -> Option<ResolvedPricing<'a>> {
    let mut row_hit: Option<(&'a CompiledModelRow, &'static str, bool)> = None;
    if let Some(pid) = provider_id.filter(|s| !s.is_empty()) {
        if let Some(row) = table.providers.get(pid).and_then(|pm| pm.get(model_id)) {
            row_hit = Some((row, "provider_override", true));
        }
    }
    if row_hit.is_none() {
        let try_lookup = |candidate: &str| -> Option<(&'a CompiledModelRow, bool)> {
            for key in tofu_core_utils::pricing::model_lookup_keys(candidate) {
                if let Some(row) = table.models.get(&key) {
                    return Some((row, key == model_id));
                }
                if let Some(actual) = table.models_lower.get(&key.to_ascii_lowercase()) {
                    if let Some(row) = table.models.get(actual) {
                        return Some((row, actual == model_id));
                    }
                }
            }
            None
        };
        if let Some((row, exact)) = try_lookup(model_id) {
            row_hit = Some((row, "model_table", exact));
        } else if !tofu_core_utils::pricing::is_free_tier_model_id(model_id) {
            if let Some((_, suffix)) = model_id.rsplit_once('/') {
                if !suffix.is_empty() {
                    if let Some((row, _)) = try_lookup(suffix) {
                        row_hit = Some((row, "model_table", false));
                    }
                }
            }
        }
    }

    if let Some((row, source, exact_key)) = row_hit {
        let tiers: &'a [CompiledTier] = if exact_key {
            row.exact_tiers.as_slice()
        } else if !row.own_tiers.is_empty() {
            row.own_tiers.as_slice()
        } else if let Some(qt) = table.qwen_tiers.get(model_id) {
            qt.as_slice()
        } else if contains_ascii_ignore_case(model_id, b"qwen") {
            table.qwen_default_tiers.as_slice()
        } else {
            &[]
        };

        let (mut base_in, mut out_p, cw_mul, cr_mul, is_cny, selected_tier) =
            if let Some(tier) = select_tier(tiers, prompt_tokens) {
                (
                    tier.input,
                    tier.output,
                    tier.cache_write_mul.unwrap_or(row.cache_write_mul),
                    tier.cache_read_mul.unwrap_or(row.cache_read_mul),
                    tier.is_cny,
                    Some(tier),
                )
            } else {
                (
                    row.input,
                    row.output,
                    row.cache_write_mul,
                    row.cache_read_mul,
                    row.is_cny,
                    None,
                )
            };

        let mult = row.peak.as_ref().map_or(1.0, |p| p.multiplier(at));
        let peak_mul = if (mult - 1.0).abs() > f64::EPSILON {
            base_in *= mult;
            out_p *= mult;
            Some(mult)
        } else {
            None
        };

        return Some(ResolvedPricing {
            base_in,
            out_p,
            cw_mul,
            cr_mul,
            cw_1h_mul_explicit: row.cache_write_1h_mul,
            peak_mul,
            pricing_source: source,
            is_cny,
            selected_tier,
        });
    }

    // Legacy qwen_pricing_cny-only model (or unknown qwen* using _default).
    let (legacy_tiers, source): (&'a [CompiledTier], &'static str) = if let Some(qt) =
        table.qwen_tiers.get(model_id)
    {
        (qt.as_slice(), "model_table")
    } else if contains_ascii_ignore_case(model_id, b"qwen") && !table.qwen_default_tiers.is_empty()
    {
        (table.qwen_default_tiers.as_slice(), "qwen_default_estimate")
    } else {
        return None;
    };
    let tier = select_tier(legacy_tiers, prompt_tokens)?;
    Some(ResolvedPricing {
        base_in: tier.input,
        out_p: tier.output,
        cw_mul: tier.cache_write_mul.unwrap_or(1.25),
        cr_mul: tier.cache_read_mul.unwrap_or(0.10),
        cw_1h_mul_explicit: None,
        peak_mul: None,
        pricing_source: source,
        is_cny: tier.is_cny,
        selected_tier: Some(tier),
    })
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
        "cachedContentTokenCount",
        "cacheReadTokens",
    ] {
        if let Some(v) = usage.get(k) {
            if value_is_truthy(v) {
                if let Some(n) = value_as_i64_lossy(v) {
                    return n;
                }
            }
        }
    }
    for parent in ["prompt_tokens_details", "input_tokens_details"] {
        if let Some(details) = usage.get(parent).and_then(Value::as_object) {
            if let Some(v) = details.get("cached_tokens").filter(|v| value_is_truthy(v)) {
                return value_as_i64_lossy(v).unwrap_or(0);
            }
        }
    }
    0
}

fn normalize_usage(usage: &Map<String, Value>) -> (i64, i64, i64, i64, i64) {
    let inp = first_truthy_int(
        usage,
        &[
            "prompt_tokens",
            "input_tokens",
            "inputTokens",
            "promptTokenCount",
        ],
    );
    let out = first_truthy_int(
        usage,
        &[
            "completion_tokens",
            "output_tokens",
            "outputTokens",
            "candidatesTokenCount",
        ],
    );
    let cw = first_truthy_int(
        usage,
        &[
            "cache_write_tokens",
            "cache_creation_input_tokens",
            "cacheWriteTokens",
        ],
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
            "cachedContentTokenCount",
            "cacheReadTokens",
        ],
    );
    if cr == 0 {
        for parent in ["prompt_tokens_details", "input_tokens_details"] {
            if let Some(details) = usage.get(parent).and_then(Value::as_object) {
                if let Some(v) = details.get("cached_tokens").filter(|v| value_is_truthy(v)) {
                    cr = value_as_i64_lossy(v).unwrap_or(0);
                    if cr > 0 {
                        break;
                    }
                }
            }
        }
    }
    let mut think = first_truthy_int(
        usage,
        &[
            "reasoning_tokens",
            "thinking_tokens",
            "thinkingTokens",
            "thoughtsTokenCount",
        ],
    );
    if think == 0 {
        for parent in ["completion_tokens_details", "output_tokens_details"] {
            if let Some(details) = usage.get(parent).and_then(Value::as_object) {
                if let Some(v) = details
                    .get("reasoning_tokens")
                    .filter(|v| value_is_truthy(v))
                {
                    think = value_as_i64_lossy(v).unwrap_or(0);
                    if think > 0 {
                        break;
                    }
                }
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
    let prompt_val = usage
        .get("prompt_tokens")
        .filter(|v| !v.is_null())
        .or_else(|| usage.get("inputTokens").filter(|v| !v.is_null()))
        .or_else(|| usage.get("promptTokenCount").filter(|v| !v.is_null()));
    if let Some(pv) = prompt_val {
        let cached = usage
            .get("cache_read_tokens")
            .and_then(value_as_i64_lossy)
            .filter(|&v| v != 0)
            .unwrap_or_else(|| nested_cached(usage));
        let written = usage
            .get("cache_write_tokens")
            .or_else(|| usage.get("cacheWriteTokens"))
            .and_then(value_as_i64_lossy)
            .unwrap_or(0);
        let prompt = value_as_i64_lossy(pv).unwrap_or(0);
        if cached + written > prompt {
            return "anthropic";
        }
        return "openai";
    }
    if usage.get("input_tokens").is_some_and(|v| !v.is_null()) {
        // OpenAI Responses API emits `input_tokens` + `input_tokens_details`
        // under OpenAI inclusive convention (never Anthropic residual).
        if usage
            .get("input_tokens_details")
            .is_some_and(Value::is_object)
        {
            return "openai";
        }
        return "anthropic";
    }
    "openai"
}

fn split_input_tokens_normalized(
    usage: &Map<String, Value>,
    inp: i64,
    cw: i64,
    cr: i64,
) -> (i64, i64) {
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
    contains_ascii_ignore_case(model_id, b"claude")
        || starts_with_ascii_ignore_case(model_id, b"anthropic/")
        || starts_with_ascii_ignore_case(model_id, b"opus")
        || starts_with_ascii_ignore_case(model_id, b"sonnet")
        || starts_with_ascii_ignore_case(model_id, b"haiku")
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

/// Typed zero-allocation output of the single cost engine, consumed directly by
/// hot aggregate loops (`office_payroll`, `daily_report`) without constructing
/// intermediate 20-key JSON maps per API round.
#[derive(Clone, Debug)]
pub(crate) struct ComputedCost {
    pub(crate) cost_usd: f64,
    pub(crate) cost_cny: f64,
    pub(crate) pricing_source: &'static str,
    pub(crate) currency: &'static str,
    pub(crate) input_tokens: i64,
    pub(crate) output_tokens: i64,
    pub(crate) total_input_tokens: i64,
    pub(crate) cache_write_tokens: i64,
    pub(crate) cache_write_1h_tokens: i64,
    pub(crate) cache_read_tokens: i64,
    pub(crate) thinking_tokens: i64,
    pub(crate) input_cost_cny: f64,
    pub(crate) output_cost_cny: f64,
    pub(crate) cache_write_cost_cny: f64,
    pub(crate) cache_read_cost_cny: f64,
    pub(crate) input_cost_usd: f64,
    pub(crate) output_cost_usd: f64,
    pub(crate) cache_write_cost_usd: f64,
    pub(crate) cache_read_cost_usd: f64,
    pub(crate) cache_savings_cny: f64,
    pub(crate) cache_savings_usd: f64,
    pub(crate) base_in: f64,
    pub(crate) out_p: f64,
    pub(crate) cw_mul: f64,
    pub(crate) cr_mul: f64,
    pub(crate) cw_1h_mul: Option<f64>,
    pub(crate) peak_multiplier: Option<f64>,
    pub(crate) tier_id: Option<String>,
    pub(crate) tier_max_prompt_tokens: Option<i64>,
}

/// Typed cost computation sharing the compiled `OnceLock` pricing tables and
/// single-pass `normalize_usage` extraction. Returns `None` when nothing to charge.
pub(crate) fn compute_cost_struct(
    usage: &Map<String, Value>,
    model_id: &str,
    provider_id: Option<&str>,
    pricing_data: &Map<String, Value>,
) -> Option<ComputedCost> {
    compute_cost_struct_at(usage, model_id, provider_id, pricing_data, now_seconds())
}

fn compute_cost_struct_at(
    usage: &Map<String, Value>,
    model_id: &str,
    provider_id: Option<&str>,
    pricing_data: &Map<String, Value>,
    at: f64,
) -> Option<ComputedCost> {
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
    let (uncached, total_input) =
        split_input_tokens_normalized(usage, inp, cache_write, cache_read);
    let compiled_table = compiled_pricing_table();
    let mp = if !model_id.is_empty() {
        lookup_compiled_pricing(&compiled_table, model_id, provider_id, total_input, at)
    } else {
        None
    };

    let (
        base_in,
        out_p,
        cw_mul,
        cr_mul,
        cw_1h_mul_explicit,
        peak_mul,
        pricing_source,
        currency,
        is_cny,
        selected_tier,
    ) = if let Some(m) = mp {
        (
            m.base_in,
            m.out_p,
            m.cw_mul,
            m.cr_mul,
            m.cw_1h_mul_explicit,
            m.peak_mul,
            m.pricing_source,
            if m.is_cny { "CNY" } else { "USD" },
            m.is_cny,
            m.selected_tier,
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
            None,
            "default_estimate",
            "USD",
            false,
            None,
        )
    };

    let cache_write_1h = cache_write_1h_tokens(usage, cache_write);
    let cw_1h_mul = if cache_write_1h > 0 {
        Some(match cw_1h_mul_explicit {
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

    let unit_to_usd = if is_cny { 1.0 / rate } else { 1.0 };
    let base_in_usd = base_in * unit_to_usd;
    let out_p_usd = out_p * unit_to_usd;
    let output_cost_usd = (out as f64 * out_p_usd) / 1e6;

    let (input_cost_usd, cw_cost_usd, cr_cost_usd) = if cache_write > 0 || cache_read > 0 {
        let ic = (uncached as f64 * base_in_usd) / 1e6;
        let cwc = (((cache_write - cache_write_1h) as f64) * base_in_usd * cw_mul
            + (cache_write_1h as f64) * base_in_usd * cw_1h_mul.unwrap_or(0.0))
            / 1e6;
        let crc = (cache_read as f64 * base_in_usd * cr_mul) / 1e6;
        (ic, cwc, crc)
    } else {
        ((inp as f64 * base_in_usd) / 1e6, 0.0, 0.0)
    };

    let cost_usd = input_cost_usd + cw_cost_usd + cr_cost_usd + output_cost_usd;
    let no_cache_input_usd = (total_input as f64 * base_in_usd) / 1e6;
    let cache_savings_usd_raw = no_cache_input_usd - (input_cost_usd + cw_cost_usd + cr_cost_usd);

    Some(ComputedCost {
        cost_usd: py_round(cost_usd, 4),
        cost_cny: py_round(cost_usd * rate, 4),
        pricing_source,
        currency,
        input_tokens: uncached,
        output_tokens: out,
        total_input_tokens: total_input,
        cache_write_tokens: cache_write,
        cache_write_1h_tokens: cache_write_1h,
        cache_read_tokens: cache_read,
        thinking_tokens: think_tok,
        input_cost_cny: py_round(input_cost_usd * rate, 6),
        output_cost_cny: py_round(output_cost_usd * rate, 6),
        cache_write_cost_cny: py_round(cw_cost_usd * rate, 6),
        cache_read_cost_cny: py_round(cr_cost_usd * rate, 6),
        input_cost_usd: py_round(input_cost_usd, 9),
        output_cost_usd: py_round(output_cost_usd, 9),
        cache_write_cost_usd: py_round(cw_cost_usd, 9),
        cache_read_cost_usd: py_round(cr_cost_usd, 9),
        cache_savings_cny: py_round(
            if cache_savings_usd_raw > 0.0 {
                cache_savings_usd_raw * rate
            } else {
                0.0
            },
            6,
        ),
        cache_savings_usd: py_round(
            if cache_savings_usd_raw > 0.0 {
                cache_savings_usd_raw
            } else {
                0.0
            },
            6,
        ),
        base_in,
        out_p,
        cw_mul,
        cr_mul,
        cw_1h_mul,
        peak_multiplier: peak_mul,
        tier_id: selected_tier.map(|t| t.id.clone()),
        tier_max_prompt_tokens: selected_tier.map(|t| t.max_prompt_tokens),
    })
}

/// Mirror `packages/tofu-core-utils/src/cost_engine.rs`. Returns `None` when nothing to charge.
pub(crate) fn compute_cost(
    usage: &Map<String, Value>,
    model_id: &str,
    provider_id: Option<&str>,
    pricing_data: &Map<String, Value>,
) -> Option<Value> {
    let c = compute_cost_struct(usage, model_id, provider_id, pricing_data)?;

    let mut rates = Map::with_capacity(5);
    rates.insert("input".to_owned(), json!(c.base_in));
    rates.insert("output".to_owned(), json!(c.out_p));
    rates.insert("cacheWriteMul".to_owned(), json!(c.cw_mul));
    rates.insert("cacheReadMul".to_owned(), json!(c.cr_mul));
    if let Some(m1h) = c.cw_1h_mul {
        rates.insert("cacheWrite1hMul".to_owned(), json!(m1h));
    }

    let mut result = Map::with_capacity(22);
    result.insert("costUsd".to_owned(), json!(c.cost_usd));
    result.insert("costCny".to_owned(), json!(c.cost_cny));
    result.insert(
        "pricingSource".to_owned(),
        Value::String(c.pricing_source.to_owned()),
    );
    result.insert(
        "pricingSnapshot".to_owned(),
        json!({
            "model": model_id,
            "provider": provider_id,
            "source": c.pricing_source,
            "currency": c.currency,
            "selectedPromptTokens": c.total_input_tokens,
            "tierId": c.tier_id.map(Value::String).unwrap_or(Value::Null),
            "maxPromptTokens": c.tier_max_prompt_tokens.map(Value::from).unwrap_or(Value::Null),
            "rates": Value::Object(rates),
        }),
    );
    result.insert("inputTokens".to_owned(), Value::from(c.input_tokens));
    result.insert("outputTokens".to_owned(), Value::from(c.output_tokens));
    result.insert(
        "totalInputTokens".to_owned(),
        Value::from(c.total_input_tokens),
    );
    result.insert(
        "cacheWriteTokens".to_owned(),
        Value::from(c.cache_write_tokens),
    );
    if c.cache_write_1h_tokens > 0 {
        result.insert(
            "cacheWrite1hTokens".to_owned(),
            Value::from(c.cache_write_1h_tokens),
        );
    }
    result.insert(
        "cacheReadTokens".to_owned(),
        Value::from(c.cache_read_tokens),
    );
    result.insert("thinkingTokens".to_owned(), Value::from(c.thinking_tokens));
    result.insert("inputCostCny".to_owned(), json!(c.input_cost_cny));
    result.insert("outputCostCny".to_owned(), json!(c.output_cost_cny));
    result.insert(
        "cacheWriteCostCny".to_owned(),
        json!(c.cache_write_cost_cny),
    );
    result.insert("cacheReadCostCny".to_owned(), json!(c.cache_read_cost_cny));
    result.insert("inputCostUsd".to_owned(), json!(c.input_cost_usd));
    result.insert("outputCostUsd".to_owned(), json!(c.output_cost_usd));
    result.insert(
        "cacheWriteCostUsd".to_owned(),
        json!(c.cache_write_cost_usd),
    );
    result.insert("cacheReadCostUsd".to_owned(), json!(c.cache_read_cost_usd));
    result.insert("cacheSavingsCny".to_owned(), json!(c.cache_savings_cny));
    result.insert("cacheSavingsUsd".to_owned(), json!(c.cache_savings_usd));
    if let Some(pm) = c.peak_multiplier {
        result.insert("peakMultiplier".to_owned(), json!(pm));
    }
    Some(Value::Object(result))
}

#[cfg(test)]
mod bench_tests {
    use super::*;

    #[ignore]
    #[test]
    fn bench_p2_pricing_compute_cost_and_rate_card() {
        use std::hint::black_box;
        use std::time::Instant;

        let pricing_data = default_pricing_data();
        let cases: Vec<(&str, Map<String, Value>)> = vec![
            (
                "claude-sonnet-4-5",
                json!({
                    "input_tokens": 25_000,
                    "output_tokens": 4_000,
                    "cache_read_input_tokens": 120_000,
                    "cache_creation_input_tokens": 10_000
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
            (
                "claude-opus-4-6",
                json!({
                    "input_tokens": 12_000,
                    "output_tokens": 3_000,
                    "cache_creation_input_tokens": 20_000,
                    "cache_creation": {"ephemeral_1h_input_tokens": 8_000},
                    "cache_read_input_tokens": 150_000
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
            (
                "gpt-5.5",
                json!({
                    "prompt_tokens": 320_000,
                    "completion_tokens": 8_000,
                    "prompt_tokens_details": {"cached_tokens": 200_000},
                    "completion_tokens_details": {"reasoning_tokens": 3_000}
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
            (
                "qwen3.5-plus",
                json!({
                    "prompt_tokens": 180_000,
                    "completion_tokens": 5_000,
                    "cached_tokens": 90_000
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
            (
                "deepseek-v4-flash",
                json!({
                    "prompt_tokens": 60_000,
                    "completion_tokens": 2_000,
                    "prompt_cache_hit_tokens": 40_000
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        ];

        let t0 = Instant::now();
        let mut acc = 0.0f64;
        for i in 0..10_000usize {
            let (model, usage) = &cases[i % cases.len()];
            if let Some(val) = compute_cost(usage, model, None, &pricing_data) {
                acc += val["costCny"].as_f64().unwrap_or(0.0);
            }
        }
        let cost_ms = t0.elapsed().as_secs_f64() * 1000.0;
        black_box(acc);

        let t1 = Instant::now();
        let mut card_len = 0usize;
        for _ in 0..500usize {
            let card = build_rate_card();
            card_len += card["models"].as_object().map(|m| m.len()).unwrap_or(0);
        }
        let card_ms = t1.elapsed().as_secs_f64() * 1000.0;
        black_box(card_len);

        println!(
            "BENCH_P2_PRICING compute_cost_10k_ms={:.3} ({:.1} ns/call) | build_rate_card_500_ms={:.3} ({:.1} us/call)",
            cost_ms,
            cost_ms * 100.0,
            card_ms,
            card_ms * 2.0
        );
    }
}
