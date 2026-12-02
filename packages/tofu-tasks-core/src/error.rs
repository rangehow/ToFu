//! Structured RPC and domain error types for `tofu-tasks-core`.

use serde_json::{Map, Value};
use std::fmt;
use std::ops::Deref;

/// Inner fields of an [`RpcError`], boxed inside [`RpcError`] so `Result<_, RpcError>` stays small.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcErrorInner {
    pub error_type: String,
    pub message: String,
    pub code: Option<String>,
    pub path: Option<String>,
    pub retryable: Option<bool>,
    pub next_action: Option<String>,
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
        Self(Box::new(RpcErrorInner {
            error_type: "ValueError".to_string(),
            message: message.into(),
            code: None,
            path: None,
            retryable: None,
            next_action: None,
        }))
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::value_error(message)
    }

    pub fn type_error(message: impl Into<String>) -> Self {
        Self(Box::new(RpcErrorInner {
            error_type: "TypeError".to_string(),
            message: message.into(),
            code: None,
            path: None,
            retryable: None,
            next_action: None,
        }))
    }

    pub fn key_error(message: impl Into<String>) -> Self {
        Self(Box::new(RpcErrorInner {
            error_type: "KeyError".to_string(),
            message: message.into(),
            code: None,
            path: None,
            retryable: None,
            next_action: None,
        }))
    }

    pub fn runtime_error(message: impl Into<String>) -> Self {
        Self(Box::new(RpcErrorInner {
            error_type: "RuntimeError".to_string(),
            message: message.into(),
            code: None,
            path: None,
            retryable: None,
            next_action: None,
        }))
    }

    pub fn custom(error_type: impl Into<String>, message: impl Into<String>) -> Self {
        Self(Box::new(RpcErrorInner {
            error_type: error_type.into(),
            message: message.into(),
            code: None,
            path: None,
            retryable: None,
            next_action: None,
        }))
    }

    pub fn native_configuration_error(message: impl Into<String>) -> Self {
        Self::custom("NativeConfigurationError", message)
    }

    pub fn native_pricing_error(message: impl Into<String>) -> Self {
        Self::custom("NativePricingError", message)
    }

    pub fn event_durability_error(message: impl Into<String>) -> Self {
        Self::custom("EventDurabilityError", message)
    }

    pub fn workspace_binding_error(message: impl Into<String>) -> Self {
        Self::custom("WorkspaceBindingError", message)
    }

    pub fn timeout_error(message: impl Into<String>) -> Self {
        Self::custom("TimeoutError", message)
    }

    pub fn external_runtime_error(
        message: impl Into<String>,
        code: impl Into<String>,
        retryable: bool,
        next_action: impl Into<String>,
    ) -> Self {
        Self(Box::new(RpcErrorInner {
            error_type: "ExternalRuntimeError".to_string(),
            message: message.into(),
            code: Some(code.into()),
            path: None,
            retryable: Some(retryable),
            next_action: Some(next_action.into()),
        }))
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.0.code = Some(code.into());
        self
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.0.path = Some(path.into());
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.0.retryable = Some(retryable);
        self
    }

    pub fn with_next_action(mut self, next_action: impl Into<String>) -> Self {
        self.0.next_action = Some(next_action.into());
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
        if let Some(path) = &self.path {
            obj.insert("path".to_string(), Value::String(path.clone()));
        }
        if let Some(retryable) = self.retryable {
            obj.insert("retryable".to_string(), Value::Bool(retryable));
        }
        if let Some(next_action) = &self.next_action {
            obj.insert(
                "next_action".to_string(),
                Value::String(next_action.clone()),
            );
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
