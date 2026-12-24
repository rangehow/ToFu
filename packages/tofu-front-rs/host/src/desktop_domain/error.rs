//! Structured errors crossing the JSON-lines RPC boundary.

use serde_json::{Map, Value};

use tofu_runtime_ops::error::OpsError;

#[derive(Debug, Clone)]
pub struct DesktopError {
    pub error_type: String,
    pub message: String,
    pub code: Option<String>,
}

impl DesktopError {
    pub fn value(message: impl Into<String>) -> Self {
        Self {
            error_type: "ValueError".into(),
            message: message.into(),
            code: None,
        }
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self {
            error_type: "RuntimeError".into(),
            message: message.into(),
            code: None,
        }
    }

    pub fn key(message: impl Into<String>) -> Self {
        Self {
            error_type: "KeyError".into(),
            message: message.into(),
            code: None,
        }
    }

    pub fn unknown_op(op: &str) -> Self {
        Self::value(format!("unknown operation: {op}"))
    }

    pub fn to_response_json(&self, id: Option<&Value>) -> Value {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error".into(), Value::String(self.message.clone()));
        obj.insert("error_type".into(), Value::String(self.error_type.clone()));
        if let Some(code) = &self.code {
            obj.insert("code".into(), Value::String(code.clone()));
        }
        if let Some(id_val) = id {
            obj.insert("id".into(), id_val.clone());
        }
        Value::Object(obj)
    }
}

impl From<OpsError> for DesktopError {
    fn from(error: OpsError) -> Self {
        let code = error.code().map(str::to_owned);
        Self {
            error_type: error.0.error_type,
            message: error.0.message,
            code,
        }
    }
}

pub type DesktopResult<T> = Result<T, DesktopError>;
