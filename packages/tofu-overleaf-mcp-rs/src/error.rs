#![forbid(unsafe_code)]
//! Structured RPC and domain error types for `tofu-overleaf-mcp`.

use serde_json::{Map, Value};
use std::fmt;
use std::ops::Deref;

/// Inner fields of an [`RpcError`], boxed so `Result<_, RpcError>` stays small.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcErrorInner {
    pub error_type: String,
    pub message: String,
    pub code: Option<String>,
    pub details: Option<Value>,
}

/// Structured error mapped onto Python exception classes across the JSONL bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError(Box<RpcErrorInner>);

impl Deref for RpcError {
    type Target = RpcErrorInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl RpcError {
    pub fn value_error(message: impl Into<String>) -> Self {
        Self::custom("ValueError", message)
    }

    pub fn type_error(message: impl Into<String>) -> Self {
        Self::custom("TypeError", message)
    }

    pub fn key_error(message: impl Into<String>) -> Self {
        Self::custom("KeyError", message)
    }

    pub fn runtime_error(message: impl Into<String>) -> Self {
        Self::custom("RuntimeError", message)
    }

    pub fn permission_error(message: impl Into<String>) -> Self {
        Self::custom("PermissionError", message)
    }

    pub fn os_error(message: impl Into<String>) -> Self {
        Self::custom("OSError", message)
    }

    pub fn file_not_found(message: impl Into<String>) -> Self {
        Self::custom("FileNotFoundError", message)
    }

    pub fn lookup_error(message: impl Into<String>) -> Self {
        Self::custom("LookupError", message)
    }

    pub fn overflow_error(message: impl Into<String>) -> Self {
        Self::custom("OverflowError", message)
    }

    pub fn custom(error_type: impl Into<String>, message: impl Into<String>) -> Self {
        Self(Box::new(RpcErrorInner {
            error_type: error_type.into(),
            message: message.into(),
            code: None,
            details: None,
        }))
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.0.code = Some(code.into());
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.0.details = Some(details);
        self
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".to_string(), Value::Bool(false));
        obj.insert(
            "error_type".to_string(),
            Value::String(self.error_type.clone()),
        );
        obj.insert("error".to_string(), Value::String(self.message.clone()));
        if let Some(code) = &self.code {
            obj.insert("code".to_string(), Value::String(code.clone()));
        }
        if let Some(details) = &self.details {
            obj.insert("details".to_string(), details.clone());
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| self.message.clone())
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error_type, self.message)
    }
}

impl std::error::Error for RpcError {}

pub type RpcResult<T> = Result<T, RpcError>;
