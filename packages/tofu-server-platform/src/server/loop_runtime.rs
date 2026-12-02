#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/server/server_loop_runtime.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{opt_i64, opt_str_or, parse_py_int};
use serde_json::{json, Value};

pub fn resolve_worker_count(key: &str, raw: &str, deployment_default: i64) -> Value {
    let input = if raw.is_empty() { "0" } else { raw };
    let (configured, debug_log) = match parse_py_int(input) {
        Ok(v) => (v, None),
        Err(err) => (
            0,
            Some(format!(
                "[Server] bad {key}, using the deployment default: {err}"
            )),
        ),
    };
    let value = if configured > 0 {
        configured
    } else {
        deployment_default
    };
    json!({"value": value, "debug_log": debug_log})
}

pub fn resolve_cleanup_interval(raw: &str) -> Value {
    let input = if raw.is_empty() { "60" } else { raw };
    match parse_py_int(input) {
        Ok(v) => json!({"value": v.max(0), "debug_log": null}),
        Err(err) => json!({
            "value": 60,
            "debug_log": format!("[Server] bad TOFU_TASK_CLEANUP_INTERVAL, using 60: {err}"),
        }),
    }
}

pub fn resolve_agent_stuck_replacements(workers: i64, raw: &str) -> Value {
    let default = 1.max(4.min((workers + 3) / 4));
    let (mut configured, debug_log) = if raw.is_empty() {
        (default, None)
    } else {
        match parse_py_int(raw) {
            Ok(v) => (v, None),
            Err(err) => (
                default,
                Some(format!(
                    "[Server] bad TOFU_AGENT_STUCK_REPLACEMENTS, using {default}: {err}"
                )),
            ),
        }
    };
    if configured <= 0 {
        configured = default;
    }
    let value = 1.max(16.min(workers).min(configured));
    json!({"value": value, "debug_log": debug_log})
}

pub fn resolve_executor_idle_seconds(raw: &str, deployment_default: i64) -> Value {
    let trimmed = raw.trim();
    if trimmed == "0" {
        return json!({"value": 0, "sweep_interval": 0, "debug_log": null});
    }
    let (mut configured, debug_log) = if trimmed.is_empty() {
        (deployment_default, None)
    } else {
        match parse_py_int(trimmed) {
            Ok(v) => (v, None),
            Err(err) => (
                deployment_default,
                Some(format!(
                    "[Server] bad TOFU_EXECUTOR_IDLE_SECONDS, using {deployment_default}: {err}"
                )),
            ),
        }
    };
    if configured < 0 {
        configured = deployment_default;
    }
    let value = configured.clamp(60, 24 * 60 * 60);
    let sweep_interval = 60.min(value);
    json!({
        "value": value,
        "sweep_interval": sweep_interval,
        "debug_log": debug_log,
    })
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.loop_runtime.resolve_worker_count" => Ok(resolve_worker_count(
            opt_str_or(payload, "key", ""),
            opt_str_or(payload, "raw", ""),
            opt_i64(payload, "deployment_default").unwrap_or(1),
        )),
        "server.loop_runtime.resolve_cleanup_interval" => {
            Ok(resolve_cleanup_interval(opt_str_or(payload, "raw", "")))
        }
        "server.loop_runtime.resolve_agent_stuck_replacements" => {
            Ok(resolve_agent_stuck_replacements(
                opt_i64(payload, "workers").unwrap_or(1),
                opt_str_or(payload, "raw", ""),
            ))
        }
        "server.loop_runtime.resolve_executor_idle_seconds" => Ok(resolve_executor_idle_seconds(
            opt_str_or(payload, "raw", ""),
            opt_i64(payload, "deployment_default").unwrap_or(600),
        )),
        _ => Err(RpcError::value_error(format!(
            "unknown loop_runtime op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_count_is_never_clamped() {
        assert_eq!(
            resolve_worker_count("TOFU_SYNC_WORKERS", "100000", 8)["value"],
            100000
        );
        assert_eq!(
            resolve_worker_count("TOFU_SYNC_WORKERS", "0", 8)["value"],
            8
        );
        assert_eq!(
            resolve_worker_count("TOFU_SYNC_WORKERS", "bad", 8)["value"],
            8
        );
    }

    #[test]
    fn executor_idle_seconds_zero_disables_and_clamps() {
        assert_eq!(resolve_executor_idle_seconds("0", 600)["value"], 0);
        assert_eq!(resolve_executor_idle_seconds("1", 600)["value"], 60);
        assert_eq!(resolve_executor_idle_seconds("999999", 600)["value"], 86400);
        assert_eq!(resolve_executor_idle_seconds("bad", 600)["value"], 600);
    }
}
