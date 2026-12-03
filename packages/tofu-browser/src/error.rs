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
