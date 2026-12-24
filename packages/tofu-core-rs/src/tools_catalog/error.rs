//! Structured error types for `tofu-tools` pure-Rust APIs and JSONL RPC.
//!
//! Consolidated onto [`tofu_contracts::rpc_error::RpcError`].

use serde_json::{Map, Value};
use std::fmt;
use std::ops::Deref;
pub use tofu_contracts::rpc_error::RpcError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolsError(pub RpcError);

impl Deref for ToolsError {
    type Target = RpcError;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<RpcError> for ToolsError {
    fn from(err: RpcError) -> Self {
        Self(err)
    }
}

impl From<ToolsError> for RpcError {
    fn from(err: ToolsError) -> Self {
        err.0
    }
}

impl ToolsError {
    pub fn value_error(message: impl Into<String>) -> Self {
        Self(RpcError::value_error(message))
    }

    pub fn type_error(message: impl Into<String>) -> Self {
        Self(RpcError::type_error(message))
    }

    pub fn runtime_error(message: impl Into<String>) -> Self {
        Self(RpcError::runtime_error(message))
    }

    pub fn contract_error(
        code: impl Into<String>,
        message: impl Into<String>,
        path: impl Into<String>,
        retryable: bool,
        next_action: impl Into<String>,
    ) -> Self {
        Self(
            RpcError::plain("ToolContractError", message)
                .with_code(code)
                .with_path(path)
                .with_flat_field("retryable", Value::Bool(retryable))
                .with_flat_field("next_action", Value::String(next_action.into())),
        )
    }

    pub fn program_error(
        code: impl Into<String>,
        message: impl Into<String>,
        detail: Map<String, Value>,
    ) -> Self {
        let mut err = RpcError::plain("ProgramExecutionError", message).with_code(code);
        if !detail.is_empty() {
            err = err.with_flat_field("detail", Value::Object(detail));
        }
        Self(err)
    }

    pub fn custom_tool_error(message: impl Into<String>) -> Self {
        Self(RpcError::plain("CustomToolError", message))
    }

    pub fn retryable(&self) -> Option<bool> {
        self.0.flat_field("retryable").and_then(Value::as_bool)
    }

    pub fn next_action(&self) -> Option<&str> {
        self.0.flat_field("next_action").and_then(Value::as_str)
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        self.0.to_response_map()
    }

    pub fn to_json_string(&self) -> String {
        self.0.to_json_string()
    }
}

impl fmt::Display for ToolsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for ToolsError {}

pub type ToolsResult<T> = Result<T, ToolsError>;
