//! Structured RPC error types for `tofu-turn-lifecycle`.
//!
//! Consolidated onto [`tofu_contracts::rpc_error::RpcError`]; the snake-case
//! turn-lifecycle error constructors below populate `error_type` (emitted as
//! `error_kind` via [`RpcError::to_kind_response_json`] / [`RpcError::to_cli_json`]).

pub use tofu_contracts::rpc_error::{RpcError, RpcResult};

pub fn new(kind: impl Into<String>, message: impl Into<String>) -> RpcError {
    RpcError::new(kind, message)
}

pub fn bad_request(message: impl Into<String>, field: Option<String>) -> RpcError {
    let mut err = RpcError::new("bad_request", message);
    if let Some(f) = field {
        err = err.with_field(f);
    }
    err
}

pub fn value(message: impl Into<String>) -> RpcError {
    RpcError::new("value_error", message)
}

pub fn type_err(message: impl Into<String>) -> RpcError {
    RpcError::new("type_error", message)
}

pub fn permission(message: impl Into<String>) -> RpcError {
    RpcError::new("permission_error", message)
}

pub fn task_board_changed(message: impl Into<String>) -> RpcError {
    RpcError::new("task_board_changed", message)
}

pub fn attachment_secret(message: impl Into<String>) -> RpcError {
    RpcError::new("attachment_secret", message)
}

pub fn attachment_refused(message: impl Into<String>) -> RpcError {
    RpcError::new("attachment_refused", message)
}

pub fn project_message(message: impl Into<String>) -> RpcError {
    RpcError::new("project_message_error", message)
}

pub fn folder_conflict(message: impl Into<String>) -> RpcError {
    RpcError::new("folder_conflict", message)
}

pub fn storage_integrity(message: impl Into<String>) -> RpcError {
    RpcError::new("storage_integrity", message)
}

pub fn storage_protocol(message: impl Into<String>) -> RpcError {
    RpcError::new("storage_protocol", message)
}

pub fn storage_conflict(code: impl Into<String>, message: impl Into<String>) -> RpcError {
    RpcError::new("storage_conflict", message).with_field(code)
}

pub fn lifecycle_conflict(code: impl Into<String>, message: impl Into<String>) -> RpcError {
    RpcError::new("lifecycle_conflict", message).with_field(code)
}

pub fn lifecycle_not_found(message: impl Into<String>) -> RpcError {
    RpcError::new("lifecycle_not_found", message)
}

pub fn runtime(message: impl Into<String>) -> RpcError {
    RpcError::new("runtime_error", message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn constructors_serialization_and_display_cover_every_error_kind() {
        let cases = [
            (value("v"), "value_error", None),
            (type_err("t"), "type_error", None),
            (permission("p"), "permission_error", None),
            (task_board_changed("c"), "task_board_changed", None),
            (attachment_secret("s"), "attachment_secret", None),
            (attachment_refused("r"), "attachment_refused", None),
            (project_message("m"), "project_message_error", None),
            (folder_conflict("f"), "folder_conflict", None),
            (storage_integrity("i"), "storage_integrity", None),
            (storage_protocol("sp"), "storage_protocol", None),
            (lifecycle_not_found("nf"), "lifecycle_not_found", None),
            (runtime("rt"), "runtime_error", None),
            (
                bad_request("bad", Some("limit".to_owned())),
                "bad_request",
                Some("limit"),
            ),
            (
                storage_conflict("database_conflict", "conflict"),
                "storage_conflict",
                Some("database_conflict"),
            ),
            (
                lifecycle_conflict("turn_busy", "busy"),
                "lifecycle_conflict",
                Some("turn_busy"),
            ),
        ];
        for (err, expected_kind, expected_field) in cases {
            assert_eq!(err.error_type, expected_kind);
            assert_eq!(err.field(), expected_field);
            assert_eq!(err.to_string(), format!("{expected_kind}: {}", err.message));
            let cli = err.to_cli_json();
            assert_eq!(cli["ok"], false);
            assert_eq!(cli["error_kind"], expected_kind);
            assert_eq!(cli["error"], err.message);
            assert_eq!(
                cli["field"],
                expected_field.map(Value::from).unwrap_or(Value::Null)
            );
            let resp = err.to_kind_response_json(Some(&json!(42)));
            assert_eq!(resp["id"], 42);
            assert_eq!(resp["error_kind"], expected_kind);
            if let Some(f) = expected_field {
                assert_eq!(resp["field"], f);
            } else {
                assert!(resp.get("field").is_none());
            }
        }
    }
}
