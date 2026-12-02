//! Requirements diff planning/evaluation and pip-install result classification.

use serde_json::{json, Value};

use crate::error::CoreUtilsResult;
use crate::self_update::{opt_i64, opt_str, py_splitlines, tail_chars};

pub fn op_requirements_plan_check(payload: &Value) -> CoreUtilsResult<Value> {
    let before = opt_str(payload, "before_sha").filter(|s| !s.is_empty());
    let after = opt_str(payload, "after_sha").filter(|s| !s.is_empty());
    match (before, after) {
        (Some(b), Some(a)) if b == a => Ok(json!({"action": "unchanged", "changed": false})),
        (Some(_), Some(_)) => Ok(json!({"action": "git_diff"})),
        _ => Ok(json!({"action": "defensive", "changed": true})),
    }
}

pub fn op_requirements_eval_diff(payload: &Value) -> CoreUtilsResult<Value> {
    let rc = opt_i64(payload, "returncode").unwrap_or(1);
    if rc != 0 {
        return Ok(json!({"changed": true, "warn_rc": rc}));
    }
    let stdout = opt_str(payload, "stdout").unwrap_or("");
    let req_name = opt_str(payload, "requirements_name").unwrap_or("requirements.txt");
    let changed = py_splitlines(stdout)
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|p| p == req_name);
    Ok(json!({"changed": changed, "warn_rc": Value::Null}))
}

pub fn op_requirements_eval_install(payload: &Value) -> CoreUtilsResult<Value> {
    let rc = opt_i64(payload, "returncode").unwrap_or(1);
    let stdout = opt_str(payload, "stdout").unwrap_or("");
    let stderr = opt_str(payload, "stderr").unwrap_or("");
    let max_log = payload
        .get("max_log")
        .and_then(Value::as_u64)
        .unwrap_or(20_000) as usize;

    if rc != 0 {
        let full = if !stderr.is_empty() { stderr } else { stdout };
        return Ok(json!({
            "ok": false,
            "detail": tail_chars(full, max_log),
            "error_tail": tail_chars(full, 500),
        }));
    }
    Ok(json!({
        "ok": true,
        "detail": tail_chars(stdout, 300),
        "error_tail": Value::Null,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requirements_plan_and_diff_eval() {
        assert_eq!(
            op_requirements_plan_check(&json!({"before_sha": "abc", "after_sha": "abc"})).unwrap()
                ["action"],
            "unchanged"
        );
        assert_eq!(
            op_requirements_plan_check(&json!({"before_sha": Value::Null, "after_sha": "abc"}))
                .unwrap()["action"],
            "defensive"
        );
        assert_eq!(
            op_requirements_plan_check(&json!({"before_sha": "abc", "after_sha": "def"})).unwrap()
                ["action"],
            "git_diff"
        );

        let hit = op_requirements_eval_diff(&json!({
            "returncode": 0,
            "stdout": "lib/foo.py\nrequirements.txt\n",
            "requirements_name": "requirements.txt",
        }))
        .unwrap();
        assert_eq!(hit["changed"], true);

        let miss = op_requirements_eval_diff(&json!({
            "returncode": 0,
            "stdout": "lib/foo.py\n",
            "requirements_name": "requirements.txt",
        }))
        .unwrap();
        assert_eq!(miss["changed"], false);
    }

    #[test]
    fn install_eval_bounds_output_tails() {
        let fail = op_requirements_eval_install(&json!({
            "returncode": 1,
            "stdout": "",
            "stderr": "ERROR: failed",
            "max_log": 20000,
        }))
        .unwrap();
        assert_eq!(fail["ok"], false);
        assert_eq!(fail["detail"], "ERROR: failed");

        let ok = op_requirements_eval_install(&json!({
            "returncode": 0,
            "stdout": "Successfully installed",
            "stderr": "",
            "max_log": 20000,
        }))
        .unwrap();
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["detail"], "Successfully installed");
    }
}
