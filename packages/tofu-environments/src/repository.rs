//! Actor scope and compare-and-swap operation storage for environment providers.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tofu_ops_tools::environments::contracts::{canonical, repo_key, validate_actor};
use tofu_ops_tools::error::{RpcError, RpcResult};

pub struct Actor {
    owner_id: i64,
    tenant_id: String,
    project_root: PathBuf,
    scope: String,
}

impl Actor {
    pub fn new(owner_id: i64, tenant_id: String, project_root: &Path) -> RpcResult<Self> {
        let validated = validate_actor(&json!({"owner_id":owner_id,"tenant_id":tenant_id}))?;
        let project_root = project_root
            .canonicalize()
            .ok()
            .filter(|path| path.is_dir() && path.to_str().is_some())
            .ok_or_else(|| error("invalid_scope", "An owned project directory is required"))?;
        let scope = validated["scope"]
            .as_str()
            .ok_or_else(|| error("invalid_scope", "Actor scope is unavailable"))?;
        Ok(Self {
            owner_id,
            tenant_id,
            project_root,
            scope: scope.into(),
        })
    }

    pub fn owner_id(&self) -> i64 {
        self.owner_id
    }
    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }
    pub fn scope(&self) -> &str {
        &self.scope
    }

    pub fn operation_key(&self, operation: &str) -> RpcResult<String> {
        let value = repo_key(&json!({"scope":self.scope,"operation_id":operation}))?;
        value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| error("invalid_operation", "Operation key is unavailable"))
    }
}

#[derive(Clone)]
pub struct VersionedOperation {
    pub version: u64,
    pub value: Value,
}

pub trait OperationRepository: Send + Sync {
    fn durable(&self) -> bool;
    fn get(&self, actor: &Actor, operation: &str) -> RpcResult<Option<VersionedOperation>>;
    fn put(
        &self,
        actor: &Actor,
        operation: &str,
        expected_version: u64,
        value: &Value,
    ) -> RpcResult<VersionedOperation>;
}

#[derive(Default)]
pub struct MemoryRepository {
    rows: Mutex<HashMap<String, VersionedOperation>>,
}

impl OperationRepository for MemoryRepository {
    fn durable(&self) -> bool {
        false
    }

    fn get(&self, actor: &Actor, operation: &str) -> RpcResult<Option<VersionedOperation>> {
        let key = actor.operation_key(operation)?;
        let rows = self.rows.lock().map_err(|_| {
            error(
                "repository_unavailable",
                "Operation repository is unavailable",
            )
        })?;
        Ok(rows.get(&key).cloned())
    }

    fn put(
        &self,
        actor: &Actor,
        operation: &str,
        expected_version: u64,
        value: &Value,
    ) -> RpcResult<VersionedOperation> {
        let key = actor.operation_key(operation)?;
        let value = normalize(value)?;
        let mut rows = self.rows.lock().map_err(|_| {
            error(
                "repository_unavailable",
                "Operation repository is unavailable",
            )
        })?;
        if rows.get(&key).map_or(0, |row| row.version) != expected_version {
            return Err(error("conflict", "Operation changed concurrently"));
        }
        let version = expected_version
            .checked_add(1)
            .ok_or_else(|| error("invalid_operation", "Operation version overflow"))?;
        let row = VersionedOperation { version, value };
        rows.insert(key, row.clone());
        Ok(row)
    }
}

pub(crate) fn normalize(value: &Value) -> RpcResult<Value> {
    let serialized = canonical(&json!({"value":value}))?;
    serde_json::from_str(
        serialized
            .as_str()
            .ok_or_else(|| error("invalid_operation", "Operation was not canonical JSON"))?,
    )
    .map_err(|_| error("invalid_operation", "Operation was not canonical JSON"))
}

pub(crate) fn error(code: &str, message: &str) -> RpcError {
    RpcError::value_error(message).with_code(code)
}
