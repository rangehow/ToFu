//! Structured error types mapped across the JSONL RPC boundary to Python exceptions.

use serde_json::{Map, Value};
use std::fmt;

#[derive(Debug, Clone)]
pub struct ResearchError {
    pub error_type: &'static str,
    pub message: String,
    pub field: Option<String>,
    pub code: Option<String>,
    pub extra: Option<Box<Map<String, Value>>>,
}

pub type ResearchResult<T> = Result<T, ResearchError>;

impl ResearchError {
    pub fn value_error(msg: impl Into<String>) -> Self {
        Self {
            error_type: "ValueError",
            message: msg.into(),
            field: None,
            code: None,
            extra: None,
        }
    }

    pub fn type_error(msg: impl Into<String>) -> Self {
        Self {
            error_type: "TypeError",
            message: msg.into(),
            field: None,
            code: None,
            extra: None,
        }
    }

    pub fn key_error(msg: impl Into<String>) -> Self {
        Self {
            error_type: "KeyError",
            message: msg.into(),
            field: None,
            code: None,
            extra: None,
        }
    }

    pub fn runtime_error(msg: impl Into<String>) -> Self {
        Self {
            error_type: "RuntimeError",
            message: msg.into(),
            field: None,
            code: None,
            extra: None,
        }
    }

    pub fn bad_request(msg: impl Into<String>, field: impl Into<String>) -> Self {
        Self {
            error_type: "BadRequest",
            message: msg.into(),
            field: Some(field.into()),
            code: None,
            extra: None,
        }
    }

    pub fn template_refused(msg: impl Into<String>) -> Self {
        Self {
            error_type: "TemplateRefused",
            message: msg.into(),
            field: None,
            code: None,
            extra: None,
        }
    }

    pub fn template_unverifiable(msg: impl Into<String>) -> Self {
        Self {
            error_type: "TemplateUnverifiable",
            message: msg.into(),
            field: None,
            code: None,
            extra: None,
        }
    }

    pub fn context_capacity_exceeded(msg: impl Into<String>) -> Self {
        Self {
            error_type: "ContextCapacityExceeded",
            message: msg.into(),
            field: None,
            code: None,
            extra: None,
        }
    }

    pub fn storage_error(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            error_type: "StorageError",
            message: msg.into(),
            field: None,
            code: Some(code.into()),
            extra: None,
        }
    }

    pub fn lifecycle_not_found(msg: impl Into<String>) -> Self {
        Self {
            error_type: "LifecycleNotFound",
            message: msg.into(),
            field: None,
            code: None,
            extra: None,
        }
    }

    pub fn lifecycle_conflict(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            error_type: "LifecycleConflict",
            message: msg.into(),
            field: None,
            code: Some(code.into()),
            extra: None,
        }
    }

    pub fn record_contract_error(msg: impl Into<String>) -> Self {
        Self {
            error_type: "ResearchRecordContractError",
            message: msg.into(),
            field: None,
            code: None,
            extra: None,
        }
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error_type".into(), Value::String(self.error_type.into()));
        obj.insert("error".into(), Value::String(self.message.clone()));
        if let Some(ref f) = self.field {
            obj.insert("field".into(), Value::String(f.clone()));
        }
        if let Some(ref c) = self.code {
            obj.insert("code".into(), Value::String(c.clone()));
        }
        if let Some(ref extra) = self.extra {
            for (k, v) in extra.iter() {
                obj.insert(k.clone(), v.clone());
            }
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| format!("{{\"ok\":false,\"error\":{:?}}}", self.message))
    }
}

impl fmt::Display for ResearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error_type, self.message)
    }
}

impl std::error::Error for ResearchError {}
