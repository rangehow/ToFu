//! JSON-RPC dispatch and structured error envelope for `tofu-storage-ops-cli`.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::migration::transcript::{TranscriptPager, TranscriptStream};

#[derive(Debug, Clone)]
pub struct RpcError {
    pub error_type: String,
    pub message: String,
    pub code: Option<String>,
    pub details: Option<Box<Value>>,
}

impl RpcError {
    pub fn new(error_type: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error_type: error_type.into(),
            message: message.into(),
            code: None,
            details: None,
        }
    }

    pub fn value(message: impl Into<String>) -> Self {
        Self::new("ValueError", message)
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self::new("RuntimeError", message)
    }

    pub fn storage(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error_type: "StorageError".into(),
            message: message.into(),
            code: Some(code.into()),
            details: None,
        }
    }

    pub fn storage_with_retry(
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
        retry_after_ms: Option<i64>,
    ) -> Self {
        Self {
            error_type: "StorageError".into(),
            message: message.into(),
            code: Some(code.into()),
            details: Some(Box::new(json!({
                "retryable": retryable,
                "retry_after_ms": retry_after_ms,
            }))),
        }
    }

    pub fn with_code(
        error_type: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            error_type: error_type.into(),
            message: message.into(),
            code: Some(code.into()),
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(Box::new(details));
        self
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error_type".into(), Value::String(self.error_type.clone()));
        obj.insert("error".into(), Value::String(self.message.clone()));
        if let Some(code) = &self.code {
            obj.insert("code".into(), Value::String(code.clone()));
        }
        if let Some(details) = &self.details {
            obj.insert("details".into(), (**details).clone());
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| format!("{{\"ok\":false,\"error\":{:?}}}", self.message))
    }
}

pub type RpcResult<T = Value> = Result<T, RpcError>;

#[derive(Default)]
pub struct RpcState {
    pub next_handle: u64,
    pub transcript_streams: HashMap<u64, TranscriptStream>,
    pub transcript_pagers: HashMap<u64, TranscriptPager>,
}

impl RpcState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn alloc_handle(&mut self) -> u64 {
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        self.next_handle
    }
}

pub fn dispatch_op(state: &mut RpcState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "ping" => Ok(json!({
            "pong": true,
            "pid": std::process::id(),
            "crate": "tofu-storage-ops",
            "version": env!("CARGO_PKG_VERSION"),
        })),
        "version" => Ok(json!({
            "crate": "tofu-storage-ops",
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "unsafe_code": "forbid",
            "libpython": false,
        })),
        _ if op.starts_with("codecs.") => crate::codecs::dispatch(op, payload),
        _ if op.starts_with("migration.") => crate::migration::dispatch(state, op, payload),
        _ if op.starts_with("storage.") => crate::storage::dispatch(state, op, payload),
        _ => Err(RpcError::value(format!(
            "unknown storage-ops operation: {op}"
        ))),
    }
}
