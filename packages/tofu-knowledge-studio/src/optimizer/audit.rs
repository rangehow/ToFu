//! Pure-Rust `audit.log` parsing, owner filtering, and single-pass projections.

use crate::error::{StudioError, StudioResult};
use crate::optimizer::common::{
    is_py_falsy, opt_string_list, parse_iso_datetime, py_json_dumps, py_str, py_str_or_empty,
    py_to_i64, req_parsed_dt, ParsedDt,
};
use crate::optimizer::logs::{safe_tail_lines, DEFAULT_TAIL_MAX_BYTES};
use crate::util::{char_prefix, opt_str};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::cmp::Ordering;

/// Keep explicitly matching audit rows; unowned rows are personal-only.
pub fn entry_matches_owner(
    entry: &Map<String, Value>,
    owner_user_id: i64,
    allow_unowned: bool,
) -> bool {
    let mut raw_owner: Option<&Value> = if entry.contains_key("owner_user_id") {
        entry.get("owner_user_id")
    } else {
        entry.get("user_id")
    };
    let empty_owner = matches!(raw_owner, None | Some(Value::Null))
        || matches!(raw_owner, Some(Value::String(s)) if s.is_empty());
    if empty_owner {
        if let Some(principal) = entry.get("principal").and_then(Value::as_object) {
            raw_owner = principal.get("owner_user_id");
        }
    }
    let still_empty = matches!(raw_owner, None | Some(Value::Null))
        || matches!(raw_owner, Some(Value::String(s)) if s.is_empty());
    if still_empty {
        return allow_unowned;
    }
    match raw_owner.and_then(py_to_i64) {
        Some(id) => id == owner_user_id,
        None => false,
    }
}

pub fn audit_ts_aware(entry: &Map<String, Value>) -> Option<ParsedDt> {
    let raw = entry.get("timestamp")?;
    let ts_str = match raw {
        Value::String(s) if !s.is_empty() => s.as_str(),
        _ => return None,
    };
    parse_iso_datetime(ts_str)
}

pub fn op_entry_matches_owner(payload: &Value) -> StudioResult<Value> {
    let entry = payload
        .get("entry")
        .and_then(Value::as_object)
        .ok_or_else(|| StudioError::type_error("entry must be a JSON object"))?;
    let owner_user_id = payload
        .get("owner_user_id")
        .and_then(py_to_i64)
        .ok_or_else(|| StudioError::value_error("missing integer 'owner_user_id'"))?;
    let allow_unowned = payload
        .get("allow_unowned")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(Value::Bool(entry_matches_owner(
        entry,
        owner_user_id,
        allow_unowned,
    )))
}

pub fn op_parse_audit_line(payload: &Value) -> StudioResult<Value> {
    let line = opt_str(payload, "line").unwrap_or("");
    let parsed = serde_json::from_str::<Value>(line).ok();
    Ok(json!({ "entry": parsed }))
}

pub fn op_audit_ts_aware(payload: &Value) -> StudioResult<Value> {
    let Some(entry) = payload.get("entry").and_then(Value::as_object) else {
        return Ok(json!({ "ts": Value::Null }));
    };
    Ok(json!({
        "ts": audit_ts_aware(entry).map(ParsedDt::to_iso_string),
    }))
}

struct ToolErrorCluster {
    fingerprint: String,
    count: i64,
    first_seen: ParsedDt,
    last_seen: ParsedDt,
    example: String,
    tool: Value,
    exc_type: Value,
}

pub fn op_scan_audit_log(payload: &Value) -> StudioResult<Value> {
    let cutoff_utc = req_parsed_dt(payload, "cutoff_utc")?;
    let owner_user_id = payload
        .get("owner_user_id")
        .and_then(py_to_i64)
        .ok_or_else(|| StudioError::value_error("missing integer 'owner_user_id'"))?;
    let allow_unowned = payload
        .get("allow_unowned")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let collect_events = payload
        .get("collect_events")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let collect_model_switches = payload
        .get("collect_model_switches")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let collect_tool_errors = payload
        .get("collect_tool_errors")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let track_indices = payload
        .get("track_indices")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (lines, warning) = if let Some(explicit) = opt_string_list(payload, "lines") {
        (explicit, None)
    } else {
        let path = opt_str(payload, "path").unwrap_or("");
        safe_tail_lines(path, DEFAULT_TAIL_MAX_BYTES)
    };

    let mut counts: IndexMap<String, i64> = IndexMap::new();
    let mut optimizer_events: Vec<Value> = Vec::new();
    let mut model_switches: Vec<Value> = Vec::new();
    let mut tool_error_clusters: IndexMap<String, ToolErrorCluster> = IndexMap::new();
    let mut parsed_indices: Vec<usize> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        if track_indices {
            parsed_indices.push(idx);
        }
        let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if entry.is_empty() {
            continue;
        }
        if !entry_matches_owner(&entry, owner_user_id, allow_unowned) {
            continue;
        }
        let Some(timestamp) = audit_ts_aware(&entry) else {
            continue;
        };
        if timestamp.cmp_py(cutoff_utc)? == Ordering::Less {
            continue;
        }

        let raw_event = entry.get("event");
        let event = if is_py_falsy(raw_event) {
            "unknown".to_string()
        } else {
            py_str(raw_event.unwrap_or(&Value::Null))
        };

        if collect_events {
            *counts.entry(event.clone()).or_insert(0) += 1;
            if event.starts_with("optimizer_") {
                let mut details = Map::new();
                for (k, v) in &entry {
                    if k != "event" && k != "timestamp" {
                        details.insert(k.clone(), v.clone());
                    }
                }
                let details_json = py_json_dumps(&Value::Object(details));
                optimizer_events.push(json!({
                    "event": event,
                    "timestamp": entry.get("timestamp").cloned().unwrap_or(Value::Null),
                    "details_preview": char_prefix(&details_json, 300),
                }));
            }
        }

        if collect_model_switches
            && matches!(raw_event, Some(Value::String(s)) if s == "model_switch")
        {
            let old_s = py_str_or_empty(entry.get("old"));
            let new_s = py_str_or_empty(entry.get("new"));
            let reason_s = py_str_or_empty(entry.get("reason"));
            let err_s = py_str_or_empty(entry.get("error"));
            model_switches.push(json!({
                "timestamp": entry.get("timestamp").cloned().unwrap_or(Value::Null),
                "old": char_prefix(&old_s, 80),
                "new": char_prefix(&new_s, 80),
                "reason": char_prefix(&reason_s, 80),
                "error": char_prefix(&err_s, 160),
            }));
        }

        if collect_tool_errors && matches!(raw_event, Some(Value::String(s)) if s == "tool_error") {
            let fp_val = if !is_py_falsy(entry.get("fingerprint")) {
                py_str(entry.get("fingerprint").unwrap_or(&Value::Null))
            } else if !is_py_falsy(entry.get("detail")) {
                py_str(entry.get("detail").unwrap_or(&Value::Null))
            } else {
                "unknown".to_string()
            };
            let key = format!("tool_error::{fp_val}");
            if let Some(cluster) = tool_error_clusters.get_mut(&key) {
                cluster.count += 1;
                if timestamp.cmp_py(cluster.first_seen)? == Ordering::Less {
                    cluster.first_seen = timestamp;
                }
                if timestamp.cmp_py(cluster.last_seen)? == Ordering::Greater {
                    cluster.last_seen = timestamp;
                }
            } else {
                let example_src = if !is_py_falsy(entry.get("detail")) {
                    py_str(entry.get("detail").unwrap_or(&Value::Null))
                } else {
                    fp_val
                };
                let cluster = ToolErrorCluster {
                    fingerprint: key.clone(),
                    count: 1,
                    first_seen: timestamp,
                    last_seen: timestamp,
                    example: char_prefix(&example_src, 240).to_string(),
                    tool: entry.get("tool").cloned().unwrap_or_else(|| json!("?")),
                    exc_type: entry.get("exc_type").cloned().unwrap_or_else(|| json!("")),
                };
                tool_error_clusters.insert(key, cluster);
            }
        }
    }

    let counts_map: Map<String, Value> = counts
        .into_iter()
        .map(|(k, v)| (k, Value::from(v)))
        .collect();
    let tail_start = model_switches.len().saturating_sub(10);
    let switches_tail = model_switches[tail_start..].to_vec();

    let mut clusters_map = Map::new();
    for (k, c) in tool_error_clusters {
        clusters_map.insert(
            k,
            json!({
                "fingerprint": c.fingerprint,
                "source": "tool_error",
                "count": c.count,
                "first_seen": c.first_seen.to_iso_string(),
                "last_seen": c.last_seen.to_iso_string(),
                "example": c.example,
                "tool": c.tool,
                "exc_type": c.exc_type,
            }),
        );
    }

    let mut out = Map::new();
    out.insert("audit_event_counts".into(), Value::Object(counts_map));
    out.insert("optimizer_events".into(), Value::Array(optimizer_events));
    out.insert("model_switch_events".into(), Value::Array(switches_tail));
    out.insert("tool_error_clusters".into(), Value::Object(clusters_map));
    if track_indices {
        out.insert("parsed_indices".into(), json!(parsed_indices));
    }
    if let Some(w) = warning {
        out.insert("warning".into(), Value::String(w));
    }
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scan_audit_log_combined_projections() {
        let now = "2026-06-28T12:00:00+00:00";
        let old = "2026-06-26T12:00:00+00:00";
        let lines = vec![
            json!({"timestamp": now, "event": "optimizer_reviewed", "user_id": 23, "detail": "kept"}).to_string(),
            json!({"timestamp": now, "event": "model_switch", "user_id": 23, "old": "a", "new": "b", "reason": "fallback"}).to_string(),
            json!({"timestamp": now, "event": "tool_error", "user_id": 23, "fingerprint": "same", "detail": "f0", "tool": "fetch_url", "exc_type": "TimeoutError"}).to_string(),
            json!({"timestamp": now, "event": "tool_error", "user_id": 23, "fingerprint": "same", "detail": "f1", "tool": "fetch_url", "exc_type": "TimeoutError"}).to_string(),
            json!({"timestamp": now, "event": "optimizer_foreign", "user_id": 24}).to_string(),
            json!({"timestamp": old, "event": "optimizer_old", "user_id": 23}).to_string(),
            "not json".to_string(),
        ];
        let payload = json!({
            "cutoff_utc": "2026-06-28T11:00:00+00:00",
            "owner_user_id": 23,
            "allow_unowned": false,
            "lines": lines,
            "collect_events": true,
            "collect_model_switches": true,
            "collect_tool_errors": true,
            "track_indices": true,
        });
        let res = op_scan_audit_log(&payload).unwrap();
        assert_eq!(
            res["audit_event_counts"],
            json!({"optimizer_reviewed": 1, "model_switch": 1, "tool_error": 2})
        );
        assert_eq!(res["model_switch_events"].as_array().unwrap().len(), 1);
        assert_eq!(res["optimizer_events"].as_array().unwrap().len(), 1);
        assert_eq!(
            res["tool_error_clusters"]["tool_error::same"]["count"],
            json!(2)
        );
        assert_eq!(res["parsed_indices"], json!([0, 1, 2, 3, 4, 5, 6]));
    }
}
