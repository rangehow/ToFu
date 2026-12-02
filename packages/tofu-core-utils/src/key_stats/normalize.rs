//! Document validation, daily rollover, telemetry merging, and namespace folding.

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::model::{
    as_f64_or_zero, as_i64_or_zero, f64_eq, is_nonempty_decision_value, is_telemetry_counter_field,
    is_telemetry_field, is_telemetry_text_field, is_truthy, managed_billing_stop, new_entry,
    str_or_empty, TELEMETRY_COUNTERS, TELEMETRY_COUNTER_FIELDS,
};

fn read_error(msg: impl Into<String>) -> CoreUtilsError {
    CoreUtilsError::new("JsonStoreReadError", msg)
}

/// Coerce a counter value matching Python `int(value or 0)` with strict validation.
fn coerce_counter(field: &str, value: &Value) -> CoreUtilsResult<i64> {
    let parsed: i64 = match value {
        Value::Null | Value::Bool(false) => 0,
        Value::Bool(true) => 1,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).map_err(|_| {
                    read_error(format!("key stats store has invalid '{field}' counter"))
                })?
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err(read_error(format!(
                        "key stats store has invalid '{field}' counter"
                    )));
                }
                let t = f.trunc();
                if t < i64::MIN as f64 || t > i64::MAX as f64 {
                    return Err(read_error(format!(
                        "key stats store has invalid '{field}' counter"
                    )));
                }
                t as i64
            } else {
                return Err(read_error(format!(
                    "key stats store has invalid '{field}' counter"
                )));
            }
        }
        Value::String(s) => {
            if s.is_empty() {
                0
            } else {
                s.trim().parse::<i64>().map_err(|_| {
                    read_error(format!("key stats store has invalid '{field}' counter"))
                })?
            }
        }
        Value::Array(a) if a.is_empty() => 0,
        Value::Object(m) if m.is_empty() => 0,
        Value::Array(_) | Value::Object(_) => {
            return Err(read_error(format!(
                "key stats store has invalid '{field}' counter"
            )));
        }
    };
    if parsed < 0 {
        return Err(read_error(format!(
            "key stats store has negative '{field}' counter"
        )));
    }
    Ok(parsed)
}

/// Parse raw UTF-8 JSON document text (or None if missing) into a `Value`.
pub fn parse_raw_document_text(raw_text: Option<&str>, path: &str) -> CoreUtilsResult<Value> {
    let Some(text) = raw_text else {
        return Ok(Value::Null);
    };
    serde_json::from_str::<Value>(text)
        .map_err(|_| read_error(format!("invalid JSON in key stats store {path}")))
}

/// Build a new day's stats by carrying key-wide 402 stops (as `probe_due`)
/// and recovery-managed per-model stops across midnight.
pub fn carried_billing_stops(stats: &Map<String, Value>) -> Map<String, Value> {
    let mut carried = Map::new();
    for (pk, raw_entry) in stats {
        let Some(entry) = raw_entry.as_object() else {
            continue;
        };
        let holds = entry.get("quota_recovery").and_then(Value::as_object);
        let mut models = Map::new();
        if let Some(ex_models) = entry.get("exhausted_models").and_then(Value::as_object) {
            for (model, reason) in ex_models {
                if managed_billing_stop(Some(entry), model) {
                    models.insert(model.clone(), reason.clone());
                }
            }
        }
        let is_exhausted = is_truthy(entry.get("exhausted"));
        if !models.is_empty() || is_exhausted {
            let mut fresh = new_entry();
            fresh.insert(
                "last_error".into(),
                Value::String(str_or_empty(entry.get("last_error"))),
            );
            if is_exhausted {
                fresh.insert("exhausted".into(), Value::Bool(true));
                fresh.insert(
                    "exhausted_at".into(),
                    entry.get("exhausted_at").cloned().unwrap_or(Value::Null),
                );
                fresh.insert("probe_due".into(), Value::Bool(true));
            }
            if !models.is_empty() {
                fresh.insert("exhausted_models".into(), Value::Object(models.clone()));
            }
            if let Some(holds_map) = holds.filter(|m| !m.is_empty()) {
                let mut kept_holds = Map::new();
                if let Some(v) = holds_map.get("") {
                    kept_holds.insert(String::new(), v.clone());
                }
                for model_key in models.keys() {
                    if let Some(v) = holds_map.get(model_key) {
                        kept_holds.insert(model_key.clone(), v.clone());
                    }
                }
                fresh.insert("quota_recovery".into(), Value::Object(kept_holds));
            }
            carried.insert(pk.clone(), Value::Object(fresh));
        }
    }
    carried
}

/// Validate a raw store document and apply the daily-reset contract.
/// Returns `(normalised_document, stored_day)`.
pub fn normalise_document(raw: &Value, today: &str) -> CoreUtilsResult<(Value, String)> {
    if raw.is_null() {
        return Ok((
            json!({
                "day": today,
                "stats": {},
                "overrides": {},
                "generation": 0,
            }),
            String::new(),
        ));
    }
    let Some(obj) = raw.as_object() else {
        return Err(read_error("key stats store is not an object"));
    };

    // Match Python: `stored_day = raw.get('day') or ''`; `if not isinstance(stored_day, str)`
    let stored_day = match obj.get("day") {
        None => String::new(),
        Some(v) if !is_truthy(Some(v)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(read_error("key stats store has an invalid day")),
    };

    // Match Python: `generation = raw.get('generation', 0)`; `if type(generation) is not int or generation < 0`
    let generation: u64 = match obj.get("generation") {
        None => 0,
        Some(Value::Number(n)) => match n.as_u64() {
            Some(g) => g,
            None => return Err(read_error("key stats store has an invalid generation")),
        },
        Some(_) => return Err(read_error("key stats store has an invalid generation")),
    };

    let empty_map = Map::new();
    let stats_map = match obj.get("stats") {
        None => &empty_map,
        Some(Value::Object(m)) => m,
        Some(_) => return Err(read_error("key stats store has invalid nested maps")),
    };
    let overrides_map = match obj.get("overrides") {
        None => &empty_map,
        Some(Value::Object(m)) => m,
        Some(_) => return Err(read_error("key stats store has invalid nested maps")),
    };

    for entry in stats_map.values() {
        if !entry.is_object() {
            return Err(read_error("key stats store has an invalid stats entry"));
        }
    }
    for value in overrides_map.values() {
        if !value.is_boolean() {
            return Err(read_error("key stats store has an invalid override"));
        }
    }
    for entry in stats_map.values() {
        let map = entry.as_object().expect("checked object above");
        if map
            .get("exhausted_models")
            .is_some_and(|ex| !ex.is_null() && !ex.is_object())
        {
            return Err(read_error(
                "key stats store has invalid per-model exhaustion data",
            ));
        }
        if map.get("quota_recovery").is_some_and(|qr| !qr.is_object()) {
            return Err(read_error(
                "key stats store has invalid quota recovery data",
            ));
        }
    }

    let mut normalised_stats = Map::new();
    for (key, raw_entry) in stats_map {
        let mut clean = raw_entry.as_object().expect("checked object above").clone();
        for field in TELEMETRY_COUNTER_FIELDS {
            if let Some(val) = clean.get(*field).cloned() {
                let coerced = coerce_counter(field, &val)?;
                clean.insert((*field).to_string(), json!(coerced));
            }
        }
        normalised_stats.insert(key.clone(), Value::Object(clean));
    }

    let final_stats = if stored_day == today {
        normalised_stats
    } else {
        carried_billing_stops(&normalised_stats)
    };

    let doc = json!({
        "day": today,
        "stats": Value::Object(final_stats),
        "overrides": Value::Object(overrides_map.clone()),
        "generation": generation,
    });
    Ok((doc, stored_day))
}

/// Parse and validate a sibling `.telemetry.json` payload against `(generation, today)`.
/// Returns `(Some(telemetry_stats), None)` when valid, or `(None, Some(debug_msg))` on torn JSON,
/// or `(None, None)` when stale/mismatched/missing.
pub fn parse_telemetry_text(
    text: Option<&str>,
    generation: u64,
    today: &str,
) -> (Option<Map<String, Value>>, Option<String>) {
    let Some(raw_text) = text else {
        return (None, None);
    };
    let raw: Value = match serde_json::from_str(raw_text) {
        Ok(v) => v,
        Err(err) => return (None, Some(err.to_string())),
    };
    let Some(obj) = raw.as_object() else {
        return (None, None);
    };
    let base_ok = obj
        .get("base")
        .and_then(Value::as_u64)
        .is_some_and(|b| b == generation);
    let day_ok = obj.get("day").and_then(Value::as_str) == Some(today);
    let Some(raw_stats) = obj.get("stats").and_then(Value::as_object) else {
        return (None, None);
    };
    if !base_ok || !day_ok {
        return (None, None);
    }

    let mut telemetry = Map::new();
    for (pk, raw_entry) in raw_stats {
        let Some(entry) = raw_entry.as_object() else {
            return (None, None);
        };
        let mut fields = Map::new();
        for (field, value) in entry {
            if is_telemetry_counter_field(field) {
                let Some(n) = value.as_u64() else {
                    return (None, None);
                };
                fields.insert(field.clone(), json!(n));
            } else if is_telemetry_text_field(field) {
                if !value.is_string() {
                    return (None, None);
                }
                fields.insert(field.clone(), value.clone());
            }
        }
        telemetry.insert(pk.clone(), Value::Object(fields));
    }
    (Some(telemetry), None)
}

/// Replace the decision document's telemetry fields with a bound telemetry document.
pub fn merge_telemetry_document(document: &mut Value, telemetry: Option<&Map<String, Value>>) {
    let Some(telemetry) = telemetry else {
        return;
    };
    let Some(doc_obj) = document.as_object_mut() else {
        return;
    };
    let old_stats = doc_obj
        .get("stats")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut stats = Map::new();
    for (pk, raw_entry) in &old_stats {
        let Some(entry) = raw_entry.as_object() else {
            continue;
        };
        let decisions: Map<String, Value> = entry
            .iter()
            .filter(|(field, _)| !is_telemetry_field(field))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if decisions.values().any(is_nonempty_decision_value) {
            let mut merged = new_entry();
            for (k, v) in decisions {
                merged.insert(k, v);
            }
            stats.insert(pk.clone(), Value::Object(merged));
        }
    }
    for (pk, raw_fields) in telemetry {
        let Some(fields) = raw_fields.as_object() else {
            continue;
        };
        let mut merged = stats
            .get(pk)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(new_entry);
        for (k, v) in fields {
            merged.insert(k.clone(), v.clone());
        }
        stats.insert(pk.clone(), Value::Object(merged));
    }
    doc_obj.insert("stats".into(), Value::Object(stats));
}

/// Extract `(overrides, billing_stops)` — the durable owner-decision view.
pub fn decision_view(document: &Value) -> Value {
    let overrides = document
        .get("overrides")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut stops = Map::new();
    if let Some(stats) = document.get("stats").and_then(Value::as_object) {
        for (pk, raw_entry) in stats {
            let Some(entry) = raw_entry.as_object() else {
                continue;
            };
            let kept: Map<String, Value> = entry
                .iter()
                .filter(|(field, value)| {
                    !is_telemetry_field(field) && is_nonempty_decision_value(value)
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if !kept.is_empty() {
                stops.insert(pk.clone(), Value::Object(kept));
            }
        }
    }
    Value::Array(vec![Value::Object(overrides), Value::Object(stops)])
}

/// Fold stats/overrides recorded under absorbed face namespaces into their account namespace.
/// Returns `(changed, unrecognised_pks)`.
pub fn fold_namespaces(
    stats: &mut Map<String, Value>,
    overrides: &mut Map<String, Value>,
    mapping: &Map<String, Value>,
) -> (bool, Vec<String>) {
    if mapping.is_empty() {
        return (false, Vec::new());
    }
    let mut changed = false;
    let mut unrecognised = Vec::new();

    let dst_pk_for = |src_ns: &str, dst_ns: &str, key_name: &str| -> Option<String> {
        let prefix = format!("{src_ns}_key_");
        if key_name.starts_with(&prefix) {
            Some(format!("{dst_ns}::{dst_ns}{}", &key_name[src_ns.len()..]))
        } else {
            None
        }
    };

    for (src_ns, dst_ns_val) in mapping {
        let Some(dst_ns) = dst_ns_val.as_str() else {
            continue;
        };
        if src_ns == dst_ns {
            continue;
        }

        let stat_keys: Vec<String> = stats
            .keys()
            .filter(|k| k.split_once("::").is_some_and(|(ns, _)| ns == src_ns))
            .cloned()
            .collect();
        for pk in stat_keys {
            let key_name = pk.split_once("::").map(|(_, kn)| kn).unwrap_or("");
            let Some(dst_pk) = dst_pk_for(src_ns, dst_ns, key_name) else {
                unrecognised.push(pk);
                continue;
            };
            let Some(src_val) = stats.shift_remove(&pk) else {
                continue;
            };
            if !stats.contains_key(&dst_pk) {
                stats.insert(dst_pk, src_val);
            } else if let (Some(src_entry), Some(dst_entry)) = (
                src_val.as_object(),
                stats.get_mut(&dst_pk).and_then(Value::as_object_mut),
            ) {
                for field in TELEMETRY_COUNTERS {
                    let sum = as_i64_or_zero(dst_entry.get(*field))
                        + as_i64_or_zero(src_entry.get(*field));
                    dst_entry.insert((*field).to_string(), json!(sum));
                }
                let max_429 = as_i64_or_zero(dst_entry.get("consecutive_429"))
                    .max(as_i64_or_zero(src_entry.get("consecutive_429")));
                dst_entry.insert("consecutive_429".into(), json!(max_429));

                let dst_ex = is_truthy(dst_entry.get("exhausted"));
                let src_ex = is_truthy(src_entry.get("exhausted"));
                let any_stopped = dst_ex || src_ex;
                let probe_due = any_stopped
                    && (!dst_ex || is_truthy(dst_entry.get("probe_due")))
                    && (!src_ex || is_truthy(src_entry.get("probe_due")));
                dst_entry.insert("probe_due".into(), Value::Bool(probe_due));
                dst_entry.insert("exhausted".into(), Value::Bool(any_stopped));
                if any_stopped {
                    let max_at = as_f64_or_zero(dst_entry.get("exhausted_at"))
                        .max(as_f64_or_zero(src_entry.get("exhausted_at")));
                    let at_val = if f64_eq(max_at, 0.0) {
                        Value::Null
                    } else {
                        json!(max_at)
                    };
                    dst_entry.insert("exhausted_at".into(), at_val);
                }

                let mut merged_models = src_entry
                    .get("exhausted_models")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                if let Some(dst_models) =
                    dst_entry.get("exhausted_models").and_then(Value::as_object)
                {
                    for (m, r) in dst_models {
                        merged_models.insert(m.clone(), r.clone());
                    }
                }
                dst_entry.insert("exhausted_models".into(), Value::Object(merged_models));

                if !is_truthy(dst_entry.get("last_error")) {
                    let inherited = src_entry
                        .get("last_error")
                        .filter(|v| is_truthy(Some(*v)))
                        .cloned()
                        .unwrap_or_else(|| json!(""));
                    dst_entry.insert("last_error".into(), inherited);
                }
                if !is_truthy(dst_entry.get("last_credential_error")) {
                    let inherited = src_entry
                        .get("last_credential_error")
                        .filter(|v| is_truthy(Some(*v)))
                        .cloned()
                        .unwrap_or_else(|| json!(""));
                    dst_entry.insert("last_credential_error".into(), inherited);
                }
            }
            changed = true;
        }

        let ov_keys: Vec<String> = overrides
            .keys()
            .filter(|k| k.split_once("::").is_some_and(|(ns, _)| ns == src_ns))
            .cloned()
            .collect();
        for pk in ov_keys {
            let key_name = pk.split_once("::").map(|(_, kn)| kn).unwrap_or("");
            let Some(dst_pk) = dst_pk_for(src_ns, dst_ns, key_name) else {
                continue;
            };
            if let Some(val) = overrides.shift_remove(&pk) {
                overrides.entry(dst_pk).or_insert(val);
                changed = true;
            }
        }
    }

    (changed, unrecognised)
}

/// Extract telemetry-only projection `{pk: {telemetry_fields...}}` for `.telemetry.json`.
pub fn extract_telemetry_stats(stats: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (pk, raw_entry) in stats {
        let Some(entry) = raw_entry.as_object() else {
            continue;
        };
        let fields: Map<String, Value> = entry
            .iter()
            .filter(|(field, _)| is_telemetry_field(field))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        out.insert(pk.clone(), Value::Object(fields));
    }
    out
}
