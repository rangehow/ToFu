//! Telemetry folding, structured decision state transitions, load/commit pipelines, and pending replay.

use serde_json::{json, Map, Value};

use crate::error::CoreUtilsResult;

use super::model::{
    as_f64_or_zero, as_i64_or_zero, clone_map_or_empty, entry_for_update, is_truthy,
    json_semantic_eq, managed_billing_stop, new_entry, truncate_chars, TELEMETRY_COUNTERS,
    TELEMETRY_TEXT,
};
use super::normalize::{
    decision_view, extract_telemetry_stats, fold_namespaces, merge_telemetry_document,
    normalise_document, parse_raw_document_text, parse_telemetry_text,
};
use super::recovery::apply_finish_billing_probe;

/// Build a canonical telemetry delta from either a structured event or a raw delta map.
pub fn resolve_delta(input: &Map<String, Value>) -> Map<String, Value> {
    match input.get("kind").and_then(Value::as_str) {
        Some("outcome") => {
            let mut delta = Map::new();
            delta.insert("streak_reset".into(), Value::Bool(true));
            let success = is_truthy(input.get("success"));
            if success {
                delta.insert("success".into(), json!(1));
            } else {
                delta.insert("failure".into(), json!(1));
                let error = input.get("error").and_then(Value::as_str).unwrap_or("");
                if !error.is_empty() {
                    delta.insert(
                        "last_error".into(),
                        Value::String(truncate_chars(error, 200)),
                    );
                }
                if is_truthy(input.get("credential_failure")) {
                    delta.insert("credential_failures".into(), json!(1));
                    delta.insert(
                        "last_credential_error".into(),
                        Value::String(truncate_chars(error, 200)),
                    );
                }
            }
            delta
        }
        Some("rate_limit") => {
            let mut delta = Map::new();
            delta.insert("rate_limited".into(), json!(1));
            delta.insert("streak_add".into(), json!(1));
            delta
        }
        Some("gateway_error") => {
            let mut delta = Map::new();
            delta.insert("gateway_errors".into(), json!(1));
            delta
        }
        _ => input.clone(),
    }
}

/// Fold *delta* into an earlier coalesced *total*, preserving order.
pub fn merge_telemetry(total: &mut Map<String, Value>, delta: &Map<String, Value>) {
    for field in TELEMETRY_COUNTERS {
        let inc = as_i64_or_zero(delta.get(*field));
        if inc != 0 {
            let cur = as_i64_or_zero(total.get(*field));
            total.insert((*field).to_string(), json!(cur + inc));
        }
    }
    if is_truthy(delta.get("streak_reset")) {
        total.insert("streak_reset".into(), Value::Bool(true));
        total.insert(
            "streak_add".into(),
            json!(as_i64_or_zero(delta.get("streak_add"))),
        );
    } else {
        let add = as_i64_or_zero(delta.get("streak_add"));
        if add != 0 {
            let cur = as_i64_or_zero(total.get("streak_add"));
            total.insert("streak_add".into(), json!(cur + add));
        }
    }
    for field in TELEMETRY_TEXT {
        if let Some(val) = delta.get(*field) {
            total.insert((*field).to_string(), val.clone());
        }
    }
}

/// Apply one telemetry delta onto an entry map.
pub fn apply_telemetry(entry: &mut Map<String, Value>, delta: &Map<String, Value>) {
    for field in TELEMETRY_COUNTERS {
        let inc = as_i64_or_zero(delta.get(*field));
        if inc != 0 {
            let cur = as_i64_or_zero(entry.get(*field));
            entry.insert((*field).to_string(), json!(cur + inc));
        }
    }
    if is_truthy(delta.get("streak_reset")) {
        entry.insert(
            "consecutive_429".into(),
            json!(as_i64_or_zero(delta.get("streak_add"))),
        );
    } else {
        let add = as_i64_or_zero(delta.get("streak_add"));
        if add != 0 {
            let cur = as_i64_or_zero(entry.get("consecutive_429"));
            entry.insert("consecutive_429".into(), json!(cur + add));
        }
    }
    for field in TELEMETRY_TEXT {
        if let Some(val) = delta.get(*field) {
            entry.insert((*field).to_string(), val.clone());
        }
    }
}

/// Apply one structured admission decision onto `(stats, overrides)`.
pub fn apply_decision(
    item: &Map<String, Value>,
    stats: &mut Map<String, Value>,
    overrides: &mut Map<String, Value>,
) {
    let op = item.get("op").and_then(Value::as_str).unwrap_or("");
    let pk = item.get("pk").and_then(Value::as_str).unwrap_or("");
    match op {
        "set_override" => {
            let enabled = is_truthy(item.get("enabled"));
            overrides.insert(pk.to_string(), Value::Bool(enabled));
            if let Some(entry) = enabled
                .then(|| stats.get_mut(pk).and_then(Value::as_object_mut))
                .flatten()
            {
                entry.insert("exhausted".into(), Value::Bool(false));
                entry.insert("exhausted_at".into(), Value::Null);
                entry.insert("probe_due".into(), Value::Bool(false));
                entry.insert("exhausted_models".into(), Value::Object(Map::new()));
                entry.shift_remove("quota_recovery");
                entry.insert("consecutive_429".into(), json!(0));
            }
        }
        "clear_override" => {
            overrides.shift_remove(pk);
        }
        "mark_exhausted" => {
            let model = item.get("model").and_then(Value::as_str).unwrap_or("");
            let reason = item.get("reason").and_then(Value::as_str).unwrap_or("");
            let observed_at = as_f64_or_zero(item.get("observed_at"));
            let evidence = item
                .get("evidence")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();

            let entry = entry_for_update(stats, pk);
            let mut holds = clone_map_or_empty(entry.get("quota_recovery"));
            let ev_retry = as_f64_or_zero(evidence.get("retry_at"));
            let next_ev = match holds.get(model).and_then(Value::as_object) {
                Some(prev)
                    if is_truthy(prev.get("provider_named"))
                        && as_f64_or_zero(prev.get("retry_at")) > observed_at.max(ev_retry) =>
                {
                    let mut merged = evidence;
                    merged.insert(
                        "retry_at".into(),
                        prev.get("retry_at").cloned().unwrap_or(json!(0)),
                    );
                    merged.insert("provider_named".into(), Value::Bool(true));
                    merged.insert("step".into(), prev.get("step").cloned().unwrap_or(json!(0)));
                    merged
                }
                _ => evidence,
            };
            holds.insert(model.to_string(), Value::Object(next_ev));
            entry.insert("quota_recovery".into(), Value::Object(holds));

            let failure = as_i64_or_zero(entry.get("failure")) + 1;
            entry.insert("failure".into(), json!(failure));

            let truncated_reason = truncate_chars(reason, 200);
            if !model.is_empty() {
                let mut ex_models = clone_map_or_empty(entry.get("exhausted_models"));
                ex_models.insert(model.to_string(), Value::String(truncated_reason.clone()));
                entry.insert("exhausted_models".into(), Value::Object(ex_models));
            } else {
                entry.insert("exhausted".into(), Value::Bool(true));
                entry.insert("exhausted_at".into(), json!(observed_at));
                entry.insert("probe_due".into(), Value::Bool(false));
            }
            if !reason.is_empty() {
                entry.insert("last_error".into(), Value::String(truncated_reason));
            }
        }
        "end_probed_stop" => {
            let receipt = item.get("receipt").and_then(Value::as_array);
            let expected_at = receipt.and_then(|r| r.first()).unwrap_or(&Value::Null);
            let expected_hold = receipt.and_then(|r| r.get(1)).unwrap_or(&Value::Null);
            let entry = entry_for_update(stats, pk);
            let mut holds = clone_map_or_empty(entry.get("quota_recovery"));
            let cur_at = entry.get("exhausted_at").unwrap_or(&Value::Null);
            let cur_hold = holds.get("").unwrap_or(&Value::Null);
            if is_truthy(entry.get("probe_due"))
                && json_semantic_eq(cur_at, expected_at)
                && json_semantic_eq(cur_hold, expected_hold)
            {
                entry.insert("exhausted".into(), Value::Bool(false));
                entry.insert("exhausted_at".into(), Value::Null);
                entry.insert("probe_due".into(), Value::Bool(false));
                holds.shift_remove("");
                entry.insert("quota_recovery".into(), Value::Object(holds));
            }
        }
        "finish_billing_probe" => {
            if let Some(stops) = item.get("stops").and_then(Value::as_array) {
                apply_finish_billing_probe(stats, overrides, pk, stops);
            }
        }
        _ => {}
    }
}

/// Apply one pending item (telemetry batch or structured decision) to a normalised document.
pub fn apply_pending(item: &Value, document: &mut Value) {
    let Some(item_obj) = item.as_object() else {
        return;
    };
    let doc_day = document
        .get("day")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let item_day = item_obj.get("day").and_then(Value::as_str).unwrap_or("");
    let kind = item_obj.get("kind").and_then(Value::as_str).unwrap_or("");

    if kind == "telemetry" {
        if item_day != doc_day {
            return;
        }
        let Some(by_key) = item_obj.get("by_key").and_then(Value::as_object) else {
            return;
        };
        let Some(stats) = document.get_mut("stats").and_then(Value::as_object_mut) else {
            return;
        };
        for (pk, raw_delta) in by_key {
            if let Some(delta) = raw_delta.as_object() {
                apply_telemetry(entry_for_update(stats, pk), delta);
            }
        }
    } else if kind == "decision" {
        let day_scoped = is_truthy(item_obj.get("day_scoped"));
        if day_scoped && item_day != doc_day {
            return;
        }
        let Some(doc_obj) = document.as_object_mut() else {
            return;
        };
        let mut stats = doc_obj
            .shift_remove("stats")
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        let mut overrides = doc_obj
            .shift_remove("overrides")
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        apply_decision(item_obj, &mut stats, &mut overrides);
        doc_obj.insert("stats".into(), Value::Object(stats));
        doc_obj.insert("overrides".into(), Value::Object(overrides));
    }
}

pub fn replay_pending(document: &mut Value, path: &str, items: &[Value]) {
    for item in items {
        if item.get("path").and_then(Value::as_str) == Some(path) {
            apply_pending(item, document);
        }
    }
}

/// Put a failed commit's *batch* back ahead of newer pending mutations for *path*,
/// merging adjacent telemetry batches of the same day in order.
pub fn requeue_failed(path: &str, batch: &[Value], pending: &[Value]) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::new();
    let same_path = batch.iter().chain(
        pending
            .iter()
            .filter(|m| m.get("path").and_then(Value::as_str) == Some(path)),
    );
    for item in same_path {
        let can_merge = item.get("kind").and_then(Value::as_str) == Some("telemetry")
            && merged.last().is_some_and(|prev| {
                prev.get("kind").and_then(Value::as_str) == Some("telemetry")
                    && prev.get("day") == item.get("day")
            });
        if can_merge {
            if let (Some(prev_by_key), Some(item_by_key)) = (
                merged
                    .last_mut()
                    .and_then(Value::as_object_mut)
                    .and_then(|m| m.get_mut("by_key"))
                    .and_then(Value::as_object_mut),
                item.get("by_key").and_then(Value::as_object),
            ) {
                for (pk, raw_delta) in item_by_key {
                    let Some(delta) = raw_delta.as_object() else {
                        continue;
                    };
                    let needs_init = !prev_by_key.get(pk).is_some_and(Value::is_object);
                    if needs_init {
                        prev_by_key.insert(pk.clone(), Value::Object(Map::new()));
                    }
                    if let Some(total) = prev_by_key.get_mut(pk).and_then(Value::as_object_mut) {
                        merge_telemetry(total, delta);
                    }
                }
            }
            continue;
        }
        merged.push(item.clone());
    }
    for m in pending {
        if m.get("path").and_then(Value::as_str) != Some(path) {
            merged.push(m.clone());
        }
    }
    merged
}

pub fn record_telemetry_op(payload: &Value) -> CoreUtilsResult<Value> {
    let empty_map = Map::new();
    let raw_delta = payload
        .get("delta")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let delta = resolve_delta(raw_delta);
    let cache_loaded = is_truthy(payload.get("cache_loaded"));

    let mut tail_delta = payload
        .get("tail_delta")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    merge_telemetry(&mut tail_delta, &delta);

    let (updated_entry, probed_stop_receipt) = if cache_loaded {
        let mut entry = payload
            .get("entry")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(new_entry);
        apply_telemetry(&mut entry, &delta);

        let receipt = if is_truthy(entry.get("exhausted"))
            && is_truthy(entry.get("probe_due"))
            && !managed_billing_stop(Some(&entry), "")
        {
            let ex_at = entry.get("exhausted_at").cloned().unwrap_or(Value::Null);
            let hold = entry
                .get("quota_recovery")
                .and_then(Value::as_object)
                .and_then(|m| m.get(""))
                .cloned()
                .unwrap_or(Value::Null);
            Value::Array(vec![ex_at, hold])
        } else {
            Value::Null
        };
        (Value::Object(entry), receipt)
    } else {
        (Value::Null, Value::Null)
    };

    Ok(json!({
        "entry": updated_entry,
        "merged_delta": Value::Object(tail_delta),
        "probed_stop_receipt": probed_stop_receipt,
    }))
}

pub fn apply_decision_op(payload: &Value) -> CoreUtilsResult<Value> {
    let empty_map = Map::new();
    let item = payload
        .get("item")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let mut stats = payload
        .get("stats")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut overrides = payload
        .get("overrides")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    apply_decision(item, &mut stats, &mut overrides);
    Ok(json!({
        "stats": Value::Object(stats),
        "overrides": Value::Object(overrides),
    }))
}

pub fn load_document_op(payload: &Value) -> CoreUtilsResult<Value> {
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let today = payload.get("today").and_then(Value::as_str).unwrap_or("");
    let raw_text = payload.get("raw_text").and_then(Value::as_str);
    let telemetry_text = payload.get("telemetry_text").and_then(Value::as_str);
    let empty_map = Map::new();
    let fold_map = payload
        .get("fold_map")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let empty_vec = Vec::new();
    let pending = payload
        .get("pending")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);

    let raw = parse_raw_document_text(raw_text, path)?;
    let (mut document, stored_day) = normalise_document(&raw, today)?;
    let generation = document
        .get("generation")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let (telemetry, telemetry_error) = parse_telemetry_text(telemetry_text, generation, today);
    merge_telemetry_document(&mut document, telemetry.as_ref());

    let (folded, fold_warnings) = {
        let doc_obj = document.as_object_mut().expect("document is object");
        let mut stats = doc_obj
            .shift_remove("stats")
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        let mut overrides = doc_obj
            .shift_remove("overrides")
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        let res = fold_namespaces(&mut stats, &mut overrides, fold_map);
        doc_obj.insert("stats".into(), Value::Object(stats));
        doc_obj.insert("overrides".into(), Value::Object(overrides));
        res
    };

    replay_pending(&mut document, path, pending);

    Ok(json!({
        "document": document,
        "stored_day": stored_day,
        "folded": folded,
        "fold_warnings": fold_warnings,
        "telemetry_error": telemetry_error,
    }))
}

pub fn commit_batch_op(payload: &Value) -> CoreUtilsResult<Value> {
    let today = payload.get("today").and_then(Value::as_str).unwrap_or("");
    let raw = payload.get("raw").unwrap_or(&Value::Null);
    let telemetry_text = payload.get("telemetry_text").and_then(Value::as_str);
    let empty_map = Map::new();
    let fold_map = payload
        .get("fold_map")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let empty_vec = Vec::new();
    let batch = payload
        .get("batch")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);

    let (mut document, _) = normalise_document(raw, today)?;
    let generation = document
        .get("generation")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let (telemetry, telemetry_error) = parse_telemetry_text(telemetry_text, generation, today);
    merge_telemetry_document(&mut document, telemetry.as_ref());

    let decisions_before = decision_view(&document);
    for item in batch {
        apply_pending(item, &mut document);
    }

    let (folded, fold_warnings) = {
        let doc_obj = document.as_object_mut().expect("document is object");
        let mut stats = doc_obj
            .shift_remove("stats")
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        let mut overrides = doc_obj
            .shift_remove("overrides")
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        let res = fold_namespaces(&mut stats, &mut overrides, fold_map);
        doc_obj.insert("stats".into(), Value::Object(stats));
        doc_obj.insert("overrides".into(), Value::Object(overrides));
        res
    };

    let decisions_after = decision_view(&document);
    let write_decision = raw.is_null() || !json_semantic_eq(&decisions_before, &decisions_after);

    let (write_kind, write_payload) = if write_decision {
        if let Some(doc_obj) = document.as_object_mut() {
            doc_obj.insert("generation".into(), json!(generation + 1));
        }
        ("decision", document.clone())
    } else {
        let tel_stats = document
            .get("stats")
            .and_then(Value::as_object)
            .map(extract_telemetry_stats)
            .unwrap_or_default();
        let doc_day = document.get("day").and_then(Value::as_str).unwrap_or(today);
        (
            "telemetry",
            json!({
                "base": generation,
                "day": doc_day,
                "stats": Value::Object(tel_stats),
            }),
        )
    };

    Ok(json!({
        "document": document,
        "write_kind": write_kind,
        "write_payload": write_payload,
        "folded": folded,
        "fold_warnings": fold_warnings,
        "telemetry_error": telemetry_error,
    }))
}
