//! Unified Resource Hub HTTP routes, live cross-domain aggregator, persisted
//! custom resource registry (cloud drives, cloud compute, custom network
//! endpoints), and on-demand connectivity probe.
//!
//! Endpoints:
//! - `GET` / `HEAD` `/api/v4/resources/hub` (optional `?category=&q=`)
//! - `GET` / `HEAD` `/api/v4/resources/hub/items`
//! - `POST` `/api/v4/resources/hub/items`
//! - `GET` / `HEAD` `/api/v4/resources/hub/items/{item_id}`
//! - `PATCH` `/api/v4/resources/hub/items/{item_id}`
//! - `DELETE` `/api/v4/resources/hub/items/{item_id}`
//! - `POST` `/api/v4/resources/hub/items/{item_id}/probe`

mod charter_supply;
#[path = "../resources_hub_cloud.rs"]
mod cloud_ops;
mod credentials;
mod custom_items;
mod snapshot;
mod snapshot_infra;
mod snapshot_services;
mod snapshot_supply;
mod stats;
#[cfg(test)]
mod tests;

pub use cloud_ops::CloudDriveTransport;
use custom_items::get_custom_record_pub;
pub use tofu_resource_fabric::cloud_drive::{
    HttpReply as CloudDriveHttpReply, HttpRequest as CloudDriveHttpRequest,
};

use crate::auth::{AuthContext, ADMIN_SCOPE};
use crate::routes::{
    percent_decode_segment, require_owner_id, v4_forbidden, v4_unauthorized, NativeRoutes,
    RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{Map, Value};
use tofu_resource_fabric::hub::{clean_tags, HubAccessMode, HubHealthStatus};

use charter_supply::{handle_get_charter, handle_put_charter, handle_reset_supply_health};
use credentials::{
    handle_create_credential, handle_delete_credential, handle_list_credentials,
    handle_patch_credential,
};
use custom_items::{
    handle_create_item, handle_delete_item, handle_discover, handle_get_item, handle_list_items,
    handle_patch_item, handle_probe_all, handle_probe_item,
};
use snapshot::handle_snapshot;

pub(super) const HUB_PATH: &str = "/api/v4/resources/hub";
pub(super) const DISCOVER_PATH: &str = "/api/v4/resources/hub/discover";
pub(super) const PROBE_ALL_PATH: &str = "/api/v4/resources/hub/probe-all";
pub(super) const ITEMS_PATH: &str = "/api/v4/resources/hub/items";
pub(super) const ITEMS_PREFIX: &str = "/api/v4/resources/hub/items/";
pub(super) const CREDENTIALS_PATH: &str = "/api/v4/resources/credentials";
pub(super) const CREDENTIALS_PREFIX: &str = "/api/v4/resources/credentials/";
pub(super) const CHARTER_PATH: &str = "/api/v4/resources/charter";
pub(super) const SUPPLY_RESET_PATH: &str = "/api/v4/resources/supply/reset-health";
pub(super) const GIB: f64 = (1u64 << 30) as f64;

pub(super) enum HubRoute {
    Snapshot,
    Discover,
    ProbeAll,
    ListItems,
    CreateItem,
    GetItem(String),
    PatchItem(String),
    DeleteItem(String),
    ProbeItem(String),
    FilesList(String),
    FilesRead(String),
    FilesWrite(String),
    FilesImportKnowledge(String),
    ListCredentials,
    CreateCredential,
    PatchCredential(String),
    DeleteCredential(String),
    GetCharter,
    PutCharter,
    ResetSupplyHealth,
}

pub(super) fn match_route(method: &Method, path: &str) -> Option<HubRoute> {
    if path == HUB_PATH {
        return matches!(*method, Method::GET | Method::HEAD).then_some(HubRoute::Snapshot);
    }
    if path == DISCOVER_PATH {
        return matches!(*method, Method::GET | Method::HEAD).then_some(HubRoute::Discover);
    }
    if path == PROBE_ALL_PATH {
        return (*method == Method::POST).then_some(HubRoute::ProbeAll);
    }
    if path == CHARTER_PATH {
        return match *method {
            Method::GET | Method::HEAD => Some(HubRoute::GetCharter),
            Method::PUT => Some(HubRoute::PutCharter),
            _ => None,
        };
    }
    if path == SUPPLY_RESET_PATH {
        return (*method == Method::POST).then_some(HubRoute::ResetSupplyHealth);
    }
    if path == CREDENTIALS_PATH {
        return match *method {
            Method::GET | Method::HEAD => Some(HubRoute::ListCredentials),
            Method::POST => Some(HubRoute::CreateCredential),
            _ => None,
        };
    }
    if let Some(rest) = path.strip_prefix(CREDENTIALS_PREFIX) {
        if !rest.is_empty() && !rest.contains('/') {
            let credential_id = percent_decode_segment(rest)?;
            return match *method {
                Method::PATCH => Some(HubRoute::PatchCredential(credential_id)),
                Method::DELETE => Some(HubRoute::DeleteCredential(credential_id)),
                _ => None,
            };
        }
        return None;
    }
    if path == ITEMS_PATH {
        return match *method {
            Method::GET | Method::HEAD => Some(HubRoute::ListItems),
            Method::POST => Some(HubRoute::CreateItem),
            _ => None,
        };
    }
    if let Some(rest) = path.strip_prefix(ITEMS_PREFIX) {
        if let Some(id_seg) = rest.strip_suffix("/probe") {
            if !id_seg.is_empty() && !id_seg.contains('/') && *method == Method::POST {
                let item_id = percent_decode_segment(id_seg)?;
                return Some(HubRoute::ProbeItem(item_id));
            }
            return None;
        }
        if let Some(id_seg) = rest.strip_suffix("/files/read") {
            if !id_seg.is_empty() && !id_seg.contains('/') && *method == Method::POST {
                let item_id = percent_decode_segment(id_seg)?;
                return Some(HubRoute::FilesRead(item_id));
            }
            return None;
        }
        if let Some(id_seg) = rest.strip_suffix("/files/write") {
            if !id_seg.is_empty() && !id_seg.contains('/') && *method == Method::POST {
                let item_id = percent_decode_segment(id_seg)?;
                return Some(HubRoute::FilesWrite(item_id));
            }
            return None;
        }
        if let Some(id_seg) = rest.strip_suffix("/files/import-knowledge") {
            if !id_seg.is_empty() && !id_seg.contains('/') && *method == Method::POST {
                let item_id = percent_decode_segment(id_seg)?;
                return Some(HubRoute::FilesImportKnowledge(item_id));
            }
            return None;
        }
        if let Some(id_seg) = rest.strip_suffix("/files") {
            if !id_seg.is_empty()
                && !id_seg.contains('/')
                && matches!(*method, Method::GET | Method::HEAD)
            {
                let item_id = percent_decode_segment(id_seg)?;
                return Some(HubRoute::FilesList(item_id));
            }
            return None;
        }
        if !rest.is_empty() && !rest.contains('/') {
            let item_id = percent_decode_segment(rest)?;
            return match *method {
                Method::GET | Method::HEAD => Some(HubRoute::GetItem(item_id)),
                Method::PATCH => Some(HubRoute::PatchItem(item_id)),
                Method::DELETE => Some(HubRoute::DeleteItem(item_id)),
                _ => None,
            };
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(
        match_route(method, path),
        Some(
            HubRoute::CreateItem
                | HubRoute::PatchItem(_)
                | HubRoute::DeleteItem(_)
                | HubRoute::ProbeItem(_)
                | HubRoute::ProbeAll
                | HubRoute::FilesRead(_)
                | HubRoute::FilesWrite(_)
                | HubRoute::FilesImportKnowledge(_)
                | HubRoute::CreateCredential
                | HubRoute::PatchCredential(_)
                | HubRoute::DeleteCredential(_)
                | HubRoute::PutCharter
                | HubRoute::ResetSupplyHealth
        )
    )
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match match_route(method, path)? {
        HubRoute::Snapshot => {
            Some(handle_snapshot(routes, method, path, query, headers, principal, request_id).await)
        }
        HubRoute::Discover => {
            Some(handle_discover(routes, method, path, headers, principal, request_id).await)
        }
        HubRoute::ProbeAll => {
            Some(handle_probe_all(routes, method, path, principal, request_id).await)
        }
        HubRoute::ListItems => {
            Some(handle_list_items(routes, method, path, headers, principal, request_id).await)
        }
        HubRoute::CreateItem => Some(
            handle_create_item(routes, method, path, headers, body, principal, request_id).await,
        ),
        HubRoute::GetItem(item_id) => Some(
            handle_get_item(
                routes, method, path, &item_id, headers, principal, request_id,
            )
            .await,
        ),
        HubRoute::PatchItem(item_id) => Some(
            handle_patch_item(
                routes, method, path, &item_id, headers, body, principal, request_id,
            )
            .await,
        ),
        HubRoute::DeleteItem(item_id) => {
            Some(handle_delete_item(routes, method, path, &item_id, principal, request_id).await)
        }
        HubRoute::ProbeItem(item_id) => {
            Some(handle_probe_item(routes, method, path, &item_id, principal, request_id).await)
        }
        HubRoute::FilesList(item_id) => Some(
            cloud_ops::handle_files_list(
                routes, method, path, query, &item_id, headers, principal, request_id,
            )
            .await,
        ),
        HubRoute::FilesRead(item_id) => Some(
            cloud_ops::handle_files_read(
                routes, method, path, &item_id, headers, body, principal, request_id,
            )
            .await,
        ),
        HubRoute::FilesWrite(item_id) => Some(
            cloud_ops::handle_files_write(
                routes, method, path, &item_id, headers, body, principal, request_id,
            )
            .await,
        ),
        HubRoute::FilesImportKnowledge(item_id) => Some(
            cloud_ops::handle_files_import_knowledge(
                routes, method, path, &item_id, headers, body, principal, request_id,
            )
            .await,
        ),
        HubRoute::ListCredentials => Some(
            handle_list_credentials(routes, method, path, headers, principal, request_id).await,
        ),
        HubRoute::CreateCredential => Some(
            handle_create_credential(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        HubRoute::PatchCredential(cred_id) => Some(
            handle_patch_credential(
                routes, method, path, &cred_id, headers, body, principal, request_id,
            )
            .await,
        ),
        HubRoute::DeleteCredential(cred_id) => Some(
            handle_delete_credential(routes, method, path, query, &cred_id, principal, request_id)
                .await,
        ),
        HubRoute::GetCharter => Some(
            handle_get_charter(routes, method, path, query, headers, principal, request_id).await,
        ),
        HubRoute::PutCharter => Some(
            handle_put_charter(routes, method, path, headers, body, principal, request_id).await,
        ),
        HubRoute::ResetSupplyHealth => Some(
            handle_reset_supply_health(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
    }
}

pub(super) fn require_read_owner(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal.filter(|p| p.has_scope("capabilities"))) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    Ok(owner)
}

fn require_admin_owner_pub(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    require_admin_owner(method, path, principal, request_id)
}

pub(super) fn require_admin_owner(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if !principal.is_some_and(|p| p.has_scope(ADMIN_SCOPE)) {
        return Err(v4_forbidden(
            method,
            "Resource hub management requires administrator scope.",
            path,
            request_id,
        ));
    }
    Ok(owner)
}

pub(super) fn json_map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

pub(super) fn integrity_err(message: impl Into<String>) -> RouteStorageError {
    RouteStorageError::new("database_integrity", message.into(), false, None, None)
}

pub(super) fn parse_access_mode(raw: Option<&Value>) -> Result<Option<HubAccessMode>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "" => Ok(None),
            "read_only" | "ro" => Ok(Some(HubAccessMode::ReadOnly)),
            "read_write" | "rw" => Ok(Some(HubAccessMode::ReadWrite)),
            _ => Err("access_mode must be 'read_only' or 'read_write'.".to_owned()),
        },
        _ => Err("access_mode must be a string.".to_owned()),
    }
}

pub(super) fn parse_tags(raw: Option<&Value>) -> Result<Option<Vec<String>>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            let mut list = Vec::with_capacity(arr.len());
            for entry in arr {
                let Some(text) = entry.as_str() else {
                    return Err("tags must be an array of strings.".to_owned());
                };
                list.push(text.to_owned());
            }
            clean_tags(list).map(Some)
        }
        _ => Err("tags must be an array of strings.".to_owned()),
    }
}

pub(super) fn sanitize_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = url::Url::parse(trimmed) {
        if parsed.set_username("").is_ok()
            && parsed.set_password(None).is_ok()
            && parsed.host_str().is_some_and(|h| !h.is_empty())
        {
            return parsed.to_string();
        }
    }
    "[redacted-url]".to_owned()
}

pub(super) fn stat_home_disk(data_dir: &std::path::Path) -> Option<(f64, f64)> {
    #[cfg(unix)]
    {
        rustix::fs::statvfs(data_dir).ok().map(|stat| {
            let total = (stat.f_blocks as f64) * (stat.f_frsize as f64) / GIB;
            let free = (stat.f_bavail as f64) * (stat.f_frsize as f64) / GIB;
            (total, free)
        })
    }
    #[cfg(not(unix))]
    {
        let _ = data_dir;
        None
    }
}

pub(super) fn active_storage_backend() -> &'static str {
    let raw = std::env::var("TOFU_PERSONAL_STORAGE_BACKEND")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if raw == "sqlite" {
        "SQLite"
    } else {
        "TofuDB"
    }
}

pub(super) fn format_gib(val: f64) -> String {
    if val >= 1000.0 {
        format!("{:.1} TiB", val / 1024.0)
    } else if val >= 10.0 {
        format!("{:.0} GiB", val)
    } else {
        format!("{:.1} GiB", val)
    }
}

pub(super) fn map_fabric_health(health: tofu_resource_fabric::access::Health) -> HubHealthStatus {
    match health {
        tofu_resource_fabric::access::Health::Healthy => HubHealthStatus::Online,
        tofu_resource_fabric::access::Health::Degraded => HubHealthStatus::Degraded,
        tofu_resource_fabric::access::Health::Offline => HubHealthStatus::Offline,
        tofu_resource_fabric::access::Health::Unknown => HubHealthStatus::Ready,
    }
}
