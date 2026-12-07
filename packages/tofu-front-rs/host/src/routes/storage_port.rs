//! Storage port abstraction and `StorageV2Client` adapter backing native HTTP
//! domain routes in `tofu-front-host`.

use http::StatusCode;
use serde_json::{Map, Value};
use std::sync::Arc;
use tofu_storage_client::{StorageError, StorageV2Client};

const SQL_FRAME_TOO_LARGE_MESSAGE: &str = "response frame exceeds maximum size";

/// Typed storage failure surfaced by [`ApiStoragePort`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteStorageError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    pub operation_id: Option<String>,
}

impl RouteStorageError {
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
        retry_after_ms: Option<u64>,
        operation_id: Option<String>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable,
            retry_after_ms,
            operation_id,
        }
    }

    pub fn from_storage_error(error: StorageError) -> Self {
        Self {
            code: error.code,
            message: error.message,
            retryable: error.retryable,
            retry_after_ms: error.retry_after_ms,
            operation_id: (!error.operation_id.is_empty()).then_some(error.operation_id),
        }
    }

    /// Mirror `lib/agent_core/storage_errors.py:http_status_for_storage_error`.
    pub fn http_status(&self) -> StatusCode {
        match self.code.as_str() {
            "database_not_found" => StatusCode::NOT_FOUND,
            "database_invalid_payload" => StatusCode::BAD_REQUEST,
            "database_unsupported" => StatusCode::UNPROCESSABLE_ENTITY,
            "storage_payload_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
            "database_forbidden" => StatusCode::FORBIDDEN,
            "database_conflict"
            | "conversation_authority_conflict"
            | "turn_projection_stale"
            | "turn_in_progress"
            | "turn_parent_invalid"
            | "turn_lane_advanced"
            | "turn_superseded_by_human"
            | "turn_later_turns_unacknowledged"
            | "turn_later_turns_changed" => StatusCode::CONFLICT,
            "database_busy" | "database_unavailable" | "database_timeout" => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Mirror `lib/agent_core/storage_errors.py:is_resource_bound_refusal`.
    pub fn is_resource_bound_refusal(&self) -> bool {
        self.code == "database_resource_exhausted"
            || (self.code == "database_unavailable"
                && self.message == "database_resource_exhausted")
            || (self.code == "database_protocol_error"
                && self.message.contains(SQL_FRAME_TOO_LARGE_MESSAGE))
    }
}

/// Storage port backing native HTTP domain routes. Production uses
/// [`StorageV2ApiPort`] over the host's shared `StorageV2Client`; tests inject
/// deterministic in-memory stores.
pub trait ApiStoragePort: Send + Sync {
    fn bound_sqlite_owner(&self) -> Option<u64> {
        None
    }

    fn bound_tenant_id(&self) -> Option<u64> {
        None
    }

    fn bound_tofudb_tenant(&self) -> Option<u64> {
        None
    }

    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError>;

    fn query_many(
        &self,
        operation: &str,
        payloads: Vec<Map<String, Value>>,
    ) -> Result<Vec<Value>, RouteStorageError> {
        payloads
            .iter()
            .map(|payload| self.query(operation, payload))
            .collect()
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError>;
}

pub(super) struct StorageV2ApiPort {
    pub(super) client: Arc<StorageV2Client>,
}

impl ApiStoragePort for StorageV2ApiPort {
    fn bound_sqlite_owner(&self) -> Option<u64> {
        (self.client.backend() == tofu_storage_client::StorageBackend::Sqlite)
            .then(|| self.client.owner_id())
    }

    fn bound_tenant_id(&self) -> Option<u64> {
        self.client.tenant_id()
    }

    fn bound_tofudb_tenant(&self) -> Option<u64> {
        if self.client.backend() == tofu_storage_client::StorageBackend::TofuDb {
            self.client.tenant_id()
        } else {
            None
        }
    }

    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        self.client
            .query(operation, Some(payload), None, None)
            .map_err(RouteStorageError::from_storage_error)
    }

    fn query_many(
        &self,
        operation: &str,
        payloads: Vec<Map<String, Value>>,
    ) -> Result<Vec<Value>, RouteStorageError> {
        let requests: Vec<_> = payloads
            .into_iter()
            .map(|payload| (operation.to_owned(), Some(payload)))
            .collect();
        self.client
            .query_many(&requests, None)
            .into_iter()
            .map(|result| result.map_err(RouteStorageError::from_storage_error))
            .collect()
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        self.client
            .command(operation, Some(payload), command_id, None)
            .map_err(RouteStorageError::from_storage_error)
    }
}

#[derive(Clone)]
pub(super) struct RouteStore(pub(super) Arc<dyn ApiStoragePort>);

impl RouteStore {
    pub(super) fn bound_tenant_id(&self) -> Option<u64> {
        self.0.bound_tenant_id()
    }

    pub(super) fn bound_sqlite_owner(&self) -> Option<u64> {
        self.0.bound_sqlite_owner()
    }

    pub(super) fn bound_tofudb_tenant(&self) -> Option<u64> {
        self.0.bound_tofudb_tenant()
    }

    pub(super) async fn query(
        &self,
        operation: &'static str,
        payload: Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let store = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || store.query(operation, &payload))
            .await
            .map_err(|error| {
                RouteStorageError::new(
                    "database_unavailable",
                    format!("storage worker task failed: {error}"),
                    true,
                    Some(100),
                    None,
                )
            })?
    }

    pub(super) async fn query_many(
        &self,
        operation: &'static str,
        payloads: Vec<Map<String, Value>>,
    ) -> Result<Vec<Value>, RouteStorageError> {
        let store = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || store.query_many(operation, payloads))
            .await
            .map_err(|error| {
                RouteStorageError::new(
                    "database_unavailable",
                    format!("storage worker task failed: {error}"),
                    true,
                    Some(100),
                    None,
                )
            })?
    }

    pub(super) async fn command(
        &self,
        operation: &'static str,
        payload: Map<String, Value>,
        command_id: Option<String>,
    ) -> Result<Value, RouteStorageError> {
        let store = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            store.command(operation, &payload, command_id.as_deref())
        })
        .await
        .map_err(|error| {
            RouteStorageError::new(
                "database_unavailable",
                format!("storage worker task failed: {error}"),
                true,
                Some(100),
                None,
            )
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_error_status_mapping_matches_python() {
        let err = |code: &str| RouteStorageError::new(code, "m", false, None, None);
        assert_eq!(
            err("database_not_found").http_status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            err("database_invalid_payload").http_status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(err("database_conflict").http_status(), StatusCode::CONFLICT);
        assert_eq!(
            err("database_unavailable").http_status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            err("database_internal").http_status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
