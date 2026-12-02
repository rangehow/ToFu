//! Pure-Rust core for `lib/desktop/egress_preferences.py`.

use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};

pub const OP_NAMES: &[&str] = &[
    "desktop_egress_pref_validate_agent_id",
    "desktop_egress_pref_extract_legacy",
    "desktop_egress_pref_result_agent_id",
];

const MAX_AGENT_ID_CHARS: usize = 128;

fn validate_agent_id(v: &Value) -> OpsResult<String> {
    let Some(s) = v.as_str() else {
        return Err(OpsError::value_error("agent_id must be a string"));
    };
    if s.chars().count() > MAX_AGENT_ID_CHARS {
        return Err(OpsError::value_error(format!(
            "agent_id must be at most {MAX_AGENT_ID_CHARS} characters"
        )));
    }
    Ok(s.to_string())
}

pub fn dispatch(op: &str, payload: &Value) -> OpsResult<Value> {
    match op {
        "desktop_egress_pref_validate_agent_id" => {
            let v = payload.get("value").unwrap_or(&Value::Null);
            Ok(Value::String(validate_agent_id(v)?))
        }
        "desktop_egress_pref_extract_legacy" => {
            let doc = payload.get("document").unwrap_or(&Value::Null);
            if doc.is_null() {
                return Ok(json!({ "agent_id": "", "warning": Value::Null }));
            }
            let Some(obj) = doc.as_object() else {
                return Ok(json!({ "agent_id": "", "warning": "not_object" }));
            };
            let owner_key = payload
                .get("owner_user_id")
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            let candidate = obj
                .get(&owner_key)
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            match validate_agent_id(&candidate) {
                Ok(id) => Ok(json!({ "agent_id": id, "warning": Value::Null })),
                Err(_) => Ok(json!({ "agent_id": "", "warning": "invalid_pin" })),
            }
        }
        "desktop_egress_pref_result_agent_id" => {
            let result = payload.get("result").unwrap_or(&Value::Null);
            let Some(obj) = result.as_object() else {
                return Err(OpsError::runtime_error(
                    "desktop egress preference returned an invalid result",
                ));
            };
            let val = obj.get("agent_id").unwrap_or(&Value::Null);
            Ok(Value::String(validate_agent_id(val)?))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown egress_preferences op: {op}"
        ))),
    }
}
