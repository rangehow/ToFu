//! Authentication and retained row verification shared by the trading routes.

use super::{
    require_owner_id, tenant_id_str, v4_forbidden, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::{auth::AuthContext, BoxBody};
use http::{Method, Response};
use serde_json::{json, Map, Value};
use tofu_storage_client::contract::{trading_storage_manifest, TRADING_MANIFEST_GET};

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
