//! Structured error vocabulary for `tofu-oauth` library and JSONL RPC responses.

use std::fmt;

use serde_json::{Map, Value};

#[derive(Clone, Debug, PartialEq, Eq)]
struct OAuthErrorInner {
    error_type: String,
    message: String,
    kind: Option<String>,
    field: Option<String>,
    status_code: Option<i64>,
    detail: Option<String>,
    reason: Option<String>,
    credential_source: Option<String>,
    transient: Option<bool>,
}

/// Compact boxed OAuth error (8 bytes on the stack, zero clippy `result_large_err` bloat).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthError(Box<OAuthErrorInner>);

impl OAuthError {
    fn new(error_type: &str, message: impl Into<String>) -> Self {
        Self(Box::new(OAuthErrorInner {
            error_type: error_type.to_owned(),
            message: message.into(),
            kind: None,
            field: None,
            status_code: None,
            detail: None,
            reason: None,
            credential_source: None,
            transient: None,
        }))
    }

    pub fn value_error(message: impl Into<String>) -> Self {
        Self::new("ValueError", message)
    }

    pub fn type_error(message: impl Into<String>) -> Self {
        Self::new("TypeError", message)
    }

    pub fn runtime_error(message: impl Into<String>) -> Self {
        Self::new("RuntimeError", message)
    }

    pub fn model_routing(message: impl Into<String>) -> Self {
        Self::new("ModelRoutingError", message)
    }

    pub fn exchange(message: impl Into<String>, status_code: i64) -> Self {
        let mut err = Self::new("OAuthExchangeError", message);
        err.0.status_code = Some(status_code);
        err
    }

    pub fn credential_unavailable(
        reason: impl Into<String>,
        credential_source: impl Into<String>,
        transient: bool,
    ) -> Self {
        let reason_str = reason.into();
        let mut err = Self::new("SubscriptionCredentialUnavailableError", reason_str.clone());
        err.0.reason = Some(reason_str);
        err.0.credential_source = Some(credential_source.into());
        err.0.transient = Some(transient);
        err
    }

    pub fn install_failure(reason: impl Into<String>) -> Self {
        Self::new("InstallFailure", reason)
    }

    pub fn json_store_read(message: impl Into<String>) -> Self {
        Self::new("JsonStoreReadError", message)
    }

    pub fn antigravity_error(message: impl Into<String>) -> Self {
        Self::new("AntigravityError", message)
    }

    pub fn native_route_error(message: impl Into<String>) -> Self {
        Self::new("NativeRouteError", message)
    }

    pub fn with_kind(mut self, kind: impl Into<String>) -> Self {
        self.0.kind = Some(kind.into());
        self
    }

    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.0.field = Some(field.into());
        self
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.0.detail = Some(detail.into());
        self
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.0.reason = Some(reason.into());
        self
    }

    pub fn error_type(&self) -> &str {
        &self.0.error_type
    }

    pub fn message(&self) -> &str {
        &self.0.message
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".to_owned(), Value::Bool(false));
        obj.insert(
            "error_type".to_owned(),
            Value::String(self.0.error_type.clone()),
        );
        obj.insert("error".to_owned(), Value::String(self.0.message.clone()));
        if let Some(ref kind) = self.0.kind {
            obj.insert("kind".to_owned(), Value::String(kind.clone()));
        }
        if let Some(ref field) = self.0.field {
            obj.insert("field".to_owned(), Value::String(field.clone()));
        }
        if let Some(status_code) = self.0.status_code {
            obj.insert("status_code".to_owned(), Value::from(status_code));
        }
        if let Some(ref detail) = self.0.detail {
            obj.insert("detail".to_owned(), Value::String(detail.clone()));
        }
        if let Some(ref reason) = self.0.reason {
            obj.insert("reason".to_owned(), Value::String(reason.clone()));
        }
        if let Some(ref source) = self.0.credential_source {
            obj.insert(
                "credential_source".to_owned(),
                Value::String(source.clone()),
            );
        }
        if let Some(transient) = self.0.transient {
            obj.insert("transient".to_owned(), Value::Bool(transient));
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| self.0.message.clone())
    }
}

impl fmt::Display for OAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.message)
    }
}

impl std::error::Error for OAuthError {}
