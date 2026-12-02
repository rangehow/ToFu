//! JSON-lines RPC engine and structured error types for `tofu-tasks-runtime`.

use serde_json::{json, Map, Value};

#[derive(Debug, Clone)]
pub struct RpcError {
    pub error_type: String,
    pub message: String,
    pub code: String,
}

impl RpcError {
    pub fn value(message: impl Into<String>) -> Self {
        Self {
            error_type: "ValueError".into(),
            message: message.into(),
            code: String::new(),
        }
    }

    pub fn key(message: impl Into<String>) -> Self {
        Self {
            error_type: "KeyError".into(),
            message: message.into(),
            code: String::new(),
        }
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self {
            error_type: "RuntimeError".into(),
            message: message.into(),
            code: String::new(),
        }
    }

    pub fn unknown_op(op: &str) -> Self {
        Self::value(format!("unknown operation: {op}"))
    }

    pub fn protocol(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error_type: "ProtocolError".into(),
            message: message.into(),
            code: code.into(),
        }
    }

    pub fn to_response_json(&self, id: Option<&Value>) -> Value {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error".into(), Value::String(self.message.clone()));
        obj.insert("error_type".into(), Value::String(self.error_type.clone()));
        if !self.code.is_empty() {
            obj.insert("code".into(), Value::String(self.code.clone()));
        }
        if let Some(id_val) = id {
            obj.insert("id".into(), id_val.clone());
        }
        Value::Object(obj)
    }
}

pub struct RpcEngine;

impl Default for RpcEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl RpcEngine {
    pub fn new() -> Self {
        Self
    }

    pub fn dispatch(&mut self, op: &str, payload: &Value) -> Result<Value, RpcError> {
        if op == "ping" {
            return Ok(json!({
                "ok": true,
                "engine": "tofu-tasks-runtime",
                "version": env!("CARGO_PKG_VERSION"),
            }));
        }
        if op.starts_with("cache.") {
            return crate::cache_tracking::dispatch(op, payload);
        }
        if op.starts_with("context.") {
            return crate::context_composer::dispatch(op, payload);
        }
        if op.starts_with("dispatch.") {
            return crate::tool_dispatch::dispatch(op, payload);
        }
        if op.starts_with("orchestrator.") {
            return crate::orchestrator::dispatch(op, payload);
        }
        Err(RpcError::unknown_op(op))
    }
}
