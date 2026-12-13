//! Structured error types mapped across pure-Rust `rlib` and JSONL RPC boundaries.

use serde_json::{Map, Value};

#[derive(Debug, Clone, Default)]
pub struct BrowserErrorExtra {
    pub code: Option<String>,
    pub status: Option<i64>,
    pub retryable: Option<bool>,
    pub next_action: Option<String>,
    pub field: Option<String>,
    pub domain: Option<String>,
    pub client_id: Option<String>,
    pub profile: Option<String>,
    pub protocol_version: Option<i64>,
    pub missing: Option<Vec<String>>,
    pub details: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct BrowserError {
    pub error_type: String,
    pub message: String,
    pub extra: Option<Box<BrowserErrorExtra>>,
}

impl BrowserError {
    pub fn new(error_type: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error_type: error_type.into(),
            message: message.into(),
            extra: None,
        }
    }

    fn extra_mut(&mut self) -> &mut BrowserErrorExtra {
        self.extra
            .get_or_insert_with(|| Box::new(BrowserErrorExtra::default()))
    }

    pub fn value_error(message: impl Into<String>) -> Self {
        Self::new("ValueError", message)
    }

    pub fn runtime_error(message: impl Into<String>) -> Self {
        Self::new("RuntimeError", message)
    }

    pub fn bad_request(message: impl Into<String>, field: impl Into<String>) -> Self {
        let mut e = Self::new("BadRequest", message);
        let f = field.into();
        if !f.is_empty() {
            e.extra_mut().field = Some(f);
        }
        e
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
        let mut e = Self::new("BrowserUpgradeRequired", msg);
        let ex = e.extra_mut();
        ex.missing = Some(sorted);
        ex.client_id = Some(client_id.into());
        ex.protocol_version = Some(protocol_version);
        e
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
        let mut e = Self::new("BrowserWriteAuthorizationRequired", msg);
        let ex = e.extra_mut();
        ex.domain = Some(dom);
        ex.client_id = Some(client_id.into());
        ex.profile = Some(profile.into());
        e
    }

    pub fn file_transfer(code: impl Into<String>, message: impl Into<String>, status: i64) -> Self {
        let mut e = Self::new("BrowserFileTransferError", message);
        let ex = e.extra_mut();
        ex.code = Some(code.into());
        ex.status = Some(status);
        e
    }

    pub fn download_target(
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
        next_action: impl Into<String>,
    ) -> Self {
        let mut e = Self::new("BrowserDownloadTargetError", message);
        let ex = e.extra_mut();
        ex.code = Some(code.into());
        ex.retryable = Some(retryable);
        ex.next_action = Some(next_action.into());
        e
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
        let mut e = Self::new("AdapterExecutionError", message);
        let ex = e.extra_mut();
        ex.code = Some(code.into());
        ex.retryable = Some(retryable);
        ex.details = details;
        e
    }

    pub fn site_throttled(message: impl Into<String>) -> Self {
        Self::new("SiteReadThrottled", message)
    }

    pub fn command_error(message: impl Into<String>) -> Self {
        Self::new("BrowserCommandError", message)
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error_type".into(), Value::String(self.error_type.clone()));
        obj.insert("error".into(), Value::String(self.message.clone()));
        if let Some(ref ex) = self.extra {
            if let Some(ref c) = ex.code {
                obj.insert("code".into(), Value::String(c.clone()));
            }
            if let Some(s) = ex.status {
                obj.insert("status".into(), Value::Number(s.into()));
            }
            if let Some(r) = ex.retryable {
                obj.insert("retryable".into(), Value::Bool(r));
            }
            if let Some(ref na) = ex.next_action {
                obj.insert("next_action".into(), Value::String(na.clone()));
            }
            if let Some(ref f) = ex.field {
                obj.insert("field".into(), Value::String(f.clone()));
            }
            if let Some(ref d) = ex.domain {
                obj.insert("domain".into(), Value::String(d.clone()));
            }
            if let Some(ref cid) = ex.client_id {
                obj.insert("client_id".into(), Value::String(cid.clone()));
            }
            if let Some(ref p) = ex.profile {
                obj.insert("profile".into(), Value::String(p.clone()));
            }
            if let Some(pv) = ex.protocol_version {
                obj.insert("protocol_version".into(), Value::Number(pv.into()));
            }
            if let Some(ref m) = ex.missing {
                obj.insert(
                    "missing".into(),
                    Value::Array(m.iter().cloned().map(Value::String).collect()),
                );
            }
            if let Some(ref det) = ex.details {
                obj.insert("details".into(), det.clone());
            }
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| format!("{{\"ok\":false,\"error\":{:?}}}", self.message))
    }
}

impl std::fmt::Display for BrowserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.error_type, self.message)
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
        assert!(val.extra.is_none());
        assert_eq!(val.to_string(), "ValueError: bad input");

        let rt = BrowserError::runtime_error("missing lease");
        assert_eq!(rt.error_type, "RuntimeError");
        assert_eq!(rt.message, "missing lease");

        let bad_with_field = BrowserError::bad_request("invalid domain", "domain");
        assert_eq!(bad_with_field.error_type, "BadRequest");
        assert_eq!(
            bad_with_field.extra.as_ref().unwrap().field.as_deref(),
            Some("domain")
        );

        let bad_empty_field = BrowserError::bad_request("missing payload", "");
        assert_eq!(bad_empty_field.error_type, "BadRequest");
        assert!(bad_empty_field.extra.is_none());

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
