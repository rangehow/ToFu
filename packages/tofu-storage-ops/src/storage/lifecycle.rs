//! Managed-sidecar lifecycle planners: startup stall accounting, managed-child
//! liveness streak accounting, and fail-closed native transport resolution.
//!
//! These are the pure state machines behind `lib/storage/supervisor.py`.
//! Python keeps the threads, the probe, process spawning and logging; this
//! module owns the decisions: when a startup budget stalls or expires, when a
//! probe streak ends or expires, which report may be emitted, and which
//! transport a configuration selects. Every function is deterministic and
//! clock-free: callers pass `now` and receive the next state.

use serde_json::{json, Map, Value};

use crate::rpc::{RpcError, RpcResult};

fn required_number(payload: &Value, key: &str) -> RpcResult<f64> {
    payload
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| RpcError::value(format!("{key} must be a finite number")))
}

fn required_state<'a>(payload: &'a Value, key: &str) -> RpcResult<&'a Map<String, Value>> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value(format!("{key} must be a state object")))
}

fn state_number(state: &Map<String, Value>, key: &str) -> RpcResult<f64> {
    state
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| RpcError::value(format!("state.{key} must be a finite number")))
}

fn state_i64(state: &Map<String, Value>, key: &str) -> RpcResult<i64> {
    state
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value(format!("state.{key} must be an integer")))
}

// ── Startup stall deadline ───────────────────────────────────────────────────

fn startup_state(
    stall_timeout: f64,
    stall_deadline: f64,
    hard_deadline: f64,
    phase: &str,
    completed_bytes: i64,
    total_bytes: i64,
) -> Value {
    json!({
        "stall_timeout": stall_timeout,
        "stall_deadline": stall_deadline,
        "hard_deadline": hard_deadline,
        "phase": phase,
        "completed_bytes": completed_bytes,
        "total_bytes": total_bytes,
    })
}

fn startup_init(payload: &Value) -> RpcResult<Value> {
    let started_at = required_number(payload, "started_at")?;
    let stall_timeout = required_number(payload, "stall_timeout")?.max(0.001);
    let hard_timeout = required_number(payload, "hard_timeout")?.max(stall_timeout);
    Ok(startup_state(
        stall_timeout,
        started_at + stall_timeout,
        started_at + hard_timeout,
        "",
        0,
        0,
    ))
}

fn startup_observe(payload: &Value) -> RpcResult<Value> {
    let state = required_state(payload, "state")?;
    let progress = required_state(payload, "progress")?;
    let now = required_number(payload, "now")?;
    let stall_timeout = state_number(state, "stall_timeout")?;
    let previous_phase = state.get("phase").and_then(Value::as_str).unwrap_or("");
    let previous_completed = state_i64(state, "completed_bytes")?;
    let previous_total = state_i64(state, "total_bytes")?;
    let phase = progress
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let completed = progress
        .get("completed_bytes")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value("progress.completed_bytes must be an integer"))?;
    let total = progress
        .get("total_bytes")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value("progress.total_bytes must be an integer"))?;
    let heartbeat = progress
        .get("heartbeat")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if completed < 0 || total < 0 {
        return Err(RpcError::value(
            "storage startup progress must be non-negative",
        ));
    }
    let phase_changed = phase != previous_phase;
    if !phase_changed {
        if total != previous_total {
            return Err(RpcError::value(
                "storage startup progress total changed within one phase",
            ));
        }
        if completed < previous_completed {
            return Err(RpcError::value("storage startup progress moved backwards"));
        }
    }
    let advanced = phase_changed || completed > previous_completed || heartbeat;
    let stall_deadline = if advanced {
        now + stall_timeout
    } else {
        state_number(state, "stall_deadline")?
    };
    Ok(json!({
        "state": startup_state(
            stall_timeout,
            stall_deadline,
            state_number(state, "hard_deadline")?,
            phase,
            completed,
            total,
        ),
        "advanced": advanced,
    }))
}

fn startup_remaining(payload: &Value) -> RpcResult<Value> {
    let state = required_state(payload, "state")?;
    let now = required_number(payload, "now")?;
    let remaining = (state_number(state, "stall_deadline")?
        .min(state_number(state, "hard_deadline")?)
        - now)
        .max(0.0);
    Ok(json!(remaining))
}

fn startup_timeout_error(payload: &Value) -> RpcResult<Value> {
    let state = required_state(payload, "state")?;
    let now = required_number(payload, "now")?;
    let phase = state.get("phase").and_then(Value::as_str).unwrap_or("");
    let completed = state_i64(state, "completed_bytes")?;
    let total = state_i64(state, "total_bytes")?;
    let detail = if phase.is_empty() {
        String::new()
    } else {
        format!(" phase={phase} progress={completed}/{total}")
    };
    if now >= state_number(state, "hard_deadline")? {
        Ok(json!({
            "kind": "hard",
            "message": format!("storage sidecar startup exceeded its hard timeout{detail}"),
        }))
    } else {
        Ok(json!({
            "kind": "stalled",
            "message": format!("storage sidecar startup stalled without progress{detail}"),
        }))
    }
}

pub fn op_startup_deadline(payload: &Value) -> RpcResult<Value> {
    match payload.get("action").and_then(Value::as_str).unwrap_or("") {
        "init" => startup_init(payload),
        "observe" => startup_observe(payload),
        "remaining" => startup_remaining(payload),
        "timeout_error" => startup_timeout_error(payload),
        other => Err(RpcError::value(format!(
            "unknown startup deadline action: {other}"
        ))),
    }
}

// ── Liveness streak ─────────────────────────────────────────────────────────

fn liveness_state(
    threshold: i64,
    budget_seconds: f64,
    failures: i64,
    since: Option<f64>,
    slow: bool,
    last_report: &Map<String, Value>,
) -> Value {
    json!({
        "threshold": threshold,
        "budget_seconds": budget_seconds,
        "failures": failures,
        "since": since,
        "slow": slow,
        "last_report": Value::Object(last_report.clone()),
    })
}

fn last_report(state: &Map<String, Value>) -> Map<String, Value> {
    state
        .get("last_report")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn liveness_init(payload: &Value) -> RpcResult<Value> {
    let threshold = payload
        .get("threshold")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value("threshold must be an integer"))?;
    let budget_seconds = required_number(payload, "budget_seconds")?;
    if threshold < 1 || !budget_seconds.is_finite() || budget_seconds < 0.0 {
        return Err(RpcError::value(
            "liveness threshold must be positive and budget non-negative",
        ));
    }
    Ok(json!({
        "state": liveness_state(threshold, budget_seconds, 0, None, false, &Map::new()),
    }))
}

fn liveness_served(payload: &Value) -> RpcResult<Value> {
    let state = required_state(payload, "state")?;
    let ended = state_i64(state, "failures")?;
    let late = payload
        .get("late")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(json!({
        "state": liveness_state(
            state_i64(state, "threshold")?,
            state_number(state, "budget_seconds")?,
            0,
            None,
            late,
            &last_report(state),
        ),
        "ended": ended,
    }))
}

fn liveness_failed(payload: &Value) -> RpcResult<Value> {
    let state = required_state(payload, "state")?;
    let now = required_number(payload, "now")?;
    let failures = state_i64(state, "failures")? + 1;
    let since = match state.get("since") {
        Some(Value::Number(number)) => number.as_f64(),
        _ => Some(now),
    };
    Ok(json!({
        "state": liveness_state(
            state_i64(state, "threshold")?,
            state_number(state, "budget_seconds")?,
            failures,
            since,
            state.get("slow").and_then(Value::as_bool).unwrap_or(false),
            &last_report(state),
        ),
    }))
}

fn liveness_evaluate(payload: &Value) -> RpcResult<Value> {
    let state = required_state(payload, "state")?;
    let now = required_number(payload, "now")?;
    let failures = state_i64(state, "failures")?;
    let threshold = state_i64(state, "threshold")?;
    let budget_seconds = state_number(state, "budget_seconds")?;
    let since = match state.get("since") {
        Some(Value::Number(number)) => number.as_f64(),
        _ => None,
    };
    let unresponsive_for = since.map_or(0.0, |since| (now - since).max(0.0));
    let expired = failures >= threshold && unresponsive_for >= budget_seconds;
    Ok(json!({
        "state": Value::Object(state.clone()),
        "failures": failures,
        "threshold": threshold,
        "budget_seconds": budget_seconds,
        "slow": state.get("slow").and_then(Value::as_bool).unwrap_or(false),
        "unresponsive_for": unresponsive_for,
        "expired": expired,
    }))
}

fn liveness_report_due(payload: &Value) -> RpcResult<Value> {
    let state = required_state(payload, "state")?;
    let now = required_number(payload, "now")?;
    let interval = required_number(payload, "interval")?;
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if kind.is_empty() {
        return Err(RpcError::value("report kind must be non-empty"));
    }
    let mut reports = last_report(state);
    let previous = reports
        .get(kind)
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let due = now - previous >= interval;
    if due {
        reports.insert(kind.to_owned(), json!(now));
    }
    Ok(json!({
        "state": liveness_state(
            state_i64(state, "threshold")?,
            state_number(state, "budget_seconds")?,
            state_i64(state, "failures")?,
            match state.get("since") {
                Some(Value::Number(number)) => number.as_f64(),
                _ => None,
            },
            state.get("slow").and_then(Value::as_bool).unwrap_or(false),
            &reports,
        ),
        "due": due,
    }))
}

pub fn op_liveness_streak(payload: &Value) -> RpcResult<Value> {
    match payload.get("action").and_then(Value::as_str).unwrap_or("") {
        "init" => liveness_init(payload),
        "served" => liveness_served(payload),
        "failed" => liveness_failed(payload),
        "evaluate" => liveness_evaluate(payload),
        "report_due" => liveness_report_due(payload),
        other => Err(RpcError::value(format!(
            "unknown liveness streak action: {other}"
        ))),
    }
}

// ── Native transport resolution ─────────────────────────────────────────────

fn text<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
}

fn validated_transport(raw: &str) -> RpcResult<&'static str> {
    match raw {
        "" | "auto" => Ok("auto"),
        "daemon" => Ok("daemon"),
        "embedded" => Ok("embedded"),
        _ => Err(RpcError::runtime(
            "TOFUDB_TRANSPORT must be auto, daemon or embedded",
        )),
    }
}

/// Validate the `TOFUDB_TRANSPORT` knob alone.
pub fn op_configured_transport(payload: &Value) -> RpcResult<Value> {
    let transport = validated_transport(text(payload, "transport"))?;
    Ok(json!(transport))
}

/// Resolve the effective transport from already-observed environment evidence.
///
/// `volume_class` is `local`, `network`, `unknown` (the engine's own tiering
/// classification) and `embedded_library` is `Some(false)` only when the
/// selected artifact was probed and lacks its sibling shared library.
pub fn op_resolve_transport(payload: &Value) -> RpcResult<Value> {
    let transport = validated_transport(text(payload, "transport"))?;
    let fastpath_dir = text(payload, "fastpath_dir");
    let sync_interval = text(payload, "sync_interval");
    if !fastpath_dir.is_empty() {
        if transport == "embedded" {
            return Err(RpcError::runtime(
                "native fastpath requires daemon transport for snapshot replication",
            ));
        }
        return Ok(json!({"transport": "daemon", "reason": "fastpath"}));
    }
    if !sync_interval.is_empty() {
        return Err(RpcError::runtime(
            "TOFU_DB_FASTPATH_SYNC_INTERVAL_MS requires TOFU_DB_FASTPATH_DIR",
        ));
    }
    if transport != "auto" {
        return Ok(json!({"transport": transport, "reason": "explicit"}));
    }
    if payload
        .get("fastpath_marker")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(json!({"transport": "daemon", "reason": "fastpath_marker"}));
    }
    if text(payload, "volume_class") == "network" {
        return Ok(json!({"transport": "daemon", "reason": "network_volume"}));
    }
    if payload.get("embedded_library").and_then(Value::as_bool) == Some(false) {
        return Ok(json!({"transport": "daemon", "reason": "no_embedded_library"}));
    }
    Ok(json!({"transport": "embedded", "reason": "auto_local"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_deadline_renews_stall_only_and_expires_hard() {
        let init = op_startup_deadline(&json!({
            "action": "init", "started_at": 10.0, "stall_timeout": 5.0, "hard_timeout": 20.0
        }))
        .unwrap();
        let progress = json!({
            "phase": "fastpath.copy", "completed_bytes": 10, "total_bytes": 100, "heartbeat": false
        });
        let observed = op_startup_deadline(&json!({
            "action": "observe", "state": init, "progress": progress, "now": 14.0
        }))
        .unwrap();
        assert_eq!(observed["advanced"], json!(true));
        let remaining = op_startup_deadline(&json!({
            "action": "remaining", "state": observed["state"], "now": 18.0
        }))
        .unwrap();
        assert!((remaining.as_f64().unwrap() - 1.0).abs() < 1e-9);

        let duplicate = op_startup_deadline(&json!({
            "action": "observe", "state": observed["state"], "progress": progress, "now": 18.0
        }))
        .unwrap();
        assert_eq!(duplicate["advanced"], json!(false));
        let exhausted = op_startup_deadline(&json!({
            "action": "remaining", "state": duplicate["state"], "now": 19.0
        }))
        .unwrap();
        assert_eq!(exhausted.as_f64(), Some(0.0));

        let heart = json!({
            "phase": "fastpath.fsync", "completed_bytes": 0, "total_bytes": 0, "heartbeat": true
        });
        let observed = op_startup_deadline(&json!({
            "action": "observe", "state": duplicate["state"], "progress": heart, "now": 19.0
        }))
        .unwrap();
        let remaining = op_startup_deadline(&json!({
            "action": "remaining", "state": observed["state"], "now": 23.0
        }))
        .unwrap();
        assert!((remaining.as_f64().unwrap() - 1.0).abs() < 1e-9);
        let error = op_startup_deadline(&json!({
            "action": "timeout_error", "state": observed["state"], "now": 30.0
        }))
        .unwrap();
        assert_eq!(error["kind"], json!("hard"));
        assert!(error["message"].as_str().unwrap().contains("hard timeout"));
    }

    #[test]
    fn startup_deadline_rejects_regressions() {
        let init = op_startup_deadline(&json!({
            "action": "init", "started_at": 0.0, "stall_timeout": 5.0, "hard_timeout": 20.0
        }))
        .unwrap();
        let observed = op_startup_deadline(&json!({
            "action": "observe", "state": init,
            "progress": {"phase": "copy", "completed_bytes": 10, "total_bytes": 100, "heartbeat": false},
            "now": 1.0
        }))
        .unwrap();
        let backwards = op_startup_deadline(&json!({
            "action": "observe", "state": observed["state"],
            "progress": {"phase": "copy", "completed_bytes": 9, "total_bytes": 100, "heartbeat": false},
            "now": 2.0
        }))
        .unwrap_err();
        assert!(backwards.message.contains("backwards"));
        let changed = op_startup_deadline(&json!({
            "action": "observe", "state": observed["state"],
            "progress": {"phase": "copy", "completed_bytes": 11, "total_bytes": 101, "heartbeat": false},
            "now": 2.0
        }))
        .unwrap_err();
        assert!(changed.message.contains("total changed"));
    }

    #[test]
    fn liveness_streak_requires_threshold_and_budget() {
        let init = op_liveness_streak(&json!({
            "action": "init", "threshold": 3, "budget_seconds": 120.0
        }))
        .unwrap();
        let mut state = init["state"].clone();
        for now in [10.0, 20.0] {
            state = op_liveness_streak(&json!({
                "action": "failed", "state": state, "now": now
            }))
            .unwrap()["state"]
                .clone();
        }
        let evaluated = op_liveness_streak(&json!({
            "action": "evaluate", "state": state, "now": 30.0
        }))
        .unwrap();
        assert_eq!(evaluated["failures"], json!(2));
        assert_eq!(evaluated["expired"], json!(false));
        assert!((evaluated["unresponsive_for"].as_f64().unwrap() - 20.0).abs() < 1e-9);

        state = op_liveness_streak(&json!({
            "action": "failed", "state": state, "now": 140.0
        }))
        .unwrap()["state"]
            .clone();
        let evaluated = op_liveness_streak(&json!({
            "action": "evaluate", "state": state, "now": 140.0
        }))
        .unwrap();
        assert_eq!(evaluated["expired"], json!(true));

        let served = op_liveness_streak(&json!({
            "action": "served", "state": state, "late": true
        }))
        .unwrap();
        assert_eq!(served["ended"], json!(3));
        assert_eq!(served["state"]["failures"], json!(0));
        assert_eq!(served["state"]["slow"], json!(true));
    }

    #[test]
    fn liveness_reports_are_rate_limited() {
        let init = op_liveness_streak(&json!({
            "action": "init", "threshold": 3, "budget_seconds": 120.0
        }))
        .unwrap();
        let first = op_liveness_streak(&json!({
            "action": "report_due", "state": init["state"], "kind": "unresponsive",
            "now": 40.0, "interval": 30.0
        }))
        .unwrap();
        assert_eq!(first["due"], json!(true));
        let second = op_liveness_streak(&json!({
            "action": "report_due", "state": first["state"], "kind": "unresponsive",
            "now": 50.0, "interval": 30.0
        }))
        .unwrap();
        assert_eq!(second["due"], json!(false));
        let third = op_liveness_streak(&json!({
            "action": "report_due", "state": second["state"], "kind": "unresponsive",
            "now": 71.0, "interval": 30.0
        }))
        .unwrap();
        assert_eq!(third["due"], json!(true));
    }

    #[test]
    fn transport_resolution_is_fail_closed() {
        let explicit = op_resolve_transport(&json!({
            "transport": "daemon", "fastpath_dir": "", "sync_interval": ""
        }))
        .unwrap();
        assert_eq!(explicit["transport"], json!("daemon"));

        let bad = op_resolve_transport(&json!({"transport": "socket"})).unwrap_err();
        assert!(bad.message.contains("TOFUDB_TRANSPORT"));

        let embedded_fastpath = op_resolve_transport(&json!({
            "transport": "embedded", "fastpath_dir": "/fast"
        }))
        .unwrap_err();
        assert!(embedded_fastpath.message.contains("requires daemon"));

        let orphan_sync = op_resolve_transport(&json!({
            "transport": "auto", "sync_interval": "1000"
        }))
        .unwrap_err();
        assert!(orphan_sync.message.contains("requires TOFU_DB_FASTPATH_DIR"));

        let marker = op_resolve_transport(&json!({
            "transport": "auto", "fastpath_marker": true, "volume_class": "local",
            "embedded_library": true
        }))
        .unwrap();
        assert_eq!(marker["reason"], json!("fastpath_marker"));

        let network = op_resolve_transport(&json!({
            "transport": "auto", "volume_class": "network", "embedded_library": true
        }))
        .unwrap();
        assert_eq!(network["transport"], json!("daemon"));

        let local = op_resolve_transport(&json!({
            "transport": "auto", "volume_class": "local", "embedded_library": true
        }))
        .unwrap();
        assert_eq!(local["transport"], json!("embedded"));

        let no_library = op_resolve_transport(&json!({
            "transport": "auto", "volume_class": "local", "embedded_library": false
        }))
        .unwrap();
        assert_eq!(no_library["reason"], json!("no_embedded_library"));
    }
}
