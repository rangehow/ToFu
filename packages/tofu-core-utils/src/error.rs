//! Structured error types mapped across the JSONL RPC boundary to Python exceptions.

#![forbid(unsafe_code)]

use serde_json::{Map, Value};
use std::fmt;

#[derive(Debug, Clone)]
pub struct CoreUtilsError {
    pub error_type: &'static str,
    pub message: String,
    pub code: Option<String>,
    pub extra: Option<Box<Map<String, Value>>>,
}

pub type CoreUtilsResult<T> = Result<T, CoreUtilsError>;

impl CoreUtilsError {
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

    pub fn is_a_directory(msg: impl Into<String>) -> Self {
        Self::new("IsADirectoryError", msg)
    }

    pub fn not_a_directory(msg: impl Into<String>) -> Self {
        Self::new("NotADirectoryError", msg)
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

impl fmt::Display for CoreUtilsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error_type, self.message)
    }
}

impl std::error::Error for CoreUtilsError {}

#[derive(Debug, Clone)]
pub struct CoreError {
    pub error_type: String,
    pub message: String,
    pub extra: Map<String, Value>,
}

impl CoreError {
    pub fn new(error_type: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error_type: error_type.into(),
            message: message.into(),
            extra: Map::new(),
        }
    }

    pub fn value(message: impl Into<String>) -> Self {
        Self::new("ValueError", message)
    }

    pub fn type_err(message: impl Into<String>) -> Self {
        Self::new("TypeError", message)
    }

    pub fn key(message: impl Into<String>) -> Self {
        Self::new("KeyError", message)
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self::new("RuntimeError", message)
    }

    pub fn permission(message: impl Into<String>) -> Self {
        Self::new("PermissionError", message)
    }

    pub fn lookup(message: impl Into<String>) -> Self {
        Self::new("LookupError", message)
    }

    pub fn with_field(mut self, key: impl Into<String>, val: Value) -> Self {
        self.extra.insert(key.into(), val);
        self
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = self.extra.clone();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error_type".into(), Value::String(self.error_type.clone()));
        obj.insert("error".into(), Value::String(self.message.clone()));
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| format!("{{\"ok\":false,\"error\":{:?}}}", self.message))
    }
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error_type, self.message)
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
