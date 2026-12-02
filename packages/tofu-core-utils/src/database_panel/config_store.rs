//! Pure-Rust preference normalization and last-backup witness logic for `config_store.py`.

use serde_json::{json, Map, Value};

use crate::error::CoreUtilsResult;

use super::util::{
    json_as_f64, json_as_i64, json_str_or_empty, json_truthy, opt_f64, truncate_prefix_chars,
};

const MAX_ERROR_CHARS: usize = 300;

/// Merge raw loaded config document over panel defaults.
pub(crate) fn op_merge_preferences(payload: &Value) -> CoreUtilsResult<Value> {
    let mut enabled = false;
    let mut directory = String::new();
    let mut last_backup = Value::Null;

    if let Some(raw_obj) = payload.get("raw").and_then(Value::as_object) {
        if let Some(backup_obj) = raw_obj.get("backup").and_then(Value::as_object) {
            if let Some(v) = backup_obj.get("enabled") {
                enabled = json_truthy(Some(v));
            }
            if let Some(v) = backup_obj.get("directory") {
                directory = json_str_or_empty(Some(v));
            }
        }
        if let Some(v) = raw_obj.get("lastBackup") {
            last_backup = v.clone();
        }
    }

    Ok(json!({
        "backup": {
            "enabled": enabled,
            "directory": directory,
        },
        "lastBackup": last_backup,
    }))
}

/// Apply one preference patch (`backup_enabled`, `backup_directory`) to the current document.
pub(crate) fn op_patch_preferences(payload: &Value) -> CoreUtilsResult<Value> {
    let mut cfg = payload
        .get("current")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut backup = cfg
        .get("backup")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    if let Some(v) = payload.get("backup_enabled").filter(|v| !v.is_null()) {
        backup.insert("enabled".into(), Value::Bool(json_truthy(Some(v))));
    }
    if let Some(v) = payload.get("backup_directory").filter(|v| !v.is_null()) {
        backup.insert("directory".into(), v.clone());
    }

    cfg.insert("backup".into(), Value::Object(backup));
    Ok(Value::Object(cfg))
}

/// Build the bounded `lastBackup` witness and attach it to the current document.
pub(crate) fn op_record_last_backup(payload: &Value) -> CoreUtilsResult<Value> {
    let mut cfg = payload
        .get("current")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let empty = Map::new();
    let summary = payload
        .get("summary")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let now = opt_f64(payload, "now").unwrap_or(0.0);

    let ok = json_truthy(summary.get("ok"));
    let at = if json_truthy(summary.get("at")) {
        json_as_f64(summary.get("at")).unwrap_or(now)
    } else {
        now
    };
    let bytes = if json_truthy(summary.get("bytes")) {
        json_as_i64(summary.get("bytes")).unwrap_or(0)
    } else {
        0
    };
    let directory = json_str_or_empty(summary.get("directory"));
    let error = truncate_prefix_chars(&json_str_or_empty(summary.get("error")), MAX_ERROR_CHARS);

    cfg.insert(
        "lastBackup".into(),
        json!({
            "ok": ok,
            "at": at,
            "bytes": bytes,
            "directory": directory,
            "error": error,
        }),
    );

    Ok(Value::Object(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_preferences_defaults_and_sanitization() {
        let merged = op_merge_preferences(&json!({"raw": null})).unwrap();
        assert_eq!(
            merged,
            json!({"backup": {"enabled": false, "directory": ""}, "lastBackup": null})
        );

        let merged = op_merge_preferences(&json!({
            "raw": {
                "backup": {"enabled": 1, "directory": "/stable", "extra": "ignored"},
                "lastBackup": {"ok": true},
                "unknown": 42
            }
        }))
        .unwrap();
        assert_eq!(
            merged,
            json!({
                "backup": {"enabled": true, "directory": "/stable"},
                "lastBackup": {"ok": true}
            })
        );
    }

    #[test]
    fn test_patch_preferences_preserves_existing_keys() {
        let patched = op_patch_preferences(&json!({
            "current": {"backup": {"enabled": false, "directory": "/old"}, "lastBackup": {"ok": true}},
            "backup_enabled": true,
            "backup_directory": null
        }))
        .unwrap();
        assert_eq!(
            patched,
            json!({
                "backup": {"enabled": true, "directory": "/old"},
                "lastBackup": {"ok": true}
            })
        );
    }

    #[test]
    fn test_record_last_backup_bounds_error_and_preserves_backup() {
        let long_err = "e".repeat(400);
        let updated = op_record_last_backup(&json!({
            "current": {"backup": {"enabled": true, "directory": "/stable"}},
            "summary": {"ok": false, "at": 0, "bytes": null, "directory": "/stable", "error": long_err},
            "now": 1234.5
        }))
        .unwrap();
        assert_eq!(
            updated["backup"],
            json!({"enabled": true, "directory": "/stable"})
        );
        assert_eq!(updated["lastBackup"]["ok"], json!(false));
        assert_eq!(updated["lastBackup"]["at"], json!(1234.5));
        assert_eq!(updated["lastBackup"]["bytes"], json!(0));
        assert_eq!(updated["lastBackup"]["error"].as_str().unwrap().len(), 300);
    }
}
