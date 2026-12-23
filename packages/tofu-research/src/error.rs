//! Structured error types mapped across the JSONL RPC boundary to Python exceptions.
//!
//! Consolidated onto [`tofu_contracts::rpc_error::RpcError`].

use serde_json::{Map, Value};
use std::fmt;
use std::ops::Deref;
pub use tofu_contracts::rpc_error::RpcError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResearchError(pub RpcError);

pub type ResearchResult<T> = Result<T, ResearchError>;

impl Deref for ResearchError {
    type Target = RpcError;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<RpcError> for ResearchError {
    fn from(err: RpcError) -> Self {
        Self(err)
    }
}

impl From<ResearchError> for RpcError {
    fn from(err: ResearchError) -> Self {
        err.0
    }
}

impl ResearchError {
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

    pub fn bad_request(msg: impl Into<String>, field: impl Into<String>) -> Self {
        Self(RpcError::plain("BadRequest", msg).with_field(field))
    }

    pub fn template_refused(msg: impl Into<String>) -> Self {
        Self(RpcError::plain("TemplateRefused", msg))
    }

    pub fn template_unverifiable(msg: impl Into<String>) -> Self {
        Self(RpcError::plain("TemplateUnverifiable", msg))
    }

    pub fn context_capacity_exceeded(msg: impl Into<String>) -> Self {
        Self(RpcError::plain("ContextCapacityExceeded", msg))
    }

    pub fn storage_error(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self(RpcError::storage_error(code, msg))
    }

    pub fn lifecycle_not_found(msg: impl Into<String>) -> Self {
        Self(RpcError::plain("LifecycleNotFound", msg))
    }

    pub fn lifecycle_conflict(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self(RpcError::plain("LifecycleConflict", msg).with_code(code))
    }

    pub fn record_contract_error(msg: impl Into<String>) -> Self {
        Self(RpcError::plain("ResearchRecordContractError", msg))
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        self.0.to_response_map()
    }

    pub fn to_json_string(&self) -> String {
        self.0.to_json_string()
    }
}

impl fmt::Display for ResearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for ResearchError {}
