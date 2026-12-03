//! Today and fleet-wide stats projection helpers (`get_today_stats` / `get_all_stats`).

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use crate::error::CoreUtilsResult;

use super::enable::{credential_auto_disabled, is_last_resort};
use super::model::{as_i64_or_zero, is_truthy, str_or_empty, MIN_ATTEMPTS, MIN_SUCCESS_RATE};

pub fn project_entry_row(
    pk: &str,
    stats: &Map<String, Value>,
    overrides: &Map<String, Value>,
    siblings: &[String],
    include_day: Option<&str>,
) -> Value {
    let entry = stats.get(pk).and_then(Value::as_object);
    let s = as_i64_or_zero(entry.and_then(|e| e.get("success")));
    let f = as_i64_or_zero(entry.and_then(|e| e.get("failure")));
    let cred_f = as_i64_or_zero(entry.and_then(|e| e.get("credential_failures")));
    let rl = as_i64_or_zero(entry.and_then(|e| e.get("rate_limited")));
    let cons429 = as_i64_or_zero(entry.and_then(|e| e.get("consecutive_429")));
    let gw = as_i64_or_zero(entry.and_then(|e| e.get("gateway_errors")));
    let exhausted = is_truthy(entry.and_then(|e| e.get("exhausted")));
    let total = s + f;
    let sr = if total != 0 {
        json!(s as f64 / total as f64)
    } else {
        Value::Null
    };
    let auto_disabled = credential_auto_disabled(entry);
    let last_err = if auto_disabled && !exhausted {
        str_or_empty(entry.and_then(|e| e.get("last_credential_error")))
    } else {
        str_or_empty(entry.and_then(|e| e.get("last_error")))
    };
    let override_val = overrides.get(pk).cloned().unwrap_or(Value::Null);
    let last_resort = is_last_resort(pk, siblings, "", stats, overrides);
    let override_is_none = override_val.is_null();
    let override_is_false = override_val == Value::Bool(false);
    let enabled =
        !(exhausted || (override_is_none && auto_disabled && !last_resort) || override_is_false);
    let exhausted_at = if exhausted {
        entry
            .and_then(|e| e.get("exhausted_at"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let exhausted_models = entry
        .and_then(|e| e.get("exhausted_models"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut row = Map::new();
    row.insert("success".into(), json!(s));
    row.insert("failure".into(), json!(f));
    row.insert("credential_failures".into(), json!(cred_f));
    row.insert("rate_limited".into(), json!(rl));
    row.insert("consecutive_429".into(), json!(cons429));
    row.insert("gateway_errors".into(), json!(gw));
    row.insert("total".into(), json!(total));
    row.insert("success_rate".into(), sr);
    row.insert("auto_disabled".into(), Value::Bool(auto_disabled));
    row.insert("exhausted".into(), Value::Bool(exhausted));
    row.insert("last_resort".into(), Value::Bool(last_resort));
    row.insert("override".into(), override_val);
    row.insert("enabled".into(), Value::Bool(enabled));
    row.insert("last_error".into(), Value::String(last_err));
    row.insert("exhausted_at".into(), exhausted_at);
    row.insert("exhausted_models".into(), Value::Object(exhausted_models));
    if let Some(day) = include_day {
        row.insert("day".into(), Value::String(day.to_string()));
    }
    Value::Object(row)
}

pub fn project_today_stats_op(payload: &Value) -> CoreUtilsResult<Value> {
    let pk = payload.get("pk").and_then(Value::as_str).unwrap_or("");
    let day = payload.get("day").and_then(Value::as_str).unwrap_or("");
    let empty_map = Map::new();
    let stats = payload
        .get("stats")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let overrides = payload
        .get("overrides")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let siblings: Vec<String> = payload
        .get("siblings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    Ok(project_entry_row(
        pk,
        stats,
        overrides,
        &siblings,
        Some(day),
    ))
}

pub fn project_all_stats_op(payload: &Value) -> CoreUtilsResult<Value> {
    let day = payload.get("day").and_then(Value::as_str).unwrap_or("");
    let empty_map = Map::new();
    let stats = payload
        .get("stats")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let overrides = payload
        .get("overrides")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let siblings_by_provider = payload
        .get("siblings_by_provider")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    let all_pks: BTreeSet<&str> = stats
        .keys()
        .chain(overrides.keys())
        .map(String::as_str)
        .collect();

    let mut keys_out = Map::new();
    for pk in all_pks {
        let prov_id = pk.split_once("::").map(|(p, _)| p).unwrap_or("default");
        let siblings: Vec<String> = siblings_by_provider
            .get(prov_id)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        keys_out.insert(
            pk.to_string(),
            project_entry_row(pk, stats, overrides, &siblings, None),
        );
    }

    Ok(json!({
        "day": day,
        "min_attempts": MIN_ATTEMPTS,
        "min_success_rate": MIN_SUCCESS_RATE,
        "keys": Value::Object(keys_out),
    }))
}
