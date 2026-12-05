//! Native Rust handlers for per-API-key usage analytics reads
//! (mirrors `routes/api_v1/usage.py` + `lib/usage_tracker.py`):
//! - `GET` / `HEAD` `/api/v4/usage` (scope `usage`; `?key_id=` requires `admin`)
//! - `GET` / `HEAD` `/api/v4/usage/summary` (scope `admin`)
//!
//! Dynamic fallthrough invariant:
//! - Because Python's `lib/usage_tracker.py` buffers proxied API request/token
//!   telemetry in memory for up to 30 seconds before flushing to
//!   `data/config/usage.json`, these handlers serve directly from
//!   `data/config/usage.json` whenever no authenticated API request has been
//!   proxied to Python since boot (or within the flush window); once Python
//!   has handled proxied API traffic, they fall through cleanly to Python.

use crate::auth::{AuthContext, ADMIN_SCOPE};
use crate::routes::{
    civil_from_unix_secs, query_param, sha256_hex, v4_conditional_read_response, v4_forbidden,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

const RETENTION_DAYS: i64 = 90;
const MAX_KEYS_PER_DAY: usize = 1024;
const MAX_MODELS_PER_KEY: usize = 128;
const MAX_KEY_ID_CHARS: usize = 128;
const MAX_MODEL_ID_CHARS: usize = 256;
const OVERFLOW_KEY: &str = "_overflow";
const OVERFLOW_MODEL: &str = "_other";

#[derive(Default, Clone)]
struct UsageRow {
    requests: i64,
    tokens: i64,
    by_model: BTreeMap<String, i64>,
}

fn utc_today_day_num() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    secs.div_euclid(86_400)
}

fn format_utc_day(day_num: i64) -> String {
    let dt = civil_from_unix_secs(day_num.saturating_mul(86_400), 0);
    format!("{:04}-{:02}-{:02}", dt.year, dt.month, dt.day)
}

pub(super) fn parse_iso_date_to_day_num(text: &str) -> Option<i64> {
    if text.len() != 10 {
        return None;
    }
    let bytes = text.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i32 = text[0..4].parse().ok()?;
    let month: u32 = text[5..7].parse().ok()?;
    let day: u32 = text[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let dt = crate::routes::CivilDateTime {
        year,
        month,
        day,
        hour: 0,
        minute: 0,
        second: 0,
        microsecond: 0,
        weekday: 0,
    };
    let secs = crate::routes::unix_secs_from_civil(&dt);
    let roundtrip = civil_from_unix_secs(secs, 0);
    if roundtrip.year != year || roundtrip.month != month || roundtrip.day != day {
        return None;
    }
    Some(secs.div_euclid(86_400))
}

fn bounded_label(raw: &str, max_chars: usize, empty: &str) -> String {
    let trimmed = raw.trim();
    let text = if trimmed.is_empty() { empty } else { trimmed };
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_owned();
    }
    let digest = &sha256_hex(text.as_bytes())[..16];
    let prefix_chars = max_chars.saturating_sub(digest.len() + 1).max(1);
    let prefix: String = chars.into_iter().take(prefix_chars).collect();
    format!("{prefix}#{digest}")
}

fn clamp_counter(val: Option<&Value>) -> i64 {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().map(|u| u.min(i64::MAX as u64) as i64))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| (f.clamp(0.0, i64::MAX as f64)) as i64)
            })
            .unwrap_or(0)
            .max(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

fn load_usage_state(routes: &NativeRoutes) -> BTreeMap<String, BTreeMap<String, UsageRow>> {
    let path = routes.config_dir().join("usage.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return BTreeMap::new();
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text) else {
        return BTreeMap::new();
    };
    let Some(raw_days) = root.get("days").and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    let today = utc_today_day_num();
    let first = today - (RETENTION_DAYS - 1);
    let mut sanitized: BTreeMap<String, BTreeMap<String, UsageRow>> = BTreeMap::new();

    for (raw_day, raw_bucket) in raw_days {
        let Some(day_num) = parse_iso_date_to_day_num(raw_day) else {
            continue;
        };
        if day_num < first || day_num > today {
            continue;
        }
        let Some(bucket_obj) = raw_bucket.as_object() else {
            continue;
        };
        let mut bucket: BTreeMap<String, UsageRow> = BTreeMap::new();
        for (raw_key, raw_row) in bucket_obj {
            let Some(row_obj) = raw_row.as_object() else {
                continue;
            };
            let candidate = bounded_label(raw_key, MAX_KEY_ID_CHARS, "_anon");
            let key_id = if bucket.contains_key(&candidate) || candidate == OVERFLOW_KEY {
                candidate
            } else {
                let regular = bucket.keys().filter(|k| k.as_str() != OVERFLOW_KEY).count();
                if regular < MAX_KEYS_PER_DAY - 1 {
                    candidate
                } else {
                    OVERFLOW_KEY.to_owned()
                }
            };
            let entry = bucket.entry(key_id).or_default();
            entry.requests = entry
                .requests
                .saturating_add(clamp_counter(row_obj.get("requests")));
            entry.tokens = entry
                .tokens
                .saturating_add(clamp_counter(row_obj.get("tokens")));
            if let Some(raw_models) = row_obj.get("by_model").and_then(Value::as_object) {
                for (raw_model, raw_tokens) in raw_models {
                    let tokens = clamp_counter(Some(raw_tokens));
                    if tokens <= 0 {
                        continue;
                    }
                    let model_cand = bounded_label(raw_model, MAX_MODEL_ID_CHARS, OVERFLOW_MODEL);
                    let model_key = if entry.by_model.contains_key(&model_cand)
                        || model_cand == OVERFLOW_MODEL
                    {
                        model_cand
                    } else {
                        let regular = entry
                            .by_model
                            .keys()
                            .filter(|k| k.as_str() != OVERFLOW_MODEL)
                            .count();
                        if regular < MAX_MODELS_PER_KEY - 1 {
                            model_cand
                        } else {
                            OVERFLOW_MODEL.to_owned()
                        }
                    };
                    let cur = entry.by_model.entry(model_key).or_insert(0);
                    *cur = cur.saturating_add(tokens);
                }
            }
        }
        if !bucket.is_empty() {
            sanitized.insert(raw_day.clone(), bucket);
        }
    }
    sanitized
}

fn parse_days(query: Option<&str>, default: i64) -> i64 {
    let raw = query_param(query, "days").unwrap_or_default();
    if raw.is_empty() {
        return default;
    }
    raw.trim()
        .parse::<i64>()
        .map(|v| v.clamp(1, 90))
        .unwrap_or(default)
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    if path != "/api/v4/usage" && path != "/api/v4/usage/summary" {
        return None;
    }
    // If Python has processed any proxied API call, its in-memory usage_tracker
    // may hold unflushed counters for up to 30s; fall through cleanly.
    if routes.has_proxied_api_traffic() {
        return None;
    }

    if path == "/api/v4/usage" {
        let days = parse_days(query, 30);
        let requested_key = query_param(query, "key_id")
            .unwrap_or_default()
            .trim()
            .to_owned();
        let target_key = if !requested_key.is_empty() {
            let is_admin = principal.is_some_and(|ctx| ctx.has_scope(ADMIN_SCOPE));
            if !is_admin {
                return Some(v4_forbidden(
                    method,
                    "admin scope required to inspect another key",
                    path,
                    request_id,
                ));
            }
            requested_key
        } else {
            principal
                .map(|ctx| ctx.key_id.clone())
                .unwrap_or_else(|| "_anon".to_owned())
        };
        let target_key = bounded_label(&target_key, MAX_KEY_ID_CHARS, "_anon");
        let state = load_usage_state(routes);
        let end = utc_today_day_num();
        let start = end - (days - 1);
        let mut out_days = Vec::with_capacity(days as usize);
        let mut total_req: i64 = 0;
        let mut total_tok: i64 = 0;
        for d in start..=end {
            let ds = format_utc_day(d);
            let row = state
                .get(&ds)
                .and_then(|b| b.get(&target_key))
                .cloned()
                .unwrap_or_default();
            total_req = total_req.saturating_add(row.requests);
            total_tok = total_tok.saturating_add(row.tokens);
            let by_model: Map<String, Value> = row
                .by_model
                .into_iter()
                .map(|(k, v)| (k, Value::from(v)))
                .collect();
            out_days.push(json!({
                "date": ds,
                "requests": row.requests,
                "tokens": row.tokens,
                "by_model": Value::Object(by_model),
            }));
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "key_id": target_key,
                "days": out_days,
                "total": {
                    "requests": total_req,
                    "tokens": total_tok,
                },
            }),
            request_id,
        ));
    }

    // GET /api/v4/usage/summary (admin scope enforced by AuthGate; double-check defensively)
    let is_admin = principal.is_some_and(|ctx| ctx.has_scope(ADMIN_SCOPE));
    if !is_admin {
        return Some(v4_forbidden(
            method,
            "Admin scope required",
            path,
            request_id,
        ));
    }
    let days = parse_days(query, 7);
    let state = load_usage_state(routes);
    let end = utc_today_day_num();
    let start = end - (days - 1);
    let mut daily = Vec::with_capacity(days as usize);
    let mut per_key: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    for d in start..=end {
        let ds = format_utc_day(d);
        let mut day_req: i64 = 0;
        let mut day_tok: i64 = 0;
        if let Some(bucket) = state.get(&ds) {
            for (kid, row) in bucket {
                day_req = day_req.saturating_add(row.requests);
                day_tok = day_tok.saturating_add(row.tokens);
                let entry = per_key.entry(kid.clone()).or_insert((0, 0));
                entry.0 = entry.0.saturating_add(row.requests);
                entry.1 = entry.1.saturating_add(row.tokens);
            }
        }
        daily.push(json!({
            "date": ds,
            "requests": day_req,
            "tokens": day_tok,
        }));
    }
    let mut active_keys: BTreeSet<&str> = BTreeSet::new();
    for bucket in state.values() {
        for kid in bucket.keys() {
            active_keys.insert(kid.as_str());
        }
    }
    let per_key_json: Map<String, Value> = per_key
        .into_iter()
        .map(|(k, (r, t))| (k, json!({ "requests": r, "tokens": t })))
        .collect();
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "window_days": days,
            "daily": daily,
            "per_key": Value::Object(per_key_json),
            "active_keys": active_keys.len(),
        }),
        request_id,
    ))
}
