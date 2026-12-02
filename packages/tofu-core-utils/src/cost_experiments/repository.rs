//! Bounded owner-scoped pagination and sorting logic for
//! `cost_experiment_repository`.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::{
    py_int_or_zero_trunc, py_int_trunc, py_str_or_empty, py_truthy, storage_protocol_error,
};

pub(crate) const SCAN_ROWS_PER_RPC: i64 = 256;
pub(crate) const MAX_SOURCE_ROWS: i64 = 10_000;

fn build_query(
    user_id: i64,
    completed_at_gte: i64,
    experiment_id: &str,
    query_limit: i64,
    scan_limit: i64,
    after_key: &str,
) -> Value {
    json!({
        "user_id": user_id,
        "completed_at_gte": completed_at_gte,
        "experiment_id": experiment_id,
        "limit": query_limit,
        "scan_limit": scan_limit,
        "after_key": after_key,
    })
}

pub(crate) fn op_repo_validate_bounds(payload: &Value) -> CoreUtilsResult<Value> {
    let normalized_user_id = payload
        .get("user_id")
        .and_then(|v| py_int_trunc(v).ok())
        .ok_or_else(|| storage_protocol_error("Invalid cost-experiment scan bounds"))?;
    let normalized_cutoff = payload
        .get("completed_at_gte")
        .and_then(|v| py_int_trunc(v).ok())
        .ok_or_else(|| storage_protocol_error("Invalid cost-experiment scan bounds"))?;
    let normalized_limit = payload
        .get("limit")
        .and_then(|v| py_int_trunc(v).ok())
        .ok_or_else(|| storage_protocol_error("Invalid cost-experiment scan bounds"))?;

    if normalized_user_id <= 0 || normalized_cutoff < 0 {
        return Err(storage_protocol_error(
            "Invalid cost-experiment owner or cutoff",
        ));
    }
    if !(1..=MAX_SOURCE_ROWS).contains(&normalized_limit) {
        return Err(storage_protocol_error(
            "Invalid cost-experiment result limit",
        ));
    }

    let normalized_experiment_id = py_str_or_empty(payload.get("experiment_id"));
    if normalized_experiment_id.is_empty() || normalized_experiment_id.chars().count() > 128 {
        return Err(storage_protocol_error("Invalid cost-experiment id"));
    }

    let query_limit = MAX_SOURCE_ROWS.min(normalized_limit + 1);
    let next_query = build_query(
        normalized_user_id,
        normalized_cutoff,
        &normalized_experiment_id,
        query_limit,
        SCAN_ROWS_PER_RPC.min(MAX_SOURCE_ROWS),
        "",
    );

    Ok(json!({
        "user_id": normalized_user_id,
        "completed_at_gte": normalized_cutoff,
        "experiment_id": normalized_experiment_id,
        "limit": normalized_limit,
        "query_limit": query_limit,
        "scan_rows_per_rpc": SCAN_ROWS_PER_RPC,
        "max_source_rows": MAX_SOURCE_ROWS,
        "next_query": next_query,
    }))
}

pub(crate) fn op_repo_step_page(payload: &Value) -> CoreUtilsResult<Value> {
    let bounds = payload
        .get("bounds")
        .and_then(Value::as_object)
        .ok_or_else(|| storage_protocol_error("Invalid cost-experiment scan bounds"))?;
    let user_id = bounds.get("user_id").and_then(Value::as_i64).unwrap_or(0);
    let completed_at_gte = bounds
        .get("completed_at_gte")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let experiment_id = bounds
        .get("experiment_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let query_limit = bounds
        .get("query_limit")
        .and_then(Value::as_i64)
        .unwrap_or(1);

    let cursor = payload
        .get("cursor")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let scanned = payload.get("scanned").and_then(Value::as_i64).unwrap_or(0);
    let invalid = payload.get("invalid").and_then(Value::as_i64).unwrap_or(0);
    let source_capped = payload
        .get("source_capped")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let result_is_mapping = payload
        .get("result_is_mapping")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| payload.get("result").is_some_and(Value::is_object));
    if !result_is_mapping {
        return Err(storage_protocol_error(
            "Malformed cost-experiment scan response",
        ));
    }
    let result = payload
        .get("result")
        .and_then(Value::as_object)
        .ok_or_else(|| storage_protocol_error("Malformed cost-experiment scan response"))?;

    let empty_records: Vec<Value> = Vec::new();
    let page_records: &[Value] = match result.get("records") {
        Some(v) if py_truthy(v) => v
            .as_array()
            .map(Vec::as_slice)
            .ok_or_else(|| storage_protocol_error("Malformed cost-experiment scan records"))?,
        _ => &empty_records,
    };

    let mut delta_invalid: i64 = 0;
    let mut valid_rows: Vec<Value> = Vec::new();
    for row in page_records {
        let Some(row_map) = row.as_object() else {
            delta_invalid += 1;
            continue;
        };
        let task_id = py_str_or_empty(row_map.get("task_id"));
        if task_id.is_empty() {
            delta_invalid += 1;
            continue;
        }
        valid_rows.push(json!({
            "task_id": task_id,
            "row": row.clone(),
        }));
    }

    let result_invalid = py_int_or_zero_trunc(result.get("invalid"))
        .map_err(|()| storage_protocol_error("Malformed cost-experiment scan counters"))?
        .max(0);
    let page_scanned = py_int_or_zero_trunc(result.get("scanned"))
        .map_err(|()| storage_protocol_error("Malformed cost-experiment scan counters"))?
        .max(0);

    let new_invalid = invalid + delta_invalid + result_invalid;
    let new_scanned = scanned + page_scanned;
    let mut new_source_capped = source_capped || result.get("capped").is_some_and(py_truthy);

    let single_page = !result.contains_key("exhausted") && !result.contains_key("next_cursor");
    if single_page || result.get("exhausted").is_some_and(py_truthy) {
        return Ok(json!({
            "done": true,
            "cursor": cursor,
            "scanned": new_scanned,
            "invalid": new_invalid,
            "source_capped": new_source_capped,
            "valid_rows": valid_rows,
            "next_query": Value::Null,
        }));
    }

    let next_cursor = result
        .get("next_cursor")
        .and_then(Value::as_str)
        .unwrap_or("");
    if next_cursor.is_empty() || next_cursor <= cursor.as_str() || page_scanned <= 0 {
        return Err(storage_protocol_error(
            "Cost-experiment scan cursor did not advance",
        ));
    }

    if new_scanned >= MAX_SOURCE_ROWS {
        new_source_capped = true;
        return Ok(json!({
            "done": true,
            "cursor": next_cursor,
            "scanned": new_scanned,
            "invalid": new_invalid,
            "source_capped": new_source_capped,
            "valid_rows": valid_rows,
            "next_query": Value::Null,
        }));
    }

    let next_scan_limit = SCAN_ROWS_PER_RPC.min(MAX_SOURCE_ROWS - new_scanned);
    let next_query = build_query(
        user_id,
        completed_at_gte,
        experiment_id,
        query_limit,
        next_scan_limit,
        next_cursor,
    );

    Ok(json!({
        "done": false,
        "cursor": next_cursor,
        "scanned": new_scanned,
        "invalid": new_invalid,
        "source_capped": new_source_capped,
        "valid_rows": valid_rows,
        "next_query": next_query,
    }))
}

pub(crate) fn op_repo_finalize_scan(payload: &Value) -> CoreUtilsResult<Value> {
    let limit = payload
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(1)
        .max(1);
    let invalid = payload.get("invalid").and_then(Value::as_i64).unwrap_or(0);
    let scanned = payload.get("scanned").and_then(Value::as_i64).unwrap_or(0);
    let source_capped = payload
        .get("source_capped")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut records_by_task: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(rows) = payload.get("rows").and_then(Value::as_array) {
        for entry in rows {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            if let (Some(tid), Some(row)) = (
                obj.get("task_id").and_then(Value::as_str),
                obj.get("row").cloned(),
            ) {
                records_by_task.insert(tid.to_owned(), row);
            }
        }
    }

    let mut keyed: Vec<(i64, String, Value)> = Vec::with_capacity(records_by_task.len());
    for row in records_by_task.into_values() {
        let completed_at = match row.as_object() {
            Some(m) => py_int_or_zero_trunc(m.get("completed_at"))
                .map_err(|()| CoreUtilsError::value_error("invalid completed_at"))?,
            None => 0,
        };
        let task_id = row
            .as_object()
            .map(|m| py_str_or_empty(m.get("task_id")))
            .unwrap_or_default();
        keyed.push((completed_at, task_id, row));
    }

    keyed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let capped = source_capped || (keyed.len() as i64) > limit;
    let records: Vec<Value> = keyed
        .into_iter()
        .take(limit as usize)
        .map(|(_, _, row)| row)
        .collect();

    Ok(json!({
        "records": records,
        "invalid": invalid,
        "scanned": scanned.min(MAX_SOURCE_ROWS),
        "capped": capped,
    }))
}
