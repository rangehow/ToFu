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

use super::fernet::seal_bound_secret;
use super::{
    browser, colab, devices, gdrive, mcp, now_millis, now_seconds, oauth, oauth_accounts,
    oauth_ext, parse_json_body, parse_query_pairs, percent_decode_segment, random_hex,
    remote_access, require_owner_id, tenant_id_str, v4_bad_request, v4_conditional_read_response,
    v4_conflict, v4_forbidden, v4_json_response, v4_not_found, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::auth::{AuthContext, ADMIN_SCOPE};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::time::Instant;
use tofu_resource_fabric::hub::{
    builtin_presets, clean_endpoint, clean_mount_path, clean_optional_text, clean_required_text,
    clean_subtype, clean_tags, filter_hub_items, is_http_probeable, summarize_hub, valid_item_id,
    CustomResourceRecord, HubAccessMode, HubActionHint, HubCategory, HubHealthStatus,
    HubHighlights, HubMetric, HubProbeSnapshot, HubResourceItem, HubSnapshot, HubSourceKind,
    HUB_CONTRACT, HUB_ITEMS_NAMESPACE, HUB_SECRET_PURPOSE, MAX_CUSTOM_ITEMS_PER_OWNER,
    MAX_NAME_LEN, MAX_NOTES_LEN, MAX_PROVIDER_LEN, MAX_REGION_LEN, MAX_SUBSCRIPTION_LEN,
};

const HUB_PATH: &str = "/api/v4/resources/hub";
const ITEMS_PATH: &str = "/api/v4/resources/hub/items";
const ITEMS_PREFIX: &str = "/api/v4/resources/hub/items/";
const ITEM_PAGE_LIMIT: usize = 256;
const GIB: f64 = (1u64 << 30) as f64;

const CREATE_FIELDS: &[&str] = &[
    "id",
    "category",
    "subtype",
    "name",
    "provider",
    "endpoint",
    "mount_path",
    "region",
    "access_mode",
    "linked_subscription",
    "tags",
    "notes",
    "enabled",
    "secret",
];

const PATCH_FIELDS: &[&str] = &[
    "category",
    "subtype",
    "name",
    "provider",
    "endpoint",
    "mount_path",
    "region",
    "access_mode",
    "linked_subscription",
    "tags",
    "notes",
    "enabled",
    "secret",
    "clear_secret",
    "expected_version",
];

enum HubRoute {
    Snapshot,
    ListItems,
    CreateItem,
    GetItem(String),
    PatchItem(String),
    DeleteItem(String),
    ProbeItem(String),
}

fn match_route(method: &Method, path: &str) -> Option<HubRoute> {
    if path == HUB_PATH {
        return matches!(*method, Method::GET | Method::HEAD).then_some(HubRoute::Snapshot);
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
        )
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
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
    }
}

fn require_read_owner(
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

fn require_admin_owner(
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

fn json_map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn integrity_err(message: impl Into<String>) -> RouteStorageError {
    RouteStorageError::new("database_integrity", message.into(), false, None, None)
}

async fn list_custom_records(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<Vec<(CustomResourceRecord, i64)>, RouteStorageError> {
    let prefix = format!("{owner}:");
    let mut after = String::new();
    let mut out = Vec::new();
    loop {
        let page = routes
            .query(
                "record.list",
                json_map(json!({
                    "namespace": HUB_ITEMS_NAMESPACE,
                    "prefix": prefix,
                    "after_key": after,
                    "limit": ITEM_PAGE_LIMIT,
                    "user_id": owner,
                })),
            )
            .await?;
        let rows = page
            .as_array()
            .ok_or_else(|| integrity_err("Invalid resource hub records page"))?;
        for row in rows {
            let key = row["key"].as_str().unwrap_or_default();
            after = key.to_owned();
            let version = row["version"].as_i64().unwrap_or(1);
            let record: CustomResourceRecord = match serde_json::from_value(row["value"].clone()) {
                Ok(parsed) => parsed,
                Err(_) => continue,
            };
            if key == CustomResourceRecord::storage_key(owner, &record.id) {
                out.push((record, version));
            }
        }
        if rows.len() < ITEM_PAGE_LIMIT {
            break;
        }
    }
    out.sort_by(|a, b| a.0.name.cmp(&b.0.name).then_with(|| a.0.id.cmp(&b.0.id)));
    Ok(out)
}

async fn get_custom_record(
    routes: &NativeRoutes,
    owner: i64,
    item_id: &str,
) -> Result<Option<(CustomResourceRecord, i64)>, RouteStorageError> {
    if !valid_item_id(item_id) {
        return Ok(None);
    }
    let key = CustomResourceRecord::storage_key(owner, item_id);
    let row = routes
        .query(
            "record.get",
            json_map(json!({
                "namespace": HUB_ITEMS_NAMESPACE,
                "key": key,
                "user_id": owner,
            })),
        )
        .await?;
    if row.is_null() {
        return Ok(None);
    }
    let version = row["version"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or_else(|| integrity_err("Invalid resource hub item revision"))?;
    let record: CustomResourceRecord = serde_json::from_value(row["value"].clone())
        .map_err(|_| integrity_err("Invalid resource hub item record"))?;
    Ok(Some((record, version)))
}

async fn put_custom_record(
    routes: &NativeRoutes,
    owner: i64,
    record: &CustomResourceRecord,
    expected_version: i64,
) -> Result<i64, RouteStorageError> {
    let key = CustomResourceRecord::storage_key(owner, &record.id);
    let suffix = random_hex(12).map_err(integrity_err)?;
    let receipt = routes
        .command(
            "record.put",
            json_map(json!({
                "namespace": HUB_ITEMS_NAMESPACE,
                "key": key,
                "user_id": owner,
                "expected_version": expected_version,
                "value": record,
            })),
            Some(format!("resource-hub-put:{suffix}")),
        )
        .await?;
    let version = receipt["version"]
        .as_i64()
        .filter(|v| *v > 0)
        .unwrap_or(expected_version + 1);
    routes.notify_devices_changed(owner);
    Ok(version)
}

async fn delete_custom_record(
    routes: &NativeRoutes,
    owner: i64,
    item_id: &str,
    expected_version: i64,
) -> Result<(), RouteStorageError> {
    let key = CustomResourceRecord::storage_key(owner, item_id);
    let suffix = random_hex(12).map_err(integrity_err)?;
    routes
        .command(
            "record.delete",
            json_map(json!({
                "namespace": HUB_ITEMS_NAMESPACE,
                "key": key,
                "user_id": owner,
                "expected_version": expected_version,
            })),
            Some(format!("resource-hub-del:{suffix}")),
        )
        .await?;
    routes.notify_devices_changed(owner);
    Ok(())
}

fn parse_access_mode(raw: Option<&Value>) -> Result<Option<HubAccessMode>, String> {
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

fn parse_tags(raw: Option<&Value>) -> Result<Option<Vec<String>>, String> {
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

fn sanitize_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = url::Url::parse(trimmed) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        return parsed.to_string();
    }
    trimmed.to_owned()
}

fn stat_home_disk(data_dir: &std::path::Path) -> Option<(f64, f64)> {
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

fn active_storage_backend() -> &'static str {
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

fn format_gib(val: f64) -> String {
    if val >= 1000.0 {
        format!("{:.1} TiB", val / 1024.0)
    } else if val >= 10.0 {
        format!("{:.0} GiB", val)
    } else {
        format!("{:.1} GiB", val)
    }
}

async fn load_routing_doc(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    owner: i64,
) -> Result<(i64, Map<String, Value>), RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert(
        "tenant_id".to_owned(),
        Value::String(tenant_id_str(principal)),
    );
    match routes.query("model_routing.get", payload).await? {
        Value::Object(row) => {
            let rev = row.get("revision").and_then(Value::as_i64).unwrap_or(0);
            let doc = row
                .get("document")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok((rev, doc))
        }
        _ => Ok((0, Map::new())),
    }
}

async fn handle_snapshot(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_read_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };

    let mut category_filter: Option<HubCategory> = None;
    let mut query_filter: Option<String> = None;
    for (k, v) in parse_query_pairs(query) {
        match k.as_str() {
            "category" if !v.trim().is_empty() && v.trim() != "all" => {
                match HubCategory::parse(&v) {
                    Some(cat) => category_filter = Some(cat),
                    None => {
                        return v4_bad_request(
                            method,
                            "Unknown resource hub category filter.",
                            path,
                            request_id,
                        );
                    }
                }
            }
            "q" if !v.trim().is_empty() => query_filter = Some(v),
            _ => {}
        }
    }

    let (fabric_res, custom_res, colab_res, gdrive_res, remote_res, browser_res, routing_res) = tokio::join!(
        devices::fabric::hub_resource_center(routes, owner),
        list_custom_records(routes, owner),
        colab::hub_summary(routes, owner),
        gdrive::hub_summary(routes, owner),
        remote_access::hub_summary(routes, owner),
        browser::bridge_status(routes, owner),
        load_routing_doc(routes, principal, owner),
    );

    let mut sources = BTreeMap::new();
    let mut items: Vec<HubResourceItem> = Vec::new();
    let mut highlights = HubHighlights::default();
    let mut aggregate_rev: i64 = 0;

    let home_disk = stat_home_disk(&routes.data_dir());
    let home_cpus = std::thread::available_parallelism()
        .ok()
        .map(|n| n.get())
        .unwrap_or(0);

    // 1. Fabric resource center (nodes, accelerators, workspaces, services, network resources)
    let mut has_home_node = false;
    match fabric_res {
        Ok(Ok((rev, center))) => {
            sources.insert("fabric".into(), "ok".into());
            aggregate_rev = aggregate_rev.saturating_add(rev);
            let node_names: BTreeMap<String, String> = center
                .nodes
                .iter()
                .map(|n| (n.id.to_string(), n.name.clone()))
                .collect();

            for node in &center.nodes {
                let node_id = node.id.to_string();
                let is_home = node_id == "home"
                    || node
                        .roles
                        .contains(&tofu_resource_fabric::domain::NodeRole::Home);
                if is_home {
                    has_home_node = true;
                }
                let mut metrics = Vec::new();
                if let Some(compute) = &node.compute {
                    if let Some(cores) = compute.cpu_cores {
                        metrics.push(HubMetric::text("CPU", format!("{cores}C")));
                    }
                    if let Some(ram) = compute.memory_gib {
                        metrics.push(HubMetric::text("RAM", format_gib(ram)));
                    }
                    for (idx, acc) in compute.accelerators.iter().enumerate() {
                        highlights.gpu_count += acc.count as usize;
                        let vram = acc
                            .memory_gib_per_device
                            .map(|g| format!(" · {}", format_gib(g)))
                            .unwrap_or_default();
                        let label = acc.model.as_deref().unwrap_or(&acc.kind);
                        metrics.push(
                            HubMetric::text("GPU", format!("{}× {label}", acc.count))
                                .with_tone("success"),
                        );
                        items.push(HubResourceItem {
                            id: format!("gpu:{node_id}:{idx}"),
                            category: HubCategory::Compute,
                            subtype: "gpu_accelerator".into(),
                            name: format!("{}× {label}", acc.count),
                            provider: Some(node.name.clone()),
                            status: if node.online {
                                HubHealthStatus::Online
                            } else {
                                HubHealthStatus::Offline
                            },
                            summary: format!("{}{vram}", acc.kind.to_uppercase()),
                            location: Some(node.name.clone()),
                            endpoint: None,
                            mount_path: None,
                            access_mode: None,
                            linked_subscription: None,
                            metrics: vec![HubMetric::text("Node", node.name.clone())],
                            tags: vec!["gpu".into(), acc.kind.to_ascii_lowercase()],
                            notes: None,
                            source: HubSourceKind::Fabric,
                            managed: false,
                            enabled: true,
                            has_secret: false,
                            version: None,
                            last_probe: None,
                            action: Some(HubActionHint {
                                kind: "observe_node".into(),
                                target: Some(node_id.clone()),
                            }),
                            meta: Some(json!({ "node_id": node_id })),
                        });
                    }
                } else if is_home && home_cpus > 0 {
                    metrics.push(HubMetric::text("CPU", format!("{home_cpus}C")));
                }

                let disk_pair = node
                    .storage
                    .as_ref()
                    .map(|s| (s.disk_total_gib, s.disk_free_gib))
                    .or(if is_home { home_disk } else { None });
                if let Some((total, free)) = disk_pair {
                    if total > 0.0 {
                        let used_ratio = ((total - free) / total).clamp(0.0, 1.0);
                        metrics.push(
                            HubMetric::text(
                                "Disk Free",
                                format!("{} / {}", format_gib(free), format_gib(total)),
                            )
                            .with_ratio(used_ratio),
                        );
                    }
                }

                let access_tags: Vec<String> = node
                    .access
                    .iter()
                    .map(|a| format!("{a:?}").to_ascii_lowercase())
                    .collect();
                let subtype = if is_home {
                    "home_host"
                } else if access_tags.iter().any(|t| t == "ssh") {
                    "ssh_host"
                } else if access_tags.iter().any(|t| t == "service") {
                    "service_node"
                } else {
                    "paired_node"
                };

                let mut summary_parts = vec![access_tags.join(" / ")];
                if !node.runtimes.is_empty() {
                    summary_parts.push(
                        node.runtimes
                            .iter()
                            .take(4)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", "),
                    );
                }

                items.push(HubResourceItem {
                    id: format!("node:{node_id}"),
                    category: HubCategory::Nodes,
                    subtype: subtype.into(),
                    name: node.name.clone(),
                    provider: Some(if is_home {
                        "Tofu Home".into()
                    } else {
                        "Tofu Fabric".into()
                    }),
                    status: if node.online {
                        HubHealthStatus::Online
                    } else {
                        HubHealthStatus::Offline
                    },
                    summary: summary_parts
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · "),
                    location: Some(node_id.clone()),
                    endpoint: None,
                    mount_path: None,
                    access_mode: None,
                    linked_subscription: None,
                    metrics,
                    tags: access_tags,
                    notes: None,
                    source: HubSourceKind::Fabric,
                    managed: false,
                    enabled: true,
                    has_secret: false,
                    version: None,
                    last_probe: None,
                    action: Some(HubActionHint {
                        kind: "open_device".into(),
                        target: Some(if is_home {
                            "self".into()
                        } else {
                            format!("node:{node_id}")
                        }),
                    }),
                    meta: Some(json!({
                        "node_id": node_id,
                        "is_home": is_home,
                        "runtimes": node.runtimes,
                    })),
                });

                for res in &node.resources {
                    if res.kind == tofu_resource_fabric::domain::ResourceKind::ModelService {
                        items.push(HubResourceItem {
                            id: format!("model_svc:{node_id}:{}", res.id),
                            category: HubCategory::Subscriptions,
                            subtype: "model_service".into(),
                            name: res.name.clone(),
                            provider: Some(node.name.clone()),
                            status: map_fabric_health(res.health),
                            summary: format!("Local / Cluster Model Service · {}", node.name),
                            location: Some(node.name.clone()),
                            endpoint: None,
                            mount_path: None,
                            access_mode: None,
                            linked_subscription: None,
                            metrics: vec![],
                            tags: res.capabilities.iter().cloned().collect(),
                            notes: None,
                            source: HubSourceKind::Fabric,
                            managed: false,
                            enabled: true,
                            has_secret: false,
                            version: None,
                            last_probe: None,
                            action: Some(HubActionHint {
                                kind: "ask_chat".into(),
                                target: Some(res.name.clone()),
                            }),
                            meta: None,
                        });
                    }
                }
            }

            // Workspaces
            for ws in &center.workspaces {
                highlights.workspaces += 1;
                let primary = ws
                    .bindings
                    .iter()
                    .find(|b| b.primary)
                    .or_else(|| ws.bindings.first());
                let locations: Vec<String> = ws
                    .bindings
                    .iter()
                    .map(|b| {
                        node_names
                            .get(&b.node_id.to_string())
                            .cloned()
                            .unwrap_or_else(|| b.node_id.to_string())
                    })
                    .collect();
                let rw = ws.bindings.iter().any(|b| {
                    matches!(
                        b.mode,
                        tofu_resource_fabric::workspace::WorkspaceMode::ReadWrite
                    )
                });
                let mut metrics = vec![HubMetric::text("Bindings", ws.bindings.len().to_string())];
                if !ws.requirements.runtimes.is_empty() {
                    let rt: Vec<&str> = ws
                        .requirements
                        .runtimes
                        .iter()
                        .map(String::as_str)
                        .collect();
                    metrics.push(HubMetric::text("Runtimes", rt.join(", ")));
                }
                items.push(HubResourceItem {
                    id: format!("workspace:{}", ws.id),
                    category: HubCategory::Storage,
                    subtype: "workspace".into(),
                    name: ws.name.clone(),
                    provider: Some("Tofu Workspace".into()),
                    status: HubHealthStatus::Online,
                    summary: format!("Distributed Workspace · {}", locations.join(", ")),
                    location: Some(locations.join(", ")),
                    endpoint: primary.filter(|b| !b.uri.is_empty()).map(|b| b.uri.clone()),
                    mount_path: None,
                    access_mode: Some(if rw {
                        HubAccessMode::ReadWrite
                    } else {
                        HubAccessMode::ReadOnly
                    }),
                    linked_subscription: None,
                    metrics,
                    tags: vec!["workspace".into()],
                    notes: None,
                    source: HubSourceKind::Fabric,
                    managed: false,
                    enabled: true,
                    has_secret: false,
                    version: None,
                    last_probe: None,
                    action: Some(HubActionHint {
                        kind: "ask_chat".into(),
                        target: primary
                            .filter(|b| !b.uri.is_empty())
                            .map(|b| b.uri.clone())
                            .or_else(|| Some(ws.name.clone())),
                    }),
                    meta: Some(json!({ "workspace_id": ws.id.to_string() })),
                });
            }

            // Network resources (named services & public web shares)
            for net in &center.network_resources {
                let online_providers = net.providers.iter().filter(|p| p.online).count();
                let status = if online_providers > 0 || !net.access.is_empty() {
                    HubHealthStatus::Online
                } else {
                    HubHealthStatus::Offline
                };
                items.push(HubResourceItem {
                    id: format!("network:{:?}:{}", net.kind, net.id).to_ascii_lowercase(),
                    category: HubCategory::Network,
                    subtype: format!("{:?}", net.kind).to_ascii_lowercase(),
                    name: net.name.clone(),
                    provider: Some("Tofu Network".into()),
                    status,
                    summary: if online_providers > 0 {
                        format!("{online_providers} online route(s)")
                    } else {
                        net.address.clone()
                    },
                    location: None,
                    endpoint: Some(net.address.clone()),
                    mount_path: None,
                    access_mode: None,
                    linked_subscription: None,
                    metrics: if online_providers > 0 {
                        vec![HubMetric::text("Providers", online_providers.to_string())]
                    } else {
                        vec![]
                    },
                    tags: vec!["fabric_network".into()],
                    notes: None,
                    source: HubSourceKind::Fabric,
                    managed: false,
                    enabled: true,
                    has_secret: false,
                    version: None,
                    last_probe: None,
                    action: Some(HubActionHint {
                        kind: "ask_chat".into(),
                        target: Some(net.address.clone()),
                    }),
                    meta: None,
                });
            }
        }
        Ok(Err(_)) | Err(_) => {
            sources.insert("fabric".into(), "degraded".into());
        }
    }

    if !has_home_node {
        let mut metrics = Vec::new();
        if home_cpus > 0 {
            metrics.push(HubMetric::text("CPU", format!("{home_cpus}C")));
        }
        if let Some((total, free)) = home_disk {
            if total > 0.0 {
                metrics.push(
                    HubMetric::text(
                        "Disk Free",
                        format!("{} / {}", format_gib(free), format_gib(total)),
                    )
                    .with_ratio(((total - free) / total).clamp(0.0, 1.0)),
                );
            }
        }
        items.push(HubResourceItem {
            id: "node:home".into(),
            category: HubCategory::Nodes,
            subtype: "home_host".into(),
            name: "Tofu Home".into(),
            provider: Some("Local Host".into()),
            status: HubHealthStatus::Online,
            summary: "Primary Tofu Home host".into(),
            location: Some("local".into()),
            endpoint: None,
            mount_path: None,
            access_mode: None,
            linked_subscription: None,
            metrics,
            tags: vec!["local".into(), "home".into()],
            notes: None,
            source: HubSourceKind::Fabric,
            managed: false,
            enabled: true,
            has_secret: false,
            version: None,
            last_probe: None,
            action: Some(HubActionHint {
                kind: "open_device".into(),
                target: Some("self".into()),
            }),
            meta: Some(json!({ "is_home": true })),
        });
    }

    // 2. Local Storage Engine capacity card (TofuDB / SQLite)
    {
        let backend = active_storage_backend();
        let mut metrics = vec![HubMetric::text("Engine", backend)];
        let summary = if let Some((total, free)) = home_disk {
            if total > 0.0 {
                let ratio = ((total - free) / total).clamp(0.0, 1.0);
                metrics.push(
                    HubMetric::text(
                        "Free",
                        format!("{} / {}", format_gib(free), format_gib(total)),
                    )
                    .with_ratio(ratio),
                );
                format!("{backend} · {} free", format_gib(free))
            } else {
                format!("{backend} local storage engine")
            }
        } else {
            format!("{backend} local storage engine")
        };
        items.push(HubResourceItem {
            id: "storage:home-engine".into(),
            category: HubCategory::Storage,
            subtype: "storage_engine".into(),
            name: format!("Home Storage ({backend})"),
            provider: Some("Tofu Home".into()),
            status: HubHealthStatus::Online,
            summary,
            location: Some("Tofu Home".into()),
            endpoint: None,
            mount_path: Some(routes.data_dir().to_string_lossy().into_owned()),
            access_mode: Some(HubAccessMode::ReadWrite),
            linked_subscription: None,
            metrics,
            tags: vec!["local".into(), "database".into()],
            notes: None,
            source: HubSourceKind::Database,
            managed: false,
            enabled: true,
            has_secret: false,
            version: None,
            last_probe: None,
            action: Some(HubActionHint {
                kind: "open_settings_tab".into(),
                target: Some("database".into()),
            }),
            meta: Some(json!({ "backend": backend })),
        });
        sources.insert("database".into(), "ok".into());
    }

    // 3. Google Colab / Gemini Managed Compute
    match colab_res {
        Ok(colab_state) => {
            sources.insert("colab".into(), "ok".into());
            highlights.colab_configured = colab_state.configured;
            highlights.colab_connected = colab_state.connected;
            let status = if colab_state.connected {
                HubHealthStatus::Online
            } else if colab_state.pending {
                HubHealthStatus::Attention
            } else if colab_state.configured {
                HubHealthStatus::Ready
            } else {
                HubHealthStatus::Unconfigured
            };
            let summary = if colab_state.connected && colab_state.ready_allocations > 0 {
                format!(
                    "Connected · {} ready runtime(s) · Agent can run GPU/Python directly",
                    colab_state.ready_allocations
                )
            } else if colab_state.connected {
                "Connected · Ready for 1-click GPU/TPU launch & direct Agent execution".into()
            } else if colab_state.pending {
                "Google OAuth authorization pending completion".into()
            } else if colab_state.configured {
                "OAuth client configured · Click to sign in with Google / Gemini".into()
            } else {
                "1-step UI setup for Google OAuth to unlock Gemini Colab GPU compute".into()
            };
            let mut metrics = Vec::new();
            metrics.push(HubMetric::text(
                "OAuth",
                if colab_state.connected {
                    "Connected"
                } else if colab_state.configured {
                    "Ready to Sign In"
                } else {
                    "Setup in UI"
                },
            ));
            metrics.push(HubMetric::text(
                "Runtime",
                if colab_state.ready_allocations > 0 {
                    format!("{} ready", colab_state.ready_allocations)
                } else {
                    "GPU / TPU".into()
                },
            ));
            items.push(HubResourceItem {
                id: "colab:managed".into(),
                category: HubCategory::Compute,
                subtype: "google_colab".into(),
                name: "Google Colab".into(),
                provider: Some("Google / Gemini".into()),
                status,
                summary,
                location: Some("Google Cloud".into()),
                endpoint: Some("https://colaboratory.googleapis.com".into()),
                mount_path: None,
                access_mode: None,
                linked_subscription: Some("Gemini / Colab".into()),
                metrics,
                tags: vec![
                    "colab".into(),
                    "gemini".into(),
                    "gpu".into(),
                    "cloud".into(),
                ],
                notes: None,
                source: HubSourceKind::Colab,
                managed: false,
                enabled: true,
                has_secret: colab_state.connected,
                version: None,
                last_probe: None,
                action: Some(HubActionHint {
                    kind: "open_colab".into(),
                    target: None,
                }),
                meta: Some(json!({
                    "configured": colab_state.configured,
                    "connected": colab_state.connected,
                    "pending": colab_state.pending,
                    "transport_available": colab_state.transport_available,
                    "ready_allocations": colab_state.ready_allocations,
                })),
            });
        }
        Err(_) => {
            sources.insert("colab".into(), "degraded".into());
        }
    }

    // 3b. Native Google Drive (OAuth2 + Drive API v3)
    match gdrive_res {
        Ok(gd) => {
            sources.insert("gdrive".into(), "ok".into());
            highlights.gdrive_configured = gd.configured;
            highlights.gdrive_connected = gd.connected;
            let status = if gd.connected {
                HubHealthStatus::Online
            } else if gd.pending {
                HubHealthStatus::Attention
            } else if gd.configured {
                HubHealthStatus::Ready
            } else {
                HubHealthStatus::Unconfigured
            };
            let summary = if gd.connected {
                match gd.account_email.as_deref() {
                    Some(email) => format!(
                        "Connected ({email}) · Direct Drive API v3 · Agent can browse, read & write files"
                    ),
                    None => {
                        "Connected · Direct Drive API v3 · Agent can browse, read & write files"
                            .into()
                    }
                }
            } else if gd.pending {
                "Google Drive OAuth authorization pending completion".into()
            } else if gd.configured {
                "OAuth client configured · Click to sign in with Google Drive".into()
            } else {
                "Native Google Drive OAuth (no rclone/FUSE required) · Reuse Colab OAuth or paste JSON".into()
            };
            let mut metrics = vec![
                HubMetric::text(
                    "OAuth",
                    if gd.connected {
                        "Connected"
                    } else if gd.configured {
                        "Ready to Sign In"
                    } else {
                        "Setup in UI"
                    },
                ),
                HubMetric::text("Access", gd.access_scope.as_str()),
            ];
            if let (Some(used), Some(limit)) = (gd.storage_usage_bytes, gd.storage_limit_bytes) {
                if limit > 0 {
                    let used_gib = (used as f64) / GIB;
                    let limit_gib = (limit as f64) / GIB;
                    let ratio = (used as f64 / limit as f64).clamp(0.0, 1.0);
                    metrics.push(
                        HubMetric::text(
                            "Storage",
                            format!("{} / {}", format_gib(used_gib), format_gib(limit_gib)),
                        )
                        .with_ratio(ratio),
                    );
                }
            }
            items.push(HubResourceItem {
                id: "gdrive:managed".into(),
                category: HubCategory::Storage,
                subtype: "google_drive".into(),
                name: "Google Drive".into(),
                provider: Some(
                    gd.account_email
                        .clone()
                        .unwrap_or_else(|| "Google One / Drive API".into()),
                ),
                status,
                summary,
                location: Some("Google Cloud".into()),
                endpoint: Some("https://www.googleapis.com/drive/v3".into()),
                mount_path: None,
                access_mode: Some(match gd.access_scope {
                    tofu_resource_fabric::gdrive::DriveAccessScope::ReadOnly => {
                        HubAccessMode::ReadOnly
                    }
                    tofu_resource_fabric::gdrive::DriveAccessScope::ReadWrite => {
                        HubAccessMode::ReadWrite
                    }
                }),
                linked_subscription: Some("Google One / Gemini".into()),
                metrics,
                tags: vec![
                    "gdrive".into(),
                    "google".into(),
                    "drive".into(),
                    "cloud".into(),
                ],
                notes: None,
                source: HubSourceKind::GoogleDrive,
                managed: false,
                enabled: true,
                has_secret: gd.connected,
                version: None,
                last_probe: None,
                action: Some(HubActionHint {
                    kind: "open_gdrive".into(),
                    target: None,
                }),
                meta: Some(json!({
                    "configured": gd.configured,
                    "connected": gd.connected,
                    "account_email": gd.account_email,
                    "access_scope": gd.access_scope.as_str(),
                })),
            });
        }
        Err(_) => {
            sources.insert("gdrive".into(), "degraded".into());
        }
    }

    // 3c. Public Remote Access & Mobile QR Connect (Cloudflare Tunnel / Tailscale / FRP)
    match remote_res {
        Ok(ra) => {
            sources.insert("remote_access".into(), "ok".into());
            highlights.remote_access_active = ra.active;
            highlights.remote_access_url = ra.public_url.clone();
            let status = match ra.state {
                tofu_resource_fabric::remote_access::TunnelState::Running
                    if ra.public_url.is_some() =>
                {
                    HubHealthStatus::Online
                }
                tofu_resource_fabric::remote_access::TunnelState::Starting => {
                    HubHealthStatus::Attention
                }
                tofu_resource_fabric::remote_access::TunnelState::Error => {
                    HubHealthStatus::Degraded
                }
                _ => HubHealthStatus::Ready,
            };
            let summary = if ra.active {
                "Public HTTPS tunnel active · Auth enforced · Scan QR on phone or laptop to connect"
                    .into()
            } else if ra.state == tofu_resource_fabric::remote_access::TunnelState::Starting {
                "Starting outbound tunnel and negotiating public HTTPS URL…".into()
            } else if ra.cloudflared_installed {
                "1-click Cloudflare Tunnel / Tailscale / FRP for phone & external laptop access"
                    .into()
            } else {
                "Auto-install cloudflared or connect Tailscale/FRP for instant phone QR login"
                    .into()
            };
            let metrics = vec![
                HubMetric::text("Provider", ra.provider.as_str()),
                HubMetric::text("Security", "Token Enforced").with_tone("success"),
            ];
            items.push(HubResourceItem {
                id: "network:remote-access".into(),
                category: HubCategory::Network,
                subtype: "remote_access".into(),
                name: "Public Link & Mobile Connect".into(),
                provider: Some("Cloudflare Tunnel / Tailscale / FRP".into()),
                status,
                summary,
                location: Some("Outbound Tunnel".into()),
                endpoint: ra.public_url.clone(),
                mount_path: None,
                access_mode: None,
                linked_subscription: None,
                metrics,
                tags: vec![
                    "mobile".into(),
                    "phone".into(),
                    "tunnel".into(),
                    "public".into(),
                    "qr".into(),
                ],
                notes: None,
                source: HubSourceKind::RemoteAccess,
                managed: false,
                enabled: true,
                has_secret: false,
                version: None,
                last_probe: None,
                action: Some(HubActionHint {
                    kind: "open_remote_access".into(),
                    target: None,
                }),
                meta: Some(json!({
                    "active": ra.active,
                    "provider": ra.provider.as_str(),
                    "cloudflared_installed": ra.cloudflared_installed,
                    "tailscale_running": ra.tailscale_running,
                })),
            });
        }
        Err(_) => {
            sources.insert("remote_access".into(), "degraded".into());
        }
    }

    // 4. Connected Browser Extensions
    match browser_res {
        Ok(val) => {
            sources.insert("browser".into(), "ok".into());
            if let Some(clients) = val.get("clients").and_then(Value::as_array) {
                for client in clients {
                    highlights.browsers += 1;
                    let cid = client
                        .get("client_id")
                        .and_then(Value::as_str)
                        .unwrap_or("browser");
                    let name = client
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Browser Extension");
                    let profile = client
                        .get("profile")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let display = match profile {
                        Some(p) => format!("{name} · {p}"),
                        None => name.to_owned(),
                    };
                    let caps: Vec<String> = client
                        .get("capabilities")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    items.push(HubResourceItem {
                        id: format!("browser:{cid}"),
                        category: HubCategory::Nodes,
                        subtype: "browser_extension".into(),
                        name: display,
                        provider: Some("Browser Bridge".into()),
                        status: HubHealthStatus::Online,
                        summary: if caps.is_empty() {
                            "Live browser session".into()
                        } else {
                            format!("Capabilities: {}", caps.join(", "))
                        },
                        location: Some("Extension".into()),
                        endpoint: None,
                        mount_path: None,
                        access_mode: None,
                        linked_subscription: None,
                        metrics: client
                            .get("ext_version")
                            .and_then(Value::as_str)
                            .map(|v| vec![HubMetric::text("Version", v)])
                            .unwrap_or_default(),
                        tags: vec!["browser".into()],
                        notes: None,
                        source: HubSourceKind::Browser,
                        managed: false,
                        enabled: true,
                        has_secret: false,
                        version: None,
                        last_probe: None,
                        action: Some(HubActionHint {
                            kind: "open_device".into(),
                            target: Some(format!("browser:{cid}")),
                        }),
                        meta: None,
                    });
                }
            }
        }
        Err(_) => {
            sources.insert("browser".into(), "degraded".into());
        }
    }

    // 5. Network Proxies & Bypass config (secrets stripped)
    {
        let saved = tofu_core_utils::server_config::read_saved(&routes.config_dir());
        let bypass_count = saved
            .get("proxy_bypass_domains")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        if let Some(pool) = saved.get("proxy_pool").and_then(Value::as_array) {
            for (idx, entry) in pool.iter().enumerate() {
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                let url_raw = obj.get("url").and_then(Value::as_str).unwrap_or("");
                if url_raw.trim().is_empty() {
                    continue;
                }
                highlights.proxies += 1;
                let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Proxy Route");
                let scope = obj.get("scope").and_then(Value::as_str).unwrap_or("global");
                let clean_url = sanitize_proxy_url(url_raw);
                let id_seg = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("pool-{idx}"));
                let mut metrics = vec![HubMetric::text("Scope", scope)];
                if bypass_count > 0 {
                    metrics.push(HubMetric::text("Bypass", format!("{bypass_count} domains")));
                }
                items.push(HubResourceItem {
                    id: format!("proxy:{id_seg}"),
                    category: HubCategory::Network,
                    subtype: "proxy_pool".into(),
                    name: name.to_owned(),
                    provider: Some("Outbound Proxy".into()),
                    status: if enabled {
                        HubHealthStatus::Online
                    } else {
                        HubHealthStatus::Offline
                    },
                    summary: format!("Proxy · {scope}"),
                    location: Some(scope.to_owned()),
                    endpoint: Some(clean_url),
                    mount_path: None,
                    access_mode: None,
                    linked_subscription: None,
                    metrics,
                    tags: vec!["proxy".into(), "network".into()],
                    notes: None,
                    source: HubSourceKind::NetworkConfig,
                    managed: false,
                    enabled,
                    has_secret: obj
                        .get("password")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty()),
                    version: None,
                    last_probe: None,
                    action: Some(HubActionHint {
                        kind: "open_settings_tab".into(),
                        target: Some("network".into()),
                    }),
                    meta: None,
                });
            }
        } else if let Some(cfg) = saved.get("proxy_config").and_then(Value::as_object) {
            let url_raw = cfg
                .get("url")
                .or_else(|| cfg.get("https_proxy"))
                .or_else(|| cfg.get("http_proxy"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !url_raw.trim().is_empty() {
                highlights.proxies += 1;
                items.push(HubResourceItem {
                    id: "proxy:default".into(),
                    category: HubCategory::Network,
                    subtype: "proxy_pool".into(),
                    name: "Default Outbound Proxy".into(),
                    provider: Some("Outbound Proxy".into()),
                    status: HubHealthStatus::Online,
                    summary: "Server outbound proxy".into(),
                    location: Some("global".into()),
                    endpoint: Some(sanitize_proxy_url(url_raw)),
                    mount_path: None,
                    access_mode: None,
                    linked_subscription: None,
                    metrics: if bypass_count > 0 {
                        vec![HubMetric::text("Bypass", format!("{bypass_count} domains"))]
                    } else {
                        vec![]
                    },
                    tags: vec!["proxy".into(), "network".into()],
                    notes: None,
                    source: HubSourceKind::NetworkConfig,
                    managed: false,
                    enabled: true,
                    has_secret: false,
                    version: None,
                    last_probe: None,
                    action: Some(HubActionHint {
                        kind: "open_settings_tab".into(),
                        target: Some("network".into()),
                    }),
                    meta: None,
                });
            }
        }
        sources.insert("network_config".into(), "ok".into());
    }

    // 6. Model Providers & OAuth Subscriptions (including Gemini / Antigravity / Claude / Codex)
    match routing_res {
        Ok((rev, doc)) => {
            sources.insert("subscriptions".into(), "ok".into());
            aggregate_rev = aggregate_rev.saturating_add(rev);

            let mut oauth_tokens = Map::new();
            if let Some(auth_ctx) = principal {
                if let Some(status) =
                    oauth_ext::owned_host_codex_status(routes, owner, auth_ctx).await
                {
                    oauth_tokens.insert("codex".to_owned(), json!({"expire": status["expire"]}));
                }
            }
            let routing_val = json!({"document": doc});
            let personal_cli = principal
                .is_some_and(|ctx| oauth::supports_antigravity(routes, ctx))
                && tofu_oauth::antigravity::verified_account(&routing_val).is_some();
            let directory = tofu_oauth::accounts::project_directory(
                &routing_val["document"],
                rev,
                oauth_accounts::all_specs(),
                &oauth_tokens,
                0,
                personal_cli,
                now_seconds(),
            );
            if let Some(subs) = directory.get("subscriptions").and_then(Value::as_array) {
                for sub in subs {
                    let connected = sub
                        .get("connected")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let account_count = sub
                        .get("account_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if !connected && account_count == 0 {
                        continue;
                    }
                    highlights.subscriptions += 1;
                    let pid = sub
                        .get("provider_id")
                        .and_then(Value::as_str)
                        .unwrap_or("sub");
                    let name = sub.get("name").and_then(Value::as_str).unwrap_or(pid);
                    let brand = sub.get("brand").and_then(Value::as_str).unwrap_or(pid);
                    items.push(HubResourceItem {
                        id: format!("sub:{pid}"),
                        category: HubCategory::Subscriptions,
                        subtype: "oauth_subscription".into(),
                        name: name.to_owned(),
                        provider: Some(brand.to_owned()),
                        status: if connected {
                            HubHealthStatus::Online
                        } else {
                            HubHealthStatus::Attention
                        },
                        summary: format!(
                            "{} · {} account(s)",
                            if connected {
                                "Connected"
                            } else {
                                "Needs re-auth"
                            },
                            account_count.max(u64::from(connected))
                        ),
                        location: None,
                        endpoint: None,
                        mount_path: None,
                        access_mode: None,
                        linked_subscription: Some(name.to_owned()),
                        metrics: vec![HubMetric::text(
                            "Accounts",
                            account_count.max(u64::from(connected)).to_string(),
                        )],
                        tags: vec!["subscription".into(), brand.to_ascii_lowercase()],
                        notes: None,
                        source: HubSourceKind::OAuth,
                        managed: false,
                        enabled: true,
                        has_secret: true,
                        version: None,
                        last_probe: None,
                        action: Some(HubActionHint {
                            kind: "open_settings_tab".into(),
                            target: Some("subscriptions".into()),
                        }),
                        meta: Some(json!({ "provider_id": pid })),
                    });
                }
            }

            if let Some(providers) = routing_val["document"]
                .get("providers")
                .and_then(Value::as_object)
            {
                for (pid, pval) in providers {
                    let Some(pobj) = pval.as_object() else {
                        continue;
                    };
                    let enabled = pobj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                    if !enabled {
                        continue;
                    }
                    highlights.model_providers += 1;
                    let name = pobj
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(pid);
                    let base_url = pobj
                        .get("base_url")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(sanitize_proxy_url);
                    let model_count = pobj
                        .get("models")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                        .unwrap_or(0);
                    items.push(HubResourceItem {
                        id: format!("provider:{pid}"),
                        category: HubCategory::Subscriptions,
                        subtype: "model_provider".into(),
                        name: name.to_owned(),
                        provider: Some("Model API".into()),
                        status: HubHealthStatus::Online,
                        summary: if model_count > 0 {
                            format!("{model_count} model(s) configured")
                        } else {
                            "Configured LLM provider".into()
                        },
                        location: None,
                        endpoint: base_url,
                        mount_path: None,
                        access_mode: None,
                        linked_subscription: None,
                        metrics: if model_count > 0 {
                            vec![HubMetric::text("Models", model_count.to_string())]
                        } else {
                            vec![]
                        },
                        tags: vec!["provider".into(), "llm".into()],
                        notes: None,
                        source: HubSourceKind::Providers,
                        managed: false,
                        enabled: true,
                        has_secret: true,
                        version: None,
                        last_probe: None,
                        action: Some(HubActionHint {
                            kind: "open_settings_tab".into(),
                            target: Some("api".into()),
                        }),
                        meta: Some(json!({ "provider_id": pid })),
                    });
                }
            }
        }
        Err(_) => {
            sources.insert("subscriptions".into(), "degraded".into());
        }
    }

    // 7. MCP Connectors (including cloud drive / external tool MCPs)
    if let Some(mcp_cfg) = mcp::load_config(routes, owner) {
        sources.insert("mcp".into(), "ok".into());
        for (name, val) in &mcp_cfg {
            let Some(obj) = val.as_object() else {
                continue;
            };
            highlights.mcp_servers += 1;
            let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let transport = obj
                .get("transport")
                .and_then(Value::as_str)
                .unwrap_or("stdio");
            let desc = obj
                .get("description")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            items.push(HubResourceItem {
                id: format!("mcp:{name}"),
                category: HubCategory::Subscriptions,
                subtype: "mcp_server".into(),
                name: name.clone(),
                provider: Some("MCP Connector".into()),
                status: if enabled {
                    HubHealthStatus::Ready
                } else {
                    HubHealthStatus::Offline
                },
                summary: desc
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("MCP ({transport})")),
                location: Some(transport.to_owned()),
                endpoint: None,
                mount_path: None,
                access_mode: None,
                linked_subscription: None,
                metrics: vec![HubMetric::text("Transport", transport)],
                tags: vec!["mcp".into(), transport.to_ascii_lowercase()],
                notes: None,
                source: HubSourceKind::Mcp,
                managed: false,
                enabled,
                has_secret: false,
                version: None,
                last_probe: None,
                action: Some(HubActionHint {
                    kind: "open_settings_tab".into(),
                    target: Some("mcp".into()),
                }),
                meta: None,
            });
        }
    }

    // 8. Owner-registered custom resources (Cloud Drives, S3/OSS, WebDAV, Google Drive, Rclone, Cloud Compute, Custom Network)
    match custom_res {
        Ok(records) => {
            sources.insert("cloud_registry".into(), "ok".into());
            for (record, version) in records {
                aggregate_rev = aggregate_rev.saturating_add(version);
                items.push(record.to_hub_item(version));
            }
        }
        Err(_) => {
            sources.insert("cloud_registry".into(), "degraded".into());
        }
    }

    // Compute summary on the full unfiltered inventory so pillar counts remain truthful
    let summary = summarize_hub(&items, highlights);
    let filtered = filter_hub_items(items, category_filter, query_filter.as_deref());
    let can_manage = principal.is_some_and(|p| p.has_scope(ADMIN_SCOPE));

    let snapshot = HubSnapshot {
        schema: HUB_CONTRACT.into(),
        generated_at_ms: now_millis(),
        rev: aggregate_rev,
        can_manage,
        summary,
        sources,
        items: filtered,
        presets: builtin_presets(),
    };
    let value = serde_json::to_value(snapshot).unwrap_or_else(|_| json!({}));
    v4_conditional_read_response(method, headers, &value, request_id)
}

async fn handle_list_items(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_read_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let records = match list_custom_records(routes, owner).await {
        Ok(records) => records,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let items: Vec<HubResourceItem> = records
        .into_iter()
        .map(|(record, version)| record.to_hub_item(version))
        .collect();
    let payload = json!({ "items": items });
    v4_conditional_read_response(method, headers, &payload, request_id)
}

async fn handle_get_item(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_read_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let found = match get_custom_record(routes, owner, item_id).await {
        Ok(found) => found,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((record, version)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    let value = json!({ "item": record.to_hub_item(version) });
    v4_conditional_read_response(method, headers, &value, request_id)
}

#[allow(clippy::too_many_arguments)]
async fn handle_create_item(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_admin_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let payload = match parse_json_body(body, headers, true, true, Some(CREATE_FIELDS)) {
        Ok(val) => val,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };

    let existing = match list_custom_records(routes, owner).await {
        Ok(list) => list,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    if existing.len() >= MAX_CUSTOM_ITEMS_PER_OWNER {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "resource_hub_limit_reached",
            "Maximum custom resource count reached for this owner.",
            path,
            request_id,
        );
    }

    let category = match payload
        .get("category")
        .and_then(Value::as_str)
        .and_then(HubCategory::parse)
    {
        Some(cat) => cat,
        None => {
            return v4_bad_request(
                method,
                "category must be one of nodes, compute, network, storage, subscriptions.",
                path,
                request_id,
            )
        }
    };
    let subtype = match clean_subtype(
        payload
            .get("subtype")
            .and_then(Value::as_str)
            .unwrap_or("custom"),
    ) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let name = match clean_required_text(
        "name",
        payload.get("name").and_then(Value::as_str).unwrap_or(""),
        MAX_NAME_LEN,
    ) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let provider = match clean_optional_text(
        "provider",
        payload.get("provider").and_then(Value::as_str),
        MAX_PROVIDER_LEN,
    ) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let endpoint = match clean_endpoint(payload.get("endpoint").and_then(Value::as_str)) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let mount_path = match clean_mount_path(payload.get("mount_path").and_then(Value::as_str)) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let region = match clean_optional_text(
        "region",
        payload.get("region").and_then(Value::as_str),
        MAX_REGION_LEN,
    ) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let linked_subscription = match clean_optional_text(
        "linked_subscription",
        payload.get("linked_subscription").and_then(Value::as_str),
        MAX_SUBSCRIPTION_LEN,
    ) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let notes = match clean_optional_text(
        "notes",
        payload.get("notes").and_then(Value::as_str),
        MAX_NOTES_LEN,
    ) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let access_mode = match parse_access_mode(payload.get("access_mode")) {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let tags = match parse_tags(payload.get("tags")) {
        Ok(v) => v.unwrap_or_default(),
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let id = if let Some(explicit) = payload.get("id").and_then(Value::as_str) {
        let trimmed = explicit.trim().to_ascii_lowercase();
        if !valid_item_id(&trimmed) {
            return v4_bad_request(
                method,
                "id must be 2..=64 lowercase alphanumeric characters, '-', '_' or '.'.",
                path,
                request_id,
            );
        }
        trimmed
    } else {
        match random_hex(8) {
            Ok(hex) => format!("res-{hex}"),
            Err(_) => {
                return v4_problem_with_code(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "resource_id_unavailable",
                    "Could not generate resource identifier.",
                    path,
                    request_id,
                )
            }
        }
    };

    if existing.iter().any(|(r, _)| r.id == id) {
        return v4_conflict(
            method,
            "A resource with this id already exists.",
            path,
            request_id,
        );
    }

    let sealed_secret = match payload.get("secret").and_then(Value::as_str) {
        Some(secret) if !secret.is_empty() => {
            match seal_bound_secret(&routes.config_dir(), secret, HUB_SECRET_PURPOSE, owner, &id) {
                Ok(sealed) => Some(sealed),
                Err(_) => {
                    return v4_problem_with_code(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "secret_seal_failed",
                        "Could not encrypt resource credential.",
                        path,
                        request_id,
                    )
                }
            }
        }
        _ => None,
    };

    let now = now_millis();
    let record = CustomResourceRecord {
        id,
        category,
        subtype,
        name,
        provider,
        endpoint,
        mount_path,
        region,
        access_mode,
        linked_subscription,
        tags,
        notes,
        enabled,
        sealed_secret,
        last_probe: None,
        created_at_ms: now,
        updated_at_ms: now,
    };

    let version = match put_custom_record(routes, owner, &record, 0).await {
        Ok(ver) => ver,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({ "item": record.to_hub_item(version) }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_patch_item(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_admin_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let payload = match parse_json_body(body, headers, true, true, Some(PATCH_FIELDS)) {
        Ok(val) => val,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let found = match get_custom_record(routes, owner, item_id).await {
        Ok(found) => found,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((mut record, current_version)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    if let Some(expected) = payload.get("expected_version").and_then(Value::as_i64) {
        if expected != current_version {
            return v4_conflict(
                method,
                "Resource item was modified concurrently; refresh and retry.",
                path,
                request_id,
            );
        }
    }

    if let Some(cat_raw) = payload.get("category").and_then(Value::as_str) {
        match HubCategory::parse(cat_raw) {
            Some(cat) => record.category = cat,
            None => return v4_bad_request(method, "Invalid category.", path, request_id),
        }
    }
    if let Some(sub_raw) = payload.get("subtype").and_then(Value::as_str) {
        match clean_subtype(sub_raw) {
            Ok(v) => record.subtype = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if let Some(name_raw) = payload.get("name").and_then(Value::as_str) {
        match clean_required_text("name", name_raw, MAX_NAME_LEN) {
            Ok(v) => record.name = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("provider") {
        match clean_optional_text(
            "provider",
            payload.get("provider").and_then(Value::as_str),
            MAX_PROVIDER_LEN,
        ) {
            Ok(v) => record.provider = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("endpoint") {
        match clean_endpoint(payload.get("endpoint").and_then(Value::as_str)) {
            Ok(v) => record.endpoint = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("mount_path") {
        match clean_mount_path(payload.get("mount_path").and_then(Value::as_str)) {
            Ok(v) => record.mount_path = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("region") {
        match clean_optional_text(
            "region",
            payload.get("region").and_then(Value::as_str),
            MAX_REGION_LEN,
        ) {
            Ok(v) => record.region = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("linked_subscription") {
        match clean_optional_text(
            "linked_subscription",
            payload.get("linked_subscription").and_then(Value::as_str),
            MAX_SUBSCRIPTION_LEN,
        ) {
            Ok(v) => record.linked_subscription = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("notes") {
        match clean_optional_text(
            "notes",
            payload.get("notes").and_then(Value::as_str),
            MAX_NOTES_LEN,
        ) {
            Ok(v) => record.notes = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("access_mode") {
        match parse_access_mode(payload.get("access_mode")) {
            Ok(v) => record.access_mode = v,
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if payload.contains_key("tags") {
        match parse_tags(payload.get("tags")) {
            Ok(v) => record.tags = v.unwrap_or_default(),
            Err(msg) => return v4_bad_request(method, &msg, path, request_id),
        }
    }
    if let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) {
        record.enabled = enabled;
    }
    if payload.get("clear_secret").and_then(Value::as_bool) == Some(true) {
        record.sealed_secret = None;
    } else if let Some(secret) = payload.get("secret").and_then(Value::as_str) {
        if !secret.is_empty() {
            match seal_bound_secret(
                &routes.config_dir(),
                secret,
                HUB_SECRET_PURPOSE,
                owner,
                &record.id,
            ) {
                Ok(sealed) => record.sealed_secret = Some(sealed),
                Err(_) => {
                    return v4_problem_with_code(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "secret_seal_failed",
                        "Could not encrypt resource credential.",
                        path,
                        request_id,
                    )
                }
            }
        }
    }

    record.updated_at_ms = now_millis();
    let version = match put_custom_record(routes, owner, &record, current_version).await {
        Ok(ver) => ver,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "item": record.to_hub_item(version) }),
        request_id,
    )
}

async fn handle_delete_item(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_admin_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let found = match get_custom_record(routes, owner, item_id).await {
        Ok(found) => found,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((_, version)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };
    if let Err(err) = delete_custom_record(routes, owner, item_id, version).await {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "deleted": true, "id": item_id }),
        request_id,
    )
}

async fn handle_probe_item(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_admin_owner(method, path, principal, request_id) {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };
    let found = match get_custom_record(routes, owner, item_id).await {
        Ok(found) => found,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((mut record, version)) = found else {
        return v4_not_found(method, "Resource item not found.", path, request_id);
    };

    let started = Instant::now();
    let probe = if let Some(endpoint) = record.endpoint.as_deref().filter(|e| is_http_probeable(e))
    {
        if let Some(probe_port) = &routes.resource_endpoint_probe {
            match probe_port.status(owner as u64, endpoint).await {
                Ok(code) => {
                    let status = if code.is_success() || code.is_redirection() {
                        HubHealthStatus::Online
                    } else if code == StatusCode::UNAUTHORIZED || code == StatusCode::FORBIDDEN {
                        HubHealthStatus::Attention
                    } else {
                        HubHealthStatus::Degraded
                    };
                    HubProbeSnapshot {
                        status,
                        probed_at_ms: now_millis(),
                        latency_ms: Some(started.elapsed().as_millis() as u64),
                        http_status: Some(code.as_u16()),
                        detail: Some(format!("HTTP {}", code.as_u16())),
                    }
                }
                Err(_) => HubProbeSnapshot {
                    status: HubHealthStatus::Offline,
                    probed_at_ms: now_millis(),
                    latency_ms: Some(started.elapsed().as_millis() as u64),
                    http_status: None,
                    detail: Some("Endpoint unreachable via Home network".into()),
                },
            }
        } else {
            HubProbeSnapshot {
                status: HubHealthStatus::Ready,
                probed_at_ms: now_millis(),
                latency_ms: None,
                http_status: None,
                detail: Some("HTTP endpoint probe port unavailable on this host".into()),
            }
        }
    } else if let Some(mount) = record.mount_path.as_deref() {
        match tokio::fs::metadata(mount).await {
            Ok(meta) if meta.is_dir() => HubProbeSnapshot {
                status: HubHealthStatus::Online,
                probed_at_ms: now_millis(),
                latency_ms: Some(started.elapsed().as_millis() as u64),
                http_status: None,
                detail: Some("Mounted directory reachable".into()),
            },
            Ok(_) => HubProbeSnapshot {
                status: HubHealthStatus::Degraded,
                probed_at_ms: now_millis(),
                latency_ms: Some(started.elapsed().as_millis() as u64),
                http_status: None,
                detail: Some("Mount path exists but is not a directory".into()),
            },
            Err(_) => HubProbeSnapshot {
                status: HubHealthStatus::Offline,
                probed_at_ms: now_millis(),
                latency_ms: Some(started.elapsed().as_millis() as u64),
                http_status: None,
                detail: Some("Mount path not currently mounted or accessible".into()),
            },
        }
    } else {
        HubProbeSnapshot {
            status: HubHealthStatus::Ready,
            probed_at_ms: now_millis(),
            latency_ms: None,
            http_status: None,
            detail: Some(
                "Registered logical resource (no HTTP endpoint or local mount to probe)".into(),
            ),
        }
    };

    record.last_probe = Some(probe.clone());
    record.updated_at_ms = now_millis();
    let new_version = match put_custom_record(routes, owner, &record, version).await {
        Ok(ver) => ver,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "item": record.to_hub_item(new_version), "probe": probe }),
        request_id,
    )
}

fn map_fabric_health(health: tofu_resource_fabric::access::Health) -> HubHealthStatus {
    match health {
        tofu_resource_fabric::access::Health::Healthy => HubHealthStatus::Online,
        tofu_resource_fabric::access::Health::Degraded => HubHealthStatus::Degraded,
        tofu_resource_fabric::access::Health::Offline => HubHealthStatus::Offline,
        tofu_resource_fabric::access::Health::Unknown => HubHealthStatus::Ready,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_matcher_claims_exact_hub_paths() {
        assert!(matches!(
            match_route(&Method::GET, "/api/v4/resources/hub"),
            Some(HubRoute::Snapshot)
        ));
        assert!(matches!(
            match_route(&Method::POST, "/api/v4/resources/hub/items"),
            Some(HubRoute::CreateItem)
        ));
        assert!(matches!(
            match_route(&Method::PATCH, "/api/v4/resources/hub/items/gdrive-1"),
            Some(HubRoute::PatchItem(id)) if id == "gdrive-1"
        ));
        assert!(matches!(
            match_route(&Method::DELETE, "/api/v4/resources/hub/items/gdrive-1"),
            Some(HubRoute::DeleteItem(id)) if id == "gdrive-1"
        ));
        assert!(matches!(
            match_route(&Method::POST, "/api/v4/resources/hub/items/gdrive-1/probe"),
            Some(HubRoute::ProbeItem(id)) if id == "gdrive-1"
        ));
        assert!(match_route(&Method::GET, "/api/v4/resources").is_none());
        assert!(match_route(&Method::GET, "/api/v4/resources/colab").is_none());
        assert!(claims_mutation(
            &Method::POST,
            "/api/v4/resources/hub/items"
        ));
        assert!(claims_mutation(
            &Method::POST,
            "/api/v4/resources/hub/items/x/probe"
        ));
        assert!(!claims_mutation(&Method::GET, "/api/v4/resources/hub"));
    }

    #[test]
    fn sanitize_proxy_url_strips_credentials() {
        assert_eq!(
            sanitize_proxy_url("http://alice:secret@proxy.internal:8080/"),
            "http://proxy.internal:8080/"
        );
    }
}
