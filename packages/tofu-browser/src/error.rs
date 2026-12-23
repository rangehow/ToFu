//! Structured error types mapped across pure-Rust `rlib` and JSONL RPC boundaries.
//!
//! Consolidated onto [`tofu_contracts::rpc_error::RpcError`].

use serde_json::{Map, Value};
use std::fmt;
use std::ops::Deref;
pub use tofu_contracts::rpc_error::RpcError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserError(pub RpcError);

impl Deref for BrowserError {
    type Target = RpcError;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<RpcError> for BrowserError {
    fn from(err: RpcError) -> Self {
        Self(err)
    }
}

impl From<BrowserError> for RpcError {
    fn from(err: BrowserError) -> Self {
        err.0
    }
}

impl BrowserError {
    pub fn new(error_type: impl Into<String>, message: impl Into<String>) -> Self {
        Self(RpcError::plain(error_type, message))
    }

    pub fn value_error(message: impl Into<String>) -> Self {
        Self(RpcError::value_error(message))
    }

    pub fn runtime_error(message: impl Into<String>) -> Self {
        Self(RpcError::runtime_error(message))
    }

    pub fn bad_request(message: impl Into<String>, field: impl Into<String>) -> Self {
        let mut err = RpcError::plain("BadRequest", message);
        let f = field.into();
        if !f.is_empty() {
            err = err.with_field(f);
        }
        Self(err)
    }

    pub fn protocol_rejected(message: impl Into<String>) -> Self {
        Self::new("BrowserProtocolRejected", message)
    }

    pub fn upgrade_required(
        missing: Vec<String>,
        client_id: impl Into<String>,
        protocol_version: i64,
    ) -> Self {
        let mut sorted = missing;
        sorted.sort();
        sorted.dedup();
        let msg = format!(
            "Browser extension upgrade required; missing capabilities: {}",
            sorted.join(", ")
        );
        Self(
            RpcError::plain("BrowserUpgradeRequired", msg)
                .with_flat_field(
                    "missing",
                    Value::Array(sorted.into_iter().map(Value::String).collect()),
                )
                .with_flat_field("client_id", Value::String(client_id.into()))
                .with_flat_field("protocol_version", Value::Number(protocol_version.into())),
        )
    }

    pub fn access_denied(message: impl Into<String>) -> Self {
        Self::new("BrowserAccessDenied", message)
    }

    pub fn write_auth_required(
        domain: impl Into<String>,
        client_id: impl Into<String>,
        profile: impl Into<String>,
    ) -> Self {
        let dom = domain.into();
        let msg = format!("Long-term browser write authorization required for {dom}");
        Self(
            RpcError::plain("BrowserWriteAuthorizationRequired", msg)
                .with_flat_field("domain", Value::String(dom))
                .with_flat_field("client_id", Value::String(client_id.into()))
                .with_flat_field("profile", Value::String(profile.into())),
        )
    }

    pub fn file_transfer(code: impl Into<String>, message: impl Into<String>, status: i64) -> Self {
        Self(
            RpcError::plain("BrowserFileTransferError", message)
                .with_code(code)
                .with_flat_field("status", Value::Number(status.into())),
        )
    }

    pub fn download_target(
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
        next_action: impl Into<String>,
    ) -> Self {
        Self(
            RpcError::plain("BrowserDownloadTargetError", message)
                .with_code(code)
                .with_flat_field("retryable", Value::Bool(retryable))
                .with_flat_field("next_action", Value::String(next_action.into())),
        )
    }

    pub fn adapter_validation(message: impl Into<String>) -> Self {
        Self::new("AdapterValidationError", message)
    }

    pub fn adapter_execution(
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
        details: Option<Value>,
    ) -> Self {
        let mut err = RpcError::plain("AdapterExecutionError", message)
            .with_code(code)
            .with_flat_field("retryable", Value::Bool(retryable));
        if let Some(det) = details {
            err = err.with_data(det);
        }
        Self(err)
    }

    pub fn site_throttled(message: impl Into<String>) -> Self {
        Self::new("SiteReadThrottled", message)
    }

    pub fn command_error(message: impl Into<String>) -> Self {
        Self::new("BrowserCommandError", message)
    }

    pub fn retryable(&self) -> Option<bool> {
        self.0.flat_field("retryable").and_then(Value::as_bool)
    }

    pub fn domain(&self) -> Option<&str> {
        self.0.flat_field("domain").and_then(Value::as_str)
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        self.0.to_response_map()
    }

    pub fn to_json_string(&self) -> String {
        self.0.to_json_string()
    }
}

impl fmt::Display for BrowserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for BrowserError {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn constructors_populate_expected_types_messages_and_extras() {
        let val = BrowserError::value_error("bad input");
        assert_eq!(val.error_type, "ValueError");
        assert_eq!(val.message, "bad input");
        assert!(val.details.is_none());
        assert_eq!(val.to_string(), "ValueError: bad input");

        let rt = BrowserError::runtime_error("missing lease");
        assert_eq!(rt.error_type, "RuntimeError");
        assert_eq!(rt.message, "missing lease");

        let bad_with_field = BrowserError::bad_request("invalid domain", "domain");
        assert_eq!(bad_with_field.error_type, "BadRequest");
        assert_eq!(bad_with_field.field(), Some("domain"));

        let bad_empty_field = BrowserError::bad_request("missing payload", "");
        assert_eq!(bad_empty_field.error_type, "BadRequest");
        assert!(bad_empty_field.details.is_none());

        let proto = BrowserError::protocol_rejected("Browser protocol 2 is required");
        assert_eq!(proto.error_type, "BrowserProtocolRejected");
        assert_eq!(proto.message, "Browser protocol 2 is required");

        let denied = BrowserError::access_denied("forbidden");
        assert_eq!(denied.error_type, "BrowserAccessDenied");

        let throttled = BrowserError::site_throttled("slow down");
        assert_eq!(throttled.error_type, "SiteReadThrottled");

        let cmd = BrowserError::command_error("no active tab");
        assert_eq!(cmd.error_type, "BrowserCommandError");

        let adapter_val = BrowserError::adapter_validation("bad adapter");
        assert_eq!(adapter_val.error_type, "AdapterValidationError");
    }

    #[test]
    fn upgrade_required_deduplicates_and_sorts_missing_capabilities() {
        let err = BrowserError::upgrade_required(
            vec!["tabs".into(), "click".into(), "tabs".into(), "read".into()],
            "client-7",
            2,
        );
        assert_eq!(err.error_type, "BrowserUpgradeRequired");
        assert_eq!(
            err.message,
            "Browser extension upgrade required; missing capabilities: click, read, tabs"
        );
        let map = err.to_response_map();
        assert_eq!(map["ok"], json!(false));
        assert_eq!(map["error_type"], json!("BrowserUpgradeRequired"));
        assert_eq!(map["missing"], json!(["click", "read", "tabs"]));
        assert_eq!(map["client_id"], json!("client-7"));
        assert_eq!(map["protocol_version"], json!(2));
        assert!(!map.contains_key("code"));
        assert!(!map.contains_key("field"));
    }

    #[test]
    fn structured_errors_serialize_exact_response_maps_and_json() {
        let write_auth = BrowserError::write_auth_required("example.test", "dev-9", "Work");
        let wm = write_auth.to_response_map();
        assert_eq!(wm["ok"], json!(false));
        assert_eq!(wm["error_type"], json!("BrowserWriteAuthorizationRequired"));
        assert_eq!(wm["domain"], json!("example.test"));
        assert_eq!(wm["client_id"], json!("dev-9"));
        assert_eq!(wm["profile"], json!("Work"));
        assert!(wm["error"].as_str().unwrap().contains("example.test"));

        let ft = BrowserError::file_transfer("transfer_expired", "gone", 410);
        let ftm = ft.to_response_map();
        assert_eq!(ftm["error_type"], json!("BrowserFileTransferError"));
        assert_eq!(ftm["code"], json!("transfer_expired"));
        assert_eq!(ftm["status"], json!(410));

        let dl = BrowserError::download_target("disk_full", "no space", true, "free space");
        let dlm = dl.to_response_map();
        assert_eq!(dlm["error_type"], json!("BrowserDownloadTargetError"));
        assert_eq!(dlm["code"], json!("disk_full"));
        assert_eq!(dlm["retryable"], json!(true));
        assert_eq!(dlm["next_action"], json!("free space"));

        let exec = BrowserError::adapter_execution(
            "login_required",
            "sign in",
            true,
            Some(json!({"login_url": "https://a.test/login"})),
        );
        let parsed: Value = serde_json::from_str(&exec.to_json_string()).unwrap();
        assert_eq!(parsed["ok"], json!(false));
        assert_eq!(parsed["error_type"], json!("AdapterExecutionError"));
        assert_eq!(parsed["code"], json!("login_required"));
        assert_eq!(parsed["retryable"], json!(true));
        assert_eq!(
            parsed["details"]["login_url"],
            json!("https://a.test/login")
        );

        let err_ref: &dyn std::error::Error = &exec;
        assert_eq!(err_ref.to_string(), "AdapterExecutionError: sign in");
    }
}
