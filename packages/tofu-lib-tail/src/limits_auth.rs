//! Cluster 5: `context_limits`, `rate_limit`, `api_keys`, `byo`, `model_profiles`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use url::{Host, Url};

use crate::error::{TailError, TailResult};
use crate::pycompat::{
    as_f64_loose, chars_prefix, get_bool, get_str, opt_arr, opt_f64, opt_i64, opt_obj, opt_str,
    py_eq, py_float_repr, py_round, py_str, py_str_repr, py_strip, py_truthy, req_str, strict_int,
};

type LimitsMap = IndexMap<String, i64>;
type MetaMap = IndexMap<String, Map<String, Value>>;
type ModelRefKey = (Option<String>, Option<String>);

// ═══════════════════════════════════════════════════════════════════════════
//  Stateful engine storage (MemoryRateLimitStore + ApiKeys touch budget)
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Default)]
pub struct State {
    next_store_id: u64,
    memory_stores: HashMap<u64, MemoryStore>,
    touch_budget: TouchBudgetState,
}

#[derive(Default)]
struct TouchBudgetState {
    seq: u64,
    due_by_id: HashMap<String, (u64, f64)>,
    order: BTreeMap<u64, String>,
    last_warning_at: f64,
}

struct MemoryBucket {
    events: VecDeque<f64>,
    window_seconds: i64,
}

struct MemoryStore {
    bucket_capacity: usize,
    event_capacity: usize,
    seq: u64,
    buckets: HashMap<(String, String), (u64, MemoryBucket)>,
    order: BTreeMap<u64, (String, String)>,
    event_count: usize,
    last_cleanup: f64,
    expired_bucket_evictions: u64,
    bucket_capacity_evictions: u64,
    event_capacity_evictions: u64,
    event_capacity_rejections: u64,
}

pub const OP_NAMES: &[&str] = &[
    // context_limits
    "context_limits.key",
    "context_limits.sanitize_state",
    "context_limits.prune_state",
    "context_limits.fold_namespaces",
    "context_limits.lookup_eval",
    "context_limits.plan_shrink",
    "context_limits.plan_expand",
    "context_limits.register_strike",
    "context_limits.clear_pending_strikes",
    // rate_limit
    "rate_limit.event_capacity",
    "rate_limit.bounded_identity",
    "rate_limit.bucket_step",
    "rate_limit.retry_after",
    "rate_limit.tpd_check",
    "rate_limit.tpd_record",
    "rate_limit.shared_tpd_decision",
    "rate_limit.headers_for_decision",
    "rate_limit.redis_bucket_transition",
    "rate_limit.retry_backoff",
    "rate_limit.select_backend",
    "rate_limit.memory_store_create",
    "rate_limit.memory_store_record_and_check",
    "rate_limit.memory_store_stats",
    "rate_limit.memory_store_drop",
    // api_keys
    "api_keys.select_credential",
    "api_keys.validate_context",
    "api_keys.has_scope",
    "api_keys.normalise_scopes",
    "api_keys.hash_token",
    "api_keys.validate_install_secret",
    "api_keys.prepare_mint",
    "api_keys.prepare_update",
    "api_keys.prepare_token_lookup",
    "api_keys.touch_interval",
    "api_keys.touch_reserve",
    "api_keys.touch_defer",
    "api_keys.touch_reset",
    // byo
    "byo.egress_parse_url",
    "byo.egress_check_ips",
    "byo.egress_format_denied",
    "byo.validate_base_url_syntax",
    "byo.validate_provider_create",
    "byo.validate_provider_update",
    "byo.redact_provider",
    "byo.parse_model_string",
    "byo.plan_resolve",
    // model_profiles
    "model_profiles.infer_family",
    "model_profiles.build_profile",
    "model_profiles.extract_provider_entries",
    "model_profiles.project_routing_document",
    "model_profiles.price_snapshot",
    "model_profiles.build_catalog_profiles",
    "model_profiles.select_for_tier",
];

pub fn dispatch(state: &mut State, op: &str, payload: &Value) -> Option<TailResult<Value>> {
    match op {
        // context_limits
        "context_limits.key" => Some(cl_op_key(payload)),
        "context_limits.sanitize_state" => Some(cl_op_sanitize_state(payload)),
        "context_limits.prune_state" => Some(cl_op_prune_state(payload)),
        "context_limits.fold_namespaces" => Some(cl_op_fold_namespaces(payload)),
        "context_limits.lookup_eval" => Some(cl_op_lookup_eval(payload)),
        "context_limits.plan_shrink" => Some(cl_op_plan_shrink(payload)),
        "context_limits.plan_expand" => Some(cl_op_plan_expand(payload)),
        "context_limits.register_strike" => Some(cl_op_register_strike(payload)),
        "context_limits.clear_pending_strikes" => Some(cl_op_clear_pending_strikes(payload)),
        // rate_limit
        "rate_limit.event_capacity" => Some(rl_op_event_capacity(payload)),
        "rate_limit.bounded_identity" => Some(rl_op_bounded_identity(payload)),
        "rate_limit.bucket_step" => Some(rl_op_bucket_step(payload)),
        "rate_limit.retry_after" => Some(rl_op_retry_after(payload)),
        "rate_limit.tpd_check" => Some(rl_op_tpd_check(payload)),
        "rate_limit.tpd_record" => Some(rl_op_tpd_record(payload)),
        "rate_limit.shared_tpd_decision" => Some(rl_op_shared_tpd_decision(payload)),
        "rate_limit.headers_for_decision" => Some(rl_op_headers_for_decision(payload)),
        "rate_limit.redis_bucket_transition" => Some(rl_op_redis_bucket_transition(payload)),
        "rate_limit.retry_backoff" => Some(rl_op_retry_backoff(payload)),
        "rate_limit.select_backend" => Some(rl_op_select_backend(payload)),
        "rate_limit.memory_store_create" => Some(rl_op_memory_store_create(state, payload)),
        "rate_limit.memory_store_record_and_check" => {
            Some(rl_op_memory_store_record_and_check(state, payload))
        }
        "rate_limit.memory_store_stats" => Some(rl_op_memory_store_stats(state, payload)),
        "rate_limit.memory_store_drop" => Some(rl_op_memory_store_drop(state, payload)),
        // api_keys
        "api_keys.select_credential" => Some(ak_op_select_credential(payload)),
        "api_keys.validate_context" => Some(ak_op_validate_context(payload)),
        "api_keys.has_scope" => Some(ak_op_has_scope(payload)),
        "api_keys.normalise_scopes" => Some(ak_op_normalise_scopes(payload)),
        "api_keys.hash_token" => Some(ak_op_hash_token(payload)),
        "api_keys.validate_install_secret" => Some(ak_op_validate_install_secret(payload)),
        "api_keys.prepare_mint" => Some(ak_op_prepare_mint(payload)),
        "api_keys.prepare_update" => Some(ak_op_prepare_update(payload)),
        "api_keys.prepare_token_lookup" => Some(ak_op_prepare_token_lookup(payload)),
        "api_keys.touch_interval" => Some(ak_op_touch_interval(payload)),
        "api_keys.touch_reserve" => Some(ak_op_touch_reserve(state, payload)),
        "api_keys.touch_defer" => Some(ak_op_touch_defer(state, payload)),
        "api_keys.touch_reset" => Some(ak_op_touch_reset(state)),
        // byo
        "byo.egress_parse_url" => Some(byo_op_egress_parse_url(payload)),
        "byo.egress_check_ips" => Some(byo_op_egress_check_ips(payload)),
        "byo.egress_format_denied" => Some(byo_op_egress_format_denied(payload)),
        "byo.validate_base_url_syntax" => Some(byo_op_validate_base_url_syntax(payload)),
        "byo.validate_provider_create" => Some(byo_op_validate_provider_create(payload)),
        "byo.validate_provider_update" => Some(byo_op_validate_provider_update(payload)),
        "byo.redact_provider" => Some(byo_op_redact_provider(payload)),
        "byo.parse_model_string" => Some(byo_op_parse_model_string(payload)),
        "byo.plan_resolve" => Some(byo_op_plan_resolve(payload)),
        // model_profiles
        "model_profiles.infer_family" => Some(mp_op_infer_family(payload)),
        "model_profiles.build_profile" => Some(mp_op_build_profile(payload)),
        "model_profiles.extract_provider_entries" => Some(mp_op_extract_provider_entries(payload)),
        "model_profiles.project_routing_document" => Some(mp_op_project_routing_document(payload)),
        "model_profiles.price_snapshot" => Some(mp_op_price_snapshot(payload)),
        "model_profiles.build_catalog_profiles" => Some(mp_op_build_catalog_profiles(payload)),
        "model_profiles.select_for_tier" => Some(mp_op_select_for_tier(payload)),
        _ => None,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  Shared helpers
// ═══════════════════════════════════════════════════════════════════════════

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

/// Exact Python `int(value)` coercion on JSON values (handles bools, ints, finite floats, int strings).
fn py_int_coerce(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).ok()
            } else {
                let f = n.as_f64()?;
                if !f.is_finite() {
                    return None;
                }
                let t = f.trunc();
                if t < i64::MIN as f64 || t > i64::MAX as f64 {
                    return None;
                }
                Some(t as i64)
            }
        }
        Value::String(s) => py_strip(s).parse::<i64>().ok(),
        _ => None,
    }
}

/// Exact Python `float(value)` coercion on JSON values (finite only).
fn py_float_coerce(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => py_strip(s).parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

/// Exact Python `str(value or '')` coercion.
fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    }
}

fn bad_request(message: impl Into<String>, field: &str) -> TailError {
    let mut err = TailError::new("BadRequest", message);
    if !field.is_empty() {
        err = err.with_field("field", Value::String(field.to_owned()));
    }
    err
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 1: context_limits
// ═══════════════════════════════════════════════════════════════════════════

const CL_MIN_LEARNABLE: i64 = 4_000;
const CL_MAX_LEARNABLE: i64 = 50_000_000;
const CL_MAX_COMPONENT_CHARS: usize = 256;
const CL_MAX_KEY_CHARS: usize = CL_MAX_COMPONENT_CHARS * 2 + 2;
const CL_MAX_ENTRIES: usize = 2048;
const CL_MAX_META_SOURCE_CHARS: usize = 32;
const CL_MAX_PENDING_STRIKES: i64 = 1_000;
const CL_EXPAND_HEADROOM: f64 = 0.05;
const CL_MIN_SHRINK_FACTOR: f64 = 0.10;
const CL_BIG_DROP_FACTOR: f64 = 0.5;
const CL_REQUIRED_STRIKES: i64 = 2;
const CL_STRIKE_WINDOW_SEC: f64 = 3600.0;

fn cl_key(provider_id: Option<&str>, model: Option<&str>) -> String {
    let pid = py_strip(provider_id.unwrap_or(""));
    let m = py_strip(model.unwrap_or(""));
    if m.is_empty()
        || m.chars().count() > CL_MAX_COMPONENT_CHARS
        || pid.chars().count() > CL_MAX_COMPONENT_CHARS
    {
        return String::new();
    }
    if pid.is_empty() {
        m.to_owned()
    } else {
        format!("{pid}::{m}")
    }
}

fn cl_valid_stored_key(key: &str) -> bool {
    if key.is_empty() || key != py_strip(key) || key.chars().count() > CL_MAX_KEY_CHARS {
        return false;
    }
    match key.split_once("::") {
        None => key.chars().count() <= CL_MAX_COMPONENT_CHARS,
        Some((provider_id, model)) => {
            !provider_id.is_empty()
                && !model.is_empty()
                && provider_id.chars().count() <= CL_MAX_COMPONENT_CHARS
                && model.chars().count() <= CL_MAX_COMPONENT_CHARS
        }
    }
}

fn cl_safe_timestamp(value: Option<&Value>) -> f64 {
    let Some(v) = value else {
        return 0.0;
    };
    if !py_truthy(v) {
        return 0.0;
    }
    match py_float_coerce(v) {
        Some(ts) if ts.is_finite() && ts >= 0.0 => ts,
        _ => 0.0,
    }
}

fn cl_pending_timestamp(meta: Option<&Map<String, Value>>) -> f64 {
    let Some(m) = meta else {
        return 0.0;
    };
    if m.contains_key("pending_ts") {
        return cl_safe_timestamp(m.get("pending_ts"));
    }
    if m.get("source").and_then(Value::as_str) == Some("pending") {
        return cl_safe_timestamp(m.get("ts"));
    }
    0.0
}

fn cl_has_pending_evidence(meta: Option<&Map<String, Value>>) -> bool {
    let Some(m) = meta else {
        return false;
    };
    let Some(candidate) = m.get("pending").and_then(py_int_coerce) else {
        return false;
    };
    let strikes_val = match m.get("strikes") {
        Some(v) if py_truthy(v) => v,
        _ => &Value::Number(0.into()),
    };
    let Some(strikes) = py_int_coerce(strikes_val) else {
        return false;
    };
    (CL_MIN_LEARNABLE..=CL_MAX_LEARNABLE).contains(&candidate)
        && (1..=CL_MAX_PENDING_STRIKES).contains(&strikes)
}

fn cl_normalize_meta_row(value: &Value, has_limit: bool) -> Option<Map<String, Value>> {
    let map = value.as_object()?;
    let mut source = py_str_or_empty(map.get("source"));
    if source.chars().count() > CL_MAX_META_SOURCE_CHARS {
        source.clear();
    }
    let pending = cl_has_pending_evidence(Some(map));
    if !has_limit && (source != "pending" || !pending) {
        return None;
    }
    if source == "pending" && !pending {
        return None;
    }
    let strikes = if pending {
        let sv = match map.get("strikes") {
            Some(v) if py_truthy(v) => v,
            _ => &Value::Number(0.into()),
        };
        py_int_coerce(sv).unwrap_or(0)
    } else {
        0
    };
    let mut normalized = Map::new();
    normalized.insert("ts".into(), json!(cl_safe_timestamp(map.get("ts"))));
    normalized.insert("source".into(), Value::String(source.clone()));
    normalized.insert("strikes".into(), json!(strikes));
    if pending {
        if let Some(cand) = map.get("pending").and_then(py_int_coerce) {
            normalized.insert("pending".into(), json!(cand));
        }
        if source != "pending" {
            normalized.insert("pending_ts".into(), json!(cl_pending_timestamp(Some(map))));
        }
    }
    Some(normalized)
}

fn cl_fold_absorbed_namespaces(
    limits: LimitsMap,
    meta: MetaMap,
    mapping: &Map<String, Value>,
) -> (LimitsMap, MetaMap, bool) {
    if mapping.is_empty() {
        return (limits, meta, false);
    }
    let mut new_limits = limits;
    let mut new_meta = meta;
    let mut changed = false;

    let limit_keys: Vec<String> = new_limits.keys().cloned().collect();
    for k in limit_keys {
        let Some((ns, model)) = k.split_once("::") else {
            continue;
        };
        let dst_ns = match mapping.get(ns) {
            Some(v) if py_truthy(v) => py_str(v),
            _ => continue,
        };
        if dst_ns.is_empty() || dst_ns == ns {
            continue;
        }
        let dst_k = format!("{dst_ns}::{model}");
        let Some(src_v) = new_limits.shift_remove(&k) else {
            continue;
        };
        let src_m = new_meta.shift_remove(&k);
        if !new_limits.contains_key(&dst_k) {
            new_limits.insert(dst_k.clone(), src_v);
            if let Some(m) = src_m {
                new_meta.insert(dst_k, m);
            }
        } else {
            let src_ts = cl_safe_timestamp(src_m.as_ref().and_then(|m| m.get("ts")));
            let dst_ts = cl_safe_timestamp(new_meta.get(&dst_k).and_then(|m| m.get("ts")));
            if src_ts > dst_ts {
                new_limits.insert(dst_k.clone(), src_v);
                if let Some(m) = src_m {
                    new_meta.insert(dst_k, m);
                }
            }
        }
        changed = true;
    }

    let meta_keys: Vec<String> = new_meta.keys().cloned().collect();
    for k in meta_keys {
        if new_limits.contains_key(&k) {
            continue;
        }
        let Some((ns, model)) = k.split_once("::") else {
            continue;
        };
        if !cl_has_pending_evidence(new_meta.get(&k)) {
            continue;
        }
        let dst_ns = match mapping.get(ns) {
            Some(v) if py_truthy(v) => py_str(v),
            _ => continue,
        };
        if dst_ns.is_empty() || dst_ns == ns {
            continue;
        }
        let dst_k = format!("{dst_ns}::{model}");
        let Some(src_m) = new_meta.shift_remove(&k) else {
            continue;
        };
        let src_ts = cl_pending_timestamp(Some(&src_m));
        let dst_m_opt = new_meta.get(&dst_k).cloned();
        let dst_ts = cl_pending_timestamp(dst_m_opt.as_ref());
        if dst_m_opt.is_none() || src_ts > dst_ts {
            if new_limits.contains_key(&dst_k) {
                if let Some(mut merged) = dst_m_opt {
                    if let Some(s) = src_m.get("strikes") {
                        merged.insert("strikes".into(), s.clone());
                    }
                    if let Some(p) = src_m.get("pending") {
                        merged.insert("pending".into(), p.clone());
                    }
                    merged.insert("pending_ts".into(), json!(src_ts));
                    new_meta.insert(dst_k, merged);
                } else {
                    new_meta.insert(dst_k, src_m);
                }
            } else {
                new_meta.insert(dst_k, src_m);
            }
        }
        changed = true;
    }

    (new_limits, new_meta, changed)
}

fn cl_prune_learned_state(
    limits: LimitsMap,
    meta: MetaMap,
    max_entries: usize,
) -> (LimitsMap, MetaMap, bool) {
    let mut keys: HashSet<String> = limits.keys().cloned().collect();
    for (k, v) in &meta {
        if cl_has_pending_evidence(Some(v)) {
            keys.insert(k.clone());
        }
    }
    if keys.len() <= max_entries {
        return (limits, meta, false);
    }
    let mut ranked: Vec<(f64, String)> = keys
        .into_iter()
        .map(|k| {
            let m = meta.get(&k);
            let ts = cl_safe_timestamp(m.and_then(|row| row.get("ts")));
            let pts = cl_pending_timestamp(m);
            (ts.max(pts), k)
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let keep: HashSet<String> = ranked
        .into_iter()
        .take(max_entries)
        .map(|(_, k)| k)
        .collect();
    let kept_limits: IndexMap<String, i64> = limits
        .into_iter()
        .filter(|(k, _)| keep.contains(k))
        .collect();
    let kept_meta: IndexMap<String, Map<String, Value>> =
        meta.into_iter().filter(|(k, _)| keep.contains(k)).collect();
    (kept_limits, kept_meta, true)
}

fn cl_limits_to_value(limits: &IndexMap<String, i64>) -> Value {
    let mut out = Map::with_capacity(limits.len());
    for (k, v) in limits {
        out.insert(k.clone(), json!(*v));
    }
    Value::Object(out)
}

fn cl_meta_to_value(meta: &IndexMap<String, Map<String, Value>>) -> Value {
    let mut out = Map::with_capacity(meta.len());
    for (k, v) in meta {
        out.insert(k.clone(), Value::Object(v.clone()));
    }
    Value::Object(out)
}

fn cl_op_key(payload: &Value) -> TailResult<Value> {
    let provider_id = opt_str(payload, "provider_id");
    let model = opt_str(payload, "model");
    Ok(Value::String(cl_key(provider_id, model)))
}

fn cl_op_sanitize_state(payload: &Value) -> TailResult<Value> {
    let limits_raw = payload.get("limits").unwrap_or(&Value::Null);
    let meta_raw = payload.get("meta").unwrap_or(&Value::Null);
    let empty_map = Map::new();
    let mapping = opt_obj(payload, "mapping").unwrap_or(&empty_map);
    let max_entries = opt_i64(payload, "max_entries")
        .filter(|&v| v >= 0)
        .map(|v| v as usize)
        .unwrap_or(CL_MAX_ENTRIES);

    let mut limits: IndexMap<String, i64> = IndexMap::new();
    if let Some(lim_obj) = limits_raw.as_object() {
        for (key, value) in lim_obj {
            if !cl_valid_stored_key(key) {
                continue;
            }
            if let Some(limit) = py_int_coerce(value) {
                if (CL_MIN_LEARNABLE..=CL_MAX_LEARNABLE).contains(&limit) {
                    limits.insert(key.clone(), limit);
                }
            }
        }
    }

    let mut meta: IndexMap<String, Map<String, Value>> = IndexMap::new();
    if let Some(meta_obj) = meta_raw.as_object() {
        for (key, value) in meta_obj {
            if !cl_valid_stored_key(key) {
                continue;
            }
            if let Some(norm) = cl_normalize_meta_row(value, limits.contains_key(key)) {
                meta.insert(key.clone(), norm);
            }
        }
    }

    let (limits, meta, _) = cl_fold_absorbed_namespaces(limits, meta, mapping);
    let (limits, meta, _) = cl_prune_learned_state(limits, meta, max_entries);

    let limits_val = cl_limits_to_value(&limits);
    let meta_val = cl_meta_to_value(&meta);
    let changed = !limits_raw.is_object()
        || !meta_raw.is_object()
        || !py_eq(&limits_val, limits_raw)
        || !py_eq(&meta_val, meta_raw);

    Ok(json!({
        "limits": limits_val,
        "meta": meta_val,
        "changed": changed,
    }))
}

fn cl_parse_limits_map(payload: &Value, field: &str) -> IndexMap<String, i64> {
    let mut out = IndexMap::new();
    if let Some(obj) = opt_obj(payload, field) {
        for (k, v) in obj {
            if let Some(i) = py_int_coerce(v) {
                out.insert(k.clone(), i);
            }
        }
    }
    out
}

fn cl_parse_meta_map(payload: &Value, field: &str) -> IndexMap<String, Map<String, Value>> {
    let mut out = IndexMap::new();
    if let Some(obj) = opt_obj(payload, field) {
        for (k, v) in obj {
            if let Some(m) = v.as_object() {
                out.insert(k.clone(), m.clone());
            }
        }
    }
    out
}

fn cl_op_prune_state(payload: &Value) -> TailResult<Value> {
    let limits = cl_parse_limits_map(payload, "limits");
    let meta = cl_parse_meta_map(payload, "meta");
    let max_entries = opt_i64(payload, "max_entries")
        .filter(|&v| v >= 0)
        .map(|v| v as usize)
        .unwrap_or(CL_MAX_ENTRIES);
    let (kept_limits, kept_meta, changed) = cl_prune_learned_state(limits, meta, max_entries);
    Ok(json!({
        "limits": cl_limits_to_value(&kept_limits),
        "meta": cl_meta_to_value(&kept_meta),
        "changed": changed,
    }))
}

fn cl_op_fold_namespaces(payload: &Value) -> TailResult<Value> {
    let limits = cl_parse_limits_map(payload, "limits");
    let meta = cl_parse_meta_map(payload, "meta");
    let empty_map = Map::new();
    let mapping = opt_obj(payload, "mapping").unwrap_or(&empty_map);
    let (new_limits, new_meta, changed) = cl_fold_absorbed_namespaces(limits, meta, mapping);
    Ok(json!({
        "limits": cl_limits_to_value(&new_limits),
        "meta": cl_meta_to_value(&new_meta),
        "changed": changed,
    }))
}

fn cl_op_lookup_eval(payload: &Value) -> TailResult<Value> {
    let model = get_str(payload, "model");
    let static_limit = opt_i64(payload, "static_limit");
    if model.is_empty() {
        return Ok(json!({
            "found": false,
            "expired": false,
            "key": "",
            "value": Value::Null,
            "resolved": static_limit,
        }));
    }
    let provider_id = opt_str(payload, "provider_id");
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    let shrink_ttl_sec = opt_f64(payload, "shrink_ttl_sec").unwrap_or(7.0 * 86400.0);
    let learned = opt_obj(payload, "learned");
    let meta_map = opt_obj(payload, "meta");

    let mut k = cl_key(provider_id, Some(model));
    let mut v = learned.and_then(|m| m.get(&k)).and_then(py_int_coerce);
    if v.is_none() && provider_id.is_some_and(|p| !p.is_empty()) {
        k = cl_key(Some(""), Some(model));
        v = learned.and_then(|m| m.get(&k)).and_then(py_int_coerce);
    }
    let Some(val) = v else {
        return Ok(json!({
            "found": false,
            "expired": false,
            "key": "",
            "value": Value::Null,
            "resolved": static_limit,
        }));
    };
    let meta = meta_map.and_then(|m| m.get(&k)).and_then(Value::as_object);
    if let Some(m) = meta {
        if m.get("source").and_then(Value::as_str) == Some("shrink") {
            let ts = m
                .get("ts")
                .filter(|x| py_truthy(x))
                .and_then(as_f64_loose)
                .unwrap_or(0.0);
            let age = now - ts;
            if ts != 0.0 && age > shrink_ttl_sec {
                return Ok(json!({
                    "found": false,
                    "expired": true,
                    "key": k,
                    "expired_value": val,
                    "age_sec": age,
                    "age_days": py_round(age / 86400.0, 2),
                    "value": Value::Null,
                    "resolved": static_limit,
                }));
            }
        }
    }
    let is_expand = meta.and_then(|m| m.get("source")).and_then(Value::as_str) == Some("expand");
    let resolved = if is_expand {
        Some(static_limit.map_or(val, |s| s.max(val)))
    } else {
        Some(val)
    };
    Ok(json!({
        "found": true,
        "expired": false,
        "key": k,
        "value": val,
        "resolved": resolved,
        "source": meta.and_then(|m| m.get("source")).and_then(Value::as_str).unwrap_or(""),
    }))
}

fn cl_register_strike_inner(
    meta: Option<&Map<String, Value>>,
    has_learned: bool,
    candidate: i64,
    now: f64,
) -> (i64, Map<String, Value>) {
    if cl_has_pending_evidence(meta) && (now - cl_pending_timestamp(meta)) <= CL_STRIKE_WINDOW_SEC {
        let mut next = meta.cloned().unwrap_or_default();
        let prev_strikes = next.get("strikes").and_then(py_int_coerce).unwrap_or(0);
        let strikes = prev_strikes + 1;
        next.insert("strikes".into(), json!(strikes));
        next.insert("pending".into(), json!(candidate));
        if next.get("source").and_then(Value::as_str) == Some("pending") {
            next.insert("ts".into(), json!(now));
        } else {
            next.insert("pending_ts".into(), json!(now));
        }
        return (strikes, next);
    }
    if has_learned {
        if let Some(m) = meta {
            let mut next = m.clone();
            next.insert("strikes".into(), json!(1));
            next.insert("pending".into(), json!(candidate));
            next.insert("pending_ts".into(), json!(now));
            return (1, next);
        }
    }
    let mut fresh = Map::new();
    fresh.insert("ts".into(), json!(now));
    fresh.insert("source".into(), Value::String("pending".into()));
    fresh.insert("strikes".into(), json!(1));
    fresh.insert("pending".into(), json!(candidate));
    (1, fresh)
}

fn cl_clear_pending_inner(meta: Option<&Map<String, Value>>) -> (bool, Option<Map<String, Value>>) {
    if !cl_has_pending_evidence(meta) {
        return (false, None);
    }
    let m = meta.expect("checked by cl_has_pending_evidence");
    if m.get("source").and_then(Value::as_str) == Some("pending") {
        return (true, None);
    }
    let mut next = m.clone();
    next.insert("strikes".into(), json!(0));
    next.remove("pending");
    next.remove("pending_ts");
    (true, Some(next))
}

fn cl_op_register_strike(payload: &Value) -> TailResult<Value> {
    let meta = opt_obj(payload, "meta");
    let has_learned = get_bool(payload, "has_learned", false);
    let candidate = opt_i64(payload, "candidate")
        .ok_or_else(|| TailError::value("missing integer field 'candidate'"))?;
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    let (strikes, next_meta) = cl_register_strike_inner(meta, has_learned, candidate, now);
    Ok(json!({
        "strikes": strikes,
        "meta": Value::Object(next_meta),
    }))
}

fn cl_op_clear_pending_strikes(payload: &Value) -> TailResult<Value> {
    let meta = opt_obj(payload, "meta");
    let (changed, next_meta) = cl_clear_pending_inner(meta);
    Ok(json!({
        "changed": changed,
        "delete": changed && next_meta.is_none(),
        "meta": next_meta.map(Value::Object).unwrap_or(Value::Null),
    }))
}

fn cl_op_plan_shrink(payload: &Value) -> TailResult<Value> {
    let provider_id = opt_str(payload, "provider_id");
    let model = get_str(payload, "model");
    let reported_tokens = opt_i64(payload, "reported_tokens");
    let preset_limit = opt_i64(payload, "preset_limit");
    let stated_max = opt_i64(payload, "stated_max");
    let now = opt_f64(payload, "now").unwrap_or(0.0);

    let authoritative = stated_max.is_some_and(|s| s >= CL_MIN_LEARNABLE);
    let mut candidate = if authoritative {
        stated_max.unwrap_or(0)
    } else {
        match reported_tokens {
            Some(rt) if rt >= CL_MIN_LEARNABLE => ((rt as f64) * 0.95) as i64,
            _ => return Ok(json!({"action": "noop"})),
        }
    };

    if model.is_empty() {
        return Ok(json!({"action": "noop"}));
    }

    let mut clamped_from: Option<(i64, i64)> = None;
    if let Some(pl) = preset_limit.filter(|&p| p > 0) {
        let floor = CL_MIN_LEARNABLE.max(((pl as f64) * CL_MIN_SHRINK_FACTOR) as i64);
        if candidate < floor {
            clamped_from = Some((candidate, floor));
            candidate = floor;
        }
    }
    candidate = candidate.clamp(CL_MIN_LEARNABLE, CL_MAX_LEARNABLE);

    let k = cl_key(provider_id, Some(model));
    if k.is_empty() {
        return Ok(json!({"action": "noop"}));
    }

    let learned = opt_obj(payload, "learned");
    let meta_map = opt_obj(payload, "meta");
    let old = learned.and_then(|m| m.get(&k)).and_then(py_int_coerce);
    let old_meta = meta_map.and_then(|m| m.get(&k)).and_then(Value::as_object);
    let prior_known = old.or(preset_limit);

    if let Some(prior) = prior_known.filter(|&p| p != 0) {
        if candidate >= prior {
            let (changed, next_meta) = cl_clear_pending_inner(old_meta);
            if changed {
                return Ok(json!({
                    "action": "clear_pending",
                    "key": k,
                    "delete_meta": next_meta.is_none(),
                    "new_meta": next_meta.map(Value::Object).unwrap_or(Value::Null),
                    "candidate": candidate,
                    "prior_known": prior,
                    "clamped_from": clamped_from.map(|(c, f)| json!([c, f])),
                }));
            }
            return Ok(json!({
                "action": "noop",
                "candidate": candidate,
                "prior_known": prior,
                "clamped_from": clamped_from.map(|(c, f)| json!([c, f])),
            }));
        }
        if !authoritative && (candidate as f64) < (prior as f64) * CL_BIG_DROP_FACTOR {
            let (strikes, next_meta) =
                cl_register_strike_inner(old_meta, old.is_some(), candidate, now);
            if strikes < CL_REQUIRED_STRIKES {
                return Ok(json!({
                    "action": "hold_strike",
                    "key": k,
                    "strikes": strikes,
                    "candidate": candidate,
                    "prior_known": prior,
                    "new_meta": Value::Object(next_meta),
                    "clamped_from": clamped_from.map(|(c, f)| json!([c, f])),
                }));
            }
        }
    }

    let old_limit_out = match old {
        Some(v) if v != 0 => v,
        _ => preset_limit.unwrap_or(0),
    };
    let pid_out = provider_id.unwrap_or("");
    Ok(json!({
        "action": "persist",
        "key": k,
        "new_limit": candidate,
        "old_limit": old,
        "authoritative": authoritative,
        "clamped_from": clamped_from.map(|(c, f)| json!([c, f])),
        "new_meta": {
            "ts": now,
            "source": "shrink",
            "strikes": 0,
        },
        "result": {
            "model": model,
            "provider_id": pid_out,
            "old_limit": old_limit_out,
            "new_limit": candidate,
            "direction": "shrink",
        },
    }))
}

fn cl_op_plan_expand(payload: &Value) -> TailResult<Value> {
    let provider_id = opt_str(payload, "provider_id");
    let model = get_str(payload, "model");
    let observed_tokens = opt_i64(payload, "observed_tokens").unwrap_or(0);
    let preset_limit = opt_i64(payload, "preset_limit").unwrap_or(0);
    let now = opt_f64(payload, "now").unwrap_or(0.0);

    if model.is_empty() || observed_tokens < CL_MIN_LEARNABLE {
        return Ok(json!({"action": "noop"}));
    }
    if preset_limit == 0 || observed_tokens <= preset_limit {
        return Ok(json!({"action": "noop"}));
    }

    let candidate = (((observed_tokens as f64) * (1.0 + CL_EXPAND_HEADROOM)) as i64)
        .clamp(CL_MIN_LEARNABLE, CL_MAX_LEARNABLE);
    let k = cl_key(provider_id, Some(model));
    if k.is_empty() {
        return Ok(json!({"action": "noop"}));
    }
    let old = opt_obj(payload, "learned")
        .and_then(|m| m.get(&k))
        .and_then(py_int_coerce);
    if old.is_some_and(|o| candidate <= o) {
        return Ok(json!({"action": "noop"}));
    }

    let old_limit_out = match old {
        Some(v) if v != 0 => v,
        _ => preset_limit,
    };
    let pid_out = provider_id.unwrap_or("");
    Ok(json!({
        "action": "persist",
        "key": k,
        "new_limit": candidate,
        "old_limit": old,
        "new_meta": {
            "ts": now,
            "source": "expand",
            "strikes": 0,
        },
        "result": {
            "model": model,
            "provider_id": pid_out,
            "old_limit": old_limit_out,
            "new_limit": candidate,
            "direction": "expand",
        },
    }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 2: rate_limit
// ═══════════════════════════════════════════════════════════════════════════

const RL_BUCKET_HARD_CAPACITY: usize = 16_384;
const RL_EVENT_HARD_CAPACITY: usize = 1_048_576;
const RL_EVENTS_PER_BUCKET: usize = 128;
const RL_MAX_ENDPOINT_KEY_CHARS: usize = 256;
const RL_MAX_CLIENT_KEY_CHARS: usize = 512;
const RL_CLEANUP_INTERVAL: f64 = 300.0;

fn rl_bounded_identity_part(text: &str, maximum_chars: usize) -> String {
    let char_len = text.chars().count();
    if char_len <= maximum_chars {
        format!("r{char_len}:{text}")
    } else {
        format!("h:{}", sha256_hex(text))
    }
}

fn rl_retry_after_calc(tokens: f64, n: f64, refill_rate: f64) -> (f64, bool) {
    if tokens >= n {
        (0.0, false)
    } else if refill_rate <= 0.0 {
        (0.0, true)
    } else {
        ((n - tokens) / refill_rate, false)
    }
}

fn rl_op_event_capacity(payload: &Value) -> TailResult<Value> {
    let bucket_capacity = opt_i64(payload, "bucket_capacity")
        .ok_or_else(|| TailError::value("missing integer field 'bucket_capacity'"))?;
    let resolved = bucket_capacity.max(1) as usize;
    let out = RL_EVENT_HARD_CAPACITY.min(resolved.saturating_mul(RL_EVENTS_PER_BUCKET));
    Ok(json!(out))
}

fn rl_op_bounded_identity(payload: &Value) -> TailResult<Value> {
    let value = match payload.get("value") {
        Some(v) => py_str(v),
        None => String::new(),
    };
    let maximum_chars = opt_i64(payload, "maximum_chars")
        .filter(|&v| v >= 0)
        .map(|v| v as usize)
        .unwrap_or(RL_MAX_CLIENT_KEY_CHARS);
    Ok(Value::String(rl_bounded_identity_part(
        &value,
        maximum_chars,
    )))
}

fn rl_op_retry_after(payload: &Value) -> TailResult<Value> {
    let tokens = opt_f64(payload, "tokens").unwrap_or(0.0);
    let n = opt_f64(payload, "n").unwrap_or(0.0);
    let refill_rate = opt_f64(payload, "refill_rate").unwrap_or(0.0);
    let (seconds, infinite) = rl_retry_after_calc(tokens, n, refill_rate);
    Ok(json!({
        "seconds": seconds,
        "infinite": infinite,
    }))
}

fn rl_op_bucket_step(payload: &Value) -> TailResult<Value> {
    let action = req_str(payload, "action")?;
    let capacity = opt_f64(payload, "capacity").unwrap_or(0.0);
    let mut tokens = opt_f64(payload, "tokens").unwrap_or(0.0);
    let refill_rate = opt_f64(payload, "refill_rate").unwrap_or(0.0);
    let last_refill = opt_f64(payload, "last_refill").unwrap_or(0.0);
    let now = opt_f64(payload, "now").unwrap_or(last_refill);
    let n = opt_f64(payload, "n").unwrap_or(0.0);

    let elapsed = (now - last_refill).max(0.0);
    tokens = (tokens + elapsed * refill_rate).min(capacity);

    match action {
        "refill" => Ok(json!({
            "tokens": tokens,
            "last_refill": now,
        })),
        "try_consume" => {
            let allowed = tokens >= n;
            if allowed {
                tokens -= n;
            }
            Ok(json!({
                "allowed": allowed,
                "tokens": tokens,
                "last_refill": now,
            }))
        }
        "consume_force" => {
            tokens -= n;
            Ok(json!({
                "tokens": tokens,
                "last_refill": now,
            }))
        }
        "retry_after" => {
            let (seconds, infinite) = rl_retry_after_calc(tokens, n, refill_rate);
            Ok(json!({
                "seconds": seconds,
                "infinite": infinite,
                "tokens": tokens,
                "last_refill": now,
            }))
        }
        _ => Err(TailError::value(format!("unknown bucket action: {action}"))),
    }
}

fn rl_op_tpd_check(payload: &Value) -> TailResult<Value> {
    let tpd = opt_i64(payload, "tpd_limit").unwrap_or(0).max(0);
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    let existing = opt_obj(payload, "bucket");

    let (capacity, mut tokens, refill_rate, mut last_refill) = match existing {
        None => {
            let cap = if tpd > 0 { tpd as f64 } else { 0.0 };
            let rate = if tpd > 0 { tpd as f64 / 86400.0 } else { 0.0 };
            (cap, cap, rate, now)
        }
        Some(b) => {
            let mut cap = b.get("capacity").and_then(as_f64_loose).unwrap_or(0.0);
            let mut tok = b.get("tokens").and_then(as_f64_loose).unwrap_or(0.0);
            let mut rate = b.get("refill_rate").and_then(as_f64_loose).unwrap_or(0.0);
            let last = b.get("last_refill").and_then(as_f64_loose).unwrap_or(now);
            if cap != tpd as f64 {
                cap = if tpd > 0 { tpd as f64 } else { 0.0 };
                rate = if tpd > 0 { tpd as f64 / 86400.0 } else { 0.0 };
                tok = tok.min(cap);
            }
            (cap, tok, rate, last)
        }
    };

    let elapsed = (now - last_refill).max(0.0);
    tokens = (tokens + elapsed * refill_rate).min(capacity);
    last_refill = now;

    let bucket_json = json!({
        "capacity": capacity,
        "tokens": tokens,
        "refill_rate": refill_rate,
        "last_refill": last_refill,
    });

    if tokens <= 0.0 {
        let (retry_after_s, retry_after_inf) = rl_retry_after_calc(tokens, 1.0, refill_rate);
        Ok(json!({
            "bucket": bucket_json,
            "decision": {
                "allowed": false,
                "reason": "tpd",
                "retry_after_s": retry_after_s,
                "retry_after_inf": retry_after_inf,
                "tpd_limit": tpd,
                "tpd_remaining": 0,
            }
        }))
    } else {
        Ok(json!({
            "bucket": bucket_json,
            "decision": {
                "allowed": true,
                "reason": "",
                "retry_after_s": 0.0,
                "retry_after_inf": false,
                "tpd_limit": tpd,
                "tpd_remaining": tokens.max(0.0) as i64,
            }
        }))
    }
}

fn rl_op_tpd_record(payload: &Value) -> TailResult<Value> {
    let n_tokens = opt_i64(payload, "n_tokens").unwrap_or(0);
    let tpd_limit = opt_i64(payload, "tpd_limit").unwrap_or(0);
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    let existing = opt_obj(payload, "bucket");

    if n_tokens <= 0 {
        return Ok(json!({"noop": true}));
    }

    let (capacity, mut tokens, refill_rate, last_refill) = match existing {
        None => {
            if tpd_limit <= 0 {
                return Ok(json!({"noop": true}));
            }
            let cap = tpd_limit as f64;
            let rate = cap / 86400.0;
            (cap, cap, rate, now)
        }
        Some(b) => (
            b.get("capacity").and_then(as_f64_loose).unwrap_or(0.0),
            b.get("tokens").and_then(as_f64_loose).unwrap_or(0.0),
            b.get("refill_rate").and_then(as_f64_loose).unwrap_or(0.0),
            b.get("last_refill").and_then(as_f64_loose).unwrap_or(now),
        ),
    };

    let elapsed = (now - last_refill).max(0.0);
    tokens = (tokens + elapsed * refill_rate).min(capacity) - (n_tokens as f64);

    Ok(json!({
        "noop": false,
        "bucket": {
            "capacity": capacity,
            "tokens": tokens,
            "refill_rate": refill_rate,
            "last_refill": now,
        }
    }))
}

fn rl_op_shared_tpd_decision(payload: &Value) -> TailResult<Value> {
    let tpd = opt_i64(payload, "tpd").unwrap_or(0).max(0);
    let backend_failed = get_bool(payload, "backend_failed", false);
    let fail_open = get_bool(payload, "fail_open", true);
    if backend_failed {
        if fail_open {
            return Ok(json!({
                "allowed": true,
                "reason": "",
                "retry_after_s": 0.0,
                "retry_after_inf": false,
                "tpd_limit": tpd,
                "tpd_remaining": tpd,
                "log_mode": "fail_open",
            }));
        }
        return Ok(json!({
            "allowed": false,
            "reason": "store",
            "retry_after_s": 5.0,
            "retry_after_inf": false,
            "tpd_limit": tpd,
            "tpd_remaining": 0,
            "log_mode": "fail_closed",
        }));
    }
    let tokens = opt_f64(payload, "tokens").unwrap_or(0.0);
    if tokens <= 0.0 {
        let (retry_after_s, retry_after_inf) =
            rl_retry_after_calc(tokens, 1.0, tpd as f64 / 86400.0);
        Ok(json!({
            "allowed": false,
            "reason": "tpd",
            "retry_after_s": retry_after_s,
            "retry_after_inf": retry_after_inf,
            "tpd_limit": tpd,
            "tpd_remaining": 0,
            "log_mode": "",
        }))
    } else {
        Ok(json!({
            "allowed": true,
            "reason": "",
            "retry_after_s": 0.0,
            "retry_after_inf": false,
            "tpd_limit": tpd,
            "tpd_remaining": tokens.max(0.0) as i64,
            "log_mode": "",
        }))
    }
}

fn rl_op_headers_for_decision(payload: &Value) -> TailResult<Value> {
    let tpd_limit = opt_i64(payload, "tpd_limit").unwrap_or(0);
    if tpd_limit <= 0 {
        return Ok(json!({}));
    }
    let tpd_remaining = opt_i64(payload, "tpd_remaining").unwrap_or(0);
    let allowed = get_bool(payload, "allowed", true);
    let retry_after_s = opt_f64(payload, "retry_after_s").unwrap_or(0.0);
    let retry_after_inf = get_bool(payload, "retry_after_inf", false);

    let mut headers = Map::new();
    headers.insert(
        "X-RateLimit-Limit-Tokens".into(),
        Value::String(tpd_limit.to_string()),
    );
    headers.insert(
        "X-RateLimit-Remaining-Tokens".into(),
        Value::String(tpd_remaining.to_string()),
    );
    if !allowed && !retry_after_inf && retry_after_s > 0.0 {
        headers.insert(
            "Retry-After".into(),
            Value::String(((retry_after_s as i64) + 1).to_string()),
        );
    }
    Ok(Value::Object(headers))
}

fn rl_parse_redis_float(data: &Map<String, Value>, key: &str) -> Option<f64> {
    match data.get(key) {
        None => Some(0.0),
        Some(v) if !py_truthy(v) => Some(0.0),
        Some(v) => py_float_coerce(v),
    }
}

fn rl_op_redis_bucket_transition(payload: &Value) -> TailResult<Value> {
    let op_kind = req_str(payload, "op")?;
    let data = opt_obj(payload, "data");
    let capacity_opt = opt_f64(payload, "capacity");
    let refill_rate_opt = opt_f64(payload, "refill_rate");
    let n = opt_f64(payload, "n").unwrap_or(0.0);
    let now = opt_f64(payload, "now").unwrap_or(0.0);

    let (cap, rate, mut tokens, last) = match data.filter(|m| !m.is_empty()) {
        Some(m) => {
            let parsed_tok = rl_parse_redis_float(m, "tok");
            let parsed_ts = rl_parse_redis_float(m, "ts");
            let cap = match capacity_opt {
                None => rl_parse_redis_float(m, "cap").unwrap_or(0.0),
                Some(c) => c,
            };
            let rate = match refill_rate_opt {
                None => rl_parse_redis_float(m, "rate").unwrap_or(0.0),
                Some(r) => r,
            };
            match (parsed_tok, parsed_ts) {
                (Some(t), Some(l)) => (cap, rate, t, l),
                _ => (cap, rate, cap, now),
            }
        }
        None => {
            let Some(cap) = capacity_opt else {
                return Ok(json!({"skip": true}));
            };
            let rate = refill_rate_opt.unwrap_or(0.0);
            (cap, rate, cap, now)
        }
    };

    tokens = (tokens + (now - last).max(0.0) * rate).min(cap);

    let (result_val, new_tokens) = match op_kind {
        "try_consume" => {
            if tokens >= n {
                (Value::Bool(true), tokens - n)
            } else {
                (Value::Bool(false), tokens)
            }
        }
        "refund" => (Value::Null, (tokens + n).min(cap)),
        "consume_force" => (Value::Null, tokens - n),
        _ => {
            return Err(TailError::value(format!(
                "unknown redis bucket op: {op_kind}"
            )))
        }
    };

    Ok(json!({
        "skip": false,
        "result": result_val,
        "tokens": new_tokens,
        "mapping": {
            "cap": py_float_repr(cap),
            "rate": py_float_repr(rate),
            "tok": py_float_repr(new_tokens),
            "ts": py_float_repr(now),
        }
    }))
}

fn rl_op_retry_backoff(payload: &Value) -> TailResult<Value> {
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    let retry_delay = opt_f64(payload, "retry_delay").unwrap_or(0.5);
    let retry_max = opt_f64(payload, "retry_max").unwrap_or(30.0);
    let last_warn_at = opt_f64(payload, "last_warn_at").unwrap_or(0.0);
    let warn_interval = opt_f64(payload, "warn_interval").unwrap_or(30.0);

    let next_retry_at = now + retry_delay;
    let next_delay = (retry_delay * 2.0).min(retry_max);
    let should_warn = (now - last_warn_at) >= warn_interval;
    let next_warn_at = if should_warn { now } else { last_warn_at };
    Ok(json!({
        "next_retry_at": next_retry_at,
        "next_delay": next_delay,
        "should_warn": should_warn,
        "next_warn_at": next_warn_at,
        "reconnect_in": (next_retry_at - now).max(0.0),
    }))
}

fn rl_op_select_backend(payload: &Value) -> TailResult<Value> {
    let kind = req_str(payload, "kind")?;
    let deployment_mode = py_strip(get_str(payload, "deployment_mode")).to_ascii_lowercase();
    let explicit = py_strip(get_str(payload, "explicit")).to_ascii_lowercase();
    let redis_url = py_strip(get_str(payload, "redis_url")).to_owned();

    match kind {
        "event" => {
            let defaulted = explicit.is_empty();
            let raw_desired = if !defaulted {
                explicit.as_str()
            } else if deployment_mode == "distributed" {
                "db"
            } else {
                "memory"
            };
            let (desired, unknown) = match raw_desired {
                "memory" | "db" => (raw_desired, None),
                other => ("memory", Some(other.to_owned())),
            };
            Ok(json!({
                "desired": desired,
                "defaulted": defaulted,
                "unknown": unknown,
            }))
        }
        "token_bucket" => {
            let (raw_desired, fail_open, resolved_url) = if deployment_mode == "distributed" {
                ("redis".to_owned(), false, redis_url)
            } else {
                let d = if explicit.is_empty() {
                    "memory".to_owned()
                } else {
                    explicit
                };
                (d, true, String::new())
            };
            let (desired, unknown) = match raw_desired.as_str() {
                "memory" | "redis" => (raw_desired.as_str(), None),
                other => ("memory", Some(other.to_owned())),
            };
            let policy = if fail_open { "open" } else { "closed" };
            Ok(json!({
                "desired": desired,
                "fail_open": fail_open,
                "redis_url": resolved_url,
                "cache_key": format!("{desired}:{policy}"),
                "unknown": unknown,
            }))
        }
        _ => Err(TailError::value(format!("unknown store kind: {kind}"))),
    }
}

impl MemoryStore {
    fn new(bucket_capacity: usize, event_capacity: usize) -> Self {
        Self {
            bucket_capacity,
            event_capacity,
            seq: 0,
            buckets: HashMap::new(),
            order: BTreeMap::new(),
            event_count: 0,
            last_cleanup: 0.0,
            expired_bucket_evictions: 0,
            bucket_capacity_evictions: 0,
            event_capacity_evictions: 0,
            event_capacity_rejections: 0,
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    fn move_to_end(&mut self, key: &(String, String)) {
        if let Some((old_seq, _)) = self.buckets.get_mut(key) {
            let prev = *old_seq;
            self.order.remove(&prev);
            let ns = self.seq + 1;
            self.seq = ns;
            *old_seq = ns;
            self.order.insert(ns, key.clone());
        }
    }

    fn remove_bucket(&mut self, key: &(String, String), reason: &str) {
        if let Some((seq, bucket)) = self.buckets.remove(key) {
            self.order.remove(&seq);
            self.event_count = self.event_count.saturating_sub(bucket.events.len());
            match reason {
                "expired" => self.expired_bucket_evictions += 1,
                "bucket_capacity" => self.bucket_capacity_evictions += 1,
                "event_capacity" => self.event_capacity_evictions += 1,
                _ => {}
            }
        }
    }

    fn cleanup_stale(&mut self, now: f64) {
        self.last_cleanup = now;
        let keys: Vec<(String, String)> = self.order.values().cloned().collect();
        for key in keys {
            let mut empty = false;
            if let Some((_, bucket)) = self.buckets.get_mut(&key) {
                let cutoff = now - bucket.window_seconds as f64;
                let mut removed = 0usize;
                while bucket.events.front().is_some_and(|&ts| ts <= cutoff) {
                    bucket.events.pop_front();
                    removed += 1;
                }
                self.event_count = self.event_count.saturating_sub(removed);
                empty = bucket.events.is_empty();
            }
            if empty {
                self.remove_bucket(&key, "expired");
            }
        }
    }

    fn admit_bucket(&mut self, key: (String, String), window_seconds: i64) {
        while self.buckets.len() >= self.bucket_capacity {
            let Some(oldest_key) = self.order.values().next().cloned() else {
                break;
            };
            self.remove_bucket(&oldest_key, "bucket_capacity");
        }
        let seq = self.next_seq();
        self.order.insert(seq, key.clone());
        self.buckets.insert(
            key,
            (
                seq,
                MemoryBucket {
                    events: VecDeque::new(),
                    window_seconds,
                },
            ),
        );
    }

    fn make_event_room(&mut self, protected_key: &(String, String)) -> bool {
        while self.event_count >= self.event_capacity && self.buckets.len() > 1 {
            let Some(oldest_key) = self.order.values().next().cloned() else {
                break;
            };
            if &oldest_key == protected_key {
                self.move_to_end(&oldest_key);
                continue;
            }
            self.remove_bucket(&oldest_key, "event_capacity");
        }
        self.event_count < self.event_capacity
    }

    fn record_and_check(
        &mut self,
        endpoint: &str,
        ip: &str,
        limit: usize,
        per_seconds: i64,
        now: f64,
    ) -> (bool, usize) {
        let key = (
            rl_bounded_identity_part(endpoint, RL_MAX_ENDPOINT_KEY_CHARS),
            rl_bounded_identity_part(ip, RL_MAX_CLIENT_KEY_CHARS),
        );
        if now - self.last_cleanup > RL_CLEANUP_INTERVAL {
            self.cleanup_stale(now);
        }
        if !self.buckets.contains_key(&key) {
            self.admit_bucket(key.clone(), per_seconds);
        } else {
            self.move_to_end(&key);
        }

        let current = {
            let (_, bucket) = self.buckets.get_mut(&key).expect("admitted above");
            let cutoff = now - per_seconds as f64;
            let mut removed = 0usize;
            while bucket.events.front().is_some_and(|&ts| ts <= cutoff) {
                bucket.events.pop_front();
                removed += 1;
            }
            self.event_count = self.event_count.saturating_sub(removed);
            bucket.window_seconds = per_seconds;
            bucket.events.len()
        };

        if current >= limit {
            return (false, current);
        }
        if !self.make_event_room(&key) {
            self.event_capacity_rejections += 1;
            return (false, current);
        }
        if let Some((_, bucket)) = self.buckets.get_mut(&key) {
            bucket.events.push_back(now);
            self.event_count += 1;
        }
        (true, current + 1)
    }

    fn stats(&self) -> Value {
        json!({
            "backend": "memory",
            "buckets": self.buckets.len(),
            "bucket_capacity": self.bucket_capacity,
            "events": self.event_count,
            "event_capacity": self.event_capacity,
            "expired_bucket_evictions": self.expired_bucket_evictions,
            "bucket_capacity_evictions": self.bucket_capacity_evictions,
            "event_capacity_evictions": self.event_capacity_evictions,
            "event_capacity_rejections": self.event_capacity_rejections,
        })
    }
}

fn rl_op_memory_store_create(state: &mut State, payload: &Value) -> TailResult<Value> {
    let bucket_cap = opt_i64(payload, "bucket_capacity")
        .ok_or_else(|| TailError::value("bucket_capacity is outside the hard bounds"))?;
    if !(1..=(RL_BUCKET_HARD_CAPACITY as i64)).contains(&bucket_cap) {
        return Err(TailError::value(
            "bucket_capacity is outside the hard bounds",
        ));
    }
    let event_cap = opt_i64(payload, "event_capacity")
        .ok_or_else(|| TailError::value("event_capacity is outside the hard bounds"))?;
    if !(1..=(RL_EVENT_HARD_CAPACITY as i64)).contains(&event_cap) {
        return Err(TailError::value(
            "event_capacity is outside the hard bounds",
        ));
    }
    state.next_store_id += 1;
    let id = state.next_store_id;
    state.memory_stores.insert(
        id,
        MemoryStore::new(bucket_cap as usize, event_cap as usize),
    );
    Ok(json!({"handle_id": id}))
}

fn rl_op_memory_store_record_and_check(state: &mut State, payload: &Value) -> TailResult<Value> {
    let limit = opt_i64(payload, "limit").unwrap_or(0);
    if limit <= 0 {
        return Err(TailError::value("limit must be positive"));
    }
    let per_seconds = opt_i64(payload, "per_seconds").unwrap_or(0);
    if per_seconds <= 0 {
        return Err(TailError::value("per_seconds must be positive"));
    }
    let handle_id = opt_i64(payload, "handle_id")
        .filter(|&v| v > 0)
        .ok_or_else(|| TailError::value("missing handle_id"))? as u64;
    let endpoint = get_str(payload, "endpoint");
    let ip = get_str(payload, "ip");
    let now = opt_f64(payload, "now").unwrap_or(0.0);

    let store = state
        .memory_stores
        .get_mut(&handle_id)
        .ok_or_else(|| TailError::runtime("memory rate-limit store handle not found"))?;
    let (allowed, count) = store.record_and_check(endpoint, ip, limit as usize, per_seconds, now);
    Ok(json!({
        "allowed": allowed,
        "count": count,
    }))
}

fn rl_op_memory_store_stats(state: &State, payload: &Value) -> TailResult<Value> {
    let handle_id = opt_i64(payload, "handle_id")
        .filter(|&v| v > 0)
        .ok_or_else(|| TailError::value("missing handle_id"))? as u64;
    let store = state
        .memory_stores
        .get(&handle_id)
        .ok_or_else(|| TailError::runtime("memory rate-limit store handle not found"))?;
    Ok(store.stats())
}

fn rl_op_memory_store_drop(state: &mut State, payload: &Value) -> TailResult<Value> {
    if let Some(handle_id) = opt_i64(payload, "handle_id").filter(|&v| v > 0) {
        state.memory_stores.remove(&(handle_id as u64));
    }
    Ok(json!({"dropped": true}))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 3: api_keys
// ═══════════════════════════════════════════════════════════════════════════

const AK_ADMIN_SCOPE: &str = "admin";
const AK_ALL_SCOPES: &[&str] = &[
    "chat",
    "tasks",
    "conversations",
    "files",
    "providers",
    "agents:paper",
    "agents:translate",
    "agents:swarm",
    "agents:scheduler",
    "agents:memory",
    "agents:browser",
    "agents:bridge",
    "agents:search",
    "agents:trading",
    "agents:image",
    "agents:mcp",
    "agents:run",
    "webhooks",
    "capabilities",
    "automations:read",
    "automations:manage",
    "automations:execute",
    "skills:read",
    "skills:install",
    "conversation.execute",
    "usage",
    "admin",
];
const AK_TOKEN_PREFIXES: &[&str] = &["tofu_live_", "tofu_admin_"];
const AK_UPDATABLE: &[&str] = &[
    "name",
    "scopes",
    "rate_limit_rpm",
    "rate_limit_tpd",
    "expires_at",
    "disabled",
    "metadata",
];

fn ak_has_token_prefix(token: &str) -> bool {
    AK_TOKEN_PREFIXES.iter().any(|p| token.starts_with(p))
}

fn ak_is_valid_scope(s: &str) -> bool {
    s == AK_ADMIN_SCOPE || AK_ALL_SCOPES.contains(&s)
}

fn ak_normalise_scopes_vec(items: Option<&[Value]>) -> (BTreeSet<String>, Vec<String>) {
    let mut cleaned = BTreeSet::new();
    let mut dropped = Vec::new();
    if let Some(arr) = items {
        for item in arr {
            let Some(raw) = item.as_str() else {
                continue;
            };
            let trimmed = py_strip(raw);
            if trimmed.is_empty() {
                continue;
            }
            if ak_is_valid_scope(trimmed) {
                cleaned.insert(trimmed.to_owned());
            } else {
                dropped.push(trimmed.to_owned());
            }
        }
    }
    (cleaned, dropped)
}

fn ak_validate_install_secret_inner(secret: Option<&Value>) -> TailResult<String> {
    let Some(s) = secret.and_then(Value::as_str) else {
        return Err(bad_request(
            "the install secret must be tofu_admin_ followed by 64 lowercase hex digits (256 bits)",
            "secret",
        ));
    };
    let rest = s.strip_prefix("tofu_admin_");
    let valid = match rest {
        Some(hex_part) => {
            hex_part.len() == 64
                && hex_part
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }
        None => false,
    };
    if !valid {
        return Err(bad_request(
            "the install secret must be tofu_admin_ followed by 64 lowercase hex digits (256 bits)",
            "secret",
        ));
    }
    Ok(s.to_owned())
}

/// Exact Python `s.split(None, 1)` on Unicode whitespace.
fn py_split_ws_once(s: &str) -> Option<(&str, &str)> {
    let trimmed = s.trim_start_matches(crate::pycompat::py_isspace);
    if trimmed.is_empty() {
        return None;
    }
    let split_idx = trimmed.find(crate::pycompat::py_isspace)?;
    let first = &trimmed[..split_idx];
    let rest = trimmed[split_idx..].trim_start_matches(crate::pycompat::py_isspace);
    if rest.is_empty() {
        None
    } else {
        Some((first, rest))
    }
}

fn ak_op_select_credential(payload: &Value) -> TailResult<Value> {
    let authorization = get_str(payload, "authorization");
    if let Some((scheme, rest)) = py_split_ws_once(authorization) {
        if scheme.to_lowercase() == "bearer" {
            let token = py_strip(rest);
            if !token.is_empty() {
                return Ok(json!({"token": token, "source": "header"}));
            }
        }
    }
    for (source, key) in [
        ("x-api-key", "x_api_key"),
        ("cookie", "cookie"),
        ("query", "query"),
    ] {
        let token = py_strip(get_str(payload, key));
        if ak_has_token_prefix(token) {
            return Ok(json!({"token": token, "source": source}));
        }
    }
    Ok(json!({"token": "", "source": "none"}))
}

fn ak_op_validate_context(payload: &Value) -> TailResult<Value> {
    let has_owner = payload.get("owner_user_id").is_some_and(|v| !v.is_null());
    let account_user_id = py_strip(&py_str_or_empty(payload.get("account_user_id"))).to_owned();
    if account_user_id.chars().count() > 256 {
        return Err(TailError::value(
            "account_user_id must be at most 256 characters",
        ));
    }
    if !account_user_id.is_empty() && !has_owner {
        return Err(TailError::value("account identity requires owner_user_id"));
    }
    let normalized_tenant = py_strip(&py_str_or_empty(payload.get("tenant_id"))).to_owned();
    if normalized_tenant.chars().count() > 256 {
        return Err(TailError::value("tenant_id must be at most 256 characters"));
    }
    let tenant_out = if normalized_tenant.is_empty() {
        Value::Null
    } else {
        Value::String(normalized_tenant)
    };
    Ok(json!({
        "account_user_id": account_user_id,
        "tenant_id": tenant_out,
    }))
}

fn ak_op_has_scope(payload: &Value) -> TailResult<Value> {
    if get_bool(payload, "via_open_mode", false) {
        return Ok(Value::Bool(true));
    }
    let scope = get_str(payload, "scope");
    let scopes = opt_arr(payload, "scopes").unwrap_or(&[]);
    let granted = scopes
        .iter()
        .filter_map(Value::as_str)
        .any(|s| s == AK_ADMIN_SCOPE || s == scope);
    Ok(Value::Bool(granted))
}

fn ak_op_normalise_scopes(payload: &Value) -> TailResult<Value> {
    let (cleaned, dropped) = ak_normalise_scopes_vec(opt_arr(payload, "scopes"));
    let scopes: Vec<String> = cleaned.into_iter().collect();
    Ok(json!({
        "scopes": scopes,
        "dropped": dropped,
    }))
}

fn ak_op_hash_token(payload: &Value) -> TailResult<Value> {
    let token = req_str(payload, "token")?;
    Ok(Value::String(sha256_hex(token)))
}

fn ak_op_validate_install_secret(payload: &Value) -> TailResult<Value> {
    let secret = ak_validate_install_secret_inner(payload.get("secret"))?;
    Ok(Value::String(secret))
}

fn ak_op_prepare_mint(payload: &Value) -> TailResult<Value> {
    let name_val = payload.get("name");
    let Some(name_raw) = name_val.and_then(Value::as_str) else {
        return Err(bad_request("name required", "name"));
    };
    let name_trimmed = py_strip(name_raw);
    if name_trimmed.is_empty() {
        return Err(bad_request("name required", "name"));
    }
    let normalized_name = chars_prefix(name_trimmed, 80);

    let (mut scope_set, dropped_scopes) = ak_normalise_scopes_vec(opt_arr(payload, "scopes"));
    let admin = get_bool(payload, "admin", false);
    if admin {
        scope_set.insert(AK_ADMIN_SCOPE.to_owned());
    }
    if scope_set.is_empty() {
        return Err(bad_request("at least one scope required", "scopes"));
    }

    let metadata_map = match payload.get("metadata") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        _ => return Err(bad_request("metadata must be an object", "metadata")),
    };

    let parse_limit = |v: Option<&Value>| -> TailResult<i64> {
        match v {
            None | Some(Value::Null) => Ok(0),
            Some(x) if !py_truthy(x) => Ok(0),
            Some(x) => py_int_coerce(x)
                .map(|n| n.max(0))
                .ok_or_else(|| bad_request("credential limits and expiry must be numeric", "")),
        }
    };
    let rpm = parse_limit(payload.get("rate_limit_rpm"))?;
    let tpd = parse_limit(payload.get("rate_limit_tpd"))?;
    let expiration: Option<f64> = match payload.get("expires_at") {
        None | Some(Value::Null) => None,
        Some(x) => Some(
            py_float_coerce(x)
                .ok_or_else(|| bad_request("credential limits and expiry must be numeric", ""))?,
        ),
    };

    let token_kind = if scope_set.contains(AK_ADMIN_SCOPE) {
        "admin"
    } else {
        "live"
    };
    let plaintext = match payload.get("plaintext") {
        None | Some(Value::Null) => {
            let rand_token = req_str(payload, "rand_token_hex")?;
            format!("tofu_{token_kind}_{rand_token}")
        }
        Some(raw) => {
            if token_kind != "admin" {
                return Err(bad_request(
                    "only an admin credential may be supplied",
                    "secret",
                ));
            }
            ak_validate_install_secret_inner(Some(raw))?
        }
    };
    let prefix = chars_prefix(&plaintext, "tofu_xxxx_".len() + 6);
    let rand_id = req_str(payload, "rand_id_hex")?;
    let key_id = format!("k_{rand_id}");

    let storage_operation = get_str(payload, "storage_operation");
    if storage_operation != "credential.create"
        && storage_operation != "credential.create_if_owner_empty"
    {
        return Err(TailError::value(
            "unsupported credential creation operation",
        ));
    }

    let owner_user_id = opt_i64(payload, "owner_user_id")
        .ok_or_else(|| TailError::value("missing owner_user_id"))?;
    let tenant_id = py_strip(&py_str_or_empty(payload.get("tenant_id"))).to_owned();
    let account_user_id = py_strip(&py_str_or_empty(payload.get("account_user_id"))).to_owned();
    let created_at = opt_f64(payload, "created_at").unwrap_or(0.0);
    let scopes_sorted: Vec<String> = scope_set.into_iter().collect();
    let idempotency_key = if storage_operation == "credential.create" {
        Value::String(format!("credential.create:{key_id}"))
    } else {
        Value::Null
    };

    Ok(json!({
        "key_id": key_id,
        "name": normalized_name,
        "plaintext": plaintext,
        "scopes": scopes_sorted,
        "dropped_scopes": dropped_scopes,
        "rpm": rpm,
        "tpd": tpd,
        "idempotency_key": idempotency_key,
        "command_payload": {
            "owner_user_id": owner_user_id,
            "tenant_id": tenant_id,
            "credential_id": key_id,
            "account_user_id": account_user_id,
            "name": normalized_name,
            "prefix": prefix,
            "secret_hash": sha256_hex(&plaintext),
            "scopes": scopes_sorted,
            "rate_limit_rpm": rpm,
            "rate_limit_tpd": tpd,
            "created_at": created_at,
            "expires_at": expiration,
            "metadata": Value::Object(metadata_map),
        }
    }))
}

fn ak_op_prepare_update(payload: &Value) -> TailResult<Value> {
    let existing = opt_obj(payload, "existing")
        .ok_or_else(|| TailError::value("missing existing credential"))?;
    let fields =
        opt_obj(payload, "fields").ok_or_else(|| TailError::value("missing fields object"))?;

    let had_admin = existing
        .get("scopes")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(AK_ADMIN_SCOPE)));

    let mut updates = Map::new();
    let mut dropped_scopes: Vec<String> = Vec::new();

    for (key, value) in fields {
        if !AK_UPDATABLE.contains(&key.as_str()) {
            continue;
        }
        let normalized: Value = match key.as_str() {
            "scopes" => {
                let arr = value.as_array().map(Vec::as_slice);
                let (mut scopes, dropped) = ak_normalise_scopes_vec(arr);
                dropped_scopes.extend(dropped);
                if had_admin {
                    scopes.insert(AK_ADMIN_SCOPE.to_owned());
                } else {
                    scopes.remove(AK_ADMIN_SCOPE);
                }
                if scopes.is_empty() {
                    return Err(bad_request("at least one scope required", "scopes"));
                }
                json!(scopes.into_iter().collect::<Vec<String>>())
            }
            "rate_limit_rpm" | "rate_limit_tpd" => {
                let parsed = if !py_truthy(value) {
                    0
                } else {
                    py_int_coerce(value)
                        .ok_or_else(|| TailError::value(format!("invalid integer for {key}")))?
                };
                json!(parsed.max(0))
            }
            "disabled" => Value::Bool(py_truthy(value)),
            "name" => {
                let Some(s) = value.as_str() else {
                    return Err(bad_request("name required", "name"));
                };
                let trimmed = py_strip(s);
                if trimmed.is_empty() {
                    return Err(bad_request("name required", "name"));
                }
                Value::String(chars_prefix(trimmed, 80))
            }
            "metadata" => {
                let Some(obj) = value.as_object() else {
                    return Err(bad_request("metadata must be an object", "metadata"));
                };
                Value::Object(obj.clone())
            }
            "expires_at" => {
                if value.is_null() {
                    Value::Null
                } else {
                    let f = py_float_coerce(value)
                        .ok_or_else(|| TailError::value("invalid float for expires_at"))?;
                    json!(f)
                }
            }
            _ => continue,
        };

        let existing_val = existing.get(key).unwrap_or(&Value::Null);
        if !py_eq(existing_val, &normalized) {
            updates.insert(key.clone(), normalized);
        }
    }

    Ok(json!({
        "updates": Value::Object(updates),
        "dropped_scopes": dropped_scopes,
    }))
}

fn ak_op_prepare_token_lookup(payload: &Value) -> TailResult<Value> {
    let Some(token) = payload.get("token").and_then(Value::as_str) else {
        return Ok(json!({"valid_shape": false, "secret_hash": ""}));
    };
    let normalized = py_strip(token);
    if !ak_has_token_prefix(normalized) {
        return Ok(json!({"valid_shape": false, "secret_hash": ""}));
    }
    Ok(json!({
        "valid_shape": true,
        "secret_hash": sha256_hex(normalized),
    }))
}

fn ak_op_touch_interval(payload: &Value) -> TailResult<Value> {
    let raw = py_strip(get_str(payload, "raw"));
    let configured = if raw.is_empty() {
        60.0
    } else {
        raw.parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .unwrap_or(60.0)
    };
    let interval = configured.clamp(15.0, 3600.0);
    Ok(json!({
        "interval_s": interval,
        "retry_s": interval.min(10.0),
    }))
}

fn ak_op_touch_reserve(state: &mut State, payload: &Value) -> TailResult<Value> {
    let credential_id = req_str(payload, "credential_id")?;
    let last_used_at = opt_f64(payload, "last_used_at");
    let now = opt_f64(payload, "now").unwrap_or(0.0);
    let monotonic_now = opt_f64(payload, "monotonic_now").unwrap_or(0.0);
    let interval_s = opt_f64(payload, "interval_s").unwrap_or(60.0);
    let cache_max = opt_i64(payload, "cache_max")
        .filter(|&v| v > 0)
        .map(|v| v as usize)
        .unwrap_or(2048);

    let tb = &mut state.touch_budget;
    if let Some((old_seq, due_at)) = tb.due_by_id.get(credential_id).copied() {
        if due_at > monotonic_now {
            tb.order.remove(&old_seq);
            tb.seq += 1;
            let ns = tb.seq;
            tb.due_by_id.insert(credential_id.to_owned(), (ns, due_at));
            tb.order.insert(ns, credential_id.to_owned());
            return Ok(json!({
                "should_touch": false,
                "touch_if_before": (now - interval_s).max(0.0),
            }));
        }
    }

    let elapsed = match last_used_at {
        None => interval_s,
        Some(last) => (now - last).max(0.0),
    };
    let remaining = (interval_s - elapsed).max(0.0);
    let next_due = monotonic_now
        + if remaining > 0.0 {
            remaining
        } else {
            interval_s
        };

    if let Some((old_seq, _)) = tb.due_by_id.get(credential_id).copied() {
        tb.order.remove(&old_seq);
    }
    tb.seq += 1;
    let ns = tb.seq;
    tb.due_by_id
        .insert(credential_id.to_owned(), (ns, next_due));
    tb.order.insert(ns, credential_id.to_owned());

    while tb.due_by_id.len() > cache_max {
        if let Some((&oldest_seq, oldest_id)) = tb.order.iter().next() {
            let id_clone = oldest_id.clone();
            tb.order.remove(&oldest_seq);
            tb.due_by_id.remove(&id_clone);
        } else {
            break;
        }
    }

    Ok(json!({
        "should_touch": remaining == 0.0,
        "touch_if_before": (now - interval_s).max(0.0),
    }))
}

fn ak_op_touch_defer(state: &mut State, payload: &Value) -> TailResult<Value> {
    let credential_id = req_str(payload, "credential_id")?;
    let monotonic_now = opt_f64(payload, "monotonic_now").unwrap_or(0.0);
    let retry_s = opt_f64(payload, "retry_s").unwrap_or(10.0);

    let tb = &mut state.touch_budget;
    let next_due = monotonic_now + retry_s;
    if let Some((_, due)) = tb.due_by_id.get_mut(credential_id) {
        *due = next_due;
    } else {
        tb.seq += 1;
        let ns = tb.seq;
        tb.due_by_id
            .insert(credential_id.to_owned(), (ns, next_due));
        tb.order.insert(ns, credential_id.to_owned());
    }
    let should_warn = if monotonic_now - tb.last_warning_at < 60.0 {
        false
    } else {
        tb.last_warning_at = monotonic_now;
        true
    };
    Ok(json!({"should_warn": should_warn}))
}

fn ak_op_touch_reset(state: &mut State) -> TailResult<Value> {
    state.touch_budget.due_by_id.clear();
    state.touch_budget.order.clear();
    state.touch_budget.last_warning_at = 0.0;
    Ok(json!({"reset": true}))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 4: byo
// ═══════════════════════════════════════════════════════════════════════════

const BYO_MAX_MODELS_PER_PROVIDER: usize = 64;
const BYO_MAX_API_KEY_BYTES: usize = 8192;
const BYO_UPDATABLE: &[&str] = &[
    "name",
    "base_url",
    "api_key",
    "models",
    "extra_headers",
    "thinking_format",
    "disabled",
];

fn ipv4_in_cidr(addr: u32, net: u32, prefix: u32) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    (addr & mask) == (net & mask)
}

fn ipv6_in_cidr(addr: u128, net: u128, prefix: u32) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    };
    (addr & mask) == (net & mask)
}

/// Exact Python 3.12 `ipaddress.IPv4Address` classification parity.
fn py_ipv4_is_link_local(v4: Ipv4Addr) -> bool {
    ipv4_in_cidr(u32::from(v4), u32::from(Ipv4Addr::new(169, 254, 0, 0)), 16)
}

fn py_ipv4_is_loopback(v4: Ipv4Addr) -> bool {
    ipv4_in_cidr(u32::from(v4), u32::from(Ipv4Addr::new(127, 0, 0, 0)), 8)
}

fn py_ipv4_is_multicast(v4: Ipv4Addr) -> bool {
    ipv4_in_cidr(u32::from(v4), u32::from(Ipv4Addr::new(224, 0, 0, 0)), 4)
}

fn py_ipv4_is_reserved(v4: Ipv4Addr) -> bool {
    ipv4_in_cidr(u32::from(v4), u32::from(Ipv4Addr::new(240, 0, 0, 0)), 4)
}

fn py_ipv4_is_unspecified(v4: Ipv4Addr) -> bool {
    u32::from(v4) == 0
}

fn py_ipv4_is_private(v4: Ipv4Addr) -> bool {
    let n = u32::from(v4);
    const PRIVATE: &[(Ipv4Addr, u32)] = &[
        (Ipv4Addr::new(0, 0, 0, 0), 8),
        (Ipv4Addr::new(10, 0, 0, 0), 8),
        (Ipv4Addr::new(127, 0, 0, 0), 8),
        (Ipv4Addr::new(169, 254, 0, 0), 16),
        (Ipv4Addr::new(172, 16, 0, 0), 12),
        (Ipv4Addr::new(192, 0, 0, 0), 29),
        (Ipv4Addr::new(192, 0, 0, 170), 31),
        (Ipv4Addr::new(192, 0, 2, 0), 24),
        (Ipv4Addr::new(192, 168, 0, 0), 16),
        (Ipv4Addr::new(198, 18, 0, 0), 15),
        (Ipv4Addr::new(198, 51, 100, 0), 24),
        (Ipv4Addr::new(203, 0, 113, 0), 24),
        (Ipv4Addr::new(240, 0, 0, 0), 4),
        (Ipv4Addr::new(255, 255, 255, 255), 32),
    ];
    PRIVATE
        .iter()
        .any(|&(net, prefix)| ipv4_in_cidr(n, u32::from(net), prefix))
}

fn py_ipv4_is_global(v4: Ipv4Addr) -> bool {
    let n = u32::from(v4);
    !ipv4_in_cidr(n, u32::from(Ipv4Addr::new(100, 64, 0, 0)), 10) && !py_ipv4_is_private(v4)
}

/// Exact Python 3.12 `ipaddress.IPv6Address` classification parity.
fn py_ipv6_ipv4_mapped(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let n = u128::from(v6);
    if (n >> 32) == 0xffff {
        Some(Ipv4Addr::from((n & 0xffff_ffff) as u32))
    } else {
        None
    }
}

fn py_ipv6_is_link_local(v6: Ipv6Addr) -> bool {
    ipv6_in_cidr(u128::from(v6), 0xfe80_u128 << 112, 10)
}

fn py_ipv6_is_multicast(v6: Ipv6Addr) -> bool {
    ipv6_in_cidr(u128::from(v6), 0xff00_u128 << 112, 8)
}

fn py_ipv6_is_reserved(v6: Ipv6Addr) -> bool {
    let n = u128::from(v6);
    const RESERVED: &[(u16, u32)] = &[
        (0x0000, 8),
        (0x0100, 8),
        (0x0200, 7),
        (0x0400, 6),
        (0x0800, 5),
        (0x1000, 4),
        (0x4000, 3),
        (0x6000, 3),
        (0x8000, 3),
        (0xa000, 3),
        (0xc000, 3),
        (0xe000, 4),
        (0xf000, 5),
        (0xf800, 6),
        (0xfe00, 9),
    ];
    RESERVED
        .iter()
        .any(|&(hi, prefix)| ipv6_in_cidr(n, (hi as u128) << 112, prefix))
}

fn py_ipv6_is_unspecified(v6: Ipv6Addr) -> bool {
    u128::from(v6) == 0
}

fn py_ipv6_is_loopback(v6: Ipv6Addr) -> bool {
    u128::from(v6) == 1
}

fn py_ipv6_is_private(v6: Ipv6Addr) -> bool {
    if let Some(v4) = py_ipv6_ipv4_mapped(v6) {
        return py_ipv4_is_private(v4);
    }
    let n = u128::from(v6);
    const PRIVATE: &[(Ipv6Addr, u32)] = &[
        (Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1), 128),
        (Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 0), 128),
        (Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0, 0), 96),
        (Ipv6Addr::new(0x0100, 0, 0, 0, 0, 0, 0, 0), 64),
        (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23),
        (Ipv6Addr::new(0x2001, 0x0002, 0, 0, 0, 0, 0, 0), 48),
        (Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 0), 32),
        (Ipv6Addr::new(0x2001, 0x0010, 0, 0, 0, 0, 0, 0), 28),
        (Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7),
        (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
    ];
    PRIVATE
        .iter()
        .any(|&(net, prefix)| ipv6_in_cidr(n, u128::from(net), prefix))
}

fn py_ipv6_is_global(v6: Ipv6Addr) -> bool {
    !py_ipv6_is_private(v6)
}

fn byo_parse_ip(ip_str: &str) -> Option<IpAddr> {
    if let Ok(ip) = ip_str.parse::<IpAddr>() {
        return Some(ip);
    }
    // Python 3.12 ipaddress.IPv6Address accepts `%scope_id` (non-empty, no `%`).
    if let Some((addr_part, scope)) = ip_str.split_once('%') {
        if !scope.is_empty() && !scope.contains('%') {
            if let Ok(v6) = addr_part.parse::<Ipv6Addr>() {
                return Some(IpAddr::V6(v6));
            }
        }
    }
    None
}

fn byo_flag(raw: &str) -> bool {
    matches!(
        py_strip(raw).to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn byo_ip_verdict(ip_str: &str, block_loopback: bool, block_private: bool) -> Option<&'static str> {
    let parsed = match byo_parse_ip(ip_str) {
        Some(ip) => ip,
        None => return Some("unparseable address"),
    };
    let ip = match parsed {
        IpAddr::V6(v6) => match py_ipv6_ipv4_mapped(v6) {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    };

    const META_V4: Ipv4Addr = Ipv4Addr::new(100, 100, 100, 200);
    const META_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);

    match ip {
        IpAddr::V4(v4) => {
            if py_ipv4_is_link_local(v4) {
                return Some("link-local (cloud-metadata range)");
            }
            if v4 == META_V4 {
                return Some("cloud metadata service");
            }
            if py_ipv4_is_multicast(v4) {
                return Some("multicast");
            }
            if py_ipv4_is_reserved(v4) {
                return Some("reserved");
            }
            if py_ipv4_is_unspecified(v4) {
                return Some("unspecified");
            }
            if py_ipv4_is_loopback(v4) && block_loopback {
                return Some("loopback (blocked by TOFU_BYO_BLOCK_LOOPBACK)");
            }
            if !py_ipv4_is_global(v4) && !py_ipv4_is_loopback(v4) && block_private {
                return Some("private (blocked by TOFU_BYO_BLOCK_PRIVATE)");
            }
        }
        IpAddr::V6(v6) => {
            if py_ipv6_is_link_local(v6) {
                return Some("link-local (cloud-metadata range)");
            }
            if v6 == META_V6 {
                return Some("cloud metadata service");
            }
            if py_ipv6_is_multicast(v6) {
                return Some("multicast");
            }
            if py_ipv6_is_reserved(v6) {
                return Some("reserved");
            }
            if py_ipv6_is_unspecified(v6) {
                return Some("unspecified");
            }
            if py_ipv6_is_loopback(v6) && block_loopback {
                return Some("loopback (blocked by TOFU_BYO_BLOCK_LOOPBACK)");
            }
            if !py_ipv6_is_global(v6) && !py_ipv6_is_loopback(v6) && block_private {
                return Some("private (blocked by TOFU_BYO_BLOCK_PRIVATE)");
            }
        }
    }
    None
}

fn extract_py_url_scheme(raw: &str) -> String {
    let trimmed = raw.trim_start_matches(|c: char| c <= ' ');
    let Some(colon) = trimmed.find(':') else {
        return String::new();
    };
    let candidate = &trimmed[..colon];
    let mut chars = candidate.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    if !first.is_ascii_alphabetic() {
        return String::new();
    }
    if chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        candidate.to_ascii_lowercase()
    } else {
        String::new()
    }
}

fn authority_has_userinfo(raw: &str) -> bool {
    let Some((_, after_scheme)) = raw.split_once("://") else {
        return false;
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    authority.contains('@')
}

fn byo_op_egress_parse_url(payload: &Value) -> TailResult<Value> {
    let raw = get_str(payload, "url");
    let allow_raw = get_str(payload, "allow_hosts_raw");
    let scheme = extract_py_url_scheme(raw);
    if scheme != "http" && scheme != "https" {
        return Ok(json!({
            "decision": "deny",
            "reason": format!(
                "unsupported scheme {} (http/https only)",
                py_str_repr(&scheme)
            ),
        }));
    }

    let parsed = match Url::parse(raw) {
        Ok(u) => u,
        Err(_) => {
            return Ok(json!({
                "decision": "deny",
                "reason": "missing hostname",
            }));
        }
    };

    let host = match parsed.host() {
        Some(Host::Domain(d)) if !d.is_empty() => d.to_ascii_lowercase(),
        Some(Host::Ipv4(v4)) => v4.to_string(),
        Some(Host::Ipv6(v6)) => v6.to_string(),
        _ => {
            return Ok(json!({
                "decision": "deny",
                "reason": "missing hostname",
            }));
        }
    };

    let allow_hosts: HashSet<String> = allow_raw
        .split(',')
        .map(|h| py_strip(h).to_lowercase())
        .filter(|h| !h.is_empty())
        .collect();
    if allow_hosts.contains(&host) {
        return Ok(json!({
            "decision": "allow",
            "reason": "",
        }));
    }

    let port = parsed.port();
    let has_userinfo =
        authority_has_userinfo(raw) || !parsed.username().is_empty() || parsed.password().is_some();
    let eligible_subscription_origin =
        scheme == "https" && matches!(port, None | Some(443)) && !has_userinfo;

    Ok(json!({
        "decision": "resolve",
        "host": host,
        "port": port,
        "eligible_subscription_origin": eligible_subscription_origin,
    }))
}

fn byo_op_egress_check_ips(payload: &Value) -> TailResult<Value> {
    let host = get_str(payload, "host");
    let block_loopback = byo_flag(get_str(payload, "block_loopback_raw"));
    let block_private = byo_flag(get_str(payload, "block_private_raw"));
    let ips = opt_arr(payload, "ips").unwrap_or(&[]);

    for ip_val in ips {
        let Some(ip_str) = ip_val.as_str() else {
            continue;
        };
        if let Some(verdict) = byo_ip_verdict(ip_str, block_loopback, block_private) {
            return Ok(json!({
                "allowed": false,
                "reason": format!(
                    "host {} resolves to blocked IP {} ({})",
                    py_str_repr(host),
                    ip_str,
                    verdict
                ),
            }));
        }
    }
    Ok(json!({
        "allowed": true,
        "reason": "",
    }))
}

fn byo_op_egress_format_denied(payload: &Value) -> TailResult<Value> {
    let reason = get_str(payload, "reason");
    Ok(Value::String(format!(
        "base_url is not an allowed request target: {reason}. \
         Self-hosted endpoints on private IPs are permitted by default; \
         cloud-metadata / link-local addresses are always blocked. \
         Operators can adjust via TOFU_BYO_BLOCK_PRIVATE / \
         TOFU_BYO_ALLOW_HOSTS."
    )))
}

fn byo_validate_base_url_syntax_inner(value: Option<&Value>) -> TailResult<String> {
    let raw = py_str_or_empty(value);
    let url = py_strip(&raw).trim_end_matches('/').to_owned();
    if url.is_empty() {
        return Err(TailError::value("base_url is required"));
    }
    if url.chars().count() > 500 {
        return Err(TailError::value("base_url exceeds 500 characters"));
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(TailError::value(
            "base_url must start with http:// or https://",
        ));
    }
    Ok(url)
}

fn byo_validate_name_inner(value: Option<&Value>) -> TailResult<String> {
    let name = py_strip(&py_str_or_empty(value)).to_owned();
    if name.is_empty() {
        return Err(TailError::value("name is required"));
    }
    if name.chars().count() > 80 {
        return Err(TailError::value("name exceeds 80 characters"));
    }
    Ok(name)
}

fn byo_validate_api_key_inner(value: Option<&Value>) -> TailResult<String> {
    let normalized = py_strip(&py_str_or_empty(value)).to_owned();
    if normalized.len() > BYO_MAX_API_KEY_BYTES {
        return Err(TailError::value(format!(
            "api_key exceeds {BYO_MAX_API_KEY_BYTES} bytes"
        )));
    }
    Ok(normalized)
}

fn byo_validate_models_shape(value: Option<&Value>) -> TailResult<()> {
    let Some(arr) = value.and_then(Value::as_array) else {
        return Err(TailError::value("models must be a list"));
    };
    if arr.len() > BYO_MAX_MODELS_PER_PROVIDER {
        return Err(TailError::value(format!(
            "too many models (max {BYO_MAX_MODELS_PER_PROVIDER})"
        )));
    }
    for (index, item) in arr.iter().enumerate() {
        if !item.is_object() {
            return Err(TailError::value(format!(
                "models[{index}] must be an object"
            )));
        }
    }
    Ok(())
}

fn byo_validate_thinking_syntax(value: Option<&Value>) -> TailResult<String> {
    match value {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) if s.is_empty() => Ok(String::new()),
        Some(Value::String(s)) => Ok(py_strip(s).to_owned()),
        _ => Err(TailError::value("thinking_format must be a string")),
    }
}

fn byo_op_validate_base_url_syntax(payload: &Value) -> TailResult<Value> {
    let url = byo_validate_base_url_syntax_inner(payload.get("base_url"))?;
    Ok(Value::String(url))
}

fn byo_op_validate_provider_create(payload: &Value) -> TailResult<Value> {
    let name = byo_validate_name_inner(payload.get("name"))?;
    let base_url = byo_validate_base_url_syntax_inner(payload.get("base_url"))?;
    let api_key = byo_validate_api_key_inner(payload.get("api_key"))?;
    byo_validate_models_shape(payload.get("models"))?;
    let thinking_format = byo_validate_thinking_syntax(payload.get("thinking_format"))?;
    Ok(json!({
        "name": name,
        "base_url": base_url,
        "api_key": api_key,
        "thinking_format": thinking_format,
    }))
}

fn byo_op_validate_provider_update(payload: &Value) -> TailResult<Value> {
    let fields =
        opt_obj(payload, "fields").ok_or_else(|| TailError::value("missing fields object"))?;
    let mut unknown: Vec<&str> = fields
        .keys()
        .map(String::as_str)
        .filter(|k| !BYO_UPDATABLE.contains(k))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(TailError::value(format!(
            "unknown provider update fields: {}",
            unknown.join(", ")
        )));
    }

    let mut validated = Map::new();
    if let Some(v) = fields.get("name") {
        validated.insert(
            "name".into(),
            Value::String(byo_validate_name_inner(Some(v))?),
        );
    }
    if let Some(v) = fields.get("base_url") {
        validated.insert(
            "base_url".into(),
            Value::String(byo_validate_base_url_syntax_inner(Some(v))?),
        );
    }
    if let Some(v) = fields.get("api_key") {
        validated.insert(
            "api_key".into(),
            Value::String(byo_validate_api_key_inner(Some(v))?),
        );
    }
    if let Some(v) = fields.get("models") {
        byo_validate_models_shape(Some(v))?;
        validated.insert("has_models".into(), Value::Bool(true));
    }
    if let Some(v) = fields.get("thinking_format") {
        validated.insert(
            "thinking_format".into(),
            Value::String(byo_validate_thinking_syntax(Some(v))?),
        );
    }
    if let Some(v) = fields.get("disabled") {
        let Some(flag) = v.as_bool() else {
            return Err(TailError::value("disabled must be a boolean"));
        };
        validated.insert("disabled".into(), Value::Bool(flag));
    }
    Ok(Value::Object(validated))
}

fn byo_op_redact_provider(payload: &Value) -> TailResult<Value> {
    let mut public = opt_obj(payload, "row").cloned().unwrap_or_default();
    let raw_key = py_str_or_empty(public.remove("api_key").as_ref());
    public.remove("api_key_ciphertext");
    public.remove("owner_user_id");
    public.remove("tenant_id");
    if !raw_key.is_empty() {
        if let Some(hint) = opt_str(payload, "key_hint") {
            public.insert("key_hint".into(), Value::String(hint.to_owned()));
        }
    } else if !public.contains_key("key_hint") {
        public.insert("key_hint".into(), Value::String(String::new()));
    }
    Ok(Value::Object(public))
}

fn byo_op_parse_model_string(payload: &Value) -> TailResult<Value> {
    let raw = match payload.get("model") {
        Some(Value::String(s)) => s.as_str(),
        Some(v) if py_truthy(v) => {
            let owned = py_str(v);
            return Ok(json!({
                "kind": "plain",
                "model_id": py_strip(&owned),
            }));
        }
        _ => {
            return Ok(json!({
                "kind": "plain",
                "model_id": "",
            }));
        }
    };
    if raw.is_empty() || !raw.contains('@') {
        return Ok(json!({
            "kind": "plain",
            "model_id": py_strip(raw),
        }));
    }
    let (name_raw, suffix_raw) = raw.rsplit_once('@').expect("checked contains '@'");
    let name = py_strip(name_raw);
    let suffix = py_strip(suffix_raw);
    if !suffix.starts_with("prov_") {
        return Ok(json!({
            "kind": "plain",
            "model_id": py_strip(raw),
        }));
    }
    if name.is_empty() {
        return Ok(json!({"kind": "invalid"}));
    }
    Ok(json!({
        "kind": "provider",
        "model_id": name,
        "provider_id": suffix,
    }))
}

fn byo_op_plan_resolve(payload: &Value) -> TailResult<Value> {
    let model_val = payload.get("model_str");
    let block_opt = payload
        .get("provider_block")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty());

    let model_str_opt = model_val.and_then(Value::as_str);
    let has_block = block_opt.is_some();
    let has_suffix = model_str_opt.is_some_and(|s| s.contains('@'));

    if has_block && has_suffix {
        return Ok(json!({
            "action": "error",
            "error": "cannot combine `model=\"name@prov_xxx\"` with an inline `provider` block; pick one",
            "status": 400,
        }));
    }

    if let Some(block) = block_opt {
        let mut resolved_model = model_str_opt
            .map(py_strip)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_default();
        if resolved_model.is_empty() {
            resolved_model = py_strip(&py_str_or_empty(block.get("model"))).to_owned();
        }
        if resolved_model.is_empty() {
            return Ok(json!({
                "action": "error",
                "error": "`model` or `provider.model` is required when an inline provider is supplied",
                "status": 400,
            }));
        }
        let url_src = match block.get("base_url") {
            Some(v) if py_truthy(v) => Some(v),
            _ => block.get("endpoint"),
        };
        let url = py_strip(&py_str_or_empty(url_src)).to_owned();
        if url.is_empty() {
            return Ok(json!({
                "action": "error",
                "error": "`provider.base_url` (or `provider.endpoint`) is required",
                "status": 400,
            }));
        }
        let api_key = py_str_or_empty(block.get("api_key"));
        let thinking_format = py_str_or_empty(block.get("thinking_format"));
        let extra_headers = match block.get("extra_headers") {
            Some(v) if py_truthy(v) => v.clone(),
            _ => json!({}),
        };
        return Ok(json!({
            "action": "inline",
            "model_id": resolved_model,
            "url": url,
            "api_key": api_key,
            "thinking_format": thinking_format,
            "extra_headers": extra_headers,
        }));
    }

    if let Some(ms) = model_str_opt.filter(|s| !py_strip(s).is_empty()) {
        return Ok(json!({
            "action": "lookup_string",
            "model_str": ms,
        }));
    }

    Ok(json!({
        "action": "error",
        "error": "`model` is required",
        "status": 400,
    }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Domain 5: model_profiles
// ═══════════════════════════════════════════════════════════════════════════

struct DeclaredRule {
    regex: Regex,
    family: &'static str,
    quality: &'static str,
    roles: &'static [&'static str],
    evidence: &'static str,
    confidence: f64,
}

const ROLES_FRONTIER: &[&str] = &["coder", "critic", "planner", "reviewer", "worker"];
const ROLES_HEAVY: &[&str] = &[
    "analyst",
    "coder",
    "critic",
    "general",
    "planner",
    "researcher",
    "reviewer",
    "worker",
];
const ROLES_LIGHT: &[&str] = &["analyst", "browser", "general", "researcher", "writer"];
const ROLES_FABLE: &[&str] = &["general", "researcher", "writer"];

fn mp_quality_score(quality: &str) -> Option<i64> {
    match quality {
        "unknown" => Some(0),
        "light" => Some(100),
        "standard" => Some(200),
        "heavy" => Some(300),
        "frontier" => Some(400),
        _ => None,
    }
}

fn mp_tier_target(tier: &str) -> Option<i64> {
    match tier {
        "light" => Some(100),
        "standard" => Some(200),
        "heavy" => Some(300),
        _ => None,
    }
}

type DeclaredRuleSpec<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], &'a str, f64);

fn mp_declared_rules() -> &'static [DeclaredRule] {
    static RULES: OnceLock<Vec<DeclaredRule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let specs: &[DeclaredRuleSpec<'_>] = &[
            (
                r"(?i)gpt[-_.]?5[.-]?6[-_.]?sol(?:$|[-_.])",
                "gpt-5.6",
                "frontier",
                ROLES_FRONTIER,
                "provider_catalog",
                1.0,
            ),
            (
                r"(?i)gpt[-_.]?5[.-]?6[-_.]?terra(?:$|[-_.])",
                "gpt-5.6",
                "heavy",
                ROLES_HEAVY,
                "provider_catalog",
                1.0,
            ),
            (
                r"(?i)^gpt-6-luna$",
                "gpt-6",
                "light",
                ROLES_LIGHT,
                "provider_catalog",
                1.0,
            ),
            (
                r"(?i)gpt[-_.]?5[.-]?6[-_.]?luna(?:$|[-_.])",
                "gpt-5.6",
                "light",
                ROLES_LIGHT,
                "provider_catalog",
                1.0,
            ),
            (
                r"(?i)deepseek[-_.]?v4(?:[.-]\d+)?[-_.]?pro(?:$|[-_.])",
                "deepseek-v4",
                "heavy",
                ROLES_HEAVY,
                "vendor_declaration",
                0.95,
            ),
            (
                r"(?i)deepseek[-_.]?v4(?:[.-]\d+)?[-_.]?flash(?:$|[-_.])",
                "deepseek-v4",
                "light",
                ROLES_LIGHT,
                "vendor_declaration",
                0.95,
            ),
            (
                r"(?i)claude[-_.]?opus[-_.]?5(?:$|[-_.])",
                "claude-5",
                "frontier",
                ROLES_FRONTIER,
                "vendor_declaration",
                0.95,
            ),
            (
                r"(?i)(?:claude[-_.]?)?fable[-_.]?5(?:$|[-_.])",
                "claude-5",
                "heavy",
                ROLES_FABLE,
                "vendor_declaration",
                0.95,
            ),
            (
                r"(?i)claude[-_.]?sonnet[-_.]?5(?:$|[-_.])",
                "claude-5",
                "heavy",
                ROLES_HEAVY,
                "vendor_declaration",
                0.95,
            ),
            (
                r"(?i)claude[-_.]?haiku[-_.]?(?:4|5)",
                "claude",
                "light",
                ROLES_LIGHT,
                "vendor_declaration",
                0.95,
            ),
            (
                r"(?i)gemini[-_.]?3(?:[.-]\d+)?[-_.]?pro",
                "gemini-3",
                "heavy",
                ROLES_HEAVY,
                "vendor_declaration",
                0.9,
            ),
            (
                r"(?i)gemini[-_.]?3(?:[.-]\d+)?[-_.]?flash[-_.]?lite",
                "gemini-3",
                "light",
                ROLES_LIGHT,
                "vendor_declaration",
                0.9,
            ),
            (
                r"(?i)gemini[-_.]?3(?:[.-]\d+)?[-_.]?flash",
                "gemini-3",
                "standard",
                ROLES_LIGHT,
                "vendor_declaration",
                0.9,
            ),
            (
                r"(?i)minimax[-_.]?m3(?:$|[-_.])",
                "minimax-m3",
                "heavy",
                ROLES_HEAVY,
                "vendor_declaration",
                0.9,
            ),
            (
                r"(?i)kimi[-_.]?k3(?:$|[-_.])",
                "kimi-k3",
                "heavy",
                ROLES_HEAVY,
                "vendor_declaration",
                0.9,
            ),
            (
                r"(?i)glm[-_.]?5(?:[.-]\d+)?(?:$|[-_.])",
                "glm-5",
                "heavy",
                ROLES_HEAVY,
                "vendor_declaration",
                0.85,
            ),
        ];
        specs
            .iter()
            .map(
                |&(pat, family, quality, roles, evidence, confidence)| DeclaredRule {
                    regex: Regex::new(pat).expect("valid static model profile regex"),
                    family,
                    quality,
                    roles,
                    evidence,
                    confidence,
                },
            )
            .collect()
    })
}

fn mp_infer_family(model_id: &str) -> String {
    let mid = model_id.to_lowercase();
    for rule in mp_declared_rules() {
        if rule.regex.is_match(&mid) {
            return rule.family.to_owned();
        }
    }
    for (family, token) in [
        ("claude", "claude"),
        ("claude", "fable"),
        ("gpt", "gpt"),
        ("deepseek", "deepseek"),
        ("gemini", "gemini"),
        ("qwen", "qwen"),
        ("kimi", "kimi"),
        ("minimax", "minimax"),
        ("glm", "glm"),
        ("doubao", "doubao"),
        ("longcat", "longcat"),
    ] {
        if mid.contains(token) {
            return family.to_owned();
        }
    }
    String::new()
}

fn mp_build_profile_inner(
    model_id: &str,
    provider_id: &str,
    model_entry: Option<&Map<String, Value>>,
) -> (Map<String, Value>, Option<String>) {
    let mut invalid_quality: Option<String> = None;
    let mut profile = Map::new();

    if let Some(raw) = model_entry
        .and_then(|e| e.get("capability_profile"))
        .and_then(Value::as_object)
    {
        let raw_q = py_str_or_empty(raw.get("quality"));
        let mut quality = if raw_q.is_empty() {
            "unknown".to_owned()
        } else {
            raw_q.to_lowercase()
        };
        if mp_quality_score(&quality).is_none() {
            invalid_quality = Some(quality);
            quality = "unknown".to_owned();
        }
        let confidence = match raw.get("confidence") {
            Some(v) if py_truthy(v) => py_float_coerce(v).unwrap_or(0.0).clamp(0.0, 1.0),
            _ => 0.0,
        };
        let roles: Vec<String> = raw
            .get("roles")
            .and_then(Value::as_array)
            .map(|arr| {
                let set: BTreeSet<String> =
                    arr.iter().filter(|x| py_truthy(x)).map(py_str).collect();
                set.into_iter().collect()
            })
            .unwrap_or_default();
        let evidence = {
            let s = py_str_or_empty(raw.get("evidence"));
            if s.is_empty() {
                "operator".to_owned()
            } else {
                s
            }
        };
        let score = mp_quality_score(&quality).unwrap_or(0);
        profile.insert(
            "family".into(),
            Value::String(py_str_or_empty(raw.get("family"))),
        );
        profile.insert("quality".into(), Value::String(quality.clone()));
        profile.insert("qualityScore".into(), json!(score));
        profile.insert("roles".into(), json!(roles));
        profile.insert("evidence".into(), Value::String(evidence));
        profile.insert("confidence".into(), json!(confidence));
        profile.insert(
            "autoSelectable".into(),
            Value::Bool(quality != "unknown" && confidence >= 0.8),
        );
    } else if let Some(rule) = mp_declared_rules()
        .iter()
        .find(|r| r.regex.is_match(model_id))
    {
        profile.insert("family".into(), Value::String(rule.family.to_owned()));
        profile.insert("quality".into(), Value::String(rule.quality.to_owned()));
        profile.insert(
            "qualityScore".into(),
            json!(mp_quality_score(rule.quality).unwrap_or(0)),
        );
        profile.insert("roles".into(), json!(rule.roles));
        profile.insert("evidence".into(), Value::String(rule.evidence.to_owned()));
        profile.insert("confidence".into(), json!(rule.confidence));
        profile.insert("autoSelectable".into(), Value::Bool(rule.confidence >= 0.8));
    } else {
        profile.insert("family".into(), Value::String(mp_infer_family(model_id)));
        profile.insert("quality".into(), Value::String("unknown".into()));
        profile.insert("qualityScore".into(), json!(0));
        profile.insert("roles".into(), json!([]));
        profile.insert(
            "evidence".into(),
            Value::String(if model_id.is_empty() {
                "unknown".into()
            } else {
                "name_only".into()
            }),
        );
        profile.insert("confidence".into(), json!(0.0));
        profile.insert("autoSelectable".into(), Value::Bool(false));
    }

    profile.insert("modelId".into(), Value::String(model_id.to_owned()));
    profile.insert("providerId".into(), Value::String(provider_id.to_owned()));
    (profile, invalid_quality)
}

fn mp_op_infer_family(payload: &Value) -> TailResult<Value> {
    let model_id = get_str(payload, "model_id");
    Ok(Value::String(mp_infer_family(model_id)))
}

fn mp_op_build_profile(payload: &Value) -> TailResult<Value> {
    let model_id = get_str(payload, "model_id");
    let provider_id = get_str(payload, "provider_id");
    let model_entry = opt_obj(payload, "model_entry");
    let (profile, invalid_quality) = mp_build_profile_inner(model_id, provider_id, model_entry);
    Ok(json!({
        "profile": Value::Object(profile),
        "invalid_quality": invalid_quality,
    }))
}

fn mp_price_snapshot_inner(
    info: Option<&Map<String, Value>>,
    fallback_cost: Option<&Value>,
    usd_cny_rate: Option<f64>,
) -> Value {
    let unknown = || {
        json!({
            "known": false,
            "blendedUsdPerMTok": Value::Null,
            "source": "unknown",
        })
    };

    let empty = Map::new();
    let info_map = info.unwrap_or(&empty);
    let (inp, out, currency) = match info_map.get("selectedTier").and_then(Value::as_object) {
        Some(selected) => {
            let c = py_str_or_empty(selected.get("currency"));
            let currency = if !c.is_empty() {
                c
            } else {
                let ic = py_str_or_empty(info_map.get("currency"));
                if !ic.is_empty() {
                    ic
                } else {
                    "USD".to_owned()
                }
            };
            (selected.get("input"), selected.get("output"), currency)
        }
        None => {
            let ic = py_str_or_empty(info_map.get("currency"));
            let currency = if !ic.is_empty() { ic } else { "USD".to_owned() };
            (info_map.get("input"), info_map.get("output"), currency)
        }
    };

    let strict_price_num = |v: &Value| -> Option<f64> {
        if v.is_boolean() {
            return None;
        }
        let f = py_float_coerce(v)?;
        if f.is_finite() && f >= 0.0 {
            Some(f)
        } else {
            None
        }
    };

    if let (Some(iv), Some(ov)) = (inp, out) {
        if !iv.is_null() && !ov.is_null() {
            let unit_ok = match info_map.get("unit") {
                None => true,
                Some(Value::String(u)) => u == "per_million_tokens",
                _ => false,
            };
            let pricing_src = info_map
                .get("_pricingSource")
                .and_then(Value::as_str)
                .unwrap_or("");
            let src_ok = !matches!(pricing_src, "default_estimate" | "qwen_default_estimate");
            let curr_up = currency.to_uppercase();
            let curr_ok = matches!(curr_up.as_str(), "USD" | "CNY");

            if unit_ok && src_ok && curr_ok {
                if let (Some(i_f), Some(o_f)) = (strict_price_num(iv), strict_price_num(ov)) {
                    let mut blended = i_f / 2.0 + o_f / 2.0;
                    let mut ok = true;
                    if curr_up == "CNY" {
                        match usd_cny_rate {
                            Some(rate) if rate.is_finite() && rate > 0.0 => {
                                blended /= rate;
                            }
                            _ => ok = false,
                        }
                    }
                    if ok && blended.is_finite() {
                        let source = {
                            let s = py_str_or_empty(info_map.get("_pricingSource"));
                            if s.is_empty() {
                                "model_entry".to_owned()
                            } else {
                                s
                            }
                        };
                        return json!({
                            "known": true,
                            "blendedUsdPerMTok": py_round(blended, 9),
                            "source": source,
                        });
                    }
                }
            }
        }
    }

    if !info_map.is_empty() {
        return unknown();
    }

    if let Some(fb) = fallback_cost.filter(|v| !v.is_null() && !v.is_boolean()) {
        if let Some(f) = py_float_coerce(fb) {
            let amount = f * 1000.0;
            if amount.is_finite() && amount >= 0.0 {
                return json!({
                    "known": true,
                    "blendedUsdPerMTok": py_round(amount, 9),
                    "source": "catalog_blended_estimate",
                });
            }
        }
    }
    unknown()
}

fn mp_op_price_snapshot(payload: &Value) -> TailResult<Value> {
    let info = opt_obj(payload, "info");
    let fallback_cost = payload.get("fallback_cost");
    let usd_cny_rate = payload
        .get("usd_cny_rate")
        .filter(|v| !v.is_boolean() && !v.is_null())
        .and_then(py_float_coerce);
    Ok(mp_price_snapshot_inner(info, fallback_cost, usd_cny_rate))
}

fn mp_op_extract_provider_entries(payload: &Value) -> TailResult<Value> {
    let providers = opt_arr(payload, "providers").unwrap_or(&[]);
    let provider_id_filter = get_str(payload, "provider_id");
    let mut entries: Vec<Value> = Vec::new();
    for prov_val in providers {
        let Some(provider) = prov_val.as_object() else {
            continue;
        };
        if provider.get("enabled") == Some(&Value::Bool(false)) {
            continue;
        }
        let pid_src = match provider.get("id") {
            Some(v) if py_truthy(v) => Some(v),
            _ => provider.get("brand"),
        };
        let pid = py_str_or_empty(pid_src);
        if !provider_id_filter.is_empty() && pid != provider_id_filter {
            continue;
        }
        let Some(models) = provider.get("models").and_then(Value::as_array) else {
            continue;
        };
        for entry_val in models {
            let Some(entry) = entry_val.as_object() else {
                continue;
            };
            if entry.get("enabled") == Some(&Value::Bool(false)) {
                continue;
            }
            entries.push(json!([pid, Value::Object(entry.clone())]));
        }
    }
    Ok(Value::Array(entries))
}

fn mp_op_project_routing_document(payload: &Value) -> TailResult<Value> {
    let document =
        opt_obj(payload, "document").ok_or_else(|| TailError::value("missing document object"))?;
    let empty_map = Map::new();
    let aa_scores = opt_obj(payload, "aa_scores").unwrap_or(&empty_map);
    let owner_user_id = opt_i64(payload, "owner_user_id")
        .ok_or_else(|| TailError::value("missing owner_user_id"))?;
    let tenant_id = payload.get("tenant_id").cloned().unwrap_or(Value::Null);
    let revision = opt_i64(payload, "revision").unwrap_or(0);

    let providers: HashSet<String> = document
        .get("providers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    row.get("provider_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();

    let accesses: HashMap<String, &Map<String, Value>> = document
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let obj = row.as_object()?;
                    if obj.get("enabled") != Some(&Value::Bool(true)) {
                        return None;
                    }
                    let id = obj.get("provider_access_id")?.as_str()?.to_owned();
                    Some((id, obj))
                })
                .collect()
        })
        .unwrap_or_default();

    let models: HashMap<ModelRefKey, &Map<String, Value>> = document
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let obj = row.as_object()?;
                    let cid = obj
                        .get("creator_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let mid = obj
                        .get("model_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    Some(((cid, mid), obj))
                })
                .collect()
        })
        .unwrap_or_default();

    let live_offerings: HashSet<String> = document
        .get("deployments")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    row.get("offering_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();

    let mut projected: Vec<Value> = Vec::new();
    if let Some(offerings) = document.get("offerings").and_then(Value::as_array) {
        for offering_val in offerings {
            let Some(offering) = offering_val.as_object() else {
                continue;
            };
            let access_id = offering
                .get("provider_access_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(&access) = accesses.get(access_id) else {
                continue;
            };
            let offering_id = offering
                .get("offering_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if offering.get("enabled") != Some(&Value::Bool(true))
                || offering.get("stale") == Some(&Value::Bool(true))
                || !live_offerings.contains(offering_id)
            {
                continue;
            }
            let provider_id = py_str(access.get("provider_id").unwrap_or(&Value::Null));
            if !providers.contains(&provider_id) {
                continue;
            }
            let model_ref = offering.get("model").and_then(Value::as_object);
            let ref_cid = model_ref
                .and_then(|m| m.get("creator_id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let ref_mid = model_ref
                .and_then(|m| m.get("model_id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let official = models.get(&(ref_cid.clone(), ref_mid)).copied();

            let model_id_raw = official
                .and_then(|o| o.get("model_id"))
                .filter(|v| py_truthy(v))
                .or_else(|| offering.get("pending_model_id").filter(|v| py_truthy(v)));
            let model_id = py_strip(&py_str_or_empty(model_id_raw)).to_owned();
            if model_id.is_empty() {
                continue;
            }

            let caps = offering
                .get("capabilities")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let context_window = offering
                .get("context_window")
                .cloned()
                .unwrap_or(Value::Null);
            let identity_state = offering
                .get("identity_state")
                .cloned()
                .unwrap_or(Value::Null);
            let creator_id_val = model_ref
                .and_then(|m| m.get("creator_id"))
                .cloned()
                .unwrap_or(Value::Null);

            let mut entry = Map::new();
            entry.insert("model_id".into(), Value::String(model_id));
            entry.insert("capabilities".into(), Value::Array(caps));
            entry.insert("context_window".into(), context_window);
            entry.insert(
                "provenance".into(),
                json!({
                    "source": "model_routing_v2",
                    "ownerUserId": owner_user_id,
                    "tenantId": tenant_id,
                    "revision": revision,
                    "providerAccessId": access.get("provider_access_id").cloned().unwrap_or(Value::Null),
                    "offeringId": offering.get("offering_id").cloned().unwrap_or(Value::Null),
                    "creatorId": creator_id_val,
                    "identityState": identity_state,
                    "contextSource": "offering",
                    "credentialsVerified": false,
                }),
            );
            if let Some(off) = official {
                let oc = py_str(off.get("creator_id").unwrap_or(&Value::Null));
                let om = py_str(off.get("model_id").unwrap_or(&Value::Null));
                let score_key = format!("{oc}::{om}");
                let score_val = aa_scores
                    .get(&score_key)
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                entry.insert("aa_scores".into(), score_val);
            }
            if let Some(pricing) = offering.get("actual_pricing").and_then(Value::as_object) {
                entry.insert("pricing".into(), Value::Object(pricing.clone()));
            }
            projected.push(json!([provider_id, Value::Object(entry)]));
        }
    }

    Ok(Value::Array(projected))
}

fn mp_op_build_catalog_profiles(payload: &Value) -> TailResult<Value> {
    let items = opt_arr(payload, "items").unwrap_or(&[]);
    let usd_cny_rate = payload
        .get("usd_cny_rate")
        .filter(|v| !v.is_boolean() && !v.is_null())
        .and_then(py_float_coerce);

    let mut out = Vec::with_capacity(items.len());
    let mut warnings: Vec<Value> = Vec::new();

    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let pid = obj.get("provider_id").and_then(Value::as_str).unwrap_or("");
        let Some(entry) = obj.get("entry").and_then(Value::as_object) else {
            continue;
        };
        let model_id = py_strip(&py_str_or_empty(entry.get("model_id"))).to_owned();
        if model_id.is_empty() {
            continue;
        }
        let caps: Vec<String> = entry
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|arr| {
                let set: BTreeSet<String> =
                    arr.iter().filter(|x| py_truthy(x)).map(py_str).collect();
                set.into_iter().collect()
            })
            .unwrap_or_default();
        if !caps.iter().any(|c| c == "text") {
            continue;
        }

        let (mut profile, invalid_q) = mp_build_profile_inner(&model_id, pid, Some(entry));
        if let Some(q) = invalid_q {
            warnings.push(json!({"model_id": model_id, "quality": q}));
        }

        let evidence = profile
            .get("evidence")
            .and_then(Value::as_str)
            .unwrap_or("");
        let profile_source = if entry
            .get("capability_profile")
            .is_some_and(Value::is_object)
        {
            "explicit_capability_profile"
        } else if matches!(evidence, "vendor_declaration" | "provider_catalog") {
            "maintained_declared_rule"
        } else {
            "unqualified"
        };

        let window_val = match entry.get("context_window").and_then(strict_int) {
            Some(w) if w > 0 => json!(w),
            _ => Value::Null,
        };

        let price_info = obj
            .get("pricing_info")
            .and_then(Value::as_object)
            .or_else(|| entry.get("pricing").and_then(Value::as_object));
        let price = mp_price_snapshot_inner(price_info, entry.get("cost"), usd_cny_rate);

        let aa_scores = entry
            .get("aa_scores")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let provenance = entry
            .get("provenance")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("source".into(), Value::String("fixture".into()));
                m.insert("credentialsVerified".into(), Value::Bool(false));
                m
            });
        let declared_pricing = entry
            .get("pricing")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        profile.insert("capabilities".into(), json!(caps));
        profile.insert(
            "profileSource".into(),
            Value::String(profile_source.to_owned()),
        );
        profile.insert("price".into(), price);
        profile.insert("enabled".into(), Value::Bool(true));
        profile.insert("aaScores".into(), Value::Object(aa_scores));
        profile.insert("contextWindow".into(), window_val);
        profile.insert("provenance".into(), Value::Object(provenance));
        profile.insert("declaredPricing".into(), Value::Object(declared_pricing));

        out.push(Value::Object(profile));
    }

    Ok(json!({
        "profiles": out,
        "warnings": warnings,
    }))
}

#[derive(PartialEq)]
struct CandidateKey {
    not_measured: bool,
    measured_scores: Vec<f64>,
    neg_quality: i64,
    price_unknown: u8,
    blended: f64,
    not_is_parent: bool,
    provider_id: String,
    model_id: String,
}

impl Eq for CandidateKey {}

impl PartialOrd for CandidateKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CandidateKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.not_measured
            .cmp(&other.not_measured)
            .then_with(|| {
                for (a, b) in self.measured_scores.iter().zip(&other.measured_scores) {
                    let ord = a.total_cmp(b);
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                }
                self.measured_scores.len().cmp(&other.measured_scores.len())
            })
            .then_with(|| self.neg_quality.cmp(&other.neg_quality))
            .then_with(|| self.price_unknown.cmp(&other.price_unknown))
            .then_with(|| self.blended.total_cmp(&other.blended))
            .then_with(|| self.not_is_parent.cmp(&other.not_is_parent))
            .then_with(|| self.provider_id.cmp(&other.provider_id))
            .then_with(|| self.model_id.cmp(&other.model_id))
    }
}

fn mp_candidate_key(profile: &Map<String, Value>, role: &str, parent_model: &str) -> CandidateKey {
    let quality = profile
        .get("qualityScore")
        .filter(|v| py_truthy(v))
        .and_then(py_int_coerce)
        .unwrap_or(0);
    let price = profile.get("price").and_then(Value::as_object);
    let price_known = price.and_then(|p| p.get("known")).is_some_and(py_truthy);
    let blended = if price_known {
        price
            .and_then(|p| p.get("blendedUsdPerMTok"))
            .filter(|v| !v.is_null())
            .and_then(py_float_coerce)
            .unwrap_or(f64::INFINITY)
    } else {
        f64::INFINITY
    };
    let model_id = profile
        .get("modelId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let provider_id = profile
        .get("providerId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let is_parent = model_id == parent_model;

    let metrics: &[&str] = match role {
        "coder" | "reviewer" | "critic" | "worker" => &["coding", "intelligence"],
        "browser" => &["agentic", "intelligence"],
        _ => &["intelligence"],
    };
    let evidence = profile.get("aaScores").and_then(Value::as_object);
    let exact_match = evidence
        .and_then(|e| e.get("match"))
        .and_then(Value::as_str)
        == Some("exact");

    let mut parsed_scores = Vec::with_capacity(metrics.len());
    let mut all_valid = exact_match;
    if all_valid {
        for &metric in metrics {
            let score = evidence
                .and_then(|e| e.get(metric))
                .filter(|v| !v.is_boolean() && !v.is_null())
                .and_then(|v| v.as_f64())
                .filter(|f| f.is_finite());
            match score {
                Some(s) => parsed_scores.push(-s),
                None => {
                    all_valid = false;
                    break;
                }
            }
        }
    }
    let measured_scores = if all_valid {
        parsed_scores
    } else {
        vec![0.0; metrics.len()]
    };

    CandidateKey {
        not_measured: !all_valid,
        measured_scores,
        neg_quality: -quality,
        price_unknown: if price_known { 0 } else { 1 },
        blended,
        not_is_parent: !is_parent,
        provider_id,
        model_id,
    }
}

fn mp_op_select_for_tier(payload: &Value) -> TailResult<Value> {
    let tier = get_str(payload, "tier");
    let parent_model = get_str(payload, "parent_model");
    let role = get_str(payload, "role");

    let Some(target) = mp_tier_target(tier) else {
        return Ok(json!({
            "resolved": parent_model,
            "chosen": Value::Null,
            "reason": "invalid_tier",
        }));
    };
    if !parent_model.is_empty() {
        return Ok(json!({
            "resolved": parent_model,
            "chosen": Value::Null,
            "reason": "inherit_parent",
        }));
    }
    if get_bool(payload, "preflight", false) {
        return Ok(json!({
            "resolved": "",
            "chosen": Value::Null,
            "reason": "need_profiles",
        }));
    }

    let profiles = opt_arr(payload, "profiles").unwrap_or(&[]);
    let mut best: Option<(CandidateKey, &Map<String, Value>)> = None;

    for p_val in profiles {
        let Some(p) = p_val.as_object() else {
            continue;
        };
        if !p.get("autoSelectable").is_some_and(py_truthy) {
            continue;
        }
        let q = p
            .get("qualityScore")
            .filter(|v| py_truthy(v))
            .and_then(py_int_coerce)
            .unwrap_or(0);
        if q < target {
            continue;
        }
        if !role.is_empty() {
            let has_role = p
                .get("roles")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|r| r.as_str() == Some(role)));
            if !has_role {
                continue;
            }
        }
        let key = mp_candidate_key(p, role, parent_model);
        let replace = match &best {
            None => true,
            Some((best_key, _)) => key < *best_key,
        };
        if replace {
            best = Some((key, p));
        }
    }

    match best {
        None => Ok(json!({
            "resolved": parent_model,
            "chosen": Value::Null,
            "reason": "no_candidate",
        })),
        Some((_, chosen)) => {
            let model_id = chosen
                .get("modelId")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_else(|| parent_model.to_owned());
            Ok(json!({
                "resolved": model_id,
                "chosen": Value::Object(chosen.clone()),
                "reason": "selected",
            }))
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  Unit Tests
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn op_names_match_dispatch_and_prefixes() {
        let mut st = State::default();
        let mut seen = HashSet::new();
        for &op in OP_NAMES {
            assert!(seen.insert(op), "duplicate op {op}");
            assert!(
                op.starts_with("context_limits.")
                    || op.starts_with("rate_limit.")
                    || op.starts_with("api_keys.")
                    || op.starts_with("byo.")
                    || op.starts_with("model_profiles."),
                "bad prefix for op {op}"
            );
            assert!(
                dispatch(&mut st, op, &json!({})).is_some(),
                "op {op} listed in OP_NAMES not handled by dispatch"
            );
        }
        assert!(dispatch(&mut st, "unknown.op", &json!({})).is_none());
    }

    #[test]
    fn context_limits_key_sanitize_fold_prune_and_selfheal() {
        let mut st = State::default();
        assert_eq!(
            dispatch(
                &mut st,
                "context_limits.key",
                &json!({"provider_id": "sankuai", "model": "deepseek-v4-pro"})
            )
            .unwrap()
            .unwrap(),
            json!("sankuai::deepseek-v4-pro")
        );
        let too_long = format!("{}::m", "p".repeat(257));
        let sanitized = dispatch(
            &mut st,
            "context_limits.sanitize_state",
            &json!({
                "limits": {
                    too_long: 100000,
                    "gw_anthropic::claude-opus-5": "1110553",
                    "gw::kimi-k3": 383727,
                },
                "meta": {
                    "gw_anthropic::claude-opus-5": {"ts": 200.0, "source": "expand", "strikes": 0},
                    "gw::kimi-k3": {"ts": "bad", "source": "expand", "strikes": 99},
                    "gw_anthropic::ghost": {"ts": 5.0, "source": "expand", "strikes": 0},
                },
                "mapping": {"gw_anthropic": "gw"},
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(sanitized["changed"], true);
        assert_eq!(sanitized["limits"]["gw::claude-opus-5"], 1110553);
        assert_eq!(sanitized["limits"]["gw::kimi-k3"], 383727);
        assert!(sanitized["meta"].get("gw::ghost").is_none());
        assert_eq!(sanitized["meta"]["gw::kimi-k3"]["ts"], 0.0);
        assert_eq!(sanitized["meta"]["gw::kimi-k3"]["strikes"], 0);

        // Two-strike big drop gate + expand floor-only resolution
        let s1 = dispatch(
            &mut st,
            "context_limits.plan_shrink",
            &json!({
                "provider_id": "sankuai",
                "model": "deepseek-v4-pro",
                "reported_tokens": 210819,
                "preset_limit": 1_000_000,
                "now": 1000.0,
                "learned": {},
                "meta": {},
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(s1["action"], "hold_strike");
        assert_eq!(s1["strikes"], 1);

        let s2 = dispatch(
            &mut st,
            "context_limits.plan_shrink",
            &json!({
                "provider_id": "sankuai",
                "model": "deepseek-v4-pro",
                "reported_tokens": 210819,
                "preset_limit": 1_000_000,
                "now": 1100.0,
                "learned": {},
                "meta": {"sankuai::deepseek-v4-pro": s1["new_meta"]},
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(s2["action"], "persist");
        assert_eq!(s2["new_limit"], 200278);

        // Expand below preset stays pinned at preset
        let resolved = dispatch(
            &mut st,
            "context_limits.lookup_eval",
            &json!({
                "provider_id": "sankuai",
                "model": "kimi-k3",
                "now": 5000.0,
                "shrink_ttl_sec": 604800.0,
                "static_limit": 1_000_000,
                "learned": {"sankuai::kimi-k3": 383727},
                "meta": {"sankuai::kimi-k3": {"ts": 1000.0, "source": "expand", "strikes": 0}},
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(resolved["resolved"], 1_000_000);
    }

    #[test]
    fn rate_limit_buckets_and_memory_store_work() {
        let mut st = State::default();
        let created = dispatch(
            &mut st,
            "rate_limit.memory_store_create",
            &json!({"bucket_capacity": 2, "event_capacity": 3}),
        )
        .unwrap()
        .unwrap();
        let hid = created["handle_id"].as_u64().unwrap();

        let r1 = dispatch(
            &mut st,
            "rate_limit.memory_store_record_and_check",
            &json!({"handle_id": hid, "endpoint": "/a", "ip": "1.1.1.1", "limit": 2, "per_seconds": 60, "now": 10.0}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(r1, json!({"allowed": true, "count": 1}));

        let r2 = dispatch(
            &mut st,
            "rate_limit.memory_store_record_and_check",
            &json!({"handle_id": hid, "endpoint": "/a", "ip": "1.1.1.1", "limit": 2, "per_seconds": 60, "now": 11.0}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(r2, json!({"allowed": true, "count": 2}));

        let r3 = dispatch(
            &mut st,
            "rate_limit.memory_store_record_and_check",
            &json!({"handle_id": hid, "endpoint": "/a", "ip": "1.1.1.1", "limit": 2, "per_seconds": 60, "now": 12.0}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(r3, json!({"allowed": false, "count": 2}));

        let stats = dispatch(
            &mut st,
            "rate_limit.memory_store_stats",
            &json!({"handle_id": hid}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(stats["events"], 2);
        assert_eq!(stats["buckets"], 1);

        dispatch(
            &mut st,
            "rate_limit.memory_store_drop",
            &json!({"handle_id": hid}),
        )
        .unwrap()
        .unwrap();
        assert!(st.memory_stores.is_empty());

        // TPD retry-after infinite handling
        let inf = dispatch(
            &mut st,
            "rate_limit.retry_after",
            &json!({"tokens": 2.0, "n": 6.0, "refill_rate": 0.0}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(inf["infinite"], true);
    }

    #[test]
    fn api_keys_transport_mint_update_and_touch_work() {
        let mut st = State::default();
        // Explicit invalid Bearer beats x-api-key
        let sel = dispatch(
            &mut st,
            "api_keys.select_credential",
            &json!({
                "authorization": "Bearer unknown",
                "x_api_key": "tofu_live_key",
                "cookie": "tofu_admin_cookie",
                "query": "tofu_live_query",
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(sel, json!({"token": "unknown", "source": "header"}));

        // Update cannot escalate live key to admin
        let upd = dispatch(
            &mut st,
            "api_keys.prepare_update",
            &json!({
                "existing": {"scopes": ["chat"], "name": "live"},
                "fields": {"scopes": ["chat", "tasks", "admin"]},
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(upd["updates"]["scopes"], json!(["chat", "tasks"]));

        // Install secret validation rejects short secret with BadRequest(field='secret')
        let err = dispatch(
            &mut st,
            "api_keys.validate_install_secret",
            &json!({"secret": "tofu_admin_1234"}),
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(err.error_type, "BadRequest");
        assert_eq!(err.extra.get("field"), Some(&json!("secret")));

        // Audit touch LRU reserve & suppress
        let t1 = dispatch(
            &mut st,
            "api_keys.touch_reserve",
            &json!({"credential_id": "c1", "last_used_at": null, "now": 1000.0, "monotonic_now": 100.0, "interval_s": 60.0}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(t1["should_touch"], true);
        let t2 = dispatch(
            &mut st,
            "api_keys.touch_reserve",
            &json!({"credential_id": "c1", "last_used_at": null, "now": 1000.0, "monotonic_now": 101.0, "interval_s": 60.0}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(t2["should_touch"], false);
    }

    #[test]
    fn byo_egress_and_model_parsing_work() {
        let mut st = State::default();
        // Metadata IPs always denied
        for ip in [
            "169.254.169.254",
            "100.100.100.200",
            "fd00:ec2::254",
            "0.0.0.0",
        ] {
            let res = dispatch(
                &mut st,
                "byo.egress_check_ips",
                &json!({"host": ip, "ips": [ip], "block_loopback_raw": "", "block_private_raw": ""}),
            )
            .unwrap()
            .unwrap();
            assert_eq!(res["allowed"], false, "expected {ip} to be denied");
        }
        // RFC 6598 shared space allowed by default, blocked under TOFU_BYO_BLOCK_PRIVATE
        let shared_ok = dispatch(
            &mut st,
            "byo.egress_check_ips",
            &json!({"host": "100.101.102.103", "ips": ["100.101.102.103"], "block_loopback_raw": "", "block_private_raw": ""}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(shared_ok["allowed"], true);
        let shared_blocked = dispatch(
            &mut st,
            "byo.egress_check_ips",
            &json!({"host": "100.101.102.103", "ips": ["100.101.102.103"], "block_loopback_raw": "", "block_private_raw": "1"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(shared_blocked["allowed"], false);
        assert!(shared_blocked["reason"]
            .as_str()
            .unwrap()
            .contains("private"));

        // Model string parsing
        let parsed = dispatch(
            &mut st,
            "byo.parse_model_string",
            &json!({"model": "deepseek-v4-pro@prov_abc123"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            parsed,
            json!({"kind": "provider", "model_id": "deepseek-v4-pro", "provider_id": "prov_abc123"})
        );
    }

    #[test]
    fn model_profiles_declared_pricing_and_selection_work() {
        let mut st = State::default();
        let sol = dispatch(
            &mut st,
            "model_profiles.build_profile",
            &json!({"model_id": "gpt-5.6-sol", "provider_id": ""}),
        )
        .unwrap()
        .unwrap()["profile"]
            .clone();
        assert_eq!(sol["family"], "gpt-5.6");
        assert_eq!(sol["qualityScore"], 400);
        assert_eq!(sol["autoSelectable"], true);

        let ds = dispatch(
            &mut st,
            "model_profiles.build_profile",
            &json!({"model_id": "deepseek-v4.1-flash-1017", "provider_id": ""}),
        )
        .unwrap()
        .unwrap()["profile"]
            .clone();
        assert_eq!(ds["family"], "deepseek-v4");
        assert_eq!(ds["quality"], "light");

        let selected = dispatch(
            &mut st,
            "model_profiles.select_for_tier",
            &json!({
                "tier": "heavy",
                "role": "coder",
                "parent_model": "",
                "profiles": [
                    {"modelId": "cheap", "qualityScore": 300, "roles": ["coder"], "autoSelectable": true,
                     "aaScores": {"match": "exact", "coding": 20, "intelligence": 50},
                     "price": {"known": true, "blendedUsdPerMTok": 0.1}},
                    {"modelId": "strong", "qualityScore": 300, "roles": ["coder"], "autoSelectable": true,
                     "aaScores": {"match": "exact", "coding": 60, "intelligence": 50},
                     "price": {"known": true, "blendedUsdPerMTok": 5.0}},
                ]
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected["resolved"], "strong");
    }

    #[test]
    fn context_limits_ttl_expiry_and_pending_fold_and_prune() {
        let mut st = State::default();
        // Expired shrink lazily drops
        let exp = dispatch(
            &mut st,
            "context_limits.lookup_eval",
            &json!({
                "provider_id": "p",
                "model": "m",
                "now": 900_000.0,
                "shrink_ttl_sec": 604_800.0,
                "static_limit": 1_000_000,
                "learned": {"p::m": 200_000},
                "meta": {"p::m": {"ts": 100_000.0, "source": "shrink", "strikes": 0}},
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(exp["expired"], true);
        assert_eq!(exp["resolved"], 1_000_000);

        // Pending-only strike folds onto destination learned entry preserving provenance
        let folded = dispatch(
            &mut st,
            "context_limits.fold_namespaces",
            &json!({
                "limits": {"acct::m": 500_000},
                "meta": {
                    "acct::m": {"ts": 100.0, "source": "expand", "strikes": 0},
                    "face::m": {"ts": 250.0, "source": "pending", "strikes": 1, "pending": 150_000},
                },
                "mapping": {"face": "acct"},
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(folded["changed"], true);
        assert_eq!(folded["meta"]["acct::m"]["source"], "expand");
        assert_eq!(folded["meta"]["acct::m"]["strikes"], 1);
        assert_eq!(folded["meta"]["acct::m"]["pending"], 150_000);
        assert_eq!(folded["meta"]["acct::m"]["pending_ts"], 250.0);

        // Shared capacity pruning keeps newest learned + pending-only rows
        let pruned = dispatch(
            &mut st,
            "context_limits.prune_state",
            &json!({
                "limits": {"old": 100_000, "mid": 200_000, "new": 300_000},
                "meta": {
                    "old": {"ts": 1.0, "source": "expand", "strikes": 0},
                    "mid": {"ts": 2.0, "source": "expand", "strikes": 0},
                    "new": {"ts": 3.0, "source": "expand", "strikes": 0},
                    "pend": {"ts": 4.0, "source": "pending", "strikes": 1, "pending": 400_000},
                },
                "max_entries": 2,
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(pruned["changed"], true);
        assert_eq!(pruned["limits"], json!({"new": 300_000}));
        assert!(pruned["meta"].get("pend").is_some());
        assert!(pruned["meta"].get("old").is_none());
    }

    #[test]
    fn rate_limit_lru_evictions_redis_tx_and_backend_selection() {
        let mut st = State::default();
        let hid = dispatch(
            &mut st,
            "rate_limit.memory_store_create",
            &json!({"bucket_capacity": 2, "event_capacity": 2}),
        )
        .unwrap()
        .unwrap()["handle_id"]
            .as_u64()
            .unwrap();
        // Fill 2 buckets (1 event each) -> third bucket evicts oldest bucket
        for ip in ["1.1.1.1", "2.2.2.2", "3.3.3.3"] {
            let r = dispatch(
                &mut st,
                "rate_limit.memory_store_record_and_check",
                &json!({"handle_id": hid, "endpoint": "/x", "ip": ip, "limit": 5, "per_seconds": 60, "now": 10.0}),
            )
            .unwrap()
            .unwrap();
            assert_eq!(r["allowed"], true);
        }
        let stats = dispatch(
            &mut st,
            "rate_limit.memory_store_stats",
            &json!({"handle_id": hid}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(stats["bucket_capacity_evictions"], 1);
        assert_eq!(stats["buckets"], 2);
        dispatch(
            &mut st,
            "rate_limit.memory_store_drop",
            &json!({"handle_id": hid}),
        )
        .unwrap()
        .unwrap();

        // Redis bucket skip when missing and capacity is None
        let skip = dispatch(
            &mut st,
            "rate_limit.redis_bucket_transition",
            &json!({"op": "consume_force", "data": {}, "capacity": null, "refill_rate": null, "n": 10.0, "now": 100.0}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(skip["skip"], true);

        // Redis bucket refund clamps to capacity
        let refd = dispatch(
            &mut st,
            "rate_limit.redis_bucket_transition",
            &json!({"op": "refund", "data": {"cap": "10.0", "rate": "1.0", "tok": "8.0", "ts": "100.0"}, "capacity": 10.0, "refill_rate": 1.0, "n": 5.0, "now": 100.0}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(refd["tokens"], 10.0);

        // Retry backoff doubles and caps
        let bo = dispatch(
            &mut st,
            "rate_limit.retry_backoff",
            &json!({"now": 100.0, "retry_delay": 20.0, "retry_max": 30.0, "last_warn_at": 0.0, "warn_interval": 30.0}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(bo["next_delay"], 30.0);
        assert_eq!(bo["should_warn"], true);

        // Distributed backend selection
        let sel = dispatch(
            &mut st,
            "rate_limit.select_backend",
            &json!({"kind": "token_bucket", "deployment_mode": "distributed", "explicit": "", "redis_url": "rediss://cache:6379/0"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(sel["desired"], "redis");
        assert_eq!(sel["fail_open"], false);
    }

    #[test]
    fn api_keys_mint_validation_and_context_bounds() {
        let mut st = State::default();
        // Account identity without owner fails
        let ctx_err = dispatch(
            &mut st,
            "api_keys.validate_context",
            &json!({"owner_user_id": null, "account_user_id": "acct-1", "tenant_id": null}),
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(ctx_err.error_type, "ValueError");

        // Mint produces expected prefix & sha256 hash
        let minted = dispatch(
            &mut st,
            "api_keys.prepare_mint",
            &json!({
                "name": "  ci-bot  ",
                "storage_operation": "credential.create",
                "scopes": ["chat", "bogus"],
                "owner_user_id": 1,
                "rand_token_hex": "0123456789abcdef0123456789abcdef",
                "rand_id_hex": "deadbeefcafebabe",
                "created_at": 1000.0,
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(minted["key_id"], "k_deadbeefcafebabe");
        assert_eq!(minted["scopes"], json!(["chat"]));
        assert_eq!(minted["dropped_scopes"], json!(["bogus"]));
        assert!(minted["plaintext"]
            .as_str()
            .unwrap()
            .starts_with("tofu_live_"));

        // Touch interval clamps bounds
        let ti = dispatch(&mut st, "api_keys.touch_interval", &json!({"raw": "5"}))
            .unwrap()
            .unwrap();
        assert_eq!(ti["interval_s"], 15.0);
    }

    #[test]
    fn byo_egress_ipv4_mapped_and_subscription_origin_and_resolve_plan() {
        let mut st = State::default();
        // IPv4-mapped metadata IP blocked
        let mapped = dispatch(
            &mut st,
            "byo.egress_check_ips",
            &json!({"host": "evil.example", "ips": ["::ffff:169.254.169.254"], "block_loopback_raw": "", "block_private_raw": ""}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(mapped["allowed"], false);

        // Userinfo or non-443 port disqualifies subscription origin
        let u1 = dispatch(
            &mut st,
            "byo.egress_parse_url",
            &json!({"url": "https://user@chatgpt.com/v1", "allow_hosts_raw": ""}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(u1["eligible_subscription_origin"], false);
        let u2 = dispatch(
            &mut st,
            "byo.egress_parse_url",
            &json!({"url": "https://chatgpt.com/backend-api/codex", "allow_hosts_raw": ""}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(u2["eligible_subscription_origin"], true);

        // Combined provider block + @prov suffix rejected
        let conflict = dispatch(
            &mut st,
            "byo.plan_resolve",
            &json!({"model_str": "m@prov_1", "provider_block": {"base_url": "http://127.0.0.1:8000"}}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(conflict["action"], "error");
        assert_eq!(conflict["status"], 400);
    }

    #[test]
    fn model_profiles_pricing_cny_and_routing_projection() {
        let mut st = State::default();
        let cny = dispatch(
            &mut st,
            "model_profiles.price_snapshot",
            &json!({
                "info": {"input": 7.0, "output": 7.0, "currency": "CNY", "unit": "per_million_tokens"},
                "fallback_cost": null,
                "usd_cny_rate": 7.0,
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(cny["known"], true);
        assert_eq!(cny["blendedUsdPerMTok"], 1.0);

        // Invalid rate card does not fall back to cost estimate
        let bad = dispatch(
            &mut st,
            "model_profiles.price_snapshot",
            &json!({
                "info": {"input": -1.0, "output": 1.0},
                "fallback_cost": 0.1,
                "usd_cny_rate": 7.0,
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(bad["known"], false);
        assert_eq!(bad["blendedUsdPerMTok"], Value::Null);
    }
}
