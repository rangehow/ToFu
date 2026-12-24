//! Structured domain error preserving `ModelRoutingError` fields.
//!
//! Serialization delegates to [`tofu_contracts::rpc_error::RpcError`] so wire
//! error envelopes remain unified across the workspace.

use serde_json::{Map, Value};
use std::fmt;
pub use tofu_contracts::rpc_error::RpcError;

#[derive(Clone, Debug, PartialEq)]
pub struct RoutingError {
    pub message: String,
    pub kind: String,
    pub field: String,
    pub candidates: Vec<Map<String, Value>>,
    pub error_type: &'static str,
}

impl RoutingError {
    pub fn routing(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: "model_routing_invalid".to_owned(),
            field: String::new(),
            candidates: Vec::new(),
            error_type: "ModelRoutingError",
        }
    }

    pub fn value_error(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: String::new(),
            field: String::new(),
            candidates: Vec::new(),
            error_type: "ValueError",
        }
    }

    pub fn native_route(kind: impl Into<String>) -> Self {
        Self {
            message: "Native routed execution refused".to_owned(),
            kind: kind.into(),
            field: String::new(),
            candidates: Vec::new(),
            error_type: "NativeRouteError",
        }
    }

    pub fn with_kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = kind.into();
        self
    }

    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = field.into();
        self
    }

    pub fn with_candidates(mut self, candidates: Vec<Map<String, Value>>) -> Self {
        self.candidates = candidates;
        self
    }

    pub fn to_rpc_error(&self) -> RpcError {
        let mut err = RpcError::plain(self.error_type, &self.message);
        if !self.kind.is_empty() {
            err = err.with_flat_field("kind", Value::String(self.kind.clone()));
        }
        if !self.field.is_empty() {
            err = err.with_field(&self.field);
        }
        if !self.candidates.is_empty() {
            err = err.with_flat_field(
                "candidates",
                Value::Array(self.candidates.iter().cloned().map(Value::Object).collect()),
            );
        }
        err
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        self.to_rpc_error().to_response_map()
    }

    pub fn to_json_string(&self) -> String {
        self.to_rpc_error().to_json_string()
    }
}

impl From<RoutingError> for RpcError {
    fn from(err: RoutingError) -> Self {
        err.to_rpc_error()
    }
}

impl fmt::Display for RoutingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.kind.is_empty() {
            write!(f, "{}: {}", self.error_type, self.message)
        } else {
            write!(f, "{}[{}]: {}", self.error_type, self.kind, self.message)
        }
    }
}

impl std::error::Error for RoutingError {}
