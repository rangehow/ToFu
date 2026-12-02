#![forbid(unsafe_code)]
//! Checkpointed stage-graph state loading, reuse evaluation, invalidation
//! planning, independent batch validation, commit entry construction, and
//! event formatting (`lib/production/stages.py`).

use crate::error::{RpcError, RpcResult};
use crate::production::util::{
    payload_obj, py_float, py_int, py_str_or_empty, py_truthy, round_ties_even,
};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

const STATE_VERSION: i64 = 1;

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "production.stages.load_state" => op_load_state(payload),
        "production.stages.checkpoint_reusable" => op_checkpoint_reusable(payload),
        "production.stages.validate_independent" => op_validate_independent(payload),
        "production.stages.plan_invalidation" => op_plan_invalidation(payload),
        "production.stages.build_commit_entry" => op_build_commit_entry(payload),
        "production.stages.format_event" => op_format_event(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown production op: {op}"
        ))),
    }
}

fn op_load_state(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let state_path = obj
        .get("state_path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let raw_str = match fs::read_to_string(Path::new(state_path)) {
        Ok(s) => s,
        Err(_) => {
            return Ok(json!({
                "state": {"version": STATE_VERSION, "stages": {}},
                "incompatible": false,
            }));
        }
    };
    let parsed: Value = match serde_json::from_str(&raw_str) {
        Ok(v) => v,
        Err(_) => {
            return Ok(json!({
                "state": {"version": STATE_VERSION, "stages": {}},
                "incompatible": false,
            }));
        }
    };
    let Some(map) = parsed.as_object() else {
        return Ok(json!({
            "state": {"version": STATE_VERSION, "stages": {}},
            "incompatible": true,
        }));
    };
    let version_ok = match map.get("version") {
        Some(Value::Number(n)) => n.as_i64() == Some(STATE_VERSION),
        _ => false,
    };
    if !version_ok {
        return Ok(json!({
            "state": {"version": STATE_VERSION, "stages": {}},
            "incompatible": true,
        }));
    }
    let stages = match map.get("stages") {
        Some(Value::Object(s)) => Value::Object(s.clone()),
        _ => json!({}),
    };
    Ok(json!({
        "state": {"version": STATE_VERSION, "stages": stages},
        "incompatible": false,
    }))
}

fn op_checkpoint_reusable(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let entry = obj.get("entry").and_then(Value::as_object);
    let Some(entry) = entry else {
        return Ok(json!({"reusable": false, "reason": "missing", "debug": null}));
    };
    let stage_ver = obj
        .get("checkpoint_version")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !stage_ver.is_empty() {
        let entry_ver = entry.get("checkpoint_version").and_then(Value::as_str);
        if entry_ver != Some(stage_ver) {
            return Ok(json!({"reusable": false, "reason": "version changed", "debug": null}));
        }
    }
    let stage_contract = obj
        .get("checkpoint_contract")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !stage_contract.is_empty() {
        if let Some(entry_contract_val) = entry.get("checkpoint_contract") {
            if py_truthy(entry_contract_val) {
                let same = entry_contract_val.as_str() == Some(stage_contract);
                if !same {
                    return Ok(json!({
                        "reusable": false,
                        "reason": "workflow contract changed",
                        "debug": null,
                    }));
                }
            }
        }
    }
    if let Some(ttl_val) = obj.get("resume_ttl_s") {
        if !ttl_val.is_null() {
            let now = py_float(obj.get("now")).unwrap_or(0.0);
            let Some(at) = py_float(entry.get("at")) else {
                return Ok(json!({
                    "reusable": false,
                    "reason": "checkpoint has no valid timestamp",
                    "debug": "invalid or missing checkpoint 'at' timestamp",
                }));
            };
            let age = (now - at).max(0.0);
            let ttl = py_float(Some(ttl_val)).unwrap_or(0.0).max(0.0);
            if age > ttl {
                let age_disp = age.round_ties_even() as i64;
                let ttl_disp = ttl.round_ties_even() as i64;
                return Ok(json!({
                    "reusable": false,
                    "reason": format!("expired ({age_disp}s > {ttl_disp}s)"),
                    "debug": null,
                }));
            }
        }
    }
    Ok(json!({"reusable": true, "reason": "", "debug": null}))
}

fn op_validate_independent(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let names: Vec<String> = obj
        .get("names")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| py_str_or_empty(Some(v))).collect())
        .unwrap_or_default();
    let mut name_set: HashSet<&str> = HashSet::with_capacity(names.len());
    for name in &names {
        if !name_set.insert(name.as_str()) {
            return Err(RpcError::value_error(
                "independent stage names must be unique",
            ));
        }
    }
    let mut dependents: Vec<String> = Vec::new();
    let mut dep_seen: HashSet<String> = HashSet::new();
    if let Some(raw_deps) = obj.get("dependent_stage_names").and_then(Value::as_array) {
        for item in raw_deps {
            if !py_truthy(item) {
                continue;
            }
            let s = py_str_or_empty(Some(item));
            if !s.is_empty() && dep_seen.insert(s.clone()) {
                dependents.push(s);
            }
        }
    }
    let mut overlap: Vec<String> = dependents
        .iter()
        .filter(|d| name_set.contains(d.as_str()))
        .cloned()
        .collect();
    if !overlap.is_empty() {
        overlap.sort();
        return Err(RpcError::value_error(format!(
            "dependent stage names overlap siblings: {}",
            overlap.join(",")
        )));
    }
    Ok(json!({"dependents": dependents}))
}

fn op_plan_invalidation(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let existing: HashSet<String> = obj
        .get("existing_keys")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    let mut ordered_targets: Vec<String> = Vec::new();
    let mut target_seen: HashSet<String> = HashSet::new();
    if let Some(targets) = obj.get("targets").and_then(Value::as_array) {
        for t in targets {
            if !py_truthy(t) {
                continue;
            }
            let s = py_str_or_empty(Some(t));
            if !s.is_empty() && target_seen.insert(s.clone()) {
                ordered_targets.push(s);
            }
        }
    }
    let removed: Vec<String> = ordered_targets
        .into_iter()
        .filter(|name| existing.contains(name))
        .collect();
    let removed_set: HashSet<&str> = removed.iter().map(String::as_str).collect();

    let dependents: Vec<String> = obj
        .get("dependents")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let total = py_int(obj.get("total"), 0);
    let mode = obj.get("mode").and_then(Value::as_str).unwrap_or("suffix");

    let mut events: Vec<Value> = Vec::new();
    if let Some(specs) = obj.get("pending_specs").and_then(Value::as_array) {
        for spec in specs {
            let Some(sm) = spec.as_object() else {
                continue;
            };
            let stage = sm.get("stage").and_then(Value::as_str).unwrap_or_default();
            let index = py_int(sm.get("index"), 0);
            let resumable = sm.get("resumable").and_then(Value::as_bool).unwrap_or(true);
            let stale_reason = sm
                .get("stale_reason")
                .and_then(Value::as_str)
                .unwrap_or_default();

            let relevant: Vec<String> = if mode == "independent" {
                std::iter::once(stage.to_string())
                    .chain(dependents.iter().cloned())
                    .filter(|n| removed_set.contains(n.as_str()))
                    .collect()
            } else {
                removed.clone()
            };
            if relevant.is_empty() {
                continue;
            }
            let reason = if resumable {
                stale_reason
            } else {
                "stage is non-resumable"
            };
            events.push(json!({
                "type": "stage_checkpoint_invalidated",
                "stage": stage,
                "reason": reason,
                "stages": relevant,
                "index": index,
                "total": total,
            }));
        }
    }

    Ok(json!({
        "removed": removed,
        "events": events,
    }))
}

fn op_build_commit_entry(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let now = py_float(obj.get("now")).unwrap_or(0.0);
    let checkpoint_version = obj
        .get("checkpoint_version")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let checkpoint_contract = obj
        .get("checkpoint_contract")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut entry = Map::new();
    entry.insert("ok".to_string(), Value::Bool(true));
    if let Some(num) = serde_json::Number::from_f64(round_ties_even(now, 3)) {
        entry.insert("at".to_string(), Value::Number(num));
    }
    entry.insert(
        "checkpoint_version".to_string(),
        Value::String(checkpoint_version.to_string()),
    );
    if !checkpoint_contract.is_empty() {
        entry.insert(
            "checkpoint_contract".to_string(),
            Value::String(checkpoint_contract.to_string()),
        );
    }
    Ok(Value::Object(entry))
}

fn op_format_event(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or_default();
    let stage = obj.get("stage").and_then(Value::as_str).unwrap_or_default();
    let index = py_int(obj.get("index"), 0);
    let total = py_int(obj.get("total"), 0);
    let clipped_errors = || -> Vec<Value> {
        obj.get("errors")
            .and_then(Value::as_array)
            .map(|a| a.iter().take(4).cloned().collect())
            .unwrap_or_default()
    };
    let ev = match kind {
        "started" => json!({
            "type": "stage_started",
            "stage": stage,
            "index": index,
            "total": total,
            "attempt": py_int(obj.get("attempt"), 1),
        }),
        "done" => {
            let elapsed = py_float(obj.get("elapsed_s")).unwrap_or(0.0);
            json!({
                "type": "stage_done",
                "stage": stage,
                "index": index,
                "total": total,
                "elapsed_s": round_ties_even(elapsed, 2),
            })
        }
        "retry" => json!({
            "type": "stage_retry",
            "stage": stage,
            "attempt": py_int(obj.get("attempt"), 1),
            "errors": clipped_errors(),
        }),
        "skipped" => json!({
            "type": "stage_skipped",
            "stage": stage,
            "index": index,
            "total": total,
            "resumed": obj.get("resumed").and_then(Value::as_bool).unwrap_or(true),
        }),
        "failed" => json!({
            "type": "stage_failed",
            "stage": stage,
            "index": index,
            "total": total,
            "detail": obj.get("detail").and_then(Value::as_str).unwrap_or_default(),
            "errors": clipped_errors(),
        }),
        _ => {
            return Err(RpcError::value_error(format!(
                "unknown stage event kind: {kind}"
            )))
        }
    };
    Ok(ev)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reusable_checks_version_contract_and_ttl() {
        let entry = json!({"ok": true, "at": 1000.0, "checkpoint_version": "v1"});
        let fresh = dispatch(
            "production.stages.checkpoint_reusable",
            &json!({"entry": entry, "checkpoint_version": "v1", "checkpoint_contract": "", "resume_ttl_s": 10.0, "now": 1005.0}),
        )
        .unwrap();
        assert_eq!(fresh["reusable"], true);

        let expired = dispatch(
            "production.stages.checkpoint_reusable",
            &json!({"entry": entry, "checkpoint_version": "v1", "checkpoint_contract": "", "resume_ttl_s": 10.0, "now": 1020.0}),
        )
        .unwrap();
        assert_eq!(expired["reusable"], false);
        assert_eq!(expired["reason"], "expired (20s > 10s)");
    }

    #[test]
    fn independent_validation_catches_duplicates_and_overlap() {
        let dup = dispatch(
            "production.stages.validate_independent",
            &json!({"names": ["a", "a"], "dependent_stage_names": []}),
        )
        .unwrap_err();
        assert!(dup.message.contains("unique"));

        let ov = dispatch(
            "production.stages.validate_independent",
            &json!({"names": ["a", "b"], "dependent_stage_names": ["b", "c"]}),
        )
        .unwrap_err();
        assert!(ov.message.contains("overlap siblings: b"));
    }
}
