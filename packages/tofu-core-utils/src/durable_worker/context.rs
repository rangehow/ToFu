//! Pure state-machine transitions and authority gates for `WorkerExecutionContext`.

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::contracts::{py_int_or_zero, py_str_or_empty, strict_nonneg_i64};

pub fn op_context_advance_cursor(payload: &Value) -> CoreUtilsResult<Value> {
    let current = payload.get("current").and_then(Value::as_i64).unwrap_or(0);
    let next = payload
        .get("replay_cursor")
        .and_then(strict_nonneg_i64)
        .ok_or_else(|| CoreUtilsError::value_error("replay cursor must be non-negative"))?;
    Ok(json!(current.max(next)))
}

fn observe_state_map(
    state: Option<&Map<String, Value>>,
    cur_cursor: i64,
    cur_cancel_seq: i64,
    cur_cancel_reason: &str,
) -> CoreUtilsResult<Value> {
    let Some(obj) = state else {
        return Ok(json!({
            "authority_lost": true,
            "replay_cursor": cur_cursor,
            "cancel_sequence": cur_cancel_seq,
            "cancel_reason": cur_cancel_reason,
            "cancel_requested": false,
        }));
    };
    if obj.get("ok") != Some(&Value::Bool(true)) {
        return Ok(json!({
            "authority_lost": true,
            "replay_cursor": cur_cursor,
            "cancel_sequence": cur_cancel_seq,
            "cancel_reason": cur_cancel_reason,
            "cancel_requested": false,
        }));
    }
    let next_cursor = py_int_or_zero(obj.get("replayCursor"))
        .map_err(|_| CoreUtilsError::value_error("replay cursor must be non-negative"))?;
    if next_cursor < 0 {
        return Err(CoreUtilsError::value_error(
            "replay cursor must be non-negative",
        ));
    }
    let merged_cursor = cur_cursor.max(next_cursor);
    let next_cancel_seq = py_int_or_zero(obj.get("cancelSequence"))
        .map_err(|_| CoreUtilsError::value_error("invalid cancelSequence"))?;
    let (cancel_requested, out_seq, out_reason) = if next_cancel_seq > 0 {
        if next_cancel_seq >= cur_cancel_seq {
            (
                true,
                next_cancel_seq,
                py_str_or_empty(obj.get("cancelReason")),
            )
        } else {
            (true, cur_cancel_seq, cur_cancel_reason.to_string())
        }
    } else {
        (false, cur_cancel_seq, cur_cancel_reason.to_string())
    };
    Ok(json!({
        "authority_lost": false,
        "replay_cursor": merged_cursor,
        "cancel_sequence": out_seq,
        "cancel_reason": out_reason,
        "cancel_requested": cancel_requested,
    }))
}

pub fn op_context_observe_state(payload: &Value) -> CoreUtilsResult<Value> {
    let cur_cursor = payload
        .get("replay_cursor")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cur_cancel_seq = payload
        .get("cancel_sequence")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cur_cancel_reason = payload
        .get("cancel_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let state = payload.get("payload").and_then(Value::as_object);
    observe_state_map(state, cur_cursor, cur_cancel_seq, cur_cancel_reason)
}

pub fn op_context_observe_heartbeat(payload: &Value) -> CoreUtilsResult<Value> {
    let cur_cursor = payload
        .get("replay_cursor")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cur_cancel_seq = payload
        .get("cancel_sequence")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cur_cancel_reason = payload
        .get("cancel_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let resp = payload.get("payload").and_then(Value::as_object);
    let ok = resp.is_some_and(|m| m.get("ok") == Some(&Value::Bool(true)));
    let job = if ok {
        resp.and_then(|m| m.get("job")).and_then(Value::as_object)
    } else {
        None
    };
    let Some(job) = job else {
        return Ok(json!({
            "authority_lost": true,
            "replay_cursor": cur_cursor,
            "cancel_sequence": cur_cancel_seq,
            "cancel_reason": cur_cancel_reason,
            "cancel_requested": false,
        }));
    };
    let mut state = Map::new();
    state.insert("ok".into(), Value::Bool(true));
    if let Some(v) = job.get("replayCursor") {
        state.insert("replayCursor".into(), v.clone());
    }
    if let Some(v) = job.get("cancelSequence") {
        state.insert("cancelSequence".into(), v.clone());
    }
    if let Some(v) = job.get("cancelReason") {
        state.insert("cancelReason".into(), v.clone());
    }
    observe_state_map(Some(&state), cur_cursor, cur_cancel_seq, cur_cancel_reason)
}

pub fn op_context_gate(payload: &Value) -> CoreUtilsResult<Value> {
    let mode = payload.get("mode").and_then(Value::as_str).unwrap_or("");
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let local_lost = payload
        .get("local_authority_lost")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let shutdown_set = payload
        .get("shutdown_set")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let authority_lost = local_lost || shutdown_set;
    let cancel_requested = payload
        .get("cancel_requested")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cancel_reason = payload
        .get("cancel_reason")
        .and_then(Value::as_str)
        .unwrap_or("");

    let cancel_msg = || {
        if cancel_reason.is_empty() {
            "worker job was cancelled".to_string()
        } else {
            cancel_reason.to_string()
        }
    };

    match mode {
        "publication_claim" => {
            let terminal = payload
                .get("terminal")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let draining = payload
                .get("draining")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let settling = terminal || draining;
            if local_lost || (!settling && authority_lost) {
                return Err(CoreUtilsError::new(
                    "WorkerLeaseLost",
                    format!("worker fence lost for {task_id}"),
                ));
            }
            if cancel_requested && !settling {
                return Err(CoreUtilsError::new(
                    "WorkerCancellationRequested",
                    cancel_msg(),
                ));
            }
            let worker_id = payload
                .get("worker_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let fencing_token = payload
                .get("fencing_token")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Ok(json!({
                "worker_id": worker_id,
                "fencing_token": fencing_token,
            }))
        }
        "checkpoint" => {
            let allow_cancelled = payload
                .get("allow_cancelled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if authority_lost {
                return Err(CoreUtilsError::new(
                    "WorkerLeaseLost",
                    format!("worker fence lost for {task_id}"),
                ));
            }
            if cancel_requested && !allow_cancelled {
                return Err(CoreUtilsError::new(
                    "WorkerCancellationRequested",
                    cancel_msg(),
                ));
            }
            Ok(Value::Null)
        }
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown context gate mode: {mode}"
        ))),
    }
}
