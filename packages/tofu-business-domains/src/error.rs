//! Typed RPC error envelope shared across all 7 business domains.

use serde_json::{Map, Value};

#[derive(Debug, Clone, Default)]
struct RpcErrorDetails {
    code: Option<String>,
    field: Option<String>,
    path: Option<String>,
    extra: Option<Map<String, Value>>,
}

#[derive(Debug, Clone)]
pub struct RpcError {
    pub error_type: String,
    pub message: String,
    details: Option<Box<RpcErrorDetails>>,
}

impl RpcError {
    fn plain(error_type: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            error_type: error_type.into(),
            message: msg.into(),
            details: None,
        }
    }

    pub fn value_error(msg: impl Into<String>) -> Self {
        Self::plain("ValueError", msg)
    }

    pub fn type_error(msg: impl Into<String>) -> Self {
        Self::plain("TypeError", msg)
    }

    pub fn key_error(msg: impl Into<String>) -> Self {
        Self::plain("KeyError", msg)
    }

    pub fn runtime_error(msg: impl Into<String>) -> Self {
        Self::plain("RuntimeError", msg)
    }

    pub fn permission_error(msg: impl Into<String>) -> Self {
        Self::plain("PermissionError", msg)
    }

    pub fn lookup_error(msg: impl Into<String>) -> Self {
        Self::plain("LookupError", msg)
    }

    pub fn storage_error(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            error_type: "StorageError".to_owned(),
            message: msg.into(),
            details: Some(Box::new(RpcErrorDetails {
                code: Some(code.into()),
                ..Default::default()
            })),
        }
    }

    pub fn bad_request(msg: impl Into<String>, field: Option<String>) -> Self {
        Self {
            error_type: "BadRequest".to_owned(),
            message: msg.into(),
            details: field.map(|f| {
                Box::new(RpcErrorDetails {
                    field: Some(f),
                    ..Default::default()
                })
            }),
        }
    }

    pub fn automation_error(
        code: impl Into<String>,
        msg: impl Into<String>,
        path: Option<String>,
    ) -> Self {
        Self {
            error_type: "AutomationError".to_owned(),
            message: msg.into(),
            details: Some(Box::new(RpcErrorDetails {
                code: Some(code.into()),
                path,
                ..Default::default()
            })),
        }
    }

    pub fn automation_conflict(msg: impl Into<String>, path: Option<String>) -> Self {
        Self {
            error_type: "AutomationConflict".to_owned(),
            message: msg.into(),
            details: Some(Box::new(RpcErrorDetails {
                code: Some("automation_conflict".to_owned()),
                path,
                ..Default::default()
            })),
        }
    }

    pub fn custom(error_type: impl Into<String>, msg: impl Into<String>) -> Self {
        Self::plain(error_type, msg)
    }

    pub fn with_extra(mut self, extra: Map<String, Value>) -> Self {
        self.details
            .get_or_insert_with(|| Box::new(RpcErrorDetails::default()))
            .extra = Some(extra);
        self
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("ok".to_owned(), Value::Bool(false));
        map.insert("error".to_owned(), Value::String(self.message.clone()));
        map.insert(
            "error_type".to_owned(),
            Value::String(self.error_type.clone()),
        );
        if let Some(d) = &self.details {
            if let Some(code) = &d.code {
                map.insert("code".to_owned(), Value::String(code.clone()));
            }
            if let Some(field) = &d.field {
                map.insert("field".to_owned(), Value::String(field.clone()));
            }
            if let Some(path) = &d.path {
                map.insert("path".to_owned(), Value::String(path.clone()));
            }
            if let Some(extra) = &d.extra {
                map.insert("extra".to_owned(), Value::Object(extra.clone()));
            }
        }
        map
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| self.message.clone())
    }
}

pub type RpcResult<T> = Result<T, RpcError>;
