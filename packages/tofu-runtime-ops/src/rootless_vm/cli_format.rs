//! CLI output/error formatting (`rootless_vm/__main__.py`).

use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{opt_bool, opt_str, req_str, shlex_join};

pub fn op_cli_format_output(payload: &Value) -> OpsResult<Value> {
    let kind = req_str(payload, "kind")?;
    let as_json = opt_bool(payload, "as_json", false);
    match kind {
        "error" => {
            let err = opt_str(payload, "error").unwrap_or("");
            let line = if as_json {
                serde_json::to_string(&json!({ "ok": false, "error": err }))
                    .unwrap_or_else(|_| format!("{{\"ok\":false,\"error\":{err:?}}}"))
            } else {
                format!("FAIL: {err}")
            };
            Ok(json!({ "line": line, "exit_code": 2 }))
        }
        "ok" => {
            let data = payload.get("payload").unwrap_or(&Value::Null);
            let line = if as_json {
                serde_json::to_string_pretty(data)
                    .map_err(|e| OpsError::value_error(format!("JSON encode failed: {e}")))?
            } else {
                format!("PASS: {data}")
            };
            Ok(json!({ "line": line, "exit_code": 0 }))
        }
        "dry_run" => {
            let argv: Vec<String> = payload
                .get("argv")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({ "line": shlex_join(&argv), "exit_code": 0 }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown cli format kind: {kind}"
        ))),
    }
}
