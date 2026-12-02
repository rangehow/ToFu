//! Typed RPC error envelope shared across all 6 domains.

use serde_json::{Map, Value};

#[derive(Debug, Clone)]
pub struct RpcError {
    pub error_type: String,
    pub message: String,
    pub code: Option<String>,
    pub field: Option<String>,
}

impl RpcError {
    pub fn value_error(msg: impl Into<String>) -> Self {
        Self {
            error_type: "ValueError".to_owned(),
            message: msg.into(),
            code: None,
            field: None,
        }
    }

    pub fn type_error(msg: impl Into<String>) -> Self {
        Self {
            error_type: "TypeError".to_owned(),
            message: msg.into(),
            code: None,
            field: None,
        }
    }

    pub fn key_error(msg: impl Into<String>) -> Self {
        Self {
            error_type: "KeyError".to_owned(),
            message: msg.into(),
            code: None,
            field: None,
        }
    }

    pub fn runtime_error(msg: impl Into<String>) -> Self {
        Self {
            error_type: "RuntimeError".to_owned(),
            message: msg.into(),
            code: None,
            field: None,
        }
    }

    pub fn storage_error(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            error_type: "StorageError".to_owned(),
            message: msg.into(),
            code: Some(code.into()),
            field: None,
        }
    }

    pub fn custom(error_type: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            error_type: error_type.into(),
            message: msg.into(),
            code: None,
            field: None,
        }
    }

    pub fn field_error(
        error_type: impl Into<String>,
        msg: impl Into<String>,
        field: impl Into<String>,
    ) -> Self {
        Self {
            error_type: error_type.into(),
            message: msg.into(),
            code: None,
            field: Some(field.into()),
        }
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("ok".to_owned(), Value::Bool(false));
        map.insert("error".to_owned(), Value::String(self.message.clone()));
        map.insert(
            "error_type".to_owned(),
            Value::String(self.error_type.clone()),
        );
        if let Some(code) = &self.code {
            map.insert("code".to_owned(), Value::String(code.clone()));
        }
        if let Some(field) = &self.field {
            map.insert("field".to_owned(), Value::String(field.clone()));
        }
        map
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| self.message.clone())
    }
}

pub type RpcResult<T> = Result<T, RpcError>;
