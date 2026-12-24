//! Canonical structured RPC error envelope shared across first-party domain crates.
//!
//! Replaces per-crate duplicate `RpcError` structs with one compact boxed-detail
//! type that preserves each crate's JSON response serialization and error typing.

use serde_json::{json, Map, Value};
use std::fmt;

/// Optional structured metadata attached to an [`RpcError`], boxed so
/// `Result<T, RpcError>` stays compact on the stack.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RpcErrorDetails {
    pub code: Option<String>,
    pub field: Option<String>,
    pub path: Option<String>,
    pub data: Option<Value>,
    pub extra: Option<Map<String, Value>>,
    /// Additional top-level fields merged into the JSON response map before
    /// the canonical `ok`, `error`, and `error_type` keys (so flat fields can
    /// never overwrite canonical envelope fields).
    pub flat_fields: Option<Map<String, Value>>,
}

/// Structured domain/RPC error shared across domain library crates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    pub error_type: String,
    pub message: String,
    pub details: Option<Box<RpcErrorDetails>>,
}

pub type RpcResult<T> = Result<T, RpcError>;

impl RpcError {
    pub fn plain(error_type: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error_type: error_type.into(),
            message: message.into(),
            details: None,
        }
    }

    pub fn new(error_type: impl Into<String>, message: impl Into<String>) -> Self {
        Self::plain(error_type, message)
    }

    pub fn custom(error_type: impl Into<String>, message: impl Into<String>) -> Self {
        Self::plain(error_type, message)
    }

    pub fn value_error(message: impl Into<String>) -> Self {
        Self::plain("ValueError", message)
    }

    pub fn value(message: impl Into<String>) -> Self {
        Self::value_error(message)
    }

    pub fn type_error(message: impl Into<String>) -> Self {
        Self::plain("TypeError", message)
    }

    pub fn key_error(message: impl Into<String>) -> Self {
        Self::plain("KeyError", message)
    }

    pub fn key(message: impl Into<String>) -> Self {
        Self::key_error(message)
    }

    pub fn runtime_error(message: impl Into<String>) -> Self {
        Self::plain("RuntimeError", message)
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self::runtime_error(message)
    }

    pub fn permission_error(message: impl Into<String>) -> Self {
        Self::plain("PermissionError", message)
    }

    pub fn permission(message: impl Into<String>) -> Self {
        Self::permission_error(message)
    }

    pub fn lookup_error(message: impl Into<String>) -> Self {
        Self::plain("LookupError", message)
    }

    pub fn lookup(message: impl Into<String>) -> Self {
        Self::lookup_error(message)
    }

    pub fn os_error(message: impl Into<String>) -> Self {
        Self::plain("OSError", message)
    }

    pub fn file_not_found(message: impl Into<String>) -> Self {
        Self::plain("FileNotFoundError", message)
    }

    pub fn file_exists(message: impl Into<String>) -> Self {
        Self::plain("FileExistsError", message)
    }

    pub fn is_a_directory(message: impl Into<String>) -> Self {
        Self::plain("IsADirectoryError", message)
    }

    pub fn not_a_directory(message: impl Into<String>) -> Self {
        Self::plain("NotADirectoryError", message)
    }

    pub fn overflow_error(message: impl Into<String>) -> Self {
        Self::plain("OverflowError", message)
    }

    pub fn attribute_error(message: impl Into<String>) -> Self {
        Self::plain("AttributeError", message)
    }

    pub fn attribute(message: impl Into<String>) -> Self {
        Self::attribute_error(message)
    }

    pub fn json_decode_error(message: impl Into<String>) -> Self {
        Self::plain("JSONDecodeError", message)
    }

    pub fn json_decode(message: impl Into<String>) -> Self {
        Self::json_decode_error(message)
    }

    pub fn storage_error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::plain("StorageError", message).with_code(code)
    }

    pub fn storage(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::storage_error(code, message)
    }

    pub fn bad_request(message: impl Into<String>, field: Option<String>) -> Self {
        let mut err = Self::plain("BadRequest", message);
        if let Some(f) = field {
            err = err.with_field(f);
        }
        err
    }

    pub fn bad_request_field(message: impl Into<String>, field: impl Into<String>) -> Self {
        Self::plain("BadRequest", message)
            .with_code("bad_request")
            .with_field(field)
    }

    pub fn automation_error(
        code: impl Into<String>,
        message: impl Into<String>,
        path: Option<String>,
    ) -> Self {
        let mut err = Self::plain("AutomationError", message).with_code(code);
        if let Some(p) = path {
            err = err.with_path(p);
        }
        err
    }

    pub fn automation_conflict(message: impl Into<String>, path: Option<String>) -> Self {
        let mut err = Self::plain("AutomationConflict", message).with_code("automation_conflict");
        if let Some(p) = path {
            err = err.with_path(p);
        }
        err
    }

    pub fn channel(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::plain("ChannelError", message).with_code(code)
    }

    pub fn protocol(code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        let mut err = Self::plain("ProtocolError", message).with_code(code.to_string());
        if let Some(d) = data {
            err = err.with_data(d);
        }
        err
    }

    pub fn delegation_refused(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::plain("DelegationRefused", message).with_code(code)
    }

    pub fn forward_refused(message: impl Into<String>) -> Self {
        Self::plain("ForwardRefused", message).with_code("owner_message_required")
    }

    pub fn unknown_op(op: impl Into<String>) -> Self {
        Self::value_error(format!("unknown operation: {}", op.into()))
    }

    pub fn pptd_error(message: impl Into<String>) -> Self {
        Self::plain("PPTDError", message).with_code("pptd_error")
    }

    pub fn asset_error(message: impl Into<String>) -> Self {
        Self::plain("AssetError", message).with_code("asset_error")
    }

    pub fn refused(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::plain("SchedulerRefused", message).with_code(code)
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        let code = code.into();
        if !code.is_empty() {
            self.details
                .get_or_insert_with(|| Box::new(RpcErrorDetails::default()))
                .code = Some(code);
        }
        self
    }

    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.details
            .get_or_insert_with(|| Box::new(RpcErrorDetails::default()))
            .field = Some(field.into());
        self
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.details
            .get_or_insert_with(|| Box::new(RpcErrorDetails::default()))
            .path = Some(path.into());
        self
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.details
            .get_or_insert_with(|| Box::new(RpcErrorDetails::default()))
            .data = Some(data);
        self
    }

    pub fn with_details(self, details: Value) -> Self {
        self.with_data(details)
    }

    pub fn with_extra(mut self, extra: Map<String, Value>) -> Self {
        self.details
            .get_or_insert_with(|| Box::new(RpcErrorDetails::default()))
            .extra = Some(extra);
        self
    }

    /// Attach a top-level field to the serialized JSON error response map.
    /// Canonical keys (`ok`, `error`, `error_type`) always take precedence.
    pub fn with_flat_field(mut self, key: impl Into<String>, value: Value) -> Self {
        self.details
            .get_or_insert_with(|| Box::new(RpcErrorDetails::default()))
            .flat_fields
            .get_or_insert_with(Map::new)
            .insert(key.into(), value);
        self
    }

    pub fn flat_field(&self, key: &str) -> Option<&Value> {
        self.details
            .as_deref()
            .and_then(|d| d.flat_fields.as_ref())
            .and_then(|m| m.get(key))
    }

    pub fn code(&self) -> Option<&str> {
        self.details.as_deref().and_then(|d| d.code.as_deref())
    }

    pub fn field(&self) -> Option<&str> {
        self.details.as_deref().and_then(|d| d.field.as_deref())
    }

    pub fn path(&self) -> Option<&str> {
        self.details.as_deref().and_then(|d| d.path.as_deref())
    }

    pub fn data(&self) -> Option<&Value> {
        self.details.as_deref().and_then(|d| d.data.as_ref())
    }

    pub fn extra(&self) -> Option<&Map<String, Value>> {
        self.details.as_deref().and_then(|d| d.extra.as_ref())
    }

    /// Standard JSON-lines RPC error response map (`ok`, `error`, `error_type`,
    /// and any populated `code`, `field`, `path`, `extra`, `details`, plus any
    /// flat domain fields emitted first so they cannot overwrite canonical keys).
    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut map = Map::new();
        if let Some(flat) = self.details.as_deref().and_then(|d| d.flat_fields.as_ref()) {
            for (k, v) in flat {
                map.insert(k.clone(), v.clone());
            }
        }
        map.insert("ok".to_owned(), Value::Bool(false));
        map.insert("error".to_owned(), Value::String(self.message.clone()));
        map.insert(
            "error_type".to_owned(),
            Value::String(self.error_type.clone()),
        );
        if let Some(d) = self.details.as_deref() {
            if let Some(code) = &d.code {
                if !code.is_empty() {
                    map.insert("code".to_owned(), Value::String(code.clone()));
                }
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
            if let Some(data) = &d.data {
                map.insert("details".to_owned(), data.clone());
            }
        }
        map
    }

    /// JSON response using `error_type` + optional `code`, `data`, and `id`
    /// (used by `tofu-channels-router` and `tofu-scheduler`).
    pub fn to_response_json(&self, id: Option<&Value>) -> Value {
        let mut obj = Map::new();
        obj.insert("ok".to_owned(), Value::Bool(false));
        obj.insert("error".to_owned(), Value::String(self.message.clone()));
        obj.insert(
            "error_type".to_owned(),
            Value::String(self.error_type.clone()),
        );
        if let Some(d) = self.details.as_deref() {
            if let Some(code) = &d.code {
                if !code.is_empty() {
                    obj.insert("code".to_owned(), Value::String(code.clone()));
                }
            }
            if let Some(field) = &d.field {
                obj.insert("field".to_owned(), Value::String(field.clone()));
            }
            if let Some(data) = &d.data {
                obj.insert("data".to_owned(), data.clone());
            }
        }
        if let Some(id_val) = id {
            obj.insert("id".to_owned(), id_val.clone());
        }
        Value::Object(obj)
    }

    /// Alias for [`Self::to_response_json`] used by scheduler JSON-lines replies.
    pub fn to_error_json(&self, id: Option<&Value>) -> Value {
        self.to_response_json(id)
    }

    /// JSON response using `error_kind` + optional `field` and `id`
    /// (used by `tofu-turn-lifecycle`).
    pub fn to_kind_response_json(&self, id: Option<&Value>) -> Value {
        let mut obj = Map::new();
        obj.insert("ok".to_owned(), Value::Bool(false));
        obj.insert(
            "error_kind".to_owned(),
            Value::String(self.error_type.clone()),
        );
        obj.insert("error".to_owned(), Value::String(self.message.clone()));
        if let Some(field) = self.field() {
            obj.insert("field".to_owned(), Value::String(field.to_owned()));
        }
        if let Some(id_val) = id {
            obj.insert("id".to_owned(), id_val.clone());
        }
        Value::Object(obj)
    }

    /// CLI error payload using `error_kind` and nullable `field`.
    pub fn to_cli_json(&self) -> Value {
        json!({
            "ok": false,
            "error_kind": self.error_type,
            "error": self.message,
            "field": self.field(),
        })
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| json!({"ok": false, "error": self.message}).to_string())
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error_type, self.message)
    }
}

impl std::error::Error for RpcError {}

impl From<String> for RpcError {
    fn from(message: String) -> Self {
        Self::value_error(message)
    }
}

impl From<&str> for RpcError {
    fn from(message: &str) -> Self {
        Self::value_error(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_error_builders_and_serializers_preserve_wire_shapes() {
        let err = RpcError::storage_error("db_conflict", "conflict")
            .with_field("version")
            .with_path("/tmp/x")
            .with_data(json!({"retry": true}));
        assert_eq!(err.error_type, "StorageError");
        assert_eq!(err.message, "conflict");
        assert_eq!(err.code(), Some("db_conflict"));
        assert_eq!(err.field(), Some("version"));
        assert_eq!(err.path(), Some("/tmp/x"));
        assert_eq!(err.data(), Some(&json!({"retry": true})));
        assert_eq!(err.to_string(), "StorageError: conflict");

        let map = err.to_response_map();
        assert_eq!(map["ok"], false);
        assert_eq!(map["error"], "conflict");
        assert_eq!(map["error_type"], "StorageError");
        assert_eq!(map["code"], "db_conflict");
        assert_eq!(map["field"], "version");
        assert_eq!(map["path"], "/tmp/x");
        assert_eq!(map["details"], json!({"retry": true}));

        let resp = err.to_response_json(Some(&json!(9)));
        assert_eq!(resp["id"], 9);
        assert_eq!(resp["data"], json!({"retry": true}));

        let kind_err = RpcError::new("bad_request", "invalid").with_field("limit");
        let cli = kind_err.to_cli_json();
        assert_eq!(cli["error_kind"], "bad_request");
        assert_eq!(cli["field"], "limit");
        let kind_resp = kind_err.to_kind_response_json(Some(&json!(42)));
        assert_eq!(kind_resp["error_kind"], "bad_request");
        assert_eq!(kind_resp["id"], 42);

        // Flat fields appear at top level but cannot clobber canonical ok/error/error_type.
        let flat_err = RpcError::plain("DomainError", "bad input")
            .with_flat_field("ok", json!(true))
            .with_flat_field("error", json!("hijacked"))
            .with_flat_field("http_status", json!(429));
        let flat_map = flat_err.to_response_map();
        assert_eq!(flat_map["ok"], json!(false));
        assert_eq!(flat_map["error"], json!("bad input"));
        assert_eq!(flat_map["error_type"], json!("DomainError"));
        assert_eq!(flat_map["http_status"], json!(429));
    }
}
