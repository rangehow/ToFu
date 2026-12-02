//! Pure-Rust policy, validation, output-cap/outcome assembly, and audit payload
//! builders for `lib/scheduler/process_runner.py` and
//! `lib/scheduler/manual_detect_control.py`.

use serde_json::{json, Map, Value};

use crate::contract::RpcError;

pub const OUTPUT_LIMIT: usize = 50_000;
pub const ERROR_OUTPUT_LIMIT: usize = 10_000;

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// Validate principal & clamp timeout for `run_bounded_process`, returning the
/// clamped timeout, `scheduled_process_started` audit fields, and reusable base
/// audit fields for `scheduled_process_finished`.
#[allow(clippy::too_many_arguments)]
pub fn prepare_run(
    is_principal: bool,
    principal_kind: &str,
    principal_subject_id: &str,
    owner_user_id: Option<&Value>,
    tenant_id: Option<&Value>,
    has_scopes: bool,
    max_runtime: i64,
    job_id: &str,
    job_type: &str,
) -> Result<Value, RpcError> {
    if !is_principal {
        return Err(RpcError::type_error(
            "scheduled process requires PrincipalContext",
        ));
    }
    if !has_scopes {
        return Err(RpcError::permission(
            "scheduled process principal requires a scope",
        ));
    }
    let timeout_seconds = max_runtime.max(1);
    let owner_val = owner_user_id.cloned().unwrap_or(Value::Null);
    let tenant_val = tenant_id.cloned().unwrap_or(Value::Null);
    let started_audit = json!({
        "task_id": job_id,
        "task_type": job_type,
        "principal_kind": principal_kind,
        "principal_subject_id": principal_subject_id,
        "owner_user_id": owner_val,
        "tenant_id": tenant_val,
        "max_runtime": timeout_seconds,
    });
    let finished_base = json!({
        "task_id": job_id,
        "task_type": job_type,
        "principal_kind": principal_kind,
        "principal_subject_id": principal_subject_id,
        "owner_user_id": owner_val,
    });
    Ok(json!({
        "timeout_seconds": timeout_seconds,
        "started_audit": started_audit,
        "finished_base": finished_base,
    }))
}

/// Build the `BoundedProcessResult` fields and `scheduled_process_finished`
/// audit fields for one completed/timed-out/cancelled/failed bounded child.
pub fn build_outcome(
    kind: &str,
    returncode: Option<i64>,
    stdout: &str,
    stderr: &str,
    timeout_seconds: i64,
    elapsed_s: f64,
    finished_base: &Value,
) -> Result<Value, RpcError> {
    let mut audit = finished_base.as_object().cloned().unwrap_or_default();
    let rounded = (elapsed_s * 1000.0).round() / 1000.0;
    audit.insert("elapsed_s".into(), json!(rounded));

    let result = match kind {
        "ok" => {
            audit.insert(
                "returncode".into(),
                returncode.map(Value::from).unwrap_or(Value::Null),
            );
            json!({
                "returncode": returncode,
                "stdout": truncate_chars(stdout, OUTPUT_LIMIT),
                "stderr": truncate_chars(stderr, ERROR_OUTPUT_LIMIT),
                "timed_out": false,
                "cancelled": false,
                "error": "",
            })
        }
        "timeout" => {
            audit.insert("outcome".into(), json!("timeout"));
            json!({
                "returncode": Value::Null,
                "stdout": "",
                "stderr": "",
                "timed_out": true,
                "cancelled": false,
                "error": format!("Timed out after {timeout_seconds}s"),
            })
        }
        "cancelled" => {
            audit.insert("outcome".into(), json!("cancelled"));
            json!({
                "returncode": Value::Null,
                "stdout": "",
                "stderr": "",
                "timed_out": false,
                "cancelled": true,
                "error": "Cancelled during scheduler shutdown",
            })
        }
        "spawn_error" => {
            audit.insert("outcome".into(), json!("spawn_error"));
            json!({
                "returncode": Value::Null,
                "stdout": "",
                "stderr": "",
                "timed_out": false,
                "cancelled": false,
                "error": "Process execution error (see logs)",
            })
        }
        other => {
            return Err(RpcError::value(format!(
                "unknown bounded process outcome kind: {other}"
            )))
        }
    };

    Ok(json!({
        "result": result,
        "audit": Value::Object(audit),
    }))
}

/// Validate whether a manual Detect relay invocation matches the personal primary topology.
pub fn manual_detect_validate_primary(
    is_admission: bool,
    mode: &str,
    owner_user_id: Option<i64>,
    personal_user_id: i64,
    has_tenant: bool,
) -> bool {
    is_admission && mode == "personal" && owner_user_id == Some(personal_user_id) && !has_tenant
}

/// Format the bounded manual-detect relay response payload.
pub fn manual_detect_format_result(success: Option<bool>, result: &str, max_chars: usize) -> Value {
    let mut map = Map::new();
    map.insert(
        "success".into(),
        success.map(Value::Bool).unwrap_or(Value::Null),
    );
    map.insert(
        "result".into(),
        Value::String(truncate_chars(result, max_chars)),
    );
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_run_enforces_principal_and_clamps_timeout() {
        assert_eq!(
            prepare_run(
                false,
                "user",
                "s",
                Some(&json!(1)),
                None,
                true,
                10,
                "j",
                "t"
            )
            .unwrap_err()
            .error_type,
            "TypeError"
        );
        assert_eq!(
            prepare_run(true, "system", "s", None, None, false, 10, "j", "t")
                .unwrap_err()
                .error_type,
            "PermissionError"
        );
        let ok = prepare_run(true, "user", "s", Some(&json!(1)), None, true, 0, "j", "t").unwrap();
        assert_eq!(ok["timeout_seconds"], 1);
        assert_eq!(ok["started_audit"]["max_runtime"], 1);
    }

    #[test]
    fn build_outcome_handles_all_variants() {
        let base = json!({"task_id": "j", "task_type": "t"});
        let timeout = build_outcome("timeout", None, "", "", 5, 1.2345, &base).unwrap();
        assert_eq!(timeout["result"]["timed_out"], true);
        assert_eq!(timeout["result"]["error"], "Timed out after 5s");
        assert_eq!(timeout["audit"]["outcome"], "timeout");
        assert_eq!(timeout["audit"]["elapsed_s"], 1.235);

        let cancelled = build_outcome("cancelled", None, "", "", 5, 0.1, &base).unwrap();
        assert_eq!(cancelled["result"]["cancelled"], true);
        assert_eq!(
            cancelled["result"]["error"],
            "Cancelled during scheduler shutdown"
        );
    }

    #[test]
    fn manual_detect_helpers_match_contract() {
        assert!(manual_detect_validate_primary(
            true,
            "personal",
            Some(1),
            1,
            false
        ));
        assert!(!manual_detect_validate_primary(
            true,
            "distributed",
            Some(1),
            1,
            false
        ));
        assert!(!manual_detect_validate_primary(
            true,
            "personal",
            Some(1),
            1,
            true
        ));
        let res = manual_detect_format_result(Some(true), "abcdef", 4);
        assert_eq!(res, json!({"success": true, "result": "abcd"}));
    }
}
