//! Structured RPC error types mapped cleanly to Python exceptions across the JSONL bridge.

#![forbid(unsafe_code)]

use serde_json::{Map, Value};
use std::fmt;

#[derive(Debug, Clone)]
pub struct TailError {
    pub error_type: String,
    pub message: String,
    pub extra: Map<String, Value>,
}

impl TailError {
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

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("FileNotFoundError", message)
    }

    pub fn overflow(message: impl Into<String>) -> Self {
        Self::new("OverflowError", message)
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

impl fmt::Display for TailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error_type, self.message)
    }
}

impl std::error::Error for TailError {}

pub type TailResult<T> = Result<T, TailError>;
