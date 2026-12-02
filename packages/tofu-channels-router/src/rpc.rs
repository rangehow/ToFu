//! JSON-lines RPC engine and structured error types for `tofu-channels-router`.

use serde_json::{json, Map, Value};

#[derive(Debug, Clone)]
pub struct RpcError {
    pub error_type: String,
    pub message: String,
    pub code: String,
    pub data: Option<Box<Value>>,
}

impl RpcError {
    pub fn value(message: impl Into<String>) -> Self {
        Self {
            error_type: "ValueError".into(),
            message: message.into(),
            code: String::new(),
            data: None,
        }
    }

    pub fn key(message: impl Into<String>) -> Self {
        Self {
            error_type: "KeyError".into(),
            message: message.into(),
            code: String::new(),
            data: None,
        }
    }

    pub fn permission(message: impl Into<String>) -> Self {
        Self {
            error_type: "PermissionError".into(),
            message: message.into(),
            code: String::new(),
            data: None,
        }
    }

    pub fn lookup(message: impl Into<String>) -> Self {
        Self {
            error_type: "LookupError".into(),
            message: message.into(),
            code: String::new(),
            data: None,
        }
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self {
            error_type: "RuntimeError".into(),
            message: message.into(),
            code: String::new(),
            data: None,
        }
    }

    pub fn channel(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error_type: "ChannelError".into(),
            message: message.into(),
            code: code.into(),
            data: None,
        }
    }

    pub fn protocol(code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            error_type: "ProtocolError".into(),
            message: message.into(),
            code: code.to_string(),
            data: data.map(Box::new),
        }
    }

    pub fn delegation_refused(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error_type: "DelegationRefused".into(),
            message: message.into(),
            code: code.into(),
            data: None,
        }
    }

    pub fn forward_refused(message: impl Into<String>) -> Self {
        Self {
            error_type: "ForwardRefused".into(),
            message: message.into(),
            code: "owner_message_required".into(),
            data: None,
        }
    }

    pub fn storage(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error_type: "StorageError".into(),
            message: message.into(),
            code: code.into(),
            data: None,
        }
    }

    pub fn unknown_op(op: impl Into<String>) -> Self {
        Self::value(format!("unknown operation: {}", op.into()))
    }

    pub fn to_response_json(&self, id: Option<&Value>) -> Value {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error".into(), Value::String(self.message.clone()));
        obj.insert("error_type".into(), Value::String(self.error_type.clone()));
        if !self.code.is_empty() {
            obj.insert("code".into(), Value::String(self.code.clone()));
        }
        if let Some(ref data) = self.data {
            obj.insert("data".into(), (**data).clone());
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
                "engine": "tofu-channels-router",
                "version": env!("CARGO_PKG_VERSION"),
                "pid": std::process::id(),
            }));
        }
        if op.starts_with("channels.") {
            return crate::channels::dispatch(op, payload);
        }
        if let Some(rest) = op.strip_prefix("router.") {
            return crate::router::dispatch(rest, payload);
        }
        Err(RpcError::unknown_op(op))
    }
}
