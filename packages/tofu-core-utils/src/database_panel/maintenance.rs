//! Pure-Rust scheduling evaluation for `maintenance.py`.

use serde_json::{json, Value};

use crate::error::CoreUtilsResult;

use super::util::{json_as_f64, json_truthy, opt_f64};

const DEFAULT_BACKUP_INTERVAL_S: f64 = 24.0 * 60.0 * 60.0;

/// Decide whether the daily dual-path backup scheduler should fire a backup run.
pub(crate) fn op_should_run_backup(payload: &Value) -> CoreUtilsResult<Value> {
    let prefs = payload.get("preferences").and_then(Value::as_object);
    let backup = prefs
        .and_then(|p| p.get("backup"))
        .and_then(Value::as_object);

    let enabled = backup.is_some_and(|b| json_truthy(b.get("enabled")));
    let has_dir = backup.is_some_and(|b| json_truthy(b.get("directory")));
    if !enabled || !has_dir {
        return Ok(json!({
            "should_run": false,
            "reason": if !enabled { "disabled" } else { "no_directory" },
        }));
    }

    let now = opt_f64(payload, "now").unwrap_or(0.0);
    let interval_s = opt_f64(payload, "interval_s").unwrap_or(DEFAULT_BACKUP_INTERVAL_S);
    let last = prefs
        .and_then(|p| p.get("lastBackup"))
        .and_then(Value::as_object);

    if let Some(last_obj) = last {
        let last_ok = json_truthy(last_obj.get("ok"));
        let last_at = json_as_f64(last_obj.get("at")).unwrap_or(0.0);
        if last_ok && (now - last_at) < interval_s {
            return Ok(json!({
                "should_run": false,
                "reason": "interval_not_elapsed",
            }));
        }
    }

    Ok(json!({
        "should_run": true,
        "reason": "due",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_run_backup_matrix() {
        let res = op_should_run_backup(&json!({
            "preferences": {"backup": {"enabled": false, "directory": "/b"}},
            "now": 100_000.0
        }))
        .unwrap();
        assert_eq!(res["should_run"], json!(false));

        let res = op_should_run_backup(&json!({
            "preferences": {
                "backup": {"enabled": true, "directory": "/b"},
                "lastBackup": {"ok": true, "at": 90_000.0}
            },
            "now": 100_000.0,
            "interval_s": 86_400.0
        }))
        .unwrap();
        assert_eq!(res["should_run"], json!(false));

        let res = op_should_run_backup(&json!({
            "preferences": {
                "backup": {"enabled": true, "directory": "/b"},
                "lastBackup": {"ok": false, "at": 99_999.0}
            },
            "now": 100_000.0,
            "interval_s": 86_400.0
        }))
        .unwrap();
        assert_eq!(res["should_run"], json!(true));

        let res = op_should_run_backup(&json!({
            "preferences": {
                "backup": {"enabled": true, "directory": "/b"},
                "lastBackup": {"ok": true, "at": 10_000.0}
            },
            "now": 100_000.0,
            "interval_s": 86_400.0
        }))
        .unwrap();
        assert_eq!(res["should_run"], json!(true));
    }
}
