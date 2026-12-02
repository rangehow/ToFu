//! Pure-Rust command-id and owner-inventory validation for `lib/knowledge/repository.py`.

use crate::error::{StudioError, StudioResult};
use crate::knowledge::chunking::py_trim;
use serde_json::{json, Value};

/// RPC: `knowledge_repo_required_command_id`
pub fn op_required_command_id(payload: &Value) -> StudioResult<Value> {
    let operation = payload
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw = match payload.get("value") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let trimmed = py_trim(&raw);
    if trimmed.is_empty() || trimmed.chars().count() > 200 {
        return Err(StudioError::value_error(format!(
            "{operation} requires a 1..200 character command_id"
        )));
    }
    Ok(Value::String(trimmed.to_owned()))
}

fn strict_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64(),
        _ => None,
    }
}

/// RPC: `knowledge_repo_validate_owner_query`
pub fn op_validate_owner_query(payload: &Value) -> StudioResult<Value> {
    let limit = match strict_int(payload.get("limit")) {
        Some(v) if (1..=512).contains(&v) => v,
        _ => {
            return Err(StudioError::value_error(
                "knowledge enrichment owner limit must be 1..512",
            ));
        }
    };
    let after_user_id = match strict_int(payload.get("after_user_id")) {
        Some(v) if v >= 0 => v,
        _ => {
            return Err(StudioError::value_error(
                "knowledge enrichment cursor must be a nonnegative owner ID",
            ));
        }
    };
    Ok(json!({
        "limit": limit,
        "after_user_id": after_user_id,
    }))
}

/// RPC: `knowledge_repo_validate_owner_page`
pub fn op_validate_owner_page(payload: &Value) -> StudioResult<Value> {
    let after_user_id = payload
        .get("after_user_id")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let Some(rows) = payload.get("rows").and_then(Value::as_array) else {
        return Err(StudioError::runtime_error(
            "Invalid knowledge owner inventory page",
        ));
    };

    let mut parsed: Vec<i64> = Vec::with_capacity(rows.len());
    for item in rows {
        let Some(owner_id) = strict_int(Some(item)) else {
            return Err(StudioError::runtime_error(
                "Invalid knowledge owner inventory page",
            ));
        };
        if owner_id <= after_user_id {
            return Err(StudioError::runtime_error(
                "Invalid knowledge owner inventory page",
            ));
        }
        parsed.push(owner_id);
    }

    for pair in parsed.windows(2) {
        if pair[0] >= pair[1] {
            return Err(StudioError::runtime_error(
                "Knowledge owner inventory page is not strictly ordered",
            ));
        }
    }

    Ok(json!(parsed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_command_id_validation() {
        assert_eq!(
            op_required_command_id(&json!({"value": "  abc-1  ", "operation": "op"})).unwrap(),
            "abc-1"
        );
        assert!(op_required_command_id(&json!({"value": "", "operation": "op"})).is_err());
        assert!(
            op_required_command_id(&json!({"value": "a".repeat(201), "operation": "op"})).is_err()
        );
    }

    #[test]
    fn test_owner_query_and_page_validation() {
        assert!(op_validate_owner_query(&json!({"limit": 513, "after_user_id": 0})).is_err());
        assert!(op_validate_owner_query(&json!({"limit": true, "after_user_id": 0})).is_err());
        assert!(op_validate_owner_page(&json!({"rows": [true], "after_user_id": 0})).is_err());
        assert!(op_validate_owner_page(&json!({"rows": [5, 3], "after_user_id": 0})).is_err());
        assert!(op_validate_owner_page(&json!({"rows": [1, 1], "after_user_id": 0})).is_err());
        assert_eq!(
            op_validate_owner_page(&json!({"rows": [7, 9], "after_user_id": 0})).unwrap(),
            json!([7, 9])
        );
    }
}
