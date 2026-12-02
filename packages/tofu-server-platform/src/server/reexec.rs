#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/server/server_reexec.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{
    opt_bool, opt_f64, opt_i64, opt_str, opt_str_or, py_str_val, req_str, truncate_chars,
};
use serde_json::{json, Value};

pub const MANAGER_DELEGATION_BRIDGE: &str = "manager delegation";
pub const INPLACE_REEXEC_BRIDGE: &str = "in-place re-exec";

pub fn outcome_detail(handed_over: bool, refusals: &[Value]) -> String {
    if handed_over {
        return String::new();
    }
    let reasons: Vec<String> = refusals
        .iter()
        .map(|pair| {
            let name = pair.get(0).and_then(Value::as_str).unwrap_or("");
            let reason = pair.get(1).and_then(Value::as_str).unwrap_or("");
            format!("{name}: {reason}")
        })
        .collect();
    format!(
        "Every restart bridge refused; the server keeps running. {}",
        reasons.join("; ")
    )
}

pub fn normalize_reason(reason: &Value) -> String {
    let raw = match reason {
        Value::Null => "restart".to_string(),
        Value::String(s) if s.is_empty() => "restart".to_string(),
        Value::String(s) => s.clone(),
        other => py_str_val(other),
    };
    let trimmed = raw.trim();
    let bounded = truncate_chars(trimmed, 80);
    if bounded.is_empty() {
        "restart".to_string()
    } else {
        bounded.to_string()
    }
}

pub fn inplace_reexec_unavailable(has_requester: bool, pid: i64) -> String {
    if has_requester {
        return String::new();
    }
    format!(
        "skipped: pid {pid} has no serving-loop shutdown bridge; only the server.py process replaces its own image, and this restart runs elsewhere (e.g. the execution host)"
    )
}

pub fn plan_fallback(
    pid: i64,
    manager_error: &str,
    manager_error_type: &str,
    has_requester: bool,
) -> Value {
    let manager_reason = if manager_error.is_empty() {
        manager_error_type
    } else {
        manager_error
    };
    let unavailable = inplace_reexec_unavailable(has_requester, pid);
    let mut refusals = vec![json!([MANAGER_DELEGATION_BRIDGE, manager_reason])];
    if !unavailable.is_empty() {
        refusals.push(json!([INPLACE_REEXEC_BRIDGE, unavailable]));
    }
    json!({
        "manager_audit_detail": truncate_chars(manager_error, 500),
        "inplace_unavailable": unavailable,
        "refusals": refusals,
        "attempt_inplace": unavailable.is_empty(),
    })
}

pub fn classify_managed_status(status: &Value, requested_at: f64, remaining: f64) -> Value {
    let status_requested = status.get("requestedAt").and_then(Value::as_f64);
    if status_requested == Some(requested_at) {
        let outcome = status.get("outcome").and_then(Value::as_str);
        if matches!(outcome, Some("refused" | "paused")) {
            let msg = status
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("The Supervisor refused the restart.");
            return json!({"action": "failed", "detail": msg, "sleep_s": 0.0});
        }
        if outcome == Some("spawned") {
            return json!({"action": "spawned", "detail": "", "sleep_s": 0.0});
        }
    }
    if remaining <= 0.0 {
        return json!({
            "action": "failed",
            "detail": "The Supervisor did not settle the restart within its lifecycle budget.",
            "sleep_s": 0.0,
        });
    }
    json!({"action": "sleep", "detail": "", "sleep_s": remaining.min(1.0)})
}

pub fn plan_execute(
    lifecycle_stopped: bool,
    preparation_finished: bool,
    storage_released: bool,
    runtime_port: &str,
    executable: &str,
    argv: &[String],
    reason: &str,
) -> RpcResult<Value> {
    if !lifecycle_stopped {
        return Err(RpcError::runtime_error(
            "server re-exec requires the completed production shutdown stack",
        ));
    }
    if !preparation_finished {
        return Err(RpcError::runtime_error(
            "server re-exec preparation did not finish before shutdown",
        ));
    }
    if !storage_released {
        return Err(RpcError::runtime_error(
            "server re-exec requires the storage boundary to be released",
        ));
    }
    let trimmed_port = runtime_port.trim();
    let set_reexec_port = if trimmed_port.is_empty() {
        None
    } else {
        Some(trimmed_port.to_string())
    };
    let mut arguments = Vec::with_capacity(argv.len() + 1);
    arguments.push(executable.to_string());
    arguments.extend(argv.iter().cloned());
    let log_line = format!(
        "[Restart] Production shutdown complete; re-execing ({reason}): {executable} {}",
        argv.join(" ")
    );
    Ok(json!({
        "set_reexec_port": set_reexec_port,
        "arguments": arguments,
        "log_line": log_line,
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.reexec.outcome_detail" => {
            let handed_over = opt_bool(payload, "handed_over", false);
            let refusals = payload
                .get("refusals")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            Ok(Value::String(outcome_detail(handed_over, refusals)))
        }
        "server.reexec.normalize_reason" => {
            let reason = payload.get("reason").unwrap_or(&Value::Null);
            Ok(Value::String(normalize_reason(reason)))
        }
        "server.reexec.inplace_unavailable" => {
            let has_requester = opt_bool(payload, "has_requester", false);
            let pid = opt_i64(payload, "pid").unwrap_or(0);
            Ok(Value::String(inplace_reexec_unavailable(
                has_requester,
                pid,
            )))
        }
        "server.reexec.plan_fallback" => {
            let pid = opt_i64(payload, "pid").unwrap_or(0);
            let manager_error = opt_str_or(payload, "manager_error", "");
            let manager_error_type = opt_str_or(payload, "manager_error_type", "Exception");
            let has_requester = opt_bool(payload, "has_requester", false);
            Ok(plan_fallback(
                pid,
                manager_error,
                manager_error_type,
                has_requester,
            ))
        }
        "server.reexec.classify_managed_status" => {
            let status = payload.get("status").unwrap_or(&Value::Null);
            let requested_at = opt_f64(payload, "requested_at").unwrap_or(0.0);
            let remaining = opt_f64(payload, "remaining").unwrap_or(0.0);
            Ok(classify_managed_status(status, requested_at, remaining))
        }
        "server.reexec.plan_execute" => {
            let lifecycle_stopped = opt_bool(payload, "lifecycle_stopped", false);
            let preparation_finished = opt_bool(payload, "preparation_finished", false);
            let storage_released = opt_bool(payload, "storage_released", false);
            let runtime_port = opt_str(payload, "runtime_port").unwrap_or("");
            let executable = req_str(payload, "executable")?;
            let argv: Vec<String> = payload
                .get("argv")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let reason = opt_str_or(payload, "reason", "restart");
            plan_execute(
                lifecycle_stopped,
                preparation_finished,
                storage_released,
                runtime_port,
                executable,
                &argv,
                reason,
            )
        }
        _ => Err(RpcError::value_error(format!("unknown reexec op: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_detail_joins_refusals() {
        assert_eq!(outcome_detail(true, &[]), "");
        let detail = outcome_detail(
            false,
            &[
                json!(["manager delegation", "timed out"]),
                json!(["in-place re-exec", "skipped"]),
            ],
        );
        assert_eq!(
            detail,
            "Every restart bridge refused; the server keeps running. manager delegation: timed out; in-place re-exec: skipped"
        );
    }

    #[test]
    fn plan_execute_enforces_preconditions() {
        let err = plan_execute(false, true, true, "", "/py", &[], "r").unwrap_err();
        assert_eq!(err.error_type, "RuntimeError");
        assert!(err.message.contains("completed production shutdown"));
        let ok = plan_execute(
            true,
            true,
            true,
            "16000",
            "/py",
            &["server.py".to_string()],
            "r",
        )
        .unwrap();
        assert_eq!(ok["set_reexec_port"], "16000");
        assert_eq!(ok["arguments"], json!(["/py", "server.py"]));
    }
}
