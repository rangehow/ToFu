//! Pure state-machine transitions for `SynchronousWorkerRunner`.

use std::collections::{BTreeMap, HashSet};

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::contracts::{
    eval_safety_blockers, is_process_bound_worker_id, py_str_or_empty, strict_i64,
};

fn format_py_blockers_dict(blockers: &BTreeMap<String, Vec<&'static str>>) -> String {
    let mut out = String::from("{");
    for (idx, (kind, items)) in blockers.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push('\'');
        out.push_str(&kind.replace('\\', "\\\\").replace('\'', "\\'"));
        out.push_str("': (");
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push('\'');
            out.push_str(item);
            out.push('\'');
        }
        if items.len() == 1 {
            out.push(',');
        }
        out.push(')');
    }
    out.push('}');
    out
}

pub fn op_validate_runner_config(payload: &Value) -> CoreUtilsResult<Value> {
    let worker_id = py_str_or_empty(payload.get("worker_id")).trim().to_string();
    if worker_id.is_empty() || worker_id.chars().count() > 256 {
        return Err(CoreUtilsError::value_error(
            "worker_id must be 1..256 characters",
        ));
    }
    let lease_ms = payload
        .get("lease_ms")
        .and_then(strict_i64)
        .ok_or_else(|| CoreUtilsError::value_error("worker lease_ms must be 10000..300000"))?;
    if !(10_000..=300_000).contains(&lease_ms) {
        return Err(CoreUtilsError::value_error(
            "worker lease_ms must be 10000..300000",
        ));
    }
    let heartbeat_interval_ms = payload
        .get("heartbeat_interval_ms")
        .and_then(strict_i64)
        .ok_or_else(|| {
            CoreUtilsError::value_error("heartbeat interval must be positive and below lease")
        })?;
    if !(1..lease_ms).contains(&heartbeat_interval_ms) {
        return Err(CoreUtilsError::value_error(
            "heartbeat interval must be positive and below lease",
        ));
    }
    let mut seen = HashSet::new();
    if let Some(kinds) = payload.get("task_kinds").and_then(Value::as_array) {
        for item in kinds {
            let kind = item.as_str().unwrap_or("");
            if !seen.insert(kind) {
                return Err(CoreUtilsError::value_error(format!(
                    "duplicate worker task kind: {kind}"
                )));
            }
        }
    }
    Ok(json!({
        "worker_id": worker_id,
    }))
}

pub fn op_resolve_claimable_kinds(payload: &Value) -> CoreUtilsResult<Value> {
    let require = payload
        .get("require")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut claimable: Vec<String> = Vec::new();
    let mut blockers: BTreeMap<String, Vec<&'static str>> = BTreeMap::new();

    if let Some(regs) = payload.get("registrations").and_then(Value::as_array) {
        for reg in regs {
            let Some(obj) = reg.as_object() else {
                continue;
            };
            let kind = obj
                .get("task_kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let safety = obj.get("safety").and_then(Value::as_object);
            let missing = match safety {
                Some(map) => eval_safety_blockers(map)?,
                None => {
                    return Err(CoreUtilsError::type_error(
                        "worker safety durable_event_replay must be boolean",
                    ));
                }
            };
            if missing.is_empty() {
                claimable.push(kind.clone());
            }
            blockers.insert(kind, missing);
        }
    }
    claimable.sort();
    if require && claimable.is_empty() {
        let repr = format_py_blockers_dict(&blockers);
        return Err(CoreUtilsError::new(
            "WorkerConfigurationError",
            format!("no production-ready worker task kinds; blockers={repr}"),
        ));
    }
    Ok(json!({ "claimable": claimable }))
}

pub fn op_check_claimed_kind(payload: &Value) -> CoreUtilsResult<Value> {
    let task_kind = payload
        .get("task_kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_registration = payload
        .get("has_registration")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let safety_ready = payload
        .get("safety_ready")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let in_filter = payload
        .get("task_kinds")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(task_kind)));

    if !has_registration || !safety_ready || !in_filter {
        let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
        let fencing_token = payload
            .get("fencing_token")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        return Ok(json!({
            "ok": false,
            "result": {
                "state": "protocol_error",
                "task_id": task_id,
                "task_kind": task_kind,
                "fencing_token": fencing_token,
                "detail": "storage returned an unsupported worker task kind",
            },
        }));
    }
    Ok(json!({ "ok": true }))
}

pub fn op_build_failed_outcome(payload: &Value) -> CoreUtilsResult<Value> {
    let exc_message = payload
        .get("exc_message")
        .and_then(Value::as_str)
        .unwrap_or("");
    let exc_type = payload
        .get("exc_type")
        .and_then(Value::as_str)
        .unwrap_or("Exception");
    let replay_cursor = payload
        .get("replay_cursor")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let truncated: String = exc_message.trim().chars().take(4000).collect();
    let detail = if truncated.is_empty() {
        exc_type.to_string()
    } else {
        truncated
    };
    Ok(json!({
        "status": "failed",
        "result_ref": "",
        "error": {
            "kind": "worker_execution_failed",
            "message": "Durable worker handler failed.",
            "detail": detail,
            "exceptionType": exc_type,
        },
        "replay_cursor": replay_cursor,
    }))
}

pub fn op_default_cancel_outcome(payload: &Value) -> CoreUtilsResult<Value> {
    let cancel_reason = payload
        .get("cancel_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let replay_cursor = payload
        .get("replay_cursor")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let message = if cancel_reason.is_empty() {
        "Worker job was cancelled."
    } else {
        cancel_reason
    };
    Ok(json!({
        "status": "cancelled",
        "result_ref": "",
        "error": {
            "kind": "cancelled",
            "message": message,
        },
        "replay_cursor": replay_cursor,
    }))
}

pub fn op_eval_defer_result(payload: &Value) -> CoreUtilsResult<Value> {
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let task_kind = payload
        .get("task_kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    let fencing_token = payload
        .get("fencing_token")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let resp = payload.get("response").and_then(Value::as_object);
    if resp.is_some_and(|m| m.get("ok") == Some(&Value::Bool(true))) {
        return Ok(json!({
            "state": "suspended",
            "task_id": task_id,
            "task_kind": task_kind,
            "fencing_token": fencing_token,
            "detail": "",
        }));
    }
    let err_str = py_str_or_empty(resp.and_then(|m| m.get("error")));
    let detail = if err_str.is_empty() {
        "suspension fence refused".to_string()
    } else {
        err_str
    };
    Ok(json!({
        "state": "lease_lost",
        "task_id": task_id,
        "task_kind": task_kind,
        "fencing_token": fencing_token,
        "detail": detail,
    }))
}

pub fn op_eval_terminal_result(payload: &Value) -> CoreUtilsResult<Value> {
    let is_mapping = payload
        .get("response_is_mapping")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let resp = payload.get("response").and_then(Value::as_object);
    if !is_mapping || resp.is_none() {
        return Err(CoreUtilsError::new(
            "WorkerProtocolError",
            "Worker completion must return an authority acknowledgement",
        ));
    }
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let task_kind = payload
        .get("task_kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    let fencing_token = payload
        .get("fencing_token")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let outcome_status = payload
        .get("outcome_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if resp.is_some_and(|m| m.get("ok") == Some(&Value::Bool(true))) {
        return Ok(json!({
            "state": outcome_status,
            "task_id": task_id,
            "task_kind": task_kind,
            "fencing_token": fencing_token,
            "detail": "",
        }));
    }
    let err_str = py_str_or_empty(resp.and_then(|m| m.get("error")));
    let detail = if err_str.is_empty() {
        "terminal fence refused".to_string()
    } else {
        err_str
    };
    Ok(json!({
        "state": "lease_lost",
        "task_id": task_id,
        "task_kind": task_kind,
        "fencing_token": fencing_token,
        "detail": detail,
    }))
}

pub fn op_eval_pre_execution_step(payload: &Value) -> CoreUtilsResult<Value> {
    if payload
        .get("shutdown_set")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(json!({
            "action": "suspend_now",
            "replay_cursor": payload.get("replay_cursor").and_then(Value::as_i64).unwrap_or(0),
            "acknowledged_cancel_sequence": payload.get("cancel_sequence").and_then(Value::as_i64).unwrap_or(0),
        }));
    }
    if payload
        .get("authority_lost")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(json!({
            "action": "return_result",
            "result": {
                "state": "lease_lost",
                "task_id": payload.get("task_id").and_then(Value::as_str).unwrap_or(""),
                "task_kind": payload.get("task_kind").and_then(Value::as_str).unwrap_or(""),
                "fencing_token": payload.get("fencing_token").and_then(Value::as_i64).unwrap_or(0),
                "detail": "initial fence proof failed",
            },
        }));
    }
    Ok(json!({ "action": "proceed" }))
}

pub fn op_eval_post_execution_step(payload: &Value) -> CoreUtilsResult<Value> {
    let released = payload
        .get("released")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let shutdown_set = payload
        .get("shutdown_set")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let authority_lost = payload
        .get("authority_lost")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let settlement_unknown = payload
        .get("settlement_unknown")
        .and_then(Value::as_str)
        .unwrap_or("");
    let outcome_kind = payload
        .get("outcome_kind")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let outcome_status = payload
        .get("outcome_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cancel_requested = payload
        .get("cancel_requested")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
    let replay_cursor = payload
        .get("replay_cursor")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cancel_sequence = payload
        .get("cancel_sequence")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let task_kind = payload
        .get("task_kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    let fencing_token = payload
        .get("fencing_token")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    if released || shutdown_set {
        return Ok(json!({
            "action": "suspend_now",
            "available_at_ms": now_ms,
            "replay_cursor": replay_cursor,
            "acknowledged_cancel_sequence": cancel_sequence,
        }));
    }
    if authority_lost {
        return Ok(json!({
            "action": "return_result",
            "result": {
                "state": "lease_lost",
                "task_id": task_id,
                "task_kind": task_kind,
                "fencing_token": fencing_token,
                "detail": "fence was lost while the handler was running",
            },
        }));
    }
    if !settlement_unknown.is_empty() {
        return Ok(json!({
            "action": "return_result",
            "result": {
                "state": "settlement_unconfirmed",
                "task_id": task_id,
                "task_kind": task_kind,
                "fencing_token": fencing_token,
                "detail": settlement_unknown,
            },
        }));
    }
    match outcome_kind {
        "none" => Err(CoreUtilsError::new(
            "WorkerProtocolError",
            "worker execution produced no outcome",
        )),
        "suspension" => Ok(json!({ "action": "suspend_outcome" })),
        "outcome" => {
            if cancel_requested && outcome_status != "cancelled" {
                Ok(json!({ "action": "late_cancel_cleanup" }))
            } else {
                Ok(json!({ "action": "complete" }))
            }
        }
        _ => Err(CoreUtilsError::new(
            "WorkerProtocolError",
            "worker handler returned an invalid outcome",
        )),
    }
}

pub fn op_eval_final_release_plan(payload: &Value) -> CoreUtilsResult<Value> {
    let worker_id = payload
        .get("worker_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let result_state = payload.get("result_state").and_then(Value::as_str);
    let uncertain = matches!(
        result_state,
        None | Some(
            "protocol_error"
                | "lease_lost"
                | "settlement_unconfirmed"
                | "terminal_unconfirmed"
                | "suspension_unconfirmed"
        )
    );
    if is_process_bound_worker_id(worker_id) && uncertain {
        let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
        let lease_ms = payload.get("lease_ms").and_then(Value::as_i64).unwrap_or(0);
        let replay_cursor = payload
            .get("replay_cursor")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        return Ok(json!({
            "should_release": true,
            "available_at_ms": now_ms.saturating_add(lease_ms),
            "delay_ms": lease_ms,
            "replay_cursor": replay_cursor,
        }));
    }
    Ok(json!({ "should_release": false }))
}
