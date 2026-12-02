//! Pure-Rust Feishu sender authorization and registered-project matching.

use std::path::Path;

use serde_json::{json, Value};

use crate::error::CoreUtilsResult;
use crate::feishu::{normpath_basename, opt_bool, opt_str, opt_str_vec};

fn positive_int_from_value(val: &Value) -> Option<i64> {
    match val {
        Value::Bool(_) | Value::Null | Value::Array(_) | Value::Object(_) => None,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                (i > 0).then_some(i)
            } else {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f as i64)
                    .filter(|&i| i > 0)
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok().filter(|&n| n > 0),
    }
}

fn mapped_owner_user_id(
    open_id: &str,
    owner_map_raw: &str,
    errors: &mut Vec<String>,
) -> Option<i64> {
    let raw = owner_map_raw.trim();
    if raw.is_empty() || open_id.is_empty() {
        return None;
    }
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) => {
            errors.push("[Feishu] FEISHU_USER_OWNER_MAP is invalid JSON".to_owned());
            return None;
        }
    };
    let Some(obj) = parsed.as_object() else {
        errors.push("[Feishu] FEISHU_USER_OWNER_MAP must be a JSON object".to_owned());
        return None;
    };
    obj.get(open_id).and_then(positive_int_from_value)
}

fn default_owner_user_id(default_owner_raw: &str, errors: &mut Vec<String>) -> Option<i64> {
    let raw = default_owner_raw.trim();
    if raw.is_empty() {
        return None;
    }
    let owner = raw.parse::<i64>().ok().filter(|&n| n > 0);
    if owner.is_none() {
        errors.push("[Feishu] FEISHU_DEFAULT_OWNER_USER_ID must be a positive integer".to_owned());
    }
    owner
}

/// Evaluate Feishu sender admission and owner binding under default-deny policy.
pub(crate) fn op_evaluate_sender(payload: &Value) -> CoreUtilsResult<Value> {
    let open_id = opt_str(payload, "open_id").unwrap_or_default();
    let allowed_users = opt_str_vec(payload, "allowed_users");
    let owner_map_raw = opt_str(payload, "owner_map_raw").unwrap_or_default();
    let default_owner_raw = opt_str(payload, "default_owner_raw").unwrap_or_default();
    let check_default_owner = opt_bool(payload, "check_default_owner").unwrap_or(true);

    let mut errors: Vec<String> = Vec::new();
    let mapped = mapped_owner_user_id(open_id, owner_map_raw, &mut errors);
    let in_allowlist = !open_id.is_empty() && allowed_users.iter().any(|u| u == open_id);
    let admitted = !open_id.is_empty() && (in_allowlist || mapped.is_some());

    let sender = if let Some(owner_id) = mapped {
        json!({
            "open_id": open_id,
            "owner_user_id": owner_id,
            "is_owner": true,
        })
    } else if !admitted || !check_default_owner {
        Value::Null
    } else if let Some(owner_id) = default_owner_user_id(default_owner_raw, &mut errors) {
        json!({
            "open_id": open_id,
            "owner_user_id": owner_id,
            "is_owner": false,
        })
    } else {
        Value::Null
    };

    Ok(json!({
        "admitted": admitted,
        "sender": sender,
        "errors": errors,
    }))
}

/// Build the external sender identity persisted with every exchange.
pub(crate) fn op_sender_identity(payload: &Value) -> CoreUtilsResult<Value> {
    let open_id = opt_str(payload, "open_id").unwrap_or_default();
    let is_owner = opt_bool(payload, "is_owner").unwrap_or(false);
    Ok(json!({
        "channel": "feishu",
        "openId": open_id,
        "owner": is_owner,
    }))
}

/// Match requested project path or directory basename against an owner's registered roots.
pub(crate) fn op_match_registered_projects(payload: &Value) -> CoreUtilsResult<Value> {
    let requested = opt_str(payload, "requested").unwrap_or_default();
    let exact = opt_str(payload, "exact_match").filter(|s| !s.is_empty());
    let registered = opt_str_vec(payload, "registered_paths");
    let only_existing_dirs = opt_bool(payload, "only_existing_dirs").unwrap_or(false);

    let mut matches: Vec<String> = if let Some(exact_path) = exact {
        vec![exact_path.to_owned()]
    } else {
        registered
            .into_iter()
            .filter(|path| normpath_basename(path) == requested)
            .collect()
    };

    if only_existing_dirs {
        matches.retain(|path| Path::new(path).is_dir());
    }

    Ok(json!({ "matches": matches }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_deny_and_owner_map_precedence() {
        let out = op_evaluate_sender(&json!({
            "open_id": "ou_owner",
            "allowed_users": [],
            "owner_map_raw": "{\"ou_owner\": 7}",
            "default_owner_raw": ""
        }))
        .unwrap();
        assert_eq!(out["admitted"], json!(true));
        assert_eq!(
            out["sender"],
            json!({"open_id": "ou_owner", "owner_user_id": 7, "is_owner": true})
        );

        let stranger = op_evaluate_sender(&json!({
            "open_id": "ou_stranger",
            "allowed_users": ["ou_guest"],
            "owner_map_raw": "{\"ou_owner\": 7}",
            "default_owner_raw": "7"
        }))
        .unwrap();
        assert_eq!(stranger["admitted"], json!(false));
        assert!(stranger["sender"].is_null());
    }

    #[test]
    fn guest_gets_non_owner_default_binding() {
        let out = op_evaluate_sender(&json!({
            "open_id": "ou_guest",
            "allowed_users": ["ou_guest"],
            "owner_map_raw": "",
            "default_owner_raw": "23"
        }))
        .unwrap();
        assert_eq!(out["admitted"], json!(true));
        assert_eq!(
            out["sender"],
            json!({"open_id": "ou_guest", "owner_user_id": 23, "is_owner": false})
        );
    }

    #[test]
    fn invalid_env_values_emit_errors_and_reject_bool() {
        let bad_json = op_evaluate_sender(&json!({
            "open_id": "ou_a",
            "allowed_users": [],
            "owner_map_raw": "{bad",
            "default_owner_raw": ""
        }))
        .unwrap();
        assert_eq!(bad_json["admitted"], json!(false));
        assert_eq!(bad_json["errors"].as_array().unwrap().len(), 1);

        let bool_val = op_evaluate_sender(&json!({
            "open_id": "ou_a",
            "allowed_users": ["ou_a"],
            "owner_map_raw": "{\"ou_a\": true}",
            "default_owner_raw": "not-an-int"
        }))
        .unwrap();
        assert!(bool_val["sender"].is_null());
        assert_eq!(bool_val["errors"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn match_registered_projects_by_exact_or_basename() {
        let exact = op_match_registered_projects(&json!({
            "requested": "/a/proj",
            "exact_match": "/a/proj",
            "registered_paths": ["/b/proj"]
        }))
        .unwrap();
        assert_eq!(exact["matches"], json!(["/a/proj"]));

        let by_name = op_match_registered_projects(&json!({
            "requested": "proj",
            "registered_paths": ["/a/proj/", "/b/other", "/c/proj"]
        }))
        .unwrap();
        assert_eq!(by_name["matches"], json!(["/a/proj/", "/c/proj"]));
    }
}
