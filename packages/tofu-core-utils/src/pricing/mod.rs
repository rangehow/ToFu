//! Pure-Rust `pricing` domain module — single authority for model rate cards,
//! dated-checkpoint folding, peak/tier resolution, and model cost calculation.
//!
//! Shared by both `tofu-core-rs` (engine per-round & settled Turn cost
//! accounting) and `tofu-front-host` (`/api/v4/pricing`, `/api/v4/billing/pricing`,
//! `/api/v4/messages/cost{,/batch}`, daily report, and office payroll).

mod tables;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock, RwLock};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::cost_engine;

// Read-boundary consumers (the Rust front host and engine) resolve a document
// model id through the same canonical/dated-pin keys the pricing engine uses.
pub use tables::{canonical_model_id, fold_dated_model_id, model_lookup_keys};

pub const PRICING_TABLES_JSON: &str = include_str!("pricing_tables.json");
pub const DEFAULT_USD_CNY_RATE: f64 = 7.24;

#[derive(Clone, Debug)]
struct PricingCacheState {
    tables: Arc<Value>,
    /// Case-insensitive index (`model_id.to_ascii_lowercase() -> exact key in model_pricing`).
    model_pricing_lower: BTreeMap<String, String>,
    digest: [u8; 32],
    overlay_version: Option<String>,
}

fn build_lower_index(tables: &Value) -> BTreeMap<String, String> {
    let mut index = BTreeMap::new();
    if let Some(mp) = tables.get("model_pricing").and_then(Value::as_object) {
        for key in mp.keys() {
            index
                .entry(key.to_ascii_lowercase())
                .or_insert_with(|| key.clone());
        }
    }
    index
}

fn compute_tables_digest(tables: &Value, overlay_version: Option<&str>) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(PRICING_TABLES_JSON.as_bytes());
    if let Some(ver) = overlay_version {
        hasher.update(b"\0overlay:");
        hasher.update(ver.as_bytes());
        hasher.update(b"\0");
        if let Ok(bytes) = serde_json::to_vec(tables) {
            hasher.update(&bytes);
        }
    }
    hasher.finalize().into()
}

fn builtin_state() -> PricingCacheState {
    let tables = Arc::new(pricing_tables().clone());
    let model_pricing_lower = build_lower_index(&tables);
    let digest = compute_tables_digest(&tables, None);
    PricingCacheState {
        tables,
        model_pricing_lower,
        digest,
        overlay_version: None,
    }
}

fn pricing_overlay_lock() -> &'static RwLock<PricingCacheState> {
    static LOCK: OnceLock<RwLock<PricingCacheState>> = OnceLock::new();
    LOCK.get_or_init(|| RwLock::new(builtin_state()))
}

pub fn pricing_tables() -> &'static Value {
    static TABLES: OnceLock<Value> = OnceLock::new();
    TABLES.get_or_init(|| serde_json::from_str(PRICING_TABLES_JSON).unwrap_or_else(|_| json!({})))
}

/// Active pricing tables: compiled-in `pricing_tables.json` merged with any
/// verified cloud catalog overlay installed at runtime.
pub fn effective_pricing_tables() -> Arc<Value> {
    pricing_snapshot().0
}

/// Read both under one lock so a concurrent overlay cannot pair a new table
/// with the digest of its predecessor.
pub fn pricing_snapshot() -> (Arc<Value>, [u8; 32]) {
    let guard = pricing_overlay_lock()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    (Arc::clone(&guard.tables), guard.digest)
}

/// SHA-256 fingerprint of the active (built-in + cloud overlay) pricing tables.
pub fn effective_pricing_tables_digest() -> [u8; 32] {
    let guard = pricing_overlay_lock()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    guard.digest
}

pub fn active_pricing_overlay_version() -> Option<String> {
    let guard = pricing_overlay_lock()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    guard.overlay_version.clone()
}

/// Atomically merge verified cloud catalog `pricing_tables` on top of the
/// compiled-in `pricing_tables.json`. Zero-restart hot swap.
pub fn install_pricing_overlay(catalog_version: &str, overlay_tables: &Value) {
    let mut merged = pricing_tables().clone();
    if let (Some(base_obj), Some(over_obj)) = (merged.as_object_mut(), overlay_tables.as_object()) {
        for section in ["model_pricing", "provider_pricing", "qwen_pricing_cny"] {
            let Some(over_sec) = over_obj.get(section).and_then(Value::as_object) else {
                continue;
            };
            if over_sec.is_empty() {
                continue;
            }
            let target = base_obj
                .entry(section.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(target_map) = target.as_object_mut() {
                for (k, v) in over_sec {
                    if section == "provider_pricing" {
                        if let (Some(existing_p), Some(over_p)) = (
                            target_map.get_mut(k).and_then(Value::as_object_mut),
                            v.as_object(),
                        ) {
                            for (mk, mv) in over_p {
                                existing_p.insert(mk.clone(), mv.clone());
                            }
                            continue;
                        }
                    }
                    target_map.insert(k.clone(), v.clone());
                }
            }
        }
    }
    let tables = Arc::new(merged);
    let model_pricing_lower = build_lower_index(&tables);
    let digest = compute_tables_digest(&tables, Some(catalog_version));
    let mut guard = pricing_overlay_lock()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    *guard = PricingCacheState {
        tables,
        model_pricing_lower,
        digest,
        overlay_version: Some(catalog_version.to_owned()),
    };
}

/// Reset the hot-reloaded pricing overlay back to the compiled-in tables.
pub fn clear_pricing_overlay() {
    let mut guard = pricing_overlay_lock()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    *guard = builtin_state();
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
        || lower.contains("fable")
        || lower.starts_with("anthropic/")
        || lower.starts_with("opus")
        || lower.starts_with("sonnet")
        || lower.starts_with("haiku")
}

pub fn is_free_tier_model_id(model_id: &str) -> bool {
    let bytes = model_id.trim().as_bytes();
    let suffix = &bytes[bytes.len().saturating_sub(b"-free".len())..];
    suffix.eq_ignore_ascii_case(b"-free") || suffix.eq_ignore_ascii_case(b":free")
}

/// Exact legacy rows win over provider-stripped aliases. Only paid Qwen
/// models can fall back to the generic estimate.
pub fn legacy_pricing_row<T>(model_id: &str, lookup: impl Fn(&str) -> Option<T>) -> Option<T> {
    if let Some(row) = lookup(model_id) {
        return Some(row);
    }
    let mut bare = model_id;
    if let Some((_, suffix)) = model_id.split_once('/') {
        if let Some(row) = lookup(suffix) {
            return Some(row);
        }
        bare = suffix;
    }
    if !is_free_tier_model_id(model_id)
        && bare
            .as_bytes()
            .windows(b"qwen".len())
            .any(|part| part.eq_ignore_ascii_case(b"qwen"))
    {
        lookup("_default")
    } else {
        None
    }
}

fn lookup_table_entry<'a>(
    table: &'a Map<String, Value>,
    lower_index: &BTreeMap<String, String>,
    candidate: &str,
) -> Option<&'a Map<String, Value>> {
    let try_one = |key: &str| -> Option<&'a Map<String, Value>> {
        if let Some(row) = table.get(key).and_then(Value::as_object) {
            return Some(row);
        }
        let lower = key.to_ascii_lowercase();
        if let Some(exact) = lower_index.get(&lower) {
            if let Some(row) = table.get(exact).and_then(Value::as_object) {
                return Some(row);
            }
        }
        None
    };
    let canonical = canonical_model_id(candidate);
    if let Some(row) = try_one(canonical) {
        return Some(row);
    }
    let folded = fold_dated_model_id(canonical);
    if folded != canonical {
        if let Some(row) = try_one(folded) {
            return Some(row);
        }
    }
    None
}

/// Owned pricing lookup consulting the active (built-in + cloud hot-update overlay)
/// pricing tables with case-insensitive matching, ISO/MMDD date folding, and
/// provider/resource prefix stripping (`openai/`, `anthropic/`, `models/`, etc.).
pub fn pricing_for_model_owned(model_id: &str) -> Option<Map<String, Value>> {
    let guard = pricing_overlay_lock()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    model_price(&guard.tables, &guard.model_pricing_lower, model_id).cloned()
}

pub fn pricing_for_model(model_id: &str) -> Option<&'static Map<String, Value>> {
    static STATIC_LOWER: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    let lower_index = STATIC_LOWER.get_or_init(|| build_lower_index(pricing_tables()));
    model_price(pricing_tables(), lower_index, model_id)
}

fn model_price<'a>(
    tables: &'a Value,
    lower_index: &BTreeMap<String, String>,
    model_id: &str,
) -> Option<&'a Map<String, Value>> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let table = tables.get("model_pricing")?.as_object()?;
    lookup_table_entry(table, lower_index, trimmed).or_else(|| {
        let (_, suffix) = trimmed.rsplit_once('/')?;
        if suffix.is_empty() || is_free_tier_model_id(trimmed) {
            return None;
        }
        lookup_table_entry(table, lower_index, suffix)
    })
}

fn legacy_context_tiers(tables: &Value, model_id: &str) -> Vec<Value> {
    let Some(qwen_table) = tables.get("qwen_pricing_cny").and_then(Value::as_object) else {
        return Vec::new();
    };
    let row = legacy_pricing_row(model_id, |id| qwen_table.get(id).and_then(Value::as_object));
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

fn normalize_pricing(
    tables: &Value,
    model_id: &str,
    info: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut row = info.cloned().unwrap_or_default();
    let has_flat_price = row.contains_key("input") || row.contains_key("output");
    let raw_tiers: Vec<Value> = match row.get("contextTiers").and_then(Value::as_array) {
        Some(arr) if !arr.is_empty() => arr.clone(),
        // Never overwrite a matched canonical flat `model_pricing` / `provider_pricing`
        // row with legacy CNY context tiers (`qwen_pricing_cny`).
        _ if !has_flat_price => legacy_context_tiers(tables, model_id),
        _ => Vec::new(),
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
    let row_cw_1h = row.get("cacheWrite1hMul").and_then(Value::as_f64);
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
        let cw_1h = obj
            .get("cacheWrite1hMul")
            .and_then(Value::as_f64)
            .or(row_cw_1h);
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
        if let Some(v) = cw_1h {
            t.insert("cacheWrite1hMul".to_owned(), json!(v));
        }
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
    rate_card_from_tables(&effective_pricing_tables())
}

/// Render a whole rate card against one immutable pricing snapshot.
pub fn rate_card_from_tables(tables: &Value) -> Value {
    let model_table = tables.get("model_pricing").and_then(Value::as_object);
    let qwen = tables.get("qwen_pricing_cny").and_then(Value::as_object);
    let mut ids = BTreeSet::new();
    if let Some(rows) = model_table {
        ids.extend(rows.keys());
    }
    if let Some(rows) = qwen {
        ids.extend(rows.keys().filter(|id| *id != "_default"));
    }

    let mut models = Map::new();
    for id in ids {
        let raw = model_table
            .and_then(|rows| rows.get(id))
            .and_then(Value::as_object);
        let row = normalize_pricing(tables, id, raw);
        let name = row.get("name").and_then(Value::as_str).unwrap_or(id);
        models.insert(id.clone(), rate_card_entry(&row, Some(name)));
    }

    let mut providers = Map::new();
    if let Some(provider_table) = tables.get("provider_pricing").and_then(Value::as_object) {
        for (provider, rows) in provider_table {
            let Some(rows) = rows.as_object() else {
                continue;
            };
            let mut entries = Map::new();
            let mut ids: Vec<_> = rows.keys().collect();
            ids.sort();
            for id in ids {
                let row = normalize_pricing(tables, id, rows[id].as_object());
                entries.insert(id.clone(), rate_card_entry(&row, None));
            }
            providers.insert(provider.clone(), Value::Object(entries));
        }
    }
    json!({"models": models, "providers": providers})
}

fn rate_card_entry(row: &Map<String, Value>, name: Option<&str>) -> Value {
    let mut entry = Map::new();
    if let Some(name) = name {
        entry.insert("name".into(), json!(name));
    }
    if let Some(tiers) = row
        .get("contextTiers")
        .and_then(Value::as_array)
        .filter(|t| !t.is_empty())
    {
        entry.insert("kind".into(), json!("tiered"));
        entry.insert("contextTiers".into(), json!(tiers));
    } else {
        let currency = row
            .get("currency")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("USD")
            .to_ascii_uppercase();
        entry.insert("kind".into(), json!("flat"));
        entry.insert("currency".into(), Value::String(currency));
        for (key, default) in [
            ("input", 0.0),
            ("output", 0.0),
            ("cacheWriteMul", 1.25),
            ("cacheReadMul", 0.10),
        ] {
            entry.insert(
                key.into(),
                json!(row.get(key).and_then(Value::as_f64).unwrap_or(default)),
            );
        }
    }
    Value::Object(entry)
}

fn peak_multiplier(info: &Map<String, Value>, at: f64) -> f64 {
    let Some(peak) = info.get("peak").and_then(Value::as_object) else {
        return 1.0;
    };
    let effective_from = peak
        .get("effective_from")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if !at.is_finite() || effective_from == 0.0 || at < effective_from {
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
    let guard = pricing_overlay_lock()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    let tables = &*guard.tables;
    if let Some(pid) = provider_id.filter(|s| !s.is_empty()) {
        if let Some(pm) = tables
            .get("provider_pricing")
            .and_then(Value::as_object)
            .and_then(|pt| pt.get(pid))
            .and_then(Value::as_object)
        {
            let matched = pm.get(model_id).and_then(Value::as_object).or_else(|| {
                model_lookup_keys(model_id)
                    .into_iter()
                    .find_map(|k| pm.get(&k).and_then(Value::as_object))
            });
            if let Some(row) = matched {
                info = Some(row.clone());
                source = "provider_override";
            }
        }
    }
    if info.is_none() {
        if let Some(row) = model_price(tables, &guard.model_pricing_lower, model_id) {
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
    if info.is_none() && !legacy_context_tiers(tables, model_id).is_empty() {
        info = Some(Map::new());
        let in_qwen = tables
            .get("qwen_pricing_cny")
            .and_then(Value::as_object)
            .is_some_and(|q| q.contains_key(model_id));
        source = if in_qwen {
            "model_table"
        } else {
            "qwen_default_estimate"
        };
    }
    let mut resolved = normalize_pricing(tables, model_id, Some(info.as_ref()?));
    drop(guard);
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
                        "cacheWrite1hMul",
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

/// Minimum prompt-token threshold above which a provider pricing-tier cliff is
/// eligible to lower automatic compaction (`MICRO_HOT_TAIL_TOKENS` in
/// `docs/CONTEXT_BUDGET_POLICY.md`, preventing compaction thrash on legacy
/// 16K/32K bands smaller than the live tool tail).
pub const MIN_PRICING_CLIFF_THRESHOLD_TOKENS: u64 = 48_000;

/// Return the first external provider pricing-tier boundary (`maxPromptTokens`)
/// where exceeding that prompt size strictly increases the per-token input or
/// output rate, and the boundary sits strictly above
/// [`MIN_PRICING_CLIFF_THRESHOLD_TOKENS`].
///
/// Flat-priced models (including 1M flat-rate models such as
/// `deepseek-v4.1-flash`, `claude-opus-5.5`, `kimi-k3.1-pro`, `gemini-*`)
/// return `None` so they retain their full physical context window.
/// Tiered models return their exact declared cliff (e.g. `Some(272_000)` for
/// `gpt-6.1-terra` / `gpt-6.2-sol`, `Some(200_000)` for `muse-ember-1.0`).
pub fn first_pricing_increase_boundary(model_id: &str, provider_id: Option<&str>) -> Option<u64> {
    if model_id.trim().is_empty() {
        return None;
    }
    let resolved = lookup_pricing(model_id, provider_id, 0, 0.0)?;
    let tiers = resolved.get("contextTiers").and_then(Value::as_array)?;
    if tiers.len() < 2 {
        return None;
    }
    for pair in tiers.windows(2) {
        let low = &pair[0];
        let high = &pair[1];
        let boundary = low
            .get("maxPromptTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if boundary <= MIN_PRICING_CLIFF_THRESHOLD_TOKENS {
            continue;
        }
        let low_in = low.get("input").and_then(Value::as_f64).unwrap_or(0.0);
        let high_in = high.get("input").and_then(Value::as_f64).unwrap_or(0.0);
        let low_out = low.get("output").and_then(Value::as_f64).unwrap_or(0.0);
        let high_out = high.get("output").and_then(Value::as_f64).unwrap_or(0.0);
        if high_in > low_in + f64::EPSILON || high_out > low_out + f64::EPSILON {
            return Some(boundary);
        }
    }
    None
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

    #[test]
    fn gpt_6_3_astra_case_insensitive_and_iso_dated_pricing_lookup_and_hot_overlay() {
        let astra = pricing_for_model_owned("openai/gpt-6.3-astra").expect("gpt-6.3-astra pricing");
        assert_eq!(astra["input"], json!(8.0));
        assert_eq!(astra["output"], json!(40.0));
        assert_eq!(astra["cacheReadMul"], json!(0.05));
        assert_eq!(astra["cacheWriteMul"], json!(1.25));

        let pdata = default_pricing_data();
        let std_usage: Map<String, Value> = serde_json::from_value(json!({
            "input_tokens": 100_000,
            "output_tokens": 10_000,
            "cache_read_input_tokens": 0,
        }))
        .unwrap();
        let std_cost =
            compute_model_cost(&std_usage, "gpt-6.3-astra", None, &pdata, 0.0, false).unwrap();
        assert_eq!(std_cost["pricingSource"], json!("model_table"));
        // 0.1M * $8 + 0.01M * $40 = $0.80 + $0.40 = $1.20
        assert!((std_cost["costUsd"].as_f64().unwrap() - 1.2).abs() < 1e-6);

        let long_usage: Map<String, Value> = serde_json::from_value(json!({
            "input_tokens": 300_000,
            "output_tokens": 10_000,
        }))
        .unwrap();
        let long_cost =
            compute_model_cost(&long_usage, "gpt-6.3-astra", None, &pdata, 0.0, false).unwrap();
        // >272k tier: 0.3M * $16 + 0.01M * $60 = $4.80 + $0.60 = $5.40
        assert!((long_cost["costUsd"].as_f64().unwrap() - 5.4).abs() < 1e-6);

        // Case-insensitive lookup fixes MiniMax-M3.1-Flash / MiniMax-M4 under lowercase wire ids.
        assert!(pricing_for_model_owned("minimax/minimax-m3.1-flash").is_some());
        assert!(pricing_for_model_owned("minimax-m4").is_some());
        // ISO date folding fixes gpt-5.4-2026-03-05 -> gpt-5.4 pricing lookup.
        assert!(pricing_for_model_owned("gpt-5.4-2026-03-05").is_some());
        // Newly verified models present.
        for id in [
            "gemini-4-neon",
            "glm-5.4",
            "hy4-flash",
            "step-5",
            "muse-ember-1.1",
        ] {
            assert!(
                pricing_for_model_owned(id).is_some(),
                "expected verified pricing row for {id}"
            );
        }

        // Hot-swap cloud overlay installs new pricing row without restart and updates digest.
        let (before_tables, snapshot_digest) = pricing_snapshot();
        let before_card = build_rate_card();
        let before_digest = effective_pricing_tables_digest();
        assert!(pricing_for_model_owned("gpt-99-cloud-test").is_none());
        install_pricing_overlay(
            "2026.12.15.test",
            &json!({
                "model_pricing": {
                    "proxy/qwen-test-free": {"input": 0.0, "output": 0.0},
                    "gpt-99-cloud-test": {
                        "name": "GPT-99 Cloud Test",
                        "input": 3.0,
                        "output": 12.0,
                        "cacheReadMul": 0.1
                    }
                }
            }),
        );
        let after_digest = effective_pricing_tables_digest();
        assert_ne!(before_digest, after_digest);
        assert_eq!(
            active_pricing_overlay_version().as_deref(),
            Some("2026.12.15.test")
        );
        let cloud_row =
            pricing_for_model_owned("openai/gpt-99-cloud-test").expect("cloud pricing row");
        assert_eq!(cloud_row["input"], json!(3.0));
        assert_eq!(before_digest, snapshot_digest);
        assert_eq!(rate_card_from_tables(&before_tables), before_card);
        let card = build_rate_card();
        assert_eq!(card["models"]["gpt-99-cloud-test"]["input"], 3.0);
        assert_eq!(card["models"]["proxy/qwen-test-free"]["kind"], "flat");
        clear_pricing_overlay();
        assert_eq!(build_rate_card(), before_card);
        assert!(pricing_for_model_owned("gpt-99-cloud-test").is_none());
        assert_eq!(effective_pricing_tables_digest(), before_digest);
    }

    #[test]
    fn canonical_flat_qwen_model_pricing_is_not_clobbered_by_legacy_cny_tiers() {
        let pdata = default_pricing_data();
        let usage: Map<String, Value> = serde_json::from_value(json!({
            "input_tokens": 1_000_000,
            "output_tokens": 100_000,
        }))
        .unwrap();
        // `qwen3.5-plus` has a flat USD row in `model_pricing` and must NOT be
        // overwritten by `qwen_pricing_cny._default` CNY tiers.
        let resolved =
            lookup_pricing("qwen3.5-plus", None, 100_000, 0.0).expect("qwen3.5-plus must resolve");
        assert_eq!(
            resolved
                .get("currency")
                .and_then(Value::as_str)
                .unwrap_or("USD"),
            "USD"
        );
        assert_eq!(resolved["_pricingSource"], json!("model_table"));

        let cost = compute_model_cost(&usage, "qwen3.5-plus", None, &pdata, 0.0, false)
            .expect("qwen3.5-plus cost");
        assert_eq!(cost["pricingSource"], json!("model_table"));
        assert_eq!(cost["pricingSnapshot"]["currency"], json!("USD"));
    }
}
