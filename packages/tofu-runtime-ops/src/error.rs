//! Structured error types mapped across the JSONL RPC boundary to Python exceptions.
//!
//! Consolidated onto [`tofu_contracts::rpc_error::RpcError`].

use serde_json::{Map, Value};
use std::fmt;
use std::ops::Deref;
pub use tofu_contracts::rpc_error::RpcError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpsError(pub RpcError);

pub type OpsResult<T> = Result<T, OpsError>;

impl Deref for OpsError {
    type Target = RpcError;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<RpcError> for OpsError {
    fn from(err: RpcError) -> Self {
        Self(err)
    }
}

impl From<OpsError> for RpcError {
    fn from(err: OpsError) -> Self {
        err.0
    }
}

impl OpsError {
    pub fn new(error_type: &'static str, msg: impl Into<String>) -> Self {
        Self(RpcError::plain(error_type, msg))
    }

    pub fn with_code(self, code: impl Into<String>) -> Self {
        Self(self.0.with_code(code))
    }

    pub fn with_extra(self, key: impl Into<String>, value: Value) -> Self {
        Self(self.0.with_flat_field(key, value))
    }

    pub fn value_error(msg: impl Into<String>) -> Self {
        Self(RpcError::value_error(msg))
    }

    pub fn type_error(msg: impl Into<String>) -> Self {
        Self(RpcError::type_error(msg))
    }

    pub fn key_error(msg: impl Into<String>) -> Self {
        Self(RpcError::key_error(msg))
    }

    pub fn runtime_error(msg: impl Into<String>) -> Self {
        Self(RpcError::runtime_error(msg))
    }

    pub fn permission_error(msg: impl Into<String>) -> Self {
        Self(RpcError::permission_error(msg))
    }

    pub fn file_not_found(msg: impl Into<String>) -> Self {
        Self(RpcError::file_not_found(msg))
    }

    pub fn file_exists(msg: impl Into<String>) -> Self {
        Self(RpcError::file_exists(msg))
    }

    pub fn os_error(msg: impl Into<String>) -> Self {
        Self(RpcError::os_error(msg))
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        self.0.to_response_map()
    }

    pub fn to_json_string(&self) -> String {
        self.0.to_json_string()
    }
}

impl fmt::Display for OpsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for OpsError {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn error_constructors_map_to_expected_types_and_display_strings() {
        let cases = [
            (OpsError::value_error("bad val"), "ValueError", "bad val"),
            (OpsError::type_error("bad type"), "TypeError", "bad type"),
            (OpsError::key_error("missing"), "KeyError", "missing"),
            (OpsError::runtime_error("boom"), "RuntimeError", "boom"),
            (
                OpsError::permission_error("denied"),
                "PermissionError",
                "denied",
            ),
            (
                OpsError::file_not_found("gone"),
                "FileNotFoundError",
                "gone",
            ),
            (OpsError::file_exists("dup"), "FileExistsError", "dup"),
            (OpsError::os_error("io"), "OSError", "io"),
        ];
        for (err, expected_type, expected_msg) in cases {
            assert_eq!(err.error_type, expected_type);
            assert_eq!(err.message, expected_msg);
            assert_eq!(err.to_string(), format!("{expected_type}: {expected_msg}"));
        }
    }

    #[test]
    fn error_response_map_and_json_include_optional_code_and_extra_fields() {
        let plain = OpsError::value_error("plain");
        let plain_val: Value =
            serde_json::from_str(&plain.to_json_string()).expect("parse plain error");
        assert_eq!(
            plain_val,
            json!({"ok": false, "error_type": "ValueError", "error": "plain"})
        );

        let enriched = OpsError::new("ConflictError", "stale rev")
            .with_code("E_STALE")
            .with_extra("expected_rev", json!(4))
            .with_extra("actual_rev", json!(5));
        let map = enriched.to_response_map();
        assert_eq!(map["ok"], json!(false));
        assert_eq!(map["error_type"], json!("ConflictError"));
        assert_eq!(map["error"], json!("stale rev"));
        assert_eq!(map["code"], json!("E_STALE"));
        assert_eq!(map["expected_rev"], json!(4));
        assert_eq!(map["actual_rev"], json!(5));

        let parsed: Value =
            serde_json::from_str(&enriched.to_json_string()).expect("parse enriched error");
        assert_eq!(parsed["code"], json!("E_STALE"));
        assert_eq!(parsed["actual_rev"], json!(5));
    }
}
