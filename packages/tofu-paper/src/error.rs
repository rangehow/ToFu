//! Structured error types for `tofu-paper` pure-Rust APIs and JSONL RPC.
//!
//! Consolidated onto [`tofu_contracts::rpc_error::RpcError`] while preserving
//! `PaperError`'s `Type[code]: message` `Display` formatting.

use serde_json::{Map, Value};
use std::fmt;
use std::ops::Deref;
pub use tofu_contracts::rpc_error::RpcError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaperError(pub RpcError);

impl Deref for PaperError {
    type Target = RpcError;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<RpcError> for PaperError {
    fn from(err: RpcError) -> Self {
        Self(err)
    }
}

impl From<PaperError> for RpcError {
    fn from(err: PaperError) -> Self {
        err.0
    }
}

impl PaperError {
    pub fn value_error(message: impl Into<String>) -> Self {
        Self(RpcError::value_error(message))
    }

    pub fn type_error(message: impl Into<String>) -> Self {
        Self(RpcError::type_error(message))
    }

    pub fn key_error(message: impl Into<String>) -> Self {
        Self(RpcError::key_error(message))
    }

    pub fn runtime_error(message: impl Into<String>) -> Self {
        Self(RpcError::runtime_error(message))
    }

    pub fn build_error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self(RpcError::plain("BuildError", message).with_code(code))
    }

    pub fn script_parse_error(message: impl Into<String>) -> Self {
        Self(RpcError::plain("ScriptParseError", message))
    }

    pub fn arxiv_query_syntax_error(message: impl Into<String>) -> Self {
        Self(RpcError::plain("ArxivQuerySyntaxError", message))
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        self.0.to_response_map()
    }

    pub fn to_json_string(&self) -> String {
        self.0.to_json_string()
    }
}

impl fmt::Display for PaperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(code) = self.0.code() {
            write!(f, "{}[{}]: {}", self.0.error_type, code, self.0.message)
        } else {
            write!(f, "{}: {}", self.0.error_type, self.0.message)
        }
    }
}

impl std::error::Error for PaperError {}

pub type PaperResult<T> = Result<T, PaperError>;
