//! Structured RPC error types for `tofu-turn-lifecycle`.

use serde_json::{json, Map, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    pub kind: String,
    pub message: String,
    pub field: Option<String>,
}

impl RpcError {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            field: None,
        }
    }

    pub fn bad_request(message: impl Into<String>, field: Option<String>) -> Self {
        Self {
            kind: "bad_request".to_owned(),
            message: message.into(),
            field,
        }
    }

    pub fn value(message: impl Into<String>) -> Self {
        Self::new("value_error", message)
    }

    pub fn type_err(message: impl Into<String>) -> Self {
        Self::new("type_error", message)
    }

    pub fn permission(message: impl Into<String>) -> Self {
        Self::new("permission_error", message)
    }

    pub fn task_board_changed(message: impl Into<String>) -> Self {
        Self::new("task_board_changed", message)
    }

    pub fn attachment_secret(message: impl Into<String>) -> Self {
        Self::new("attachment_secret", message)
    }

    pub fn attachment_refused(message: impl Into<String>) -> Self {
        Self::new("attachment_refused", message)
    }

    pub fn project_message(message: impl Into<String>) -> Self {
        Self::new("project_message_error", message)
    }

    pub fn folder_conflict(message: impl Into<String>) -> Self {
        Self::new("folder_conflict", message)
    }

    pub fn storage_integrity(message: impl Into<String>) -> Self {
        Self::new("storage_integrity", message)
    }

    pub fn storage_protocol(message: impl Into<String>) -> Self {
        Self::new("storage_protocol", message)
    }

    pub fn storage_conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: "storage_conflict".to_owned(),
            message: message.into(),
            field: Some(code.into()),
        }
    }

    pub fn lifecycle_conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: "lifecycle_conflict".to_owned(),
            message: message.into(),
            field: Some(code.into()),
        }
    }

    pub fn lifecycle_not_found(message: impl Into<String>) -> Self {
        Self::new("lifecycle_not_found", message)
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self::new("runtime_error", message)
    }

    pub fn to_response_json(&self, id: Option<&Value>) -> Value {
        let mut obj = Map::new();
        obj.insert("ok".to_owned(), Value::Bool(false));
        obj.insert("error_kind".to_owned(), Value::String(self.kind.clone()));
        obj.insert("error".to_owned(), Value::String(self.message.clone()));
        if let Some(field) = &self.field {
            obj.insert("field".to_owned(), Value::String(field.clone()));
        }
        if let Some(id_val) = id {
            obj.insert("id".to_owned(), id_val.clone());
        }
        Value::Object(obj)
    }

    pub fn to_cli_json(&self) -> Value {
        json!({
            "ok": false,
            "error_kind": self.kind,
            "error": self.message,
            "field": self.field,
        })
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl std::error::Error for RpcError {}
