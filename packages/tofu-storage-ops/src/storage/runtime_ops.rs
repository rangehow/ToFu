//! StorageRuntime restart-breaker, status state machine, and event-batcher metrics quantiles.

use serde_json::{json, Value};

use crate::rpc::RpcResult;
use crate::storage::supervisor_ops::clamp_knob;

const DEGRADED_MESSAGE: &str = "Storage runtime is degraded after repeated sidecar crashes; it stays fenced while the start is retried minutes apart, and a server process restart retries at once";

pub fn op_breaker_config(payload: &Value) -> RpcResult<Value> {
    let raw_win = payload["window"].as_str().unwrap_or("");
    let raw_lim = payload["limit"].as_str().unwrap_or("");
    let (window, w1) = clamp_knob(
        raw_win,
        "TOFU_STORAGE_RESTART_CRASH_WINDOW_SECONDS",
        600.0,
        60.0,
        86400.0,
    );
    let (limit, w2) = clamp_knob(raw_lim, "TOFU_STORAGE_RESTART_CRASH_LIMIT", 5.0, 1.0, 100.0);
    let warnings: Vec<String> = [w1, w2].into_iter().flatten().collect();
    Ok(json!({
        "window": window,
        "limit": limit as i64,
        "warnings": warnings,
    }))
}

pub fn op_next_restart_delay(payload: &Value) -> RpcResult<Value> {
    let delay = payload["delay"].as_f64().unwrap_or(0.1);
    let after_trip = payload["after_trip"].as_bool().unwrap_or(false);
    let max_delay = payload["max_delay"].as_f64().unwrap_or(60.0);
    let window = payload["window"].as_f64().unwrap_or(600.0);
    let next = if after_trip {
        window.min(max_delay.max(delay * 2.0))
    } else {
        max_delay.min(delay * 2.0)
    };
    Ok(json!(next))
}

pub fn op_status_snapshot(payload: &Value) -> RpcResult<Value> {
    let sup_obj = payload.get("supervisor").and_then(Value::as_object);
    let sup_ready = sup_obj
        .and_then(|s| s.get("ready"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sup_state = sup_obj
        .and_then(|s| s.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("stopped");
    let rt_ready = payload["rt_ready"].as_bool().unwrap_or(false);
    let ready = rt_ready && sup_ready;
    let degraded = payload["degraded"].as_bool().unwrap_or(false);
    let has_refusal = payload.get("refusal").is_some_and(|v| !v.is_null());
    let stopping = payload["stopping"].as_bool().unwrap_or(false);
    let restarting = payload["restarting"].as_bool().unwrap_or(false);

    let state = if ready {
        "ready"
    } else if degraded {
        "degraded"
    } else if has_refusal && !stopping {
        "refused"
    } else if stopping && sup_state == "stopped" && !restarting {
        "stopped"
    } else if stopping {
        "stopping"
    } else if restarting {
        "restarting"
    } else {
        sup_state
    };

    let mut out = sup_obj.cloned().unwrap_or_default();
    out.insert("ready".into(), json!(ready));
    out.insert("state".into(), json!(state));
    out.insert("degraded".into(), json!(degraded));
    out.insert(
        "refusal".into(),
        if ready {
            Value::Null
        } else {
            payload.get("refusal").cloned().unwrap_or(Value::Null)
        },
    );
    out.insert("restarting".into(), json!(restarting));
    out.insert(
        "restart_attempts".into(),
        payload.get("restart_attempts").cloned().unwrap_or(json!(0)),
    );
    let exit_code = match payload.get("last_exit_code") {
        Some(v) if !v.is_null() => v.clone(),
        _ => sup_obj
            .and_then(|s| s.get("last_exit_code"))
            .cloned()
            .unwrap_or(Value::Null),
    };
    out.insert("last_exit_code".into(), exit_code);
    out.insert(
        "last_error".into(),
        payload.get("last_error").cloned().unwrap_or(json!("")),
    );
    out.insert(
        "unavailable_since".into(),
        payload
            .get("unavailable_since")
            .cloned()
            .unwrap_or(Value::Null),
    );
    Ok(Value::Object(out))
}

pub fn op_unavailable_state(payload: &Value) -> RpcResult<Value> {
    let degraded = payload["degraded"].as_bool().unwrap_or(false);
    let write = payload["write"].as_bool().unwrap_or(false);
    if degraded {
        Ok(json!({"message": DEGRADED_MESSAGE, "degraded": true}))
    } else {
        let msg = if write {
            "Storage writes are fenced while the sidecar is unavailable"
        } else {
            "Storage sidecar is unavailable"
        };
        Ok(json!({"message": msg, "degraded": false}))
    }
}

pub fn op_event_batcher_quantiles(payload: &Value) -> RpcResult<Value> {
    let samples_val = payload
        .get("samples")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut ordered: Vec<f64> = samples_val.iter().filter_map(Value::as_f64).collect();
    ordered.sort_by(|a, b| a.total_cmp(b));
    let n = ordered.len();
    let round3 = |v: f64| (v * 1000.0).round() / 1000.0;
    let pct = |q: f64| -> f64 {
        if n == 0 {
            return 0.0;
        }
        let idx = ((n as f64 * q).ceil() as isize - 1).max(0) as usize;
        round3(ordered[idx.min(n - 1)])
    };
    let max_ms = if n == 0 { 0.0 } else { round3(ordered[n - 1]) };
    Ok(json!({
        "persist_lag_samples": n,
        "persist_lag_p95_ms": pct(0.95),
        "persist_lag_p99_ms": pct(0.99),
        "persist_lag_max_ms": max_ms,
    }))
}
