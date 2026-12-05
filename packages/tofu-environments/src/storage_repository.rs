//! Persist environment checkpoints through the selected Tofu storage authority.

use crate::repository::{error, normalize, Actor, OperationRepository, VersionedOperation};
use serde_json::{json, Value};
use std::sync::Arc;
use tofu_ops_tools::error::{RpcError, RpcResult};
use tofu_storage_client::contract::{
    environment_operations_manifest, ENVIRONMENT_GET, ENVIRONMENT_PUT,
};
use tofu_storage_client::{StorageError, StorageV2Client};
use uuid::Uuid;

pub struct StorageRepository {
    client: Arc<StorageV2Client>,
}

impl StorageRepository {
    /// Register the original operation namespace using the host's authenticated client.
    pub fn register(client: Arc<StorageV2Client>) -> RpcResult<Self> {
        let manifest = environment_operations_manifest();
        let body = json!({"manifest":manifest});
        let command_id = format!("environment-manifest:{}", Uuid::new_v4());
        let result = client
            .command("plugin.register", body.as_object(), Some(&command_id), None)
            .map_err(storage_error)?;
        if result["namespace"] != manifest["namespace"] || result["version"] != manifest["version"]
        {
            return Err(invalid_receipt());
        }
        Ok(Self { client })
    }

    fn key(&self, actor: &Actor, operation: &str) -> RpcResult<String> {
        let tenant = self.client.tenant_id().map(|id| id.to_string());
        if u64::try_from(actor.owner_id()).ok() != Some(self.client.owner_id())
            || actor.tenant_id() != tenant.as_deref().unwrap_or_default()
        {
            return Err(error(
                "invalid_scope",
                "Storage is bound to a different actor",
            ));
        }
        actor.operation_key(operation)
    }
}

impl OperationRepository for StorageRepository {
    fn durable(&self) -> bool {
        true
    }

    fn get(&self, actor: &Actor, operation: &str) -> RpcResult<Option<VersionedOperation>> {
        let key = self.key(actor, operation)?;
        let body = json!({"key":key});
        let row = self
            .client
            .query(ENVIRONMENT_GET, body.as_object(), None, None)
            .map_err(storage_error)?;
        if row.is_null() {
            return Ok(None);
        }
        let version = row["version"]
            .as_u64()
            .filter(|&version| version != 0)
            .ok_or_else(invalid_receipt)?;
        let document = &row["document"];
        if document["key"].as_str() != Some(&key) {
            return Err(invalid_receipt());
        }
        let value = document.get("value").ok_or_else(invalid_receipt)?.clone();
        Ok(Some(VersionedOperation { version, value }))
    }

    fn put(
        &self,
        actor: &Actor,
        operation: &str,
        expected_version: u64,
        value: &Value,
    ) -> RpcResult<VersionedOperation> {
        let key = self.key(actor, operation)?;
        let version = expected_version
            .checked_add(1)
            .ok_or_else(|| error("invalid_operation", "Operation version overflow"))?;
        let value = normalize(value)?;
        let body = json!({
            "document": {"key":key,"value":value},
            "expected_version": expected_version
        });
        // A replay of this one transport call may reuse its receipt. Two
        // concurrent workflow claims must have distinct command identities.
        let command_id = format!("environment-cas:{}", Uuid::new_v4());
        let result = self
            .client
            .command(ENVIRONMENT_PUT, body.as_object(), Some(&command_id), None)
            .map_err(storage_error)?;
        if result["version"].as_u64() != Some(version) {
            return Err(invalid_receipt());
        }
        Ok(VersionedOperation { version, value })
    }
}

fn invalid_receipt() -> RpcError {
    error(
        "repository_integrity",
        "Operation storage returned an invalid receipt",
    )
}

fn storage_error(failure: StorageError) -> RpcError {
    match failure.code.as_str() {
        "database_conflict" => error("conflict", "Operation changed concurrently"),
        "database_forbidden" => error(
            "repository_forbidden",
            "Operation storage refused the authenticated request or its contents",
        ),
        _ => error("repository_unavailable", "Operation storage is unavailable")
            .with_details(json!({"storage_code":failure.code})),
    }
}
