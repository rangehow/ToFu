//! Pure-Rust `_state` helpers for the Feishu domain (`fs_parse_allowed_users`, `fs_apply_config`).

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

/// Parse a comma-separated `FEISHU_ALLOWED_USERS` string into unique non-empty open IDs.
pub(crate) fn op_parse_allowed_users(payload: &Value) -> CoreUtilsResult<Value> {
    let raw = payload
        .get("raw")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut users: Vec<String> = Vec::new();
    for part in raw.split(',') {
        if !part.is_empty() && !users.iter().any(|u| u == part) {
            users.push(part.to_owned());
        }
    }
    Ok(json!({ "allowed_users": users }))
}

/// Apply a `server_config.json` `feishu` block onto the current runtime state.
///
/// Retired project/workspace keys (`default_project`, `workspace_root`) are ignored.
pub(crate) fn op_apply_config(payload: &Value) -> CoreUtilsResult<Value> {
    let feishu = payload
        .get("feishu")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::type_error("feishu config block must be a dict"))?;
    let mut app_id = payload
        .get("current_app_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut app_secret = payload
        .get("current_app_secret")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let mut creds_changed = false;
    if let Some(val) = feishu.get("app_id") {
        let new_id = val.as_str().unwrap_or_default();
        if new_id != app_id {
            creds_changed = true;
        }
        app_id = new_id.to_owned();
    }
    if let Some(val) = feishu.get("app_secret") {
        let new_secret = val.as_str().unwrap_or_default();
        if new_secret != app_secret {
            creds_changed = true;
        }
        app_secret = new_secret.to_owned();
    }

    let enabled = !app_id.is_empty() && !app_secret.is_empty();
    let allowed_users = match feishu.get("allowed_users") {
        Some(Value::Array(items)) => Value::Array(items.clone()),
        _ => Value::Null,
    };

    Ok(json!({
        "app_id": app_id,
        "app_secret": app_secret,
        "enabled": enabled,
        "creds_changed": creds_changed,
        "allowed_users": allowed_users,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_allowed_users_filters_empty_entries() {
        let out = op_parse_allowed_users(&json!({ "raw": "ou_a,,ou_b,ou_a," })).unwrap();
        assert_eq!(out["allowed_users"], json!(["ou_a", "ou_b"]));
    }

    #[test]
    fn apply_config_tracks_cred_changes_and_ignores_retired_keys() {
        let out = op_apply_config(&json!({
            "current_app_id": "cli_old",
            "current_app_secret": "sec_old",
            "feishu": {
                "app_id": "cli_new",
                "app_secret": "sec_new",
                "allowed_users": ["ou_a"],
                "default_project": "/tmp/legacy",
                "workspace_root": "/tmp/root"
            }
        }))
        .unwrap();
        assert_eq!(out["creds_changed"], json!(true));
        assert_eq!(out["enabled"], json!(true));
        assert_eq!(out["app_id"], json!("cli_new"));
        assert_eq!(out["app_secret"], json!("sec_new"));
        assert_eq!(out["allowed_users"], json!(["ou_a"]));
    }

    #[test]
    fn apply_config_absent_keys_leave_creds_unchanged() {
        let out = op_apply_config(&json!({
            "current_app_id": "cli_keep",
            "current_app_secret": "sec_keep",
            "feishu": { "allowed_users": [] }
        }))
        .unwrap();
        assert_eq!(out["creds_changed"], json!(false));
        assert_eq!(out["enabled"], json!(true));
        assert_eq!(out["app_id"], json!("cli_keep"));
        assert_eq!(out["app_secret"], json!("sec_keep"));
        assert_eq!(out["allowed_users"], json!([]));
    }

    #[test]
    fn apply_config_empty_secret_disables() {
        let out = op_apply_config(&json!({
            "current_app_id": "cli_x",
            "current_app_secret": "sec_x",
            "feishu": { "app_secret": "" }
        }))
        .unwrap();
        assert_eq!(out["creds_changed"], json!(true));
        assert_eq!(out["enabled"], json!(false));
        assert_eq!(out["app_secret"], json!(""));
        assert!(out["allowed_users"].is_null());
    }
}
