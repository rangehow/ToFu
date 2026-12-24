//! Structured error types mapped across the JSONL RPC boundary to Python exceptions.
//!
//! Consolidated onto [`tofu_contracts::rpc_error::RpcError`] so every error
//! envelope shares one canonical serializer and never lets extra fields
//! overwrite `ok` / `error` / `error_type`.

#![forbid(unsafe_code)]

use serde_json::{Map, Value};
use std::fmt;
use std::ops::Deref;
pub use tofu_contracts::rpc_error::RpcError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreUtilsError(pub RpcError);

pub type CoreUtilsResult<T> = Result<T, CoreUtilsError>;

impl Deref for CoreUtilsError {
    type Target = RpcError;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<RpcError> for CoreUtilsError {
    fn from(err: RpcError) -> Self {
        Self(err)
    }
}

impl From<CoreUtilsError> for RpcError {
    fn from(err: CoreUtilsError) -> Self {
        err.0
    }
}

impl CoreUtilsError {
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

    pub fn is_a_directory(msg: impl Into<String>) -> Self {
        Self(RpcError::is_a_directory(msg))
    }

    pub fn not_a_directory(msg: impl Into<String>) -> Self {
        Self(RpcError::not_a_directory(msg))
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

impl fmt::Display for CoreUtilsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for CoreUtilsError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreError(pub RpcError);

impl Deref for CoreError {
    type Target = RpcError;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<RpcError> for CoreError {
    fn from(err: RpcError) -> Self {
        Self(err)
    }
}

impl From<CoreError> for RpcError {
    fn from(err: CoreError) -> Self {
        err.0
    }
}

impl CoreError {
    pub fn new(error_type: impl Into<String>, message: impl Into<String>) -> Self {
        Self(RpcError::plain(error_type, message))
    }

    pub fn value(message: impl Into<String>) -> Self {
        Self(RpcError::value_error(message))
    }

    pub fn type_err(message: impl Into<String>) -> Self {
        Self(RpcError::type_error(message))
    }

    pub fn key(message: impl Into<String>) -> Self {
        Self(RpcError::key_error(message))
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self(RpcError::runtime_error(message))
    }

    pub fn permission(message: impl Into<String>) -> Self {
        Self(RpcError::permission_error(message))
    }

    pub fn lookup(message: impl Into<String>) -> Self {
        Self(RpcError::lookup_error(message))
    }

    pub fn with_field(self, key: impl Into<String>, val: Value) -> Self {
        Self(self.0.with_flat_field(key, val))
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        self.0.to_response_map()
    }

    pub fn to_json_string(&self) -> String {
        self.0.to_json_string()
    }
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for CoreError {}

pub type CoreResult<T> = Result<T, CoreError>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn core_utils_error_constructors_and_serialization() {
        let err = CoreUtilsError::value_error("bad field")
            .with_code("E_BAD")
            .with_extra("field", json!("name"));
        assert_eq!(err.to_string(), "ValueError: bad field");
        let resp = err.to_response_map();
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["error_type"], "ValueError");
        assert_eq!(resp["error"], "bad field");
        assert_eq!(resp["code"], "E_BAD");
        assert_eq!(resp["field"], "name");
        let parsed: Value = serde_json::from_str(&err.to_json_string()).unwrap();
        assert_eq!(parsed["code"], "E_BAD");

        assert_eq!(CoreUtilsError::type_error("t").error_type, "TypeError");
        assert_eq!(CoreUtilsError::key_error("k").error_type, "KeyError");
        assert_eq!(
            CoreUtilsError::runtime_error("r").error_type,
            "RuntimeError"
        );
        assert_eq!(
            CoreUtilsError::permission_error("p").error_type,
            "PermissionError"
        );
        assert_eq!(
            CoreUtilsError::file_not_found("f").error_type,
            "FileNotFoundError"
        );
        assert_eq!(
            CoreUtilsError::file_exists("e").error_type,
            "FileExistsError"
        );
        assert_eq!(
            CoreUtilsError::is_a_directory("d").error_type,
            "IsADirectoryError"
        );
        assert_eq!(
            CoreUtilsError::not_a_directory("n").error_type,
            "NotADirectoryError"
        );
        assert_eq!(CoreUtilsError::os_error("o").error_type, "OSError");
    }

    #[test]
    fn core_error_constructors_and_serialization() {
        let err = CoreError::lookup("missing key").with_field("key", json!("abc"));
        assert_eq!(err.to_string(), "LookupError: missing key");
        let resp = err.to_response_map();
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["error_type"], "LookupError");
        assert_eq!(resp["key"], "abc");
        let parsed: Value = serde_json::from_str(&err.to_json_string()).unwrap();
        assert_eq!(parsed["error"], "missing key");

        assert_eq!(CoreError::value("v").error_type, "ValueError");
        assert_eq!(CoreError::type_err("t").error_type, "TypeError");
        assert_eq!(CoreError::key("k").error_type, "KeyError");
        assert_eq!(CoreError::runtime("r").error_type, "RuntimeError");
        assert_eq!(CoreError::permission("p").error_type, "PermissionError");
    }
}
