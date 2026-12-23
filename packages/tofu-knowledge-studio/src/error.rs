//! Structured error types mapped across the JSONL RPC boundary to Python exceptions.
//!
//! Consolidated onto [`tofu_contracts::rpc_error::RpcError`].

use serde_json::{Map, Value};
use std::fmt;
use std::ops::Deref;
pub use tofu_contracts::rpc_error::RpcError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudioError(pub RpcError);

pub type StudioResult<T> = Result<T, StudioError>;

impl Deref for StudioError {
    type Target = RpcError;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<RpcError> for StudioError {
    fn from(err: RpcError) -> Self {
        Self(err)
    }
}

impl From<StudioError> for RpcError {
    fn from(err: StudioError) -> Self {
        err.0
    }
}

impl StudioError {
    pub fn new(error_type: &'static str, msg: impl Into<String>) -> Self {
        Self(RpcError::plain(error_type, msg))
    }

    pub fn with_field(self, field: impl Into<String>) -> Self {
        Self(self.0.with_field(field))
    }

    pub fn with_code(self, code: impl Into<String>) -> Self {
        Self(self.0.with_code(code))
    }

    pub fn with_extra(self, key: impl Into<String>, value: Value) -> Self {
        Self(self.0.with_flat_field(key, value))
    }

    pub fn value_error(msg: impl Into<String>) -> Self {
        Self(RpcError::value_error(msg))
    }

    pub fn type_error(msg: impl Into<String>) -> Self {
        Self(RpcError::type_error(msg))
    }

    pub fn key_error(msg: impl Into<String>) -> Self {
        Self(RpcError::key_error(msg))
    }

    pub fn runtime_error(msg: impl Into<String>) -> Self {
        Self(RpcError::runtime_error(msg))
    }

    pub fn permission_error(msg: impl Into<String>) -> Self {
        Self(RpcError::permission_error(msg))
    }

    pub fn file_not_found(msg: impl Into<String>) -> Self {
        Self(RpcError::file_not_found(msg))
    }

    pub fn os_error(msg: impl Into<String>) -> Self {
        Self(RpcError::os_error(msg))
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
        self.0.to_response_map()
    }

    pub fn to_json_string(&self) -> String {
        self.0.to_json_string()
    }
}

impl fmt::Display for StudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for StudioError {}
