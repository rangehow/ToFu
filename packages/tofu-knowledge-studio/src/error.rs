//! Structured error types mapped across the JSONL RPC boundary to Python exceptions.

use serde_json::{Map, Value};
use std::fmt;

#[derive(Debug, Clone)]
pub struct StudioError {
    pub error_type: &'static str,
    pub message: String,
    pub field: Option<String>,
    pub code: Option<String>,
    pub extra: Option<Box<Map<String, Value>>>,
}

pub type StudioResult<T> = Result<T, StudioError>;

impl StudioError {
    pub fn new(error_type: &'static str, msg: impl Into<String>) -> Self {
        Self {
            error_type,
            message: msg.into(),
            field: None,
            code: None,
            extra: None,
        }
    }

    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    pub fn with_extra(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra
            .get_or_insert_with(|| Box::new(Map::new()))
            .insert(key.into(), value);
        self
    }

    pub fn value_error(msg: impl Into<String>) -> Self {
        Self::new("ValueError", msg)
    }

    pub fn type_error(msg: impl Into<String>) -> Self {
        Self::new("TypeError", msg)
    }

    pub fn key_error(msg: impl Into<String>) -> Self {
        Self::new("KeyError", msg)
    }

    pub fn runtime_error(msg: impl Into<String>) -> Self {
        Self::new("RuntimeError", msg)
    }

    pub fn permission_error(msg: impl Into<String>) -> Self {
        Self::new("PermissionError", msg)
    }

    pub fn file_not_found(msg: impl Into<String>) -> Self {
        Self::new("FileNotFoundError", msg)
    }

    pub fn os_error(msg: impl Into<String>) -> Self {
        Self::new("OSError", msg)
    }

    pub fn bad_request(msg: impl Into<String>, field: impl Into<String>) -> Self {
        Self::new("BadRequest", msg).with_field(field)
    }

    pub fn knowledge_ingest_error(msg: impl Into<String>) -> Self {
        Self::new("KnowledgeIngestError", msg)
    }

    pub fn knowledge_image_error(msg: impl Into<String>) -> Self {
        Self::new("KnowledgeImageError", msg)
    }

    pub fn ocr_worker_error(msg: impl Into<String>, worker_error_type: impl Into<String>) -> Self {
        Self::new("OcrWorkerError", msg)
            .with_extra("worker_error_type", Value::String(worker_error_type.into()))
    }

    pub fn installer_error(msg: impl Into<String>) -> Self {
        Self::new("InstallerError", msg)
    }

    pub fn catalog_install_error(
        msg: impl Into<String>,
        code: impl Into<String>,
        http_status: Option<u16>,
    ) -> Self {
        let mut e = Self::new("CatalogInstallError", msg).with_code(code);
        if let Some(st) = http_status {
            e = e.with_extra("http_status", Value::from(st));
        }
        e
    }

    pub fn online_catalog_error(
        msg: impl Into<String>,
        code: impl Into<String>,
        http_status: Option<u16>,
        retry_after: Option<f64>,
    ) -> Self {
        let mut e = Self::new("OnlineCatalogError", msg).with_code(code);
        if let Some(st) = http_status {
            e = e.with_extra("http_status", Value::from(st));
        }
        if let Some(ra) = retry_after {
            e = e.with_extra("retry_after", Value::from(ra));
        }
        e
    }

    pub fn skill_selection_error(msg: impl Into<String>) -> Self {
        Self::new("SkillSelectionError", msg)
    }

    pub fn mtskills_cli_error(msg: impl Into<String>) -> Self {
        Self::new("MTSkillsCLIError", msg)
    }

    pub fn segment_batch_validation_error(msg: impl Into<String>) -> Self {
        Self::new("SegmentBatchValidationError", msg)
    }

    pub fn json_store_read_error(msg: impl Into<String>) -> Self {
        Self::new("JsonStoreReadError", msg)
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

impl fmt::Display for StudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error_type, self.message)
    }
}

impl std::error::Error for StudioError {}
