#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/server/server_assembly.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{
    opt_bool, opt_f64, opt_i64, opt_str, opt_str_or, process_role_has, py_truthy, req_str,
};
use serde_json::{json, Value};

pub fn import_manifest() -> Value {
    json!({
        "critical_imports": [
            "lib.tasks_pkg.orchestrator",
            "lib.tasks_pkg.executor",
            "lib.llm",
        ],
        "native_preloads": [
            "PIL._imaging",
            "lxml.etree",
            "greenlet._greenlet",
            "numpy.core._multiarray_umath",
            "markupsafe._speedups",
            "charset_normalizer.md",
        ],
        "native_preloads_optional": [
            "pymupdf._extra",
            "yaml._yaml",
        ],
    })
}

pub fn format_import_failures(failures: &[Value]) -> String {
    let msgs: Vec<String> = failures
        .iter()
        .map(|pair| {
            let mod_name = pair.get(0).and_then(Value::as_str).unwrap_or("");
            let err = pair.get(1).and_then(Value::as_str).unwrap_or("");
            format!("  {mod_name}: {err}")
        })
        .collect();
    format!("Missing dependencies:\n{}", msgs.join("\n"))
}

pub fn format_frontend_error(role: &str, error: &str) -> String {
    format!(
        "Required frontend artifact validation failed for process role {role}: {error}. Run `npm run build:frontend`, then restart Tofu."
    )
}

#[allow(clippy::too_many_arguments)]
pub fn decide_readiness_retry(
    label: &str,
    attempt: i64,
    elapsed_s: f64,
    deadline_s: f64,
    delay_s: f64,
    retryable: bool,
    exc_code: &str,
    exc_msg: &str,
    exc_str: &str,
) -> Value {
    let remaining = deadline_s - elapsed_s;
    if !retryable || remaining <= 0.0 {
        let retryable_py = if retryable { "True" } else { "False" };
        let msg = format!(
            "Readiness step {label} failed after {elapsed_s:.3}s (attempt {attempt}, code={exc_code}, retryable={retryable_py}): {exc_msg}"
        );
        return json!({
            "retry": false,
            "wait_s": 0.0,
            "next_delay_s": delay_s,
            "log_level": "error",
            "log_message": msg,
        });
    }
    let wait = delay_s.min(remaining);
    let next_delay = (delay_s * 2.0).min(15.0);
    let msg = format!(
        "Readiness step {label} hit a transient storage failure (attempt {attempt}, {exc_str}) \u{2014} retrying in {wait:.1}s ({remaining:.0}s budget left)"
    );
    json!({
        "retry": true,
        "wait_s": wait,
        "next_delay_s": next_delay,
        "log_level": "info",
        "log_message": msg,
    })
}

pub fn decide_boot_recovery_retry(
    label: &str,
    attempt: i64,
    max_attempts: i64,
    delay_s: f64,
    retryable: bool,
    exc_str: &str,
    exc_msg: &str,
) -> Value {
    if !retryable || attempt >= max_attempts {
        let msg = format!("Sidecar {label} failed after {attempt} attempts: {exc_str} ({exc_msg})");
        return json!({
            "retry": false,
            "wait_s": 0.0,
            "next_delay_s": delay_s,
            "log_level": "warning",
            "log_message": msg,
        });
    }
    let next_delay = (delay_s * 2.5).min(15.0);
    let msg = format!(
        "Sidecar {label} attempt {attempt}/{max_attempts} failed: {exc_str} \u{2014} retrying in {delay_s:.0}s"
    );
    json!({
        "retry": true,
        "wait_s": delay_s,
        "next_delay_s": next_delay,
        "log_level": "info",
        "log_message": msg,
    })
}

pub fn decide_sidecar_start_retry(
    attempt: i64,
    max_attempts: i64,
    backoff_s: &[f64],
    retryable_false: bool,
    exc_str: &str,
) -> Value {
    if retryable_false || attempt >= max_attempts {
        return json!({"retry": false, "wait_s": 0.0, "log_message": ""});
    }
    let idx = if backoff_s.is_empty() {
        0
    } else {
        ((attempt - 1).max(0) as usize).min(backoff_s.len() - 1)
    };
    let delay = backoff_s.get(idx).copied().unwrap_or(1.0);
    let msg = format!(
        "[Storage] sidecar start attempt {attempt}/{max_attempts} failed: {exc_str} \u{2014} retrying in {delay:.0}s"
    );
    json!({"retry": true, "wait_s": delay, "log_message": msg})
}

pub fn plan_boot_phases(
    role: &str,
    mode: &str,
    distributed_preview_read_only: bool,
) -> RpcResult<Value> {
    let owns_frontend = process_role_has(role, "frontend")?;
    let owns_task_recovery = process_role_has(role, "task_recovery")?;
    let owns_attempt_execution = process_role_has(role, "attempt_execution")?;
    let owns_task_workers = process_role_has(role, "task_workers")?;
    Ok(json!({
        "owns_frontend": owns_frontend,
        "should_converge_model_routing": mode == "personal" && owns_task_recovery,
        "skip_init_for_preview": distributed_preview_read_only,
        "owns_task_recovery": owns_task_recovery,
        "skip_post_ready_for_shard": owns_attempt_execution && !owns_task_workers,
        "run_post_ready_recovery": !distributed_preview_read_only && owns_task_recovery,
    }))
}

pub fn validate_model_routing_result(result: &Value) -> RpcResult<()> {
    let has_revision = result.get("revision").map(py_truthy).unwrap_or(false);
    let status = result.get("status").and_then(Value::as_str);
    if !has_revision || status == Some("migration_failed") {
        return Err(RpcError::runtime_error(
            "Startup model-routing authority was not activated",
        ));
    }
    let pending_status = result
        .get("pending_provider")
        .and_then(Value::as_object)
        .and_then(|o| o.get("status"))
        .and_then(Value::as_str);
    if pending_status == Some("deferred") {
        return Err(RpcError::runtime_error(
            "Startup model-routing provider import did not converge",
        ));
    }
    Ok(())
}

pub fn resolve_secret_key(env_key: &str, file_key: Option<&str>) -> RpcResult<Value> {
    let env_trimmed = env_key.trim();
    if !env_trimmed.is_empty() {
        return Ok(json!({"key": env_trimmed, "persist": false}));
    }
    if let Some(fk) = file_key {
        let fk_trimmed = fk.trim();
        if !fk_trimmed.is_empty() {
            return Ok(json!({"key": fk_trimmed, "persist": false}));
        }
    }
    let mut buf = [0u8; 32];
    getrandom::getrandom(&mut buf)
        .map_err(|e| RpcError::os_error(format!("getrandom failed: {e}")))?;
    Ok(json!({"key": hex::encode(buf), "persist": true}))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.assembly.import_manifest" => Ok(import_manifest()),
        "server.assembly.format_import_failures" => {
            let failures = payload
                .get("failures")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            Ok(Value::String(format_import_failures(failures)))
        }
        "server.assembly.format_frontend_error" => {
            let role = req_str(payload, "role")?;
            let error = opt_str_or(payload, "error", "");
            Ok(Value::String(format_frontend_error(role, error)))
        }
        "server.assembly.decide_readiness_retry" => Ok(decide_readiness_retry(
            opt_str_or(payload, "label", ""),
            opt_i64(payload, "attempt").unwrap_or(1),
            opt_f64(payload, "elapsed_s").unwrap_or(0.0),
            opt_f64(payload, "deadline_s").unwrap_or(240.0),
            opt_f64(payload, "delay_s").unwrap_or(1.0),
            opt_bool(payload, "retryable", false),
            opt_str_or(payload, "exc_code", "Exception"),
            opt_str_or(payload, "exc_msg", ""),
            opt_str_or(payload, "exc_str", ""),
        )),
        "server.assembly.decide_boot_recovery_retry" => Ok(decide_boot_recovery_retry(
            opt_str_or(payload, "label", ""),
            opt_i64(payload, "attempt").unwrap_or(1),
            opt_i64(payload, "max_attempts").unwrap_or(4),
            opt_f64(payload, "delay_s").unwrap_or(2.0),
            opt_bool(payload, "retryable", false),
            opt_str_or(payload, "exc_str", ""),
            opt_str_or(payload, "exc_msg", ""),
        )),
        "server.assembly.decide_sidecar_start_retry" => {
            let backoff: Vec<f64> = payload
                .get("backoff_s")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_else(|| vec![1.0, 2.0, 4.0, 8.0, 15.0]);
            Ok(decide_sidecar_start_retry(
                opt_i64(payload, "attempt").unwrap_or(1),
                opt_i64(payload, "max_attempts").unwrap_or(6),
                &backoff,
                opt_bool(payload, "retryable_false", false),
                opt_str_or(payload, "exc_str", ""),
            ))
        }
        "server.assembly.plan_boot_phases" => {
            let role = opt_str_or(payload, "role", "all");
            let mode = opt_str_or(payload, "mode", "personal");
            let ro = opt_bool(payload, "distributed_preview_read_only", false);
            plan_boot_phases(role, mode, ro)
        }
        "server.assembly.validate_model_routing_result" => {
            let result = payload.get("result").unwrap_or(&Value::Null);
            validate_model_routing_result(result)?;
            Ok(Value::Bool(true))
        }
        "server.assembly.orchestration_retirement_error" => Ok(json!({
            "kind": "worker_lost",
            "message": "Run interrupted by a server restart before completion.",
            "source": "orchestration.startup_recovery",
        })),
        "server.assembly.resolve_secret_key" => {
            let env_key = opt_str_or(payload, "env_key", "");
            let file_key = opt_str(payload, "file_key");
            resolve_secret_key(env_key, file_key)
        }
        _ => Err(RpcError::value_error(format!("unknown assembly op: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_recovery_backoff_matches_2_5_12_5() {
        let d1 = decide_boot_recovery_retry("test", 1, 4, 2.0, true, "e", "m");
        assert_eq!(d1["retry"], true);
        assert_eq!(d1["wait_s"], 2.0);
        assert_eq!(d1["next_delay_s"], 5.0);
        let d2 = decide_boot_recovery_retry("test", 2, 4, 5.0, true, "e", "m");
        assert_eq!(d2["wait_s"], 5.0);
        assert_eq!(d2["next_delay_s"], 12.5);
    }

    #[test]
    fn readiness_retry_non_retryable_fails_fast() {
        let out = decide_readiness_retry(
            "step",
            1,
            0.1,
            30.0,
            1.0,
            false,
            "RuntimeError",
            "bad",
            "bad",
        );
        assert_eq!(out["retry"], false);
        assert!(out["log_message"]
            .as_str()
            .unwrap()
            .contains("retryable=False"));
    }

    #[test]
    fn plan_boot_phases_handles_shard() {
        let shard = plan_boot_phases("execution_shard", "personal", false).unwrap();
        assert_eq!(shard["skip_post_ready_for_shard"], true);
        assert_eq!(shard["owns_task_recovery"], false);
    }
}
