//! Structured error types mapped across the JSONL RPC boundary to Python exceptions.

use serde_json::{Map, Value};
use std::fmt;

#[derive(Debug, Clone)]
pub struct OpsError {
    pub error_type: &'static str,
    pub message: String,
    pub code: Option<String>,
    pub extra: Option<Box<Map<String, Value>>>,
}

pub type OpsResult<T> = Result<T, OpsError>;

impl OpsError {
    pub fn new(error_type: &'static str, msg: impl Into<String>) -> Self {
        Self {
            error_type,
            message: msg.into(),
            code: None,
            extra: None,
        }
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    pub fn with_extra(mut self, key: impl Into<String>, value: Value) -> Self {
        let map = self.extra.get_or_insert_with(|| Box::new(Map::new()));
        map.insert(key.into(), value);
        self
    }

    pub fn value_error(msg: impl Into<String>) -> Self {
        Self::new("ValueError", msg)
    }

    pub fn type_error(msg: impl Into<String>) -> Self {
        Self::new("TypeError", msg)
    }

    pub fn key_error(msg: impl Into<String>) -> Self {
        Self::new("KeyError", msg)
    }

    pub fn runtime_error(msg: impl Into<String>) -> Self {
        Self::new("RuntimeError", msg)
    }

    pub fn permission_error(msg: impl Into<String>) -> Self {
        Self::new("PermissionError", msg)
    }

    pub fn file_not_found(msg: impl Into<String>) -> Self {
        Self::new("FileNotFoundError", msg)
    }

    pub fn file_exists(msg: impl Into<String>) -> Self {
        Self::new("FileExistsError", msg)
    }

    pub fn os_error(msg: impl Into<String>) -> Self {
        Self::new("OSError", msg)
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error_type".into(), Value::String(self.error_type.into()));
        obj.insert("error".into(), Value::String(self.message.clone()));
        if let Some(ref c) = self.code {
            obj.insert("code".into(), Value::String(c.clone()));
        }
        if let Some(ref extra) = self.extra {
            for (k, v) in extra.iter() {
                obj.insert(k.clone(), v.clone());
            }
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| format!("{{\"ok\":false,\"error\":{:?}}}", self.message))
    }
}

impl fmt::Display for OpsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error_type, self.message)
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
