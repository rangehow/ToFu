//! Structured error vocabulary for `tofu-oauth` library and JSONL RPC responses.
//!
//! Consolidated onto [`tofu_contracts::rpc_error::RpcError`] while preserving
//! `OAuthError`'s message-only `Display` formatting.

use serde_json::{Map, Value};
use std::fmt;
use std::ops::Deref;
pub use tofu_contracts::rpc_error::RpcError;

/// Compact OAuth error backed by [`RpcError`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthError(pub RpcError);

impl Deref for OAuthError {
    type Target = RpcError;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<RpcError> for OAuthError {
    fn from(err: RpcError) -> Self {
        Self(err)
    }
}

impl From<OAuthError> for RpcError {
    fn from(err: OAuthError) -> Self {
        err.0
    }
}

impl OAuthError {
    fn new(error_type: &str, message: impl Into<String>) -> Self {
        Self(RpcError::plain(error_type, message))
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
        Self(
            RpcError::plain("OAuthExchangeError", message)
                .with_flat_field("status_code", Value::from(status_code)),
        )
    }

    pub fn credential_unavailable(
        reason: impl Into<String>,
        credential_source: impl Into<String>,
        transient: bool,
    ) -> Self {
        let reason_str = reason.into();
        Self(
            RpcError::plain("SubscriptionCredentialUnavailableError", reason_str.clone())
                .with_flat_field("reason", Value::String(reason_str))
                .with_flat_field("credential_source", Value::String(credential_source.into()))
                .with_flat_field("transient", Value::Bool(transient)),
        )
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

    pub fn with_kind(self, kind: impl Into<String>) -> Self {
        Self(self.0.with_flat_field("kind", Value::String(kind.into())))
    }

    pub fn with_field(self, field: impl Into<String>) -> Self {
        Self(self.0.with_field(field))
    }

    pub fn with_detail(self, detail: impl Into<String>) -> Self {
        Self(
            self.0
                .with_flat_field("detail", Value::String(detail.into())),
        )
    }

    pub fn with_reason(self, reason: impl Into<String>) -> Self {
        Self(
            self.0
                .with_flat_field("reason", Value::String(reason.into())),
        )
    }

    pub fn error_type(&self) -> &str {
        &self.0.error_type
    }

    pub fn message(&self) -> &str {
        &self.0.message
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        self.0.to_response_map()
    }

    pub fn to_json_string(&self) -> String {
        self.0.to_json_string()
    }
}

impl fmt::Display for OAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.message)
    }
}

impl std::error::Error for OAuthError {}
