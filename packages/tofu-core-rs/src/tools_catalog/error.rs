//! Structured error types for `tofu-tools` pure-Rust APIs and JSONL RPC.

use serde_json::{Map, Value};
use std::fmt;

#[derive(Debug, Clone)]
pub struct ToolsErrorInner {
    pub error_type: &'static str,
    pub message: String,
    pub code: Option<String>,
    pub path: Option<String>,
    pub retryable: Option<bool>,
    pub next_action: Option<String>,
    pub detail: Option<Map<String, Value>>,
}

#[derive(Debug, Clone)]
pub struct ToolsError(Box<ToolsErrorInner>);

impl std::ops::Deref for ToolsError {
    type Target = ToolsErrorInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl ToolsError {
    fn from_inner(inner: ToolsErrorInner) -> Self {
        Self(Box::new(inner))
    }

    pub fn value_error(message: impl Into<String>) -> Self {
        Self::from_inner(ToolsErrorInner {
            error_type: "ValueError",
            message: message.into(),
            code: None,
            path: None,
            retryable: None,
            next_action: None,
            detail: None,
        })
    }

    pub fn type_error(message: impl Into<String>) -> Self {
        Self::from_inner(ToolsErrorInner {
            error_type: "TypeError",
            message: message.into(),
            code: None,
            path: None,
            retryable: None,
            next_action: None,
            detail: None,
        })
    }

    pub fn runtime_error(message: impl Into<String>) -> Self {
        Self::from_inner(ToolsErrorInner {
            error_type: "RuntimeError",
            message: message.into(),
            code: None,
            path: None,
            retryable: None,
            next_action: None,
            detail: None,
        })
    }

    pub fn contract_error(
        code: impl Into<String>,
        message: impl Into<String>,
        path: impl Into<String>,
        retryable: bool,
        next_action: impl Into<String>,
    ) -> Self {
        Self::from_inner(ToolsErrorInner {
            error_type: "ToolContractError",
            message: message.into(),
            code: Some(code.into()),
            path: Some(path.into()),
            retryable: Some(retryable),
            next_action: Some(next_action.into()),
            detail: None,
        })
    }

    pub fn program_error(
        code: impl Into<String>,
        message: impl Into<String>,
        detail: Map<String, Value>,
    ) -> Self {
        Self::from_inner(ToolsErrorInner {
            error_type: "ProgramExecutionError",
            message: message.into(),
            code: Some(code.into()),
            path: None,
            retryable: None,
            next_action: None,
            detail: if detail.is_empty() {
                None
            } else {
                Some(detail)
            },
        })
    }

    pub fn custom_tool_error(message: impl Into<String>) -> Self {
        Self::from_inner(ToolsErrorInner {
            error_type: "CustomToolError",
            message: message.into(),
            code: None,
            path: None,
            retryable: None,
            next_action: None,
            detail: None,
        })
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error_type".into(), Value::String(self.error_type.into()));
        obj.insert("error".into(), Value::String(self.message.clone()));
        if let Some(ref code) = self.code {
            obj.insert("code".into(), Value::String(code.clone()));
        }
        if let Some(ref path) = self.path {
            obj.insert("path".into(), Value::String(path.clone()));
        }
        if let Some(retryable) = self.retryable {
            obj.insert("retryable".into(), Value::Bool(retryable));
        }
        if let Some(ref next_action) = self.next_action {
            obj.insert("next_action".into(), Value::String(next_action.clone()));
        }
        if let Some(ref detail) = self.detail {
            obj.insert("detail".into(), Value::Object(detail.clone()));
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| self.message.clone())
    }
}

impl fmt::Display for ToolsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error_type, self.message)
    }
}

impl std::error::Error for ToolsError {}

pub type ToolsResult<T> = Result<T, ToolsError>;
