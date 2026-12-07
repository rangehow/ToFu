//! Structured domain error preserving `ModelRoutingError` fields.

use serde_json::{Map, Value};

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

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error".into(), Value::String(self.message.clone()));
        obj.insert(
            "error_type".into(),
            Value::String(self.error_type.to_owned()),
        );
        if !self.kind.is_empty() {
            obj.insert("kind".into(), Value::String(self.kind.clone()));
        }
        if !self.field.is_empty() {
            obj.insert("field".into(), Value::String(self.field.clone()));
        }
        if !self.candidates.is_empty() {
            obj.insert(
                "candidates".into(),
                Value::Array(self.candidates.iter().cloned().map(Value::Object).collect()),
            );
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| format!("{{\"ok\":false,\"error\":{:?}}}", self.message))
    }
}
