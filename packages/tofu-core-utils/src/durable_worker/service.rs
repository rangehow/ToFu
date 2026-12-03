//! Pure scheduling, reaping, config validation, and lifecycle state machine for `DurableWorkerService`.

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::contracts::strict_i64;

pub(crate) fn compute_next_probe(
    known: bool,
    claimed: bool,
    claimable_in_ms: Option<i64>,
    now: f64,
    failure_backoff_ms: i64,
    horizon_reanchor_ms: i64,
) -> Option<f64> {
    if !known || claimed {
        return Some(now);
    }
    let delay = claimable_in_ms?;
    if delay == 0 {
        return Some(now + (failure_backoff_ms as f64) / 1000.0);
    }
    Some(now + (delay.min(horizon_reanchor_ms) as f64) / 1000.0)
}

pub fn op_validate_service_config(payload: &Value) -> CoreUtilsResult<Value> {
    let invalid_principal = || {
        CoreUtilsError::permission_error(
            "Durable worker service requires an ownerless worker control principal",
        )
    };
    if payload.get("principal_is_context").and_then(Value::as_bool) != Some(true) {
        return Err(invalid_principal());
    }
    let principal = payload
        .get("principal")
        .and_then(Value::as_object)
        .ok_or_else(invalid_principal)?;
    let control_scope = payload
        .get("control_scope")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid_principal)?;

    let kind_ok = principal.get("kind").and_then(Value::as_str) == Some("system");
    let owner_ok = matches!(principal.get("owner_user_id"), None | Some(Value::Null));
    let tenant_ok = matches!(principal.get("tenant_id"), None | Some(Value::Null));
    let scopes_ok = principal
        .get("scopes")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.len() == 1 && arr[0].as_str() == Some(control_scope));

    if !kind_ok || !owner_ok || !tenant_ok || !scopes_ok {
        return Err(invalid_principal());
    }
    let max_workers = payload
        .get("max_workers")
        .and_then(strict_i64)
        .filter(|&n| n >= 1)
        .ok_or_else(|| {
            CoreUtilsError::value_error(
                "Durable worker idle worker hint must be a positive integer",
            )
        })?;
    Ok(json!({ "ok": true, "max_workers": max_workers }))
}

pub fn op_service_next_probe(payload: &Value) -> CoreUtilsResult<Value> {
    let known = payload
        .get("known")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let claimed = payload
        .get("claimed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let claimable_in_ms = payload.get("claimable_in_ms").and_then(Value::as_i64);
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let failure_backoff_ms = payload
        .get("failure_backoff_ms")
        .and_then(Value::as_i64)
        .unwrap_or(1000);
    let horizon_reanchor_ms = payload
        .get("horizon_reanchor_ms")
        .and_then(Value::as_i64)
        .unwrap_or(60_000);

    match compute_next_probe(
        known,
        claimed,
        claimable_in_ms,
        now,
        failure_backoff_ms,
        horizon_reanchor_ms,
    ) {
        Some(t) => Ok(json!(t)),
        None => Ok(Value::Null),
    }
}

pub fn op_service_reap_outcomes(payload: &Value) -> CoreUtilsResult<Value> {
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let failure_backoff_ms = payload
        .get("failure_backoff_ms")
        .and_then(Value::as_i64)
        .unwrap_or(1000);
    let backoff_secs = (failure_backoff_ms as f64) / 1000.0;

    let mut backoff_until = now;
    let mut settled = false;
    let mut warnings = Vec::new();

    if let Some(items) = payload.get("items").and_then(Value::as_array) {
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            if obj.get("ok").and_then(Value::as_bool) != Some(true) {
                backoff_until = backoff_until.max(now + backoff_secs);
                settled = true;
                continue;
            }
            let claimed = obj.get("claimed").and_then(Value::as_bool).unwrap_or(false);
            settled = settled || claimed;
            let state = obj.get("state").and_then(Value::as_str).unwrap_or("");
            let task_id = obj
                .get("task_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("-");
            let detail = obj
                .get("detail")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("-");
            match state {
                "succeeded" | "failed" | "cancelled" | "suspended" | "idle" => {}
                "settlement_unconfirmed" => {
                    warnings.push(Value::String(format!(
                        "[DurableWorker] worker outcome requires recovery: {state} task={task_id} detail={detail}"
                    )));
                }
                "lease_lost"
                | "protocol_error"
                | "terminal_unconfirmed"
                | "suspension_unconfirmed" => {
                    warnings.push(Value::String(format!(
                        "[DurableWorker] worker outcome requires recovery: {state} task={task_id} detail={detail}"
                    )));
                    backoff_until = backoff_until.max(now + backoff_secs);
                }
                other => {
                    return Err(CoreUtilsError::value_error(format!(
                        "unexpected worker run state: {other}"
                    )));
                }
            }
        }
    }

    Ok(json!({
        "backoff_until": backoff_until,
        "settled": settled,
        "warnings": warnings,
    }))
}

pub fn op_service_coordinator_step(payload: &Value) -> CoreUtilsResult<Value> {
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let prev_backoff = payload
        .get("backoff_until")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let reaped_until = payload
        .get("reaped_until")
        .and_then(Value::as_f64)
        .unwrap_or(now);
    let settled = payload
        .get("settled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut due = payload.get("due").and_then(Value::as_f64);
    let has_pending = payload
        .get("has_pending")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pending_resolved = payload
        .get("pending_resolved")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pending_known = payload
        .get("pending_known")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pending_claimed = payload
        .get("pending_claimed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pending_claimable_in_ms = payload
        .get("pending_claimable_in_ms")
        .and_then(Value::as_i64);
    let admitted = payload
        .get("admitted")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let claim_hint_set = payload
        .get("claim_hint_set")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let failure_backoff_ms = payload
        .get("failure_backoff_ms")
        .and_then(Value::as_i64)
        .unwrap_or(1000);
    let horizon_reanchor_ms = payload
        .get("horizon_reanchor_ms")
        .and_then(Value::as_i64)
        .unwrap_or(60_000);

    let backoff_until = prev_backoff.max(reaped_until);
    let clear_pending = has_pending && pending_resolved;
    if clear_pending {
        due = compute_next_probe(
            pending_known,
            pending_claimed,
            pending_claimable_in_ms,
            now,
            failure_backoff_ms,
            horizon_reanchor_ms,
        );
    }
    if settled {
        due = Some(now);
    }
    let pending_is_none = !has_pending || clear_pending;
    let should_submit = admitted
        && pending_is_none
        && now >= backoff_until
        && (claim_hint_set || due.is_some_and(|d| now >= d));
    let pending_after_none = pending_is_none && !should_submit;
    let wait_deadline = if pending_after_none && admitted {
        let target = if claim_hint_set { Some(now) } else { due };
        target.map(|t| t.max(backoff_until))
    } else {
        None
    };

    Ok(json!({
        "backoff_until": backoff_until,
        "due": due,
        "clear_pending": clear_pending,
        "should_submit": should_submit,
        "wait_deadline": wait_deadline,
    }))
}

pub fn op_service_lifecycle_transition(payload: &Value) -> CoreUtilsResult<Value> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
    match action {
        "start_begin" => match state {
            "running" => Ok(json!({
                "action": "return_false",
                "next_state": "running",
                "launched": false,
            })),
            "new" => Ok(json!({
                "action": "launch",
                "next_state": "starting",
                "launched": true,
            })),
            "starting" => Ok(json!({
                "action": "wait",
                "next_state": "starting",
                "launched": false,
            })),
            _ => Err(CoreUtilsError::runtime_error(
                "A stopped durable worker service cannot restart",
            )),
        },
        "start_finish" => {
            if state != "running" {
                return Err(CoreUtilsError::runtime_error(
                    "Durable worker service stopped during startup",
                ));
            }
            let launched = payload
                .get("launched")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(json!({ "launched": launched }))
        }
        "stop_begin" => {
            let next_state = match state {
                "new" => "stopped",
                "starting" | "running" => "stopping",
                other => other,
            };
            Ok(json!({ "next_state": next_state }))
        }
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown durable worker lifecycle action: {action}"
        ))),
    }
}

pub fn op_runtime_ensure_plan(payload: &Value) -> CoreUtilsResult<Value> {
    if payload
        .get("shutdown_requested")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(CoreUtilsError::runtime_error(
            "Cannot start durable workers during shutdown",
        ));
    }
    let current_state = payload.get("current_state").and_then(Value::as_str);
    let need_create = matches!(current_state, None | Some("stopped" | "failed"));
    Ok(json!({ "need_create": need_create }))
}
