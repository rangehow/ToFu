//! Authentication and retained row verification shared by the trading routes.

use super::{
    require_owner_id, tenant_id_str, v4_forbidden, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::{auth::AuthContext, BoxBody};
use http::{Method, Response};
use serde_json::{json, Map, Value};
use tofu_contracts::trading_sim_read::{Archive, INDEX_ONLY};
use tofu_storage_client::contract::{
    trading_list_limit, trading_owned_table, trading_owner_prefix, trading_row_key,
    trading_storage_manifest, TRADING_LIST, TRADING_MANIFEST_GET,
};

pub(super) enum ReadError {
    Storage(RouteStorageError),
    InvalidReceipt,
}

impl From<RouteStorageError> for ReadError {
    fn from(error: RouteStorageError) -> Self {
        Self::Storage(error)
    }
}

pub(super) const PLUGIN_INCOMPATIBLE: &str = "plugin_storage_incompatible";

pub(super) async fn manifest_is_missing(
    routes: &NativeRoutes,
    owner: u64,
) -> Result<bool, RouteStorageError> {
    let manifest = trading_storage_manifest();
    routes
        .query(
            TRADING_MANIFEST_GET,
            Map::from_iter([
                ("namespace".into(), manifest["namespace"].clone()),
                ("user_id".into(), json!(owner)),
            ]),
        )
        .await
        .map(|value| value.is_null())
}

pub(super) async fn register_trading_manifest(
    routes: &NativeRoutes,
    owner: u64,
) -> Result<(), ReadError> {
    let manifest = trading_storage_manifest();
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("manifest".into(), manifest.clone()),
    ]);
    let receipt = routes
        .command(
            "plugin.register",
            payload,
            Some(format!("trading-manifest-holding:{owner}")),
        )
        .await?;
    if receipt["namespace"] == manifest["namespace"] && receipt["version"] == manifest["version"] {
        Ok(())
    } else {
        Err(ReadError::InvalidReceipt)
    }
}

pub(super) fn require_trading_owner(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Result<u64, Response<BoxBody>> {
    let owner = require_owner_id(principal)
        .and_then(|owner| u64::try_from(owner).ok())
        .ok_or_else(|| v4_unauthorized(method, path, request_id))?;
    let requested_tenant = tenant_id_str(principal);
    if !principal.is_some_and(|actor| actor.has_scope("tasks") && actor.has_scope("agents:trading"))
        || routes
            .store
            .bound_sqlite_owner()
            .is_some_and(|bound| bound != owner)
        || (!requested_tenant.is_empty()
            && routes
                .store
                .bound_tenant_id()
                .is_some_and(|bound| bound.to_string() != requested_tenant))
    {
        return Err(v4_forbidden(
            method,
            "Trading access is outside the authenticated scope",
            path,
            request_id,
        ));
    }
    Ok(owner)
}

pub(super) fn retained_row<'a>(
    receipt: &'a Value,
    owner: u64,
    table: &str,
    key: &str,
) -> Option<&'a Value> {
    let document = &receipt["document"];
    let data = &document["row"];
    if document["owner_user_id"].as_u64() != Some(owner)
        || document["key"] != key
        || document["logical_table"] != table
        || document["schema_version"] != 1
        || !receipt["version"]
            .as_u64()
            .is_some_and(|version| version != 0)
        || !data.is_object()
        || data
            .get("user_id")
            .is_some_and(|id| id.as_u64() != Some(owner))
    {
        return None;
    }
    Some(data)
}

pub(super) async fn visit_owned_rows(
    routes: &NativeRoutes,
    owner: u64,
    table: &str,
    visit: impl FnMut(&Value, u64) -> Result<(), ReadError>,
) -> Result<(), ReadError> {
    visit_owned_projection(routes, owner, table, None, None, visit).await
}

/// Read an archive family with its narrow storage projection. A verified
/// missing manifest denotes an uninitialized trading installation.
pub(super) async fn visit_sim_archive(
    routes: &NativeRoutes,
    owner: u64,
    archive: Archive,
    visit: impl FnMut(&Value, u64) -> Result<(), ReadError>,
) -> Result<(), ReadError> {
    match visit_owned_projection(
        routes,
        owner,
        archive.table(),
        None,
        Some((INDEX_ONLY, Value::Bool(true))),
        visit,
    )
    .await
    {
        Err(ReadError::Storage(error)) if error.code == PLUGIN_INCOMPATIBLE => {
            if manifest_is_missing(routes, owner).await? {
                Ok(())
            } else {
                Err(ReadError::Storage(error))
            }
        }
        result => result,
    }
}

pub(super) async fn visit_replay_steps(
    routes: &NativeRoutes,
    owner: u64,
    run: &str,
    visit: impl FnMut(&Value, u64) -> Result<(), ReadError>,
) -> Result<(), ReadError> {
    use tofu_contracts::trading_replay_read::{PERFORMANCE_STEPS, STEP_TABLE};
    use tofu_storage_client::contract::trading_replay_step_prefix;
    let prefix = trading_replay_step_prefix(owner, run).ok_or(ReadError::InvalidReceipt)?;
    visit_owned_projection(
        routes,
        owner,
        STEP_TABLE,
        Some(prefix),
        Some((PERFORMANCE_STEPS, json!(run))),
        visit,
    )
    .await
}

/// Visit verified owned records in storage key order, with an optional
/// storage-side projection that keeps every field of the primary key.
async fn visit_owned_projection(
    routes: &NativeRoutes,
    owner: u64,
    table: &str,
    prefix: Option<String>,
    projection: Option<(&'static str, Value)>,
    mut visit: impl FnMut(&Value, u64) -> Result<(), ReadError>,
) -> Result<(), ReadError> {
    let scope = trading_owned_table(table).ok_or(ReadError::InvalidReceipt)?;
    let prefix = prefix
        .or_else(|| trading_owner_prefix(owner, table))
        .ok_or(ReadError::InvalidReceipt)?;
    let limit = trading_list_limit();
    let mut payload = Map::from_iter([
        ("key_prefix".into(), json!(prefix)),
        (
            "filters".into(),
            json!({"logical_table":table,"owner_user_id":owner}),
        ),
        ("limit".into(), json!(limit)),
        ("user_id".into(), json!(owner)),
    ]);
    if let Some((projection, value)) = projection {
        payload.insert(projection.into(), value);
    }
    let mut last = String::new();
    loop {
        let receipt = routes.query(TRADING_LIST, payload.clone()).await?;
        let page = receipt
            .as_array()
            .filter(|rows| rows.len() <= limit)
            .ok_or(ReadError::InvalidReceipt)?;
        for receipt in page {
            let row = &receipt["document"]["row"];
            let key_parts = scope
                .primary_key
                .iter()
                .map(|field| {
                    row.get(field.as_str().ok_or(ReadError::InvalidReceipt)?)
                        .cloned()
                        .ok_or(ReadError::InvalidReceipt)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let key = trading_row_key(owner, table, &key_parts).ok_or(ReadError::InvalidReceipt)?;
            if key <= last || !key.starts_with(&prefix) {
                return Err(ReadError::InvalidReceipt);
            }
            let data =
                retained_row(receipt, owner, table, &key).ok_or(ReadError::InvalidReceipt)?;
            let version = receipt["version"]
                .as_u64()
                .ok_or(ReadError::InvalidReceipt)?;
            visit(data, version)?;
            last = key;
        }
        if page.len() < limit {
            return Ok(());
        }
        payload.insert("after_key".into(), json!(last));
    }
}

pub(super) fn numeric(row: &Value, field: &str) -> Result<serde_json::Number, ReadError> {
    row[field]
        .as_number()
        .cloned()
        .ok_or(ReadError::InvalidReceipt)
}

pub(super) fn text(row: &Value, field: &str) -> String {
    row[field].as_str().unwrap_or_default().to_owned()
}
