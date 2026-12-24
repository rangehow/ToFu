//! Storage port abstraction and `StorageV2Client` adapter backing native HTTP
//! domain routes in `tofu-front-host`.

use http::StatusCode;
use serde_json::{Map, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tofu_storage_client::{StorageError, StorageV2Client};

pub type StorageFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, RouteStorageError>> + Send + 'a>>;

const SQL_FRAME_TOO_LARGE_MESSAGE: &str = "response frame exceeds maximum size";

/// The command that waits for one native online-backup epoch's outcome.
const SYSTEM_BACKUP_OPERATION: &str = "system.backup";

/// The request deadline one route command is granted beyond the storage
/// client's default per-request timeout. `system.backup` waits for a native
/// online-backup epoch, and `contracts/storage_v2.json`
/// (`nativeOnlineBackup.scheduledWait: epoch-outcome-within-recovery-point`,
/// `recoveryPointSeconds`) bounds that wait by the recovery point. The
/// client's default timeout is far shorter than any epoch, so the request
/// must carry the contract's bound or the backup is reported failed while
/// the epoch keeps running and publishes. Every other operation keeps the
/// client's default timeout.
pub(crate) fn command_deadline(
    operation: &str,
    backend: tofu_storage_client::StorageBackend,
) -> Option<std::time::Duration> {
    (operation == SYSTEM_BACKUP_OPERATION && backend == tofu_storage_client::StorageBackend::TofuDb)
        .then(|| {
            std::time::Duration::from_secs(
                tofu_contracts::generated_storage_v2::ONLINE_BACKUP_RECOVERY_POINT_SECONDS,
            )
        })
}

/// Typed storage failure surfaced by [`ApiStoragePort`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteStorageError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    pub operation_id: Option<String>,
}

impl std::fmt::Display for RouteStorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.code.is_empty() {
            f.write_str(&self.message)
        } else {
            write!(f, "{}: {}", self.code, self.message)
        }
    }
}

impl std::error::Error for RouteStorageError {}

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

    /// Mirror `packages/tofu-core-rs/src`.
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

    /// Mirror `packages/tofu-core-rs/src`.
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

    fn query_many_results(
        &self,
        operation: &str,
        payloads: Vec<Map<String, Value>>,
    ) -> Vec<Result<Value, RouteStorageError>> {
        if let Ok(values) = self.query_many(operation, payloads.clone()) {
            if values.len() == payloads.len() {
                return values.into_iter().map(Ok).collect();
            }
        }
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

    /// Optional native async read path (implemented by [`StorageV2ApiPort`] over
    /// the multiplexed `storage.v2` transport so callers skip `spawn_blocking`).
    fn query_async<'a>(
        &'a self,
        _operation: &'a str,
        _payload: &'a Map<String, Value>,
    ) -> Option<StorageFuture<'a, Value>> {
        None
    }

    /// Optional native async pipelined batch read path.
    fn query_many_async<'a>(
        &'a self,
        _operation: &'a str,
        _payloads: &'a [Map<String, Value>],
    ) -> Option<StorageFuture<'a, Vec<Value>>> {
        None
    }

    /// Optional native async pipelined batch read path returning per-item results
    /// so one item error (such as `database_not_found`) never poisons siblings.
    fn query_many_results_async<'a>(
        &'a self,
        _operation: &'a str,
        _payloads: &'a [Map<String, Value>],
    ) -> Option<Pin<Box<dyn Future<Output = Vec<Result<Value, RouteStorageError>>> + Send + 'a>>>
    {
        None
    }

    /// Optional native async mutating command path.
    fn command_async<'a>(
        &'a self,
        _operation: &'a str,
        _payload: &'a Map<String, Value>,
        _command_id: Option<&'a str>,
    ) -> Option<StorageFuture<'a, Value>> {
        None
    }
}

/// Execute one query against an [`ApiStoragePort`] via its native async path
/// when available, falling back to `spawn_blocking` for sync-only/mock ports.
pub(crate) async fn port_query_async(
    store: &Arc<dyn ApiStoragePort>,
    operation: &'static str,
    payload: Map<String, Value>,
) -> Result<Value, RouteStorageError> {
    if let Some(fut) = store.query_async(operation, &payload) {
        return fut.await;
    }
    let store = Arc::clone(store);
    crate::spawn_blocking(move || store.query(operation, &payload))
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

/// Execute a pipelined batch of queries against an [`ApiStoragePort`],
/// returning per-item results so individual item failures do not abort siblings.
pub(crate) async fn port_query_many_results_async(
    store: &Arc<dyn ApiStoragePort>,
    operation: &'static str,
    payloads: Vec<Map<String, Value>>,
) -> Vec<Result<Value, RouteStorageError>> {
    if payloads.is_empty() {
        return Vec::new();
    }
    if let Some(fut) = store.query_many_results_async(operation, &payloads) {
        return fut.await;
    }
    if let Some(fut) = store.query_many_async(operation, &payloads) {
        if let Ok(values) = fut.await {
            if values.len() == payloads.len() {
                return values.into_iter().map(Ok).collect();
            }
        }
    }
    let count = payloads.len();
    let store = Arc::clone(store);
    match crate::spawn_blocking(move || store.query_many_results(operation, payloads)).await {
        Ok(results) => results,
        Err(error) => {
            let err = RouteStorageError::new(
                "database_unavailable",
                format!("storage worker task failed: {error}"),
                true,
                Some(100),
                None,
            );
            (0..count).map(|_| Err(err.clone())).collect()
        }
    }
}

/// Execute one command against an [`ApiStoragePort`] via its native async path
/// when available, falling back to `spawn_blocking` for sync-only/mock ports.
pub(crate) async fn port_command_async(
    store: &Arc<dyn ApiStoragePort>,
    operation: &'static str,
    payload: Map<String, Value>,
    command_id: Option<String>,
) -> Result<Value, RouteStorageError> {
    if let Some(fut) = store.command_async(operation, &payload, command_id.as_deref()) {
        return fut.await;
    }
    let store = Arc::clone(store);
    crate::spawn_blocking(move || store.command(operation, &payload, command_id.as_deref()))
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
        let requests: Vec<(&str, Option<&Map<String, Value>>)> = payloads
            .iter()
            .map(|payload| (operation, Some(payload)))
            .collect();
        self.client
            .query_many_refs(&requests, None)
            .into_iter()
            .map(|result| result.map_err(RouteStorageError::from_storage_error))
            .collect()
    }

    fn query_many_results(
        &self,
        operation: &str,
        payloads: Vec<Map<String, Value>>,
    ) -> Vec<Result<Value, RouteStorageError>> {
        let requests: Vec<(&str, Option<&Map<String, Value>>)> = payloads
            .iter()
            .map(|payload| (operation, Some(payload)))
            .collect();
        self.client
            .query_many_refs(&requests, None)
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
            .command(
                operation,
                Some(payload),
                command_id,
                command_deadline(operation, self.client.backend()),
            )
            .map_err(RouteStorageError::from_storage_error)
    }

    fn query_async<'a>(
        &'a self,
        operation: &'a str,
        payload: &'a Map<String, Value>,
    ) -> Option<StorageFuture<'a, Value>> {
        Some(Box::pin(async move {
            self.client
                .query_async(operation, Some(payload), None, None)
                .await
                .map_err(RouteStorageError::from_storage_error)
        }))
    }

    fn query_many_async<'a>(
        &'a self,
        operation: &'a str,
        payloads: &'a [Map<String, Value>],
    ) -> Option<StorageFuture<'a, Vec<Value>>> {
        Some(Box::pin(async move {
            let requests: Vec<(&str, Option<&Map<String, Value>>)> = payloads
                .iter()
                .map(|payload| (operation, Some(payload)))
                .collect();
            self.client
                .query_many_refs_async(&requests, None)
                .await
                .into_iter()
                .map(|result| result.map_err(RouteStorageError::from_storage_error))
                .collect()
        }))
    }

    fn query_many_results_async<'a>(
        &'a self,
        operation: &'a str,
        payloads: &'a [Map<String, Value>],
    ) -> Option<Pin<Box<dyn Future<Output = Vec<Result<Value, RouteStorageError>>> + Send + 'a>>>
    {
        Some(Box::pin(async move {
            let requests: Vec<(&str, Option<&Map<String, Value>>)> = payloads
                .iter()
                .map(|payload| (operation, Some(payload)))
                .collect();
            self.client
                .query_many_refs_async(&requests, None)
                .await
                .into_iter()
                .map(|result| result.map_err(RouteStorageError::from_storage_error))
                .collect()
        }))
    }

    fn command_async<'a>(
        &'a self,
        operation: &'a str,
        payload: &'a Map<String, Value>,
        command_id: Option<&'a str>,
    ) -> Option<StorageFuture<'a, Value>> {
        Some(Box::pin(async move {
            self.client
                .command_async(
                    operation,
                    Some(payload),
                    command_id,
                    command_deadline(operation, self.client.backend()),
                )
                .await
                .map_err(RouteStorageError::from_storage_error)
        }))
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
        port_query_async(&self.0, operation, payload).await
    }

    pub(super) async fn query_many(
        &self,
        operation: &'static str,
        payloads: Vec<Map<String, Value>>,
    ) -> Result<Vec<Value>, RouteStorageError> {
        if let Some(fut) = self.0.query_many_async(operation, &payloads) {
            return fut.await;
        }
        let store = Arc::clone(&self.0);
        crate::spawn_blocking(move || store.query_many(operation, payloads))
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

    pub(super) async fn query_many_results(
        &self,
        operation: &'static str,
        payloads: Vec<Map<String, Value>>,
    ) -> Vec<Result<Value, RouteStorageError>> {
        port_query_many_results_async(&self.0, operation, payloads).await
    }

    pub(super) async fn command(
        &self,
        operation: &'static str,
        payload: Map<String, Value>,
        command_id: Option<String>,
    ) -> Result<Value, RouteStorageError> {
        port_command_async(&self.0, operation, payload, command_id).await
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

    /// `system.backup` on native storage waits for one online-backup epoch; the
    /// contract (`nativeOnlineBackup.scheduledWait`) bounds that wait by the
    /// recovery point, never by the client's per-request default timeout.
    #[test]
    fn system_backup_request_carries_the_contract_recovery_point_wait() {
        use tofu_contracts::generated_storage_v2::ONLINE_BACKUP_RECOVERY_POINT_SECONDS;
        use tofu_storage_client::StorageBackend;
        assert_eq!(
            command_deadline("system.backup", StorageBackend::TofuDb),
            Some(std::time::Duration::from_secs(
                ONLINE_BACKUP_RECOVERY_POINT_SECONDS
            ))
        );
        assert_eq!(
            command_deadline("system.reclaim", StorageBackend::TofuDb),
            None
        );
        assert_eq!(
            command_deadline("scheduler.task.record_result", StorageBackend::TofuDb),
            None
        );
    }
}
