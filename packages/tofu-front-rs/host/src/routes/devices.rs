//! Native Rust handlers for paired desktop/mobile device directory, device
//! policy, device waits, desktop distribution downloads, and client
//! diagnostics routes
//! (mirrors `routes/api_v1/devices.py` + `routes/api_v1/desktop.py` +
//! `lib/desktop/{device_policy,device_waits,node_registry}.py` +
//! `lib/desktop_dist/{store,builder,winbuilder}.py`):
//! - `GET` / `HEAD` `/api/v4/devices/defaults`
//! - `GET` / `HEAD` `/api/v4/devices/permissions` (falls through to Python while
//!   a live desktop bridge poll is active within the liveness window)
//! - `GET` / `HEAD` `/api/v4/desktop/device-waits`
//! - `POST` `/api/v4/desktop/device-waits/{wait_id}/cancel`
//! - `GET` / `HEAD` `/api/v4/desktop/nodes` (falls through to Python while a
//!   live desktop bridge poll is active within the liveness window)
//! - `GET` / `HEAD` `/api/v4/desktop/devices` (falls through to Python while a
//!   live desktop bridge poll is active within the liveness window)
//! - `GET` / `HEAD` `/api/v4/desktop/client-diag`
//! - `POST` `/api/v4/desktop/client-diag`
//! - `POST` `/api/v4/desktop/token`
//! - `GET` / `HEAD` `/api/v4/desktop/build`
//! - `GET` / `HEAD` `/api/v4/desktop/download/{filename}` (RAW conditional/Range)
//!
//! Intentionally kept proxied to Python:
//! - `GET /api/v4/desktop/status` (kicks `_dist_mirror` installer refresh,
//!   reads in-process bridge command queue and `last_poll_time`)
//! - `POST /api/v4/desktop/build` (starts background PyInstaller/Wine build)
//! - `GET /api/v4/devices/fabric` and `PUT /api/v4/devices/fabric/config` /
//!   `POST /api/v4/devices/fabric/ssh-hosts/{id}/discover` (invokes `tofu-fabric`
//!   subprocess + SSH discovery)
//! - `GET /api/v4/desktop/streams/{cmd_id}` (in-process live stream buffer)
//! - Pairing/node/policy mutations (`PUT /api/v4/devices/{id}/ceiling`,
//!   `PUT /api/v4/devices/defaults`, `POST /api/v4/desktop/pair-code`,
//!   `DELETE /api/v4/desktop/token/{id}`, `POST`/`PATCH`/`DELETE /api/v4/desktop/nodes/*`,
//!   `POST /api/desktop/{pair,poll}`): execute execution-host invalidations,
//!   push broadcasts, bridge disconnects, and pairing redemption.

use crate::auth::AuthContext;
use crate::routes::{
    now_millis, now_seconds, optional_str, parse_json_body, percent_decode_path,
    percent_decode_segment, query_param, random_hex, require_owner_id, serve_conditional_file,
    sha256_hex, tenant_id_str, v4_bad_request, v4_conditional_read_response, v4_forbidden,
    v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized,
    NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const DEVICE_POLICY_NAMESPACE: &str = "desktop.device_policy.v1";
const NODE_REGISTRY_NAMESPACE: &str = "desktop.node.v1";
const NODE_CREDENTIAL_NAMESPACE: &str = "desktop.node.credential.v1";
const PAIRING_NAMESPACE: &str = "desktop.pairing.v1";
const PAIRING_INDEX_NAMESPACE: &str = "desktop.pairing.index.v1";
const PAIRING_TTL_S: i64 = 300;
const DEVICE_WAIT_NAMESPACE: &str = "desktop.device_wait.v1";
const DEVICE_WAIT_PENDING_NAMESPACE: &str = "desktop.device_wait.pending.v1";
const BRIDGE_SCOPE: &str = "agents:bridge";
const TOKEN_PREFIX_DISPLAY_LEN: usize = 16;
const LIVENESS_WINDOW_S: i64 = 15;
const RECORD_LIST_LIMIT: i64 = 1000;
const DEVICE_WAIT_PAGE_ROWS: usize = 32;
const DIAG_LIST_LIMIT: usize = 20;
const DIAG_MAX_CHARS: usize = 200_000;
const DIAG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;
const DIAG_SEEK_THRESHOLD_BYTES: u64 = 2_000_000;
const DIAG_TAIL_WINDOW_BYTES: u64 = 1_000_000;

const CEILING_TIERS: [&str; 5] = ["write", "exec", "gui", "egress", "codex_login"];
const DEFAULT_KINDS: [&str; 3] = ["computer", "server", "browser"];

enum DevicesRoute {
    Defaults,
    Permissions,
    DeviceWaits,
    DeviceWaitCancel(String),
    DesktopNodes,
    DesktopDevices,
    DesktopPairCode,
    DesktopToken,
    DesktopTokenRevoke(String),
    DesktopBuild,
    DesktopDownload(String),
    ClientDiag,
}

fn match_route(path: &str) -> Option<DevicesRoute> {
    match path {
        "/api/v4/devices/defaults" => Some(DevicesRoute::Defaults),
        "/api/v4/devices/permissions" => Some(DevicesRoute::Permissions),
        "/api/v4/desktop/device-waits" => Some(DevicesRoute::DeviceWaits),
        "/api/v4/desktop/nodes" => Some(DevicesRoute::DesktopNodes),
        "/api/v4/desktop/devices" => Some(DevicesRoute::DesktopDevices),
        "/api/v4/desktop/pair-code" => Some(DevicesRoute::DesktopPairCode),
        "/api/v4/desktop/token" => Some(DevicesRoute::DesktopToken),
        "/api/v4/desktop/build" => Some(DevicesRoute::DesktopBuild),
        "/api/v4/desktop/client-diag" => Some(DevicesRoute::ClientDiag),
        _ => {
            if let Some(raw_key_id) = path.strip_prefix("/api/v4/desktop/token/") {
                if !raw_key_id.is_empty() && !raw_key_id.contains('/') {
                    return Some(DevicesRoute::DesktopTokenRevoke(percent_decode_segment(
                        raw_key_id,
                    )?));
                }
                return None;
            }
            if let Some(rest) = path.strip_prefix("/api/v4/desktop/device-waits/") {
                if let Some(raw_id) = rest.strip_suffix("/cancel") {
                    if !raw_id.is_empty() && !raw_id.contains('/') {
                        return Some(DevicesRoute::DeviceWaitCancel(percent_decode_segment(
                            raw_id,
                        )?));
                    }
                }
                return None;
            }
            if let Some(rest) = path.strip_prefix("/api/v4/desktop/download/") {
                if !rest.is_empty() {
                    return Some(DevicesRoute::DesktopDownload(percent_decode_path(rest)?));
                }
            }
            None
        }
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(
            DevicesRoute::DeviceWaitCancel(_)
            | DevicesRoute::DesktopPairCode
            | DevicesRoute::DesktopToken
            | DevicesRoute::ClientDiag,
        ) => *method == Method::POST,
        Some(DevicesRoute::DesktopTokenRevoke(_)) => *method == Method::DELETE,
        _ => false,
    }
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
    match match_route(path)? {
        DevicesRoute::Defaults => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_defaults(routes, method, path, headers, principal, request_id).await)
        }
        DevicesRoute::Permissions => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            if routes.has_recent_desktop_poll() {
                return None;
            }
            Some(handle_permissions(routes, method, path, headers, principal, request_id).await)
        }
        DevicesRoute::DeviceWaits => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                handle_device_waits(routes, method, path, query, headers, principal, request_id)
                    .await,
            )
        }
        DevicesRoute::DeviceWaitCancel(wait_id) => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_device_wait_cancel(routes, method, path, &wait_id, principal, request_id)
                    .await,
            )
        }
        DevicesRoute::DesktopNodes => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            if routes.has_recent_desktop_poll() {
                return None;
            }
            Some(handle_desktop_nodes(routes, method, path, headers, principal, request_id).await)
        }
        DevicesRoute::DesktopDevices => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            if routes.has_recent_desktop_poll() {
                return None;
            }
            Some(handle_desktop_devices(routes, method, path, headers, principal, request_id).await)
        }
        DevicesRoute::DesktopPairCode => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_desktop_pair_code_mint(
                    routes, method, path, query, headers, principal, request_id,
                )
                .await,
            )
        }
        DevicesRoute::DesktopToken => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_desktop_token_mint(
                    routes, method, path, headers, body, principal, request_id,
                )
                .await,
            )
        }
        DevicesRoute::DesktopTokenRevoke(key_id) => {
            if *method != Method::DELETE {
                return None;
            }
            handle_desktop_token_revoke(routes, method, path, &key_id, principal, request_id).await
        }
        DevicesRoute::DesktopBuild => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_desktop_build(routes, method, path, headers, principal, request_id).await)
        }
        DevicesRoute::DesktopDownload(filename) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                handle_desktop_download(
                    routes, method, path, &filename, headers, principal, request_id,
                )
                .await,
            )
        }
        DevicesRoute::ClientDiag => match *method {
            Method::GET | Method::HEAD => {
                Some(handle_client_diag(routes, method, path, headers, principal, request_id).await)
            }
            Method::POST => Some(
                handle_client_diag_submit(
                    routes, method, path, headers, body, principal, request_id,
                )
                .await,
            ),
            _ => None,
        },
    }
}

fn integrity_err(message: impl Into<String>) -> RouteStorageError {
    RouteStorageError::new("database_integrity", message, false, None, None)
}

fn empty_policy_record(owner: i64) -> Map<String, Value> {
    let mut defaults = Map::new();
    for kind in DEFAULT_KINDS {
        defaults.insert(kind.to_owned(), Value::Null);
    }
    let mut record = Map::new();
    record.insert("version".to_owned(), Value::from(1));
    record.insert("owner".to_owned(), Value::from(owner));
    record.insert("ceilings".to_owned(), Value::Object(Map::new()));
    record.insert("defaults".to_owned(), Value::Object(defaults));
    record
}

fn validate_ceiling(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    if obj.len() != CEILING_TIERS.len() {
        return false;
    }
    CEILING_TIERS
        .iter()
        .all(|tier| obj.get(*tier).is_some_and(Value::is_boolean))
}

fn validate_defaults(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    if obj.len() != DEFAULT_KINDS.len() {
        return false;
    }
    DEFAULT_KINDS.iter().all(|kind| match obj.get(*kind) {
        Some(Value::Null) => true,
        Some(Value::String(s)) => !s.is_empty() && s.chars().count() <= 256,
        _ => false,
    })
}

fn validate_policy_record(
    value: &Value,
    expected_owner: i64,
) -> Result<Map<String, Value>, RouteStorageError> {
    let Some(obj) = value.as_object() else {
        return Err(integrity_err("Invalid device policy record"));
    };
    if obj.get("version").and_then(Value::as_i64) != Some(1)
        || obj.get("owner").and_then(Value::as_i64) != Some(expected_owner)
    {
        return Err(integrity_err("Invalid device policy record"));
    }
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "version" | "owner" | "ceilings" | "defaults" | "last_ceiling_write"
        ) {
            return Err(integrity_err("Invalid device policy record"));
        }
    }
    let Some(ceilings) = obj.get("ceilings").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid device policy record"));
    };
    if ceilings.len() > 4096 {
        return Err(integrity_err("Invalid device policy record"));
    }
    for (node_id, ceiling) in ceilings {
        if node_id.is_empty() || node_id.chars().count() > 256 || !validate_ceiling(ceiling) {
            return Err(integrity_err("Invalid device policy record"));
        }
    }
    if !obj.get("defaults").is_some_and(validate_defaults) {
        return Err(integrity_err("Invalid device policy record"));
    }
    if let Some(last) = obj.get("last_ceiling_write") {
        if !last
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 256)
        {
            return Err(integrity_err("Invalid device policy record"));
        }
    }
    Ok(obj.clone())
}

async fn read_device_policy(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<(Map<String, Value>, i64), RouteStorageError> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(DEVICE_POLICY_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(owner.to_string()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = routes.query("record.get", payload).await?;
    if raw.is_null() {
        return Ok((empty_policy_record(owner), 0));
    }
    let Some(row) = raw.as_object() else {
        return Err(integrity_err("Invalid device policy record"));
    };
    let Some(version) = row
        .get("version")
        .and_then(Value::as_i64)
        .filter(|v| *v >= 1)
    else {
        return Err(integrity_err("Invalid device policy record"));
    };
    let Some(val) = row.get("value") else {
        return Err(integrity_err("Invalid device policy record"));
    };
    let record = validate_policy_record(val, owner)?;
    Ok((record, version))
}

fn ceiling_tiers(record: &Map<String, Value>, node_id: &str) -> Value {
    let stored = record
        .get("ceilings")
        .and_then(Value::as_object)
        .and_then(|map| map.get(node_id))
        .and_then(Value::as_object);
    let mut tiers = Map::new();
    tiers.insert("read".to_owned(), Value::Bool(true));
    for tier in CEILING_TIERS {
        let enabled = stored
            .and_then(|m| m.get(tier))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        tiers.insert(tier.to_owned(), Value::Bool(enabled));
    }
    Value::Object(tiers)
}

fn read_only_tiers() -> Value {
    json!({
        "read": true,
        "write": false,
        "exec": false,
        "gui": false,
        "egress": false,
        "codex_login": false,
    })
}

fn offline_permissions_view(record: &Map<String, Value>, node_id: &str, rev: i64) -> Value {
    json!({
        "node_id": node_id,
        "home": ceiling_tiers(record, node_id),
        "device": Value::Null,
        "effective": read_only_tiers(),
        "rev": rev,
    })
}

fn valid_node_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn validate_node_record(
    value: &Value,
    expected_owner: i64,
) -> Result<Map<String, Value>, RouteStorageError> {
    let Some(obj) = value.as_object() else {
        return Err(integrity_err("Invalid node registry record"));
    };
    if obj.get("version").and_then(Value::as_i64) != Some(1)
        || obj.get("owner").and_then(Value::as_i64) != Some(expected_owner)
    {
        return Err(integrity_err("Invalid node registry record"));
    }
    if !obj
        .get("nodeId")
        .and_then(Value::as_str)
        .is_some_and(valid_node_id)
    {
        return Err(integrity_err("Invalid node registry record"));
    }
    if !matches!(
        obj.get("state").and_then(Value::as_str),
        Some("pending" | "active")
    ) {
        return Err(integrity_err("Invalid node registry record"));
    }
    if !obj
        .get("credentialId")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty() && s.chars().count() <= 128)
    {
        return Err(integrity_err("Invalid node registry record"));
    }
    Ok(obj.clone())
}

async fn list_node_records(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<Vec<Map<String, Value>>, RouteStorageError> {
    let prefix = format!("{owner}:");
    let mut out = Vec::new();
    let mut after = String::new();
    loop {
        let mut payload = Map::new();
        payload.insert(
            "namespace".to_owned(),
            Value::String(NODE_REGISTRY_NAMESPACE.to_owned()),
        );
        payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        payload.insert("after_key".to_owned(), Value::String(after.clone()));
        payload.insert("limit".to_owned(), Value::from(RECORD_LIST_LIMIT));
        payload.insert("user_id".to_owned(), Value::from(owner));
        let raw = routes.query("record.list", payload).await?;
        let Some(rows) = raw.as_array() else {
            return Err(integrity_err("Invalid node registry page"));
        };
        let mut last_key = String::new();
        for row in rows {
            let Some(obj) = row.as_object() else {
                return Err(integrity_err("Node registry page escaped its owner"));
            };
            let Some(key) = obj.get("key").and_then(Value::as_str) else {
                return Err(integrity_err("Node registry page escaped its owner"));
            };
            if !key.starts_with(&prefix) {
                return Err(integrity_err("Node registry page escaped its owner"));
            }
            let Some(version) = obj
                .get("version")
                .and_then(Value::as_i64)
                .filter(|v| *v >= 1)
            else {
                return Err(integrity_err("Invalid node registry record"));
            };
            let _ = version;
            let Some(val) = obj.get("value") else {
                return Err(integrity_err("Invalid node registry record"));
            };
            out.push(validate_node_record(val, owner)?);
            last_key = key.to_owned();
        }
        if (rows.len() as i64) < RECORD_LIST_LIMIT {
            return Ok(out);
        }
        after = last_key;
    }
}

async fn list_bridge_credentials(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
) -> Result<Vec<Map<String, Value>>, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    let raw = routes.query("credential.list", payload).await?;
    let rows = raw.as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for item in rows {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let has_bridge = obj
            .get("scopes")
            .and_then(Value::as_array)
            .is_some_and(|scopes| scopes.iter().any(|s| s.as_str() == Some(BRIDGE_SCOPE)));
        if has_bridge {
            out.push(obj.clone());
        }
    }
    Ok(out)
}

async fn handle_defaults(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let (record, rev) = match read_device_policy(routes, owner).await {
        Ok(res) => res,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let defaults = record
        .get("defaults")
        .cloned()
        .unwrap_or_else(|| json!({"computer": null, "server": null, "browser": null}));
    v4_conditional_read_response(
        method,
        headers,
        &json!({"defaults": defaults, "rev": rev}),
        request_id,
    )
}

async fn handle_permissions(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let nodes = match list_node_records(routes, owner).await {
        Ok(items) => items,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let (record, rev) = match read_device_policy(routes, owner).await {
        Ok(res) => res,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let mut seen = HashSet::new();
    let mut ordered_ids: Vec<String> = Vec::new();
    for node in &nodes {
        if node.get("state").and_then(Value::as_str) == Some("active") {
            if let Some(id) = node.get("nodeId").and_then(Value::as_str) {
                if seen.insert(id.to_owned()) {
                    ordered_ids.push(id.to_owned());
                }
            }
        }
    }
    if let Some(ceilings) = record.get("ceilings").and_then(Value::as_object) {
        for id in ceilings.keys() {
            if seen.insert(id.clone()) {
                ordered_ids.push(id.clone());
            }
        }
    }

    let mut permissions = Map::new();
    for node_id in ordered_ids {
        let view = offline_permissions_view(&record, &node_id, rev);
        permissions.insert(node_id, view);
    }

    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "permissions": permissions,
            "rev": rev,
            "liveness_window_s": LIVENESS_WINDOW_S,
        }),
        request_id,
    )
}

fn validate_wait_record(
    value: &Value,
    expected_owner: i64,
) -> Result<Map<String, Value>, RouteStorageError> {
    let Some(obj) = value.as_object() else {
        return Err(integrity_err("Invalid device wait record"));
    };
    if obj.get("version").and_then(Value::as_i64) != Some(1)
        || obj.get("owner").and_then(Value::as_i64) != Some(expected_owner)
    {
        return Err(integrity_err("Invalid device wait record"));
    }
    if !matches!(
        obj.get("state").and_then(Value::as_str),
        Some("pending" | "delivered" | "cancelled" | "failed")
    ) {
        return Err(integrity_err("Invalid device wait record"));
    }
    if !obj.get("device").is_some_and(Value::is_object)
        || !obj.get("waitId").is_some_and(Value::is_string)
        || !obj.get("conversationId").is_some_and(Value::is_string)
        || !obj.get("reason").is_some_and(Value::is_string)
    {
        return Err(integrity_err("Invalid device wait record"));
    }
    Ok(obj.clone())
}

fn validate_pending_pointer(
    value: &Value,
    expected_owner: i64,
) -> Result<(String, String), RouteStorageError> {
    let Some(obj) = value.as_object() else {
        return Err(integrity_err("Invalid device wait record"));
    };
    if obj.get("version").and_then(Value::as_i64) != Some(1)
        || obj.get("owner").and_then(Value::as_i64) != Some(expected_owner)
    {
        return Err(integrity_err("Invalid device wait record"));
    }
    let Some(wait_id) = obj
        .get("waitId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 256)
    else {
        return Err(integrity_err("Invalid device wait record"));
    };
    let Some(conv_id) = obj
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 256)
    else {
        return Err(integrity_err("Invalid device wait record"));
    };
    Ok((wait_id.to_owned(), conv_id.to_owned()))
}

fn public_wait_view(record: &Map<String, Value>) -> Value {
    let device = record.get("device").and_then(Value::as_object);
    let public_device = json!({
        "selector": device.and_then(|d| d.get("selector")).cloned().unwrap_or(Value::Null),
        "agentId": device.and_then(|d| d.get("agentId")).cloned().unwrap_or(Value::Null),
        "name": device.and_then(|d| d.get("name")).cloned().unwrap_or(Value::Null),
    });
    json!({
        "waitId": record.get("waitId").cloned().unwrap_or(Value::Null),
        "state": record.get("state").cloned().unwrap_or(Value::Null),
        "conversationId": record.get("conversationId").cloned().unwrap_or(Value::Null),
        "device": public_device,
        "reason": record.get("reason").cloned().unwrap_or(Value::Null),
        "createdAt": record.get("createdAt").cloned().unwrap_or(Value::Null),
        "delivery": record.get("delivery").cloned().unwrap_or(Value::Null),
        "closedAt": record.get("closedAt").cloned().unwrap_or(Value::Null),
        "closeReason": record.get("closeReason").cloned().unwrap_or(Value::Null),
    })
}

async fn handle_device_waits(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };

    // Strict validation matching `routes/api_v1/desktop.py:desktop_device_waits`
    // + `waitListQuery` in `contracts/device_waits_v1.schema.json`.
    let mut parsed_query: HashMap<String, String> = HashMap::new();
    if let Some(q) = query {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            let key = k.into_owned();
            if parsed_query.contains_key(&key) {
                return v4_bad_request(
                    method,
                    &format!("Repeated query field: {key}"),
                    path,
                    request_id,
                );
            }
            parsed_query.insert(key, v.into_owned());
        }
    }
    let mut unexpected: Vec<&str> = parsed_query
        .keys()
        .map(String::as_str)
        .filter(|key| *key != "includeClosed" && *key != "cursor")
        .collect();
    if !unexpected.is_empty() {
        unexpected.sort_unstable();
        let formatted: Vec<String> = unexpected.iter().map(|k| format!("'{k}'")).collect();
        let verb = if formatted.len() == 1 { "was" } else { "were" };
        return v4_bad_request(
            method,
            &format!(
                "Invalid device wait waitListQuery (waitListQuery): Additional properties are not allowed ({} {verb} unexpected)",
                formatted.join(", ")
            ),
            path,
            request_id,
        );
    }
    let include_closed = match parsed_query.get("includeClosed") {
        None => false,
        Some(v) if v == "true" => true,
        Some(v) if v == "false" => false,
        Some(v) => {
            return v4_bad_request(
                method,
                &format!(
                    "Invalid device wait waitListQuery (includeClosed): '{v}' is not one of ['true', 'false']"
                ),
                path,
                request_id,
            );
        }
    };
    let cursor = match parsed_query.get("cursor") {
        None => None,
        Some(c) if !c.is_empty() && c.chars().count() <= 289 => Some(c.as_str()),
        Some(_) => {
            return v4_bad_request(
                method,
                "Invalid device wait waitListQuery (cursor): invalid cursor",
                path,
                request_id,
            );
        }
    };

    let prefix = format!("{owner}:");
    let after_key = cursor.map(|c| format!("{prefix}{c}")).unwrap_or_default();
    let namespace = if include_closed {
        DEVICE_WAIT_NAMESPACE
    } else {
        DEVICE_WAIT_PENDING_NAMESPACE
    };

    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
    payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
    payload.insert("after_key".to_owned(), Value::String(after_key));
    payload.insert(
        "limit".to_owned(),
        Value::from((DEVICE_WAIT_PAGE_ROWS + 1) as i64),
    );
    payload.insert("user_id".to_owned(), Value::from(owner));

    let raw = match routes.query("record.list", payload).await {
        Ok(value) => value,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(rows) = raw.as_array() else {
        return v4_storage_problem(
            method,
            &integrity_err("Invalid device wait page"),
            path,
            request_id,
            false,
        );
    };
    if rows.len() > DEVICE_WAIT_PAGE_ROWS + 1 {
        return v4_storage_problem(
            method,
            &integrity_err("Invalid device wait page"),
            path,
            request_id,
            false,
        );
    }

    for row in rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            return v4_storage_problem(
                method,
                &integrity_err("Device wait page escaped its owner"),
                path,
                request_id,
                false,
            );
        };
        if !key.starts_with(&prefix) {
            return v4_storage_problem(
                method,
                &integrity_err("Device wait page escaped its owner"),
                path,
                request_id,
                false,
            );
        }
    }

    let mut waits = Vec::new();
    let take_count = rows.len().min(DEVICE_WAIT_PAGE_ROWS);
    for row in &rows[..take_count] {
        let Some(obj) = row.as_object() else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid device wait record"),
                path,
                request_id,
                false,
            );
        };
        if obj
            .get("version")
            .and_then(Value::as_i64)
            .is_none_or(|v| v < 1)
        {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid device wait record"),
                path,
                request_id,
                false,
            );
        }
        let Some(val) = obj.get("value") else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid device wait record"),
                path,
                request_id,
                false,
            );
        };
        if include_closed {
            match validate_wait_record(val, owner) {
                Ok(record) => waits.push(public_wait_view(&record)),
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            }
        } else {
            let (wait_id, expected_conv_id) = match validate_pending_pointer(val, owner) {
                Ok(pair) => pair,
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            };
            let mut get_payload = Map::new();
            get_payload.insert(
                "namespace".to_owned(),
                Value::String(DEVICE_WAIT_NAMESPACE.to_owned()),
            );
            get_payload.insert(
                "key".to_owned(),
                Value::String(format!("{prefix}{wait_id}")),
            );
            get_payload.insert("user_id".to_owned(), Value::from(owner));
            let wait_raw = match routes.query("record.get", get_payload).await {
                Ok(value) => value,
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            };
            if wait_raw.is_null() {
                continue;
            }
            let Some(wait_row) = wait_raw.as_object() else {
                return v4_storage_problem(
                    method,
                    &integrity_err("Invalid device wait record"),
                    path,
                    request_id,
                    false,
                );
            };
            if wait_row
                .get("version")
                .and_then(Value::as_i64)
                .is_none_or(|v| v < 1)
            {
                return v4_storage_problem(
                    method,
                    &integrity_err("Invalid device wait record"),
                    path,
                    request_id,
                    false,
                );
            }
            let Some(wait_val) = wait_row.get("value") else {
                return v4_storage_problem(
                    method,
                    &integrity_err("Invalid device wait record"),
                    path,
                    request_id,
                    false,
                );
            };
            let record = match validate_wait_record(wait_val, owner) {
                Ok(rec) => rec,
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            };
            if record.get("state").and_then(Value::as_str) == Some("pending")
                && record.get("conversationId").and_then(Value::as_str)
                    == Some(expected_conv_id.as_str())
            {
                waits.push(public_wait_view(&record));
            }
        }
    }

    let next_cursor = if rows.len() > DEVICE_WAIT_PAGE_ROWS {
        rows[DEVICE_WAIT_PAGE_ROWS - 1]
            .get("key")
            .and_then(Value::as_str)
            .and_then(|k| k.strip_prefix(&prefix))
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "waits": waits,
            "nextCursor": next_cursor,
        }),
        request_id,
    )
}

fn node_row_from_record(
    record: &Map<String, Value>,
    credential: Option<&Value>,
    predecessor: Option<Value>,
) -> Value {
    let raw_state = record.get("state").and_then(Value::as_str).unwrap_or("");
    let conflict = record.get("conflict").cloned().unwrap_or(Value::Null);
    let state = if raw_state == "active" && !conflict.is_null() {
        "conflict"
    } else {
        raw_state
    };
    let name = record
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            credential
                .and_then(|c| c.get("name"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            credential
                .and_then(|c| c.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let platform = record.get("platform").and_then(Value::as_str).unwrap_or("");
    let replacement_fingerprint = record
        .get("replacement")
        .and_then(Value::as_object)
        .and_then(|r| r.get("fingerprint"))
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "node_id": record.get("nodeId").cloned().unwrap_or(Value::Null),
        "name": name,
        "state": state,
        "online": false,
        "last_seen": Value::Null,
        "platform": platform,
        "version": "",
        "outdated": false,
        "system": Value::Null,
        "share_roots": [],
        "tiers": read_only_tiers(),
        "credential": credential.cloned().unwrap_or(Value::Null),
        "attachment": "paired",
        "fingerprint": record.get("fingerprint").cloned().unwrap_or(Value::Null),
        "kind": record.get("kind").cloned().unwrap_or(Value::Null),
        "paired_at": record.get("pairedAt").cloned().unwrap_or(Value::Null),
        "confirmed_at": record.get("confirmedAt").cloned().unwrap_or(Value::Null),
        "route": Value::Null,
        "rtt_ms": Value::Null,
        "running": 0,
        "replacement_fingerprint": replacement_fingerprint,
        "conflict": conflict,
        "predecessor": predecessor.unwrap_or(Value::Null),
    })
}

fn node_row_from_unbound_credential(credential: &Value) -> Value {
    let name = credential
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            credential
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    json!({
        "node_id": Value::Null,
        "name": name,
        "state": "unregistered",
        "online": false,
        "last_seen": Value::Null,
        "platform": "",
        "version": "",
        "outdated": false,
        "system": Value::Null,
        "share_roots": [],
        "tiers": read_only_tiers(),
        "credential": credential,
        "attachment": "paired",
        "fingerprint": Value::Null,
        "kind": Value::Null,
        "paired_at": Value::Null,
        "confirmed_at": Value::Null,
        "route": Value::Null,
        "rtt_ms": Value::Null,
        "running": 0,
        "replacement_fingerprint": Value::Null,
        "conflict": Value::Null,
        "predecessor": Value::Null,
    })
}

async fn handle_desktop_nodes(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let tenant_id = tenant_id_str(principal);

    // Validate policy integrity identically to Python's `_node_listing`.
    if let Err(error) = read_device_policy(routes, owner).await {
        return v4_storage_problem(method, &error, path, request_id, false);
    }
    let creds_raw = match list_bridge_credentials(routes, owner, &tenant_id).await {
        Ok(items) => items,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let records = match list_node_records(routes, owner).await {
        Ok(items) => items,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let mut cred_order: Vec<String> = Vec::new();
    let mut cred_map: HashMap<String, Value> = HashMap::new();
    for cred in creds_raw {
        let Some(id) = cred.get("id").and_then(Value::as_str) else {
            continue;
        };
        let summary = json!({
            "id": id,
            "name": cred.get("name").cloned().unwrap_or(Value::Null),
            "created_at": cred.get("created_at").cloned().unwrap_or(Value::Null),
        });
        if !cred_map.contains_key(id) {
            cred_order.push(id.to_owned());
        }
        cred_map.insert(id.to_owned(), summary);
    }

    let by_id: HashMap<&str, &Map<String, Value>> = records
        .iter()
        .filter_map(|rec| {
            rec.get("nodeId")
                .and_then(Value::as_str)
                .map(|id| (id, rec))
        })
        .collect();

    let mut bound: HashSet<String> = HashSet::new();
    let mut nodes: Vec<Value> = Vec::with_capacity(records.len());
    for record in &records {
        let predecessor = record
            .get("predecessor")
            .and_then(Value::as_str)
            .and_then(|pred_id| by_id.get(pred_id))
            .map(|pred| {
                json!({
                    "node_id": pred.get("nodeId").cloned().unwrap_or(Value::Null),
                    "name": pred.get("name").cloned().unwrap_or(Value::Null),
                    "online": false,
                })
            });
        let cred_id = record
            .get("credentialId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !cred_id.is_empty() {
            bound.insert(cred_id.to_owned());
        }
        if let Some(repl_cred_id) = record
            .get("replacement")
            .and_then(Value::as_object)
            .and_then(|r| r.get("credentialId"))
            .and_then(Value::as_str)
        {
            bound.insert(repl_cred_id.to_owned());
        }
        let credential = cred_map.get(cred_id);
        nodes.push(node_row_from_record(record, credential, predecessor));
    }

    for cred_id in cred_order {
        if !bound.contains(&cred_id) {
            if let Some(cred) = cred_map.get(&cred_id) {
                nodes.push(node_row_from_unbound_credential(cred));
            }
        }
    }

    v4_conditional_read_response(method, headers, &json!({"nodes": nodes}), request_id)
}

async fn handle_desktop_devices(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let tenant_id = tenant_id_str(principal);

    let creds = match list_bridge_credentials(routes, owner, &tenant_id).await {
        Ok(items) => items,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let tokens: Vec<Value> = creds
        .into_iter()
        .map(|k| {
            let mut scopes: BTreeSet<String> = BTreeSet::new();
            if let Some(arr) = k.get("scopes").and_then(Value::as_array) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        scopes.insert(s.to_owned());
                    }
                }
            }
            let sorted_scopes: Vec<String> = scopes.into_iter().collect();
            json!({
                "id": k.get("id").cloned().unwrap_or(Value::Null),
                "name": k.get("name").cloned().unwrap_or(Value::Null),
                "created_at": k.get("created_at").cloned().unwrap_or(Value::Null),
                "scopes": sorted_scopes,
            })
        })
        .collect();

    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "agents": [],
            "tokens": tokens,
        }),
        request_id,
    )
}

fn read_client_diag_entries(
    diag_path: &std::path::Path,
    requesting_owner: &str,
    include_all_users: bool,
) -> Result<Vec<Value>, std::io::Error> {
    let meta = match std::fs::symlink_metadata(diag_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "client-diag log must not be a symlink",
        ));
    }
    let mut file = std::fs::File::open(diag_path)?;
    let size = file.metadata()?.len();
    if size > DIAG_SEEK_THRESHOLD_BYTES {
        file.seek(SeekFrom::Start(size - DIAG_TAIL_WINDOW_BYTES))?;
    }
    let mut reader = BufReader::new(file);
    if size > DIAG_SEEK_THRESHOLD_BYTES {
        let mut discard = Vec::new();
        let _ = reader.read_until(b'\n', &mut discard)?;
    }
    let mut raw_lines: Vec<Vec<u8>> = Vec::new();
    loop {
        let mut line = Vec::new();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        raw_lines.push(line);
    }

    let mut entries = Vec::new();
    for raw in raw_lines.into_iter().rev() {
        let text = String::from_utf8_lossy(&raw);
        let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(obj) = parsed.as_object() else {
            continue;
        };
        let entry_owner = match obj.get("owner_user_id") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        if !include_all_users && entry_owner != requesting_owner {
            continue;
        }
        let body_text = obj.get("text").and_then(Value::as_str).unwrap_or("");
        let preview: String = body_text.chars().take(200).collect();
        entries.push(json!({
            "ts": obj.get("ts").cloned().unwrap_or(Value::Null),
            "owner_user_id": obj.get("owner_user_id").cloned().unwrap_or(Value::Null),
            "chars": body_text.chars().count(),
            "preview": preview,
        }));
        if entries.len() >= DIAG_LIST_LIMIT {
            break;
        }
    }
    Ok(entries)
}

async fn handle_client_diag(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let include_all = principal.is_some_and(|ctx| ctx.has_scope("admin"));
    let requesting_owner = owner.to_string();
    let diag_path = routes.logs_dir().join("desktop_client_diag.log");

    let entries = match tokio::task::spawn_blocking(move || {
        read_client_diag_entries(&diag_path, &requesting_owner, include_all)
    })
    .await
    {
        Ok(Ok(items)) => items,
        Ok(Err(_)) | Err(_) => {
            return crate::routes::v4_problem(
                method,
                http::StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                path,
                request_id,
            );
        }
    };

    v4_conditional_read_response(method, headers, &json!({"entries": entries}), request_id)
}

// ── Wave 4 desktop distribution & mutation handlers ────────────────────

async fn handle_device_wait_cancel(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    wait_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if principal.is_none_or(|ctx| !ctx.has_scope("conversations")) {
        return v4_forbidden(method, "conversations scope required", path, request_id);
    }
    let key = format!("{owner}:{wait_id}");
    let closed_record = loop {
        let mut get_payload = Map::new();
        get_payload.insert(
            "namespace".to_owned(),
            Value::String(DEVICE_WAIT_NAMESPACE.to_owned()),
        );
        get_payload.insert("key".to_owned(), Value::String(key.clone()));
        get_payload.insert("user_id".to_owned(), Value::from(owner));

        let raw = match routes.query("record.get", get_payload).await {
            Ok(val) => val,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        if raw.is_null() {
            return v4_not_found(method, "not_found", path, request_id);
        }
        let Some(row_obj) = raw.as_object() else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid device wait record"),
                path,
                request_id,
                false,
            );
        };
        let Some(version) = row_obj
            .get("version")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 1)
        else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid device wait record"),
                path,
                request_id,
                false,
            );
        };
        let Some(val) = row_obj.get("value") else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid device wait record"),
                path,
                request_id,
                false,
            );
        };
        let mut record = match validate_wait_record(val, owner) {
            Ok(rec) => rec,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        if record.get("state").and_then(Value::as_str) != Some("pending") {
            break record;
        }
        record.insert("state".to_owned(), Value::String("cancelled".to_owned()));
        record.insert("closedAt".to_owned(), Value::from(now_millis()));
        record.insert(
            "closeReason".to_owned(),
            Value::String("owner_cancelled".to_owned()),
        );
        record.insert("delivery".to_owned(), Value::Null);

        let cmd_suffix = match random_hex(12) {
            Ok(s) => s,
            Err(msg) => {
                let err =
                    RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
                return v4_storage_problem(method, &err, path, request_id, false);
            }
        };
        let mut put_payload = Map::new();
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(DEVICE_WAIT_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(key.clone()));
        put_payload.insert("value".to_owned(), Value::Object(record.clone()));
        put_payload.insert("expected_version".to_owned(), Value::from(version));
        put_payload.insert("user_id".to_owned(), Value::from(owner));

        match routes
            .command(
                "record.put",
                put_payload,
                Some(format!("device-wait-cancel:{cmd_suffix}")),
            )
            .await
        {
            Ok(_) => {
                // Best-effort pending pointer cleanup matching `DeviceWaits._close`.
                let device_key = record
                    .get("device")
                    .and_then(Value::as_object)
                    .and_then(|d| d.get("key"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let conv_id = record
                    .get("conversationId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !device_key.is_empty() && !conv_id.is_empty() {
                    let pointer_key = format!("{owner}:{device_key}:{conv_id}");
                    let mut pget = Map::new();
                    pget.insert(
                        "namespace".to_owned(),
                        Value::String(DEVICE_WAIT_PENDING_NAMESPACE.to_owned()),
                    );
                    pget.insert("key".to_owned(), Value::String(pointer_key.clone()));
                    pget.insert("user_id".to_owned(), Value::from(owner));
                    if let Ok(Value::Object(prow)) = routes.query("record.get", pget).await {
                        let pwait = prow
                            .get("value")
                            .and_then(Value::as_object)
                            .and_then(|v| v.get("waitId"))
                            .and_then(Value::as_str);
                        let pver = prow.get("version").and_then(Value::as_i64).unwrap_or(0);
                        if pwait == Some(wait_id) && pver >= 1 {
                            if let Ok(dsuf) = random_hex(12) {
                                let mut pdel = Map::new();
                                pdel.insert(
                                    "namespace".to_owned(),
                                    Value::String(DEVICE_WAIT_PENDING_NAMESPACE.to_owned()),
                                );
                                pdel.insert("key".to_owned(), Value::String(pointer_key));
                                pdel.insert("expected_version".to_owned(), Value::from(pver));
                                pdel.insert("user_id".to_owned(), Value::from(owner));
                                let _ = routes
                                    .command(
                                        "record.delete",
                                        pdel,
                                        Some(format!("device-wait-pdel:{dsuf}")),
                                    )
                                    .await;
                            }
                        }
                    }
                }
                break record;
            }
            Err(error) if error.code == "database_conflict" => continue,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    };

    v4_json_response(
        method,
        StatusCode::OK,
        &public_wait_view(&closed_record),
        request_id,
    )
}

async fn handle_desktop_token_mint(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["name"])) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let raw_name = match optional_str(&parsed, "name", "", Some(80)) {
        Ok(n) => n,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let name = if raw_name.trim().is_empty() {
        "desktop-bridge".to_owned()
    } else {
        raw_name.trim().to_owned()
    };

    let token_rand = match random_hex(16) {
        Ok(h) => h,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let key_rand = match random_hex(8) {
        Ok(h) => h,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let plaintext = format!("tofu_live_{token_rand}");
    let prefix = plaintext[..TOKEN_PREFIX_DISPLAY_LEN].to_owned();
    let key_id = format!("k_{key_rand}");
    let secret_hash = sha256_hex(plaintext.as_bytes());
    let tenant_id = tenant_id_str(principal);
    let account_user_id = principal
        .map(|ctx| ctx.account_user_id.trim().to_owned())
        .unwrap_or_default();

    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id));
    payload.insert("credential_id".to_owned(), Value::String(key_id.clone()));
    payload.insert("account_user_id".to_owned(), Value::String(account_user_id));
    payload.insert("name".to_owned(), Value::String(name.clone()));
    payload.insert("prefix".to_owned(), Value::String(prefix));
    payload.insert("secret_hash".to_owned(), Value::String(secret_hash));
    payload.insert("scopes".to_owned(), json!([BRIDGE_SCOPE]));
    payload.insert("rate_limit_rpm".to_owned(), Value::from(0));
    payload.insert("rate_limit_tpd".to_owned(), Value::from(0));
    payload.insert("created_at".to_owned(), Value::from(now_seconds()));
    payload.insert("expires_at".to_owned(), Value::Null);
    payload.insert("metadata".to_owned(), Value::Object(Map::new()));

    let row = match routes
        .command(
            "credential.create",
            payload,
            Some(format!("credential.create:{key_id}")),
        )
        .await
    {
        Ok(val) if !val.is_null() => val,
        Ok(_) => {
            return v4_storage_problem(
                method,
                &integrity_err("credential.create returned null"),
                path,
                request_id,
                false,
            );
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let returned_id = row
        .get("id")
        .cloned()
        .unwrap_or_else(|| Value::String(key_id));

    v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({
            "id": returned_id,
            "name": name,
            "token": plaintext,
            "scopes": [BRIDGE_SCOPE],
        }),
        request_id,
    )
}

fn encode_urlsafe_b64_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let b1 = if i + 1 < bytes.len() { bytes[i + 1] } else { 0 };
        let b2 = if i + 2 < bytes.len() { bytes[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < bytes.len() {
            out.push(TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
        }
        if i + 2 < bytes.len() {
            out.push(TABLE[(b2 & 0x3F) as usize] as char);
        }
        i += 3;
    }
    out
}

fn pairing_digest(kind: &str, secret: &str) -> String {
    let material = format!("tofu-pairing/v1\0{kind}\0{secret}");
    sha256_hex(material.as_bytes())
}

fn url_quote_strict(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn shlex_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
                )
        })
    {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

fn external_base_url(query: Option<&str>, headers: &HeaderMap) -> String {
    let req_host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1");
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|s| s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https"))
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "http".to_owned());
    let fallback = format!("{scheme}://{req_host}");
    let Some(raw_base) = query_param(query, "base").map(|s| s.trim().to_owned()) else {
        return fallback;
    };
    if raw_base.is_empty() || raw_base.contains('?') || raw_base.contains('#') {
        return fallback;
    }
    let Ok(parsed) = url::Url::parse(&raw_base) else {
        return fallback;
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return fallback;
    }
    let Some(host) = parsed.host_str() else {
        return fallback;
    };
    let netloc = match parsed.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    };
    if !netloc.eq_ignore_ascii_case(req_host) {
        return fallback;
    }
    let path = parsed.path().trim_end_matches('/');
    format!("{}://{}{}", parsed.scheme(), netloc, path)
}

fn direct_lan_candidate(headers: &HeaderMap) -> Option<String> {
    let bind = std::env::var("_TOFU_RUNTIME_HOST")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("BIND_HOST").ok())
        .unwrap_or_else(|| "0.0.0.0".to_owned())
        .trim()
        .to_ascii_lowercase();
    if matches!(bind.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    let port: u16 = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.rsplit_once(':'))
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .filter(|&p| p > 0)?;
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        return None;
    }
    Some(format!("http://{ip}:{port}"))
}

fn random_six_digit_code() -> Result<String, String> {
    let hex_bytes = random_hex(8)?;
    let decoded = hex::decode(&hex_bytes).map_err(|e| e.to_string())?;
    let mut arr = [0u8; 8];
    arr.copy_from_slice(&decoded[..8]);
    let n = u64::from_le_bytes(arr) % 1_000_000;
    Ok(format!("{n:06}"))
}

async fn claim_pairing_index(
    routes: &NativeRoutes,
    kind: &str,
    secret: &str,
    pairing_key: &str,
    now: f64,
) -> Result<bool, RouteStorageError> {
    let key = format!("{kind}:{}", pairing_digest(kind, secret));
    let mut get_payload = Map::new();
    get_payload.insert(
        "namespace".to_owned(),
        Value::String(PAIRING_INDEX_NAMESPACE.to_owned()),
    );
    get_payload.insert("key".to_owned(), Value::String(key.clone()));
    let current = routes.query("record.get", get_payload).await?;
    let mut version = 0i64;
    if let Some(cur_obj) = current.as_object() {
        let holder_key = cur_obj
            .get("value")
            .and_then(Value::as_object)
            .and_then(|v| v.get("pairingKey"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !holder_key.is_empty() {
            let mut hp = Map::new();
            hp.insert(
                "namespace".to_owned(),
                Value::String(PAIRING_NAMESPACE.to_owned()),
            );
            hp.insert("key".to_owned(), Value::String(holder_key.to_owned()));
            if let Ok(Value::Object(holder)) = routes.query("record.get", hp).await {
                if let Some(hv) = holder.get("value").and_then(Value::as_object) {
                    let is_open = hv.get("state").and_then(Value::as_str) == Some("open");
                    let exp = hv.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0);
                    if is_open && exp > now {
                        return Ok(false);
                    }
                }
            }
        }
        version = cur_obj.get("version").and_then(Value::as_i64).unwrap_or(0);
    }
    let mut put_payload = Map::new();
    put_payload.insert(
        "namespace".to_owned(),
        Value::String(PAIRING_INDEX_NAMESPACE.to_owned()),
    );
    put_payload.insert("key".to_owned(), Value::String(key));
    put_payload.insert(
        "value".to_owned(),
        json!({"version": 1, "pairingKey": pairing_key}),
    );
    put_payload.insert("expected_version".to_owned(), Value::from(version));
    let cmd_id = random_hex(16).ok().map(|h| format!("desktop-pairing:{h}"));
    match routes.command("record.put", put_payload, cmd_id).await {
        Ok(_) => Ok(true),
        Err(err) if err.code == "database_conflict" => Ok(false),
        Err(err) => Err(err),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_desktop_pair_code_mint(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let account_user_id = principal
        .map(|ctx| ctx.account_user_id.trim().to_owned())
        .unwrap_or_default();
    let tenant_opt = principal
        .and_then(|ctx| ctx.tenant_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let now = now_seconds();
    // Sweep expired/non-open pairings for this owner.
    let prefix = format!("{owner}:");
    let mut after = String::new();
    let mut existing_rows: Vec<Value> = Vec::new();
    loop {
        let mut lp = Map::new();
        lp.insert(
            "namespace".to_owned(),
            Value::String(PAIRING_NAMESPACE.to_owned()),
        );
        lp.insert("prefix".to_owned(), Value::String(prefix.clone()));
        lp.insert("after_key".to_owned(), Value::String(after.clone()));
        lp.insert("limit".to_owned(), Value::from(RECORD_LIST_LIMIT));
        let page = match routes.query("record.list", lp).await {
            Ok(Value::Array(arr)) => arr,
            Ok(_) => Vec::new(),
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let page_len = page.len();
        for row in page {
            if let Some(k) = row.get("key").and_then(Value::as_str) {
                if k.starts_with(&prefix) {
                    after = k.to_owned();
                    existing_rows.push(row);
                }
            }
        }
        if page_len < RECORD_LIST_LIMIT as usize {
            break;
        }
    }
    let mut open_existing = 0i64;
    for row in existing_rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            continue;
        };
        let ver = row.get("version").and_then(Value::as_i64).unwrap_or(0);
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        let is_open = val.get("state").and_then(Value::as_str) == Some("open");
        let exp = val.get("expiresAt").and_then(Value::as_f64).unwrap_or(0.0);
        if is_open && exp > now {
            open_existing += 1;
            continue;
        }
        // Retire finished/expired pairing record & index entries.
        for (kind, field) in [("code", "codeDigest"), ("link", "linkDigest")] {
            if let Some(digest) = val.get(field).and_then(Value::as_str) {
                let idx_key = format!("{kind}:{digest}");
                let mut gp = Map::new();
                gp.insert(
                    "namespace".to_owned(),
                    Value::String(PAIRING_INDEX_NAMESPACE.to_owned()),
                );
                gp.insert("key".to_owned(), Value::String(idx_key.clone()));
                if let Ok(Value::Object(idx_row)) = routes.query("record.get", gp).await {
                    let pts_here = idx_row
                        .get("value")
                        .and_then(Value::as_object)
                        .and_then(|v| v.get("pairingKey"))
                        .and_then(Value::as_str)
                        == Some(key);
                    if pts_here {
                        let iver = idx_row.get("version").and_then(Value::as_i64).unwrap_or(0);
                        let mut dp = Map::new();
                        dp.insert(
                            "namespace".to_owned(),
                            Value::String(PAIRING_INDEX_NAMESPACE.to_owned()),
                        );
                        dp.insert("key".to_owned(), Value::String(idx_key));
                        dp.insert("expected_version".to_owned(), Value::from(iver));
                        let cid = random_hex(16)
                            .ok()
                            .map(|h| format!("desktop-pairing-delete:{h}"));
                        let _ = routes.command("record.delete", dp, cid).await;
                    }
                }
            }
        }
        let mut dp = Map::new();
        dp.insert(
            "namespace".to_owned(),
            Value::String(PAIRING_NAMESPACE.to_owned()),
        );
        dp.insert("key".to_owned(), Value::String(key.to_owned()));
        dp.insert("expected_version".to_owned(), Value::from(ver));
        let cid = random_hex(16)
            .ok()
            .map(|h| format!("desktop-pairing-delete:{h}"));
        let _ = routes.command("record.delete", dp, cid).await;
    }

    let raw_secret_hex = match random_hex(24) {
        Ok(h) => h,
        Err(msg) => {
            return v4_storage_problem(
                method,
                &RouteStorageError::new("database_unavailable", msg, true, Some(100), None),
                path,
                request_id,
                false,
            );
        }
    };
    let raw_secret_bytes = match hex::decode(&raw_secret_hex) {
        Ok(b) => b,
        Err(err) => {
            return v4_storage_problem(
                method,
                &integrity_err(err.to_string()),
                path,
                request_id,
                false,
            );
        }
    };
    let link_secret = encode_urlsafe_b64_no_pad(&raw_secret_bytes);
    let pairing_id = match random_hex(16) {
        Ok(h) => format!("pr-{h}"),
        Err(msg) => {
            return v4_storage_problem(
                method,
                &RouteStorageError::new("database_unavailable", msg, true, Some(100), None),
                path,
                request_id,
                false,
            );
        }
    };
    let pairing_key = format!("{owner}:{pairing_id}");
    let expires_at = now + PAIRING_TTL_S as f64;
    let mut code = match random_six_digit_code() {
        Ok(c) => c,
        Err(msg) => {
            return v4_storage_problem(
                method,
                &RouteStorageError::new("database_unavailable", msg, true, Some(100), None),
                path,
                request_id,
                false,
            );
        }
    };
    let mut record = json!({
        "version": 1,
        "owner": owner,
        "accountUserId": account_user_id,
        "tenantId": tenant_opt,
        "pairingId": pairing_id,
        "expiresAt": expires_at,
        "state": "open",
        "codeDigest": pairing_digest("code", &code),
        "linkDigest": pairing_digest("link", &link_secret),
        "redeemedBy": Value::Null,
    });

    let mut put_rec = Map::new();
    put_rec.insert(
        "namespace".to_owned(),
        Value::String(PAIRING_NAMESPACE.to_owned()),
    );
    put_rec.insert("key".to_owned(), Value::String(pairing_key.clone()));
    put_rec.insert("value".to_owned(), record.clone());
    put_rec.insert("expected_version".to_owned(), Value::from(0));
    let cid = random_hex(16).ok().map(|h| format!("desktop-pairing:{h}"));
    if let Err(err) = routes.command("record.put", put_rec, cid).await {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    match claim_pairing_index(routes, "link", &link_secret, &pairing_key, now).await {
        Ok(true) => {}
        Ok(false) => {
            return v4_storage_problem(
                method,
                &integrity_err("pairing link secret collided"),
                path,
                request_id,
                false,
            );
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    }
    for attempt in 0..8 {
        match claim_pairing_index(routes, "code", &code, &pairing_key, now).await {
            Ok(true) => break,
            Ok(false) => {
                if attempt == 7 {
                    return v4_storage_problem(
                        method,
                        &integrity_err("pairing code space exhausted"),
                        path,
                        request_id,
                        false,
                    );
                }
                let Ok(next_code) = random_six_digit_code() else {
                    break;
                };
                code = next_code;
                if let Some(obj) = record.as_object_mut() {
                    obj.insert(
                        "codeDigest".to_owned(),
                        Value::String(pairing_digest("code", &code)),
                    );
                }
                let mut gp = Map::new();
                gp.insert(
                    "namespace".to_owned(),
                    Value::String(PAIRING_NAMESPACE.to_owned()),
                );
                gp.insert("key".to_owned(), Value::String(pairing_key.clone()));
                let cur_ver = match routes.query("record.get", gp).await {
                    Ok(Value::Object(r)) => r.get("version").and_then(Value::as_i64).unwrap_or(1),
                    _ => 1,
                };
                let mut pp = Map::new();
                pp.insert(
                    "namespace".to_owned(),
                    Value::String(PAIRING_NAMESPACE.to_owned()),
                );
                pp.insert("key".to_owned(), Value::String(pairing_key.clone()));
                pp.insert("value".to_owned(), record.clone());
                pp.insert("expected_version".to_owned(), Value::from(cur_ver));
                let cid2 = random_hex(16).ok().map(|h| format!("desktop-pairing:{h}"));
                if let Err(err) = routes.command("record.put", pp, cid2).await {
                    return v4_storage_problem(method, &err, path, request_id, false);
                }
            }
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }

    let base = external_base_url(query, headers);
    let mut fragment = format!("tofu-pair={}", url_quote_strict(&link_secret));
    if let Some(direct) = direct_lan_candidate(headers) {
        if direct != base {
            fragment.push_str("&via=");
            fragment.push_str(&url_quote_strict(&direct));
        }
    }
    let link = format!("{base}/#{fragment}");
    let command = format!("python -m lib.desktop_agent --join {}", shlex_quote(&link));
    v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({
            "code": code,
            "link": link,
            "command": command,
            "expires_at": expires_at,
            "ttl": PAIRING_TTL_S,
            "pending": open_existing + 1,
        }),
        request_id,
    )
}

async fn handle_desktop_token_revoke(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    key_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant_id = tenant_id_str(principal);
    let mut get_payload = Map::new();
    get_payload.insert("owner_user_id".to_owned(), Value::from(owner));
    get_payload.insert("tenant_id".to_owned(), Value::String(tenant_id.clone()));
    get_payload.insert("credential_id".to_owned(), Value::String(key_id.to_owned()));
    let row = match routes.query("credential.get", get_payload).await {
        Ok(Value::Object(obj)) if !obj.is_empty() => obj,
        Ok(_) => {
            return Some(v4_not_found(
                method,
                "bridge token not found",
                path,
                request_id,
            ));
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let has_bridge = row
        .get("scopes")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|s| s.as_str() == Some(BRIDGE_SCOPE)));
    if !has_bridge {
        return Some(v4_not_found(
            method,
            "bridge token not found",
            path,
            request_id,
        ));
    }
    // If bound to a desktop node or a live desktop bridge poll was recently seen,
    // fall through cleanly to Python for NodeRegistry.forget_credential + live disconnect.
    if routes.has_recent_desktop_poll() {
        return None;
    }
    let mut idx_payload = Map::new();
    idx_payload.insert(
        "namespace".to_owned(),
        Value::String(NODE_CREDENTIAL_NAMESPACE.to_owned()),
    );
    idx_payload.insert("key".to_owned(), Value::String(format!("{owner}:{key_id}")));
    match routes.query("record.get", idx_payload).await {
        Ok(Value::Null) => {}
        Ok(_) => return None,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    }

    let suffix = match random_hex(8) {
        Ok(h) => h,
        Err(msg) => {
            return Some(v4_storage_problem(
                method,
                &RouteStorageError::new("database_unavailable", msg, true, Some(100), None),
                path,
                request_id,
                false,
            ));
        }
    };
    let mut rev_payload = Map::new();
    rev_payload.insert("owner_user_id".to_owned(), Value::from(owner));
    rev_payload.insert("tenant_id".to_owned(), Value::String(tenant_id));
    rev_payload.insert("credential_id".to_owned(), Value::String(key_id.to_owned()));
    rev_payload.insert("revoked_at".to_owned(), Value::from(now_seconds()));
    if let Err(err) = routes
        .command(
            "credential.revoke",
            rev_payload,
            Some(format!("credential.revoke:{owner}:{key_id}:{suffix}")),
        )
        .await
    {
        return Some(v4_storage_problem(method, &err, path, request_id, false));
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "revoked": key_id,
            "disconnected": [],
        }),
        request_id,
    ))
}

fn desktop_dist_dir(routes: &NativeRoutes) -> PathBuf {
    if let Ok(raw) = std::env::var("TOFU_DESKTOP_DIST_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    routes.data_dir().join("desktop_dist")
}

fn load_desktop_dist_manifest(dist_dir: &Path) -> Map<String, Value> {
    let manifest_path = dist_dir.join("manifest.json");
    let Ok(raw) = fs::read_to_string(manifest_path) else {
        return Map::new();
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(obj)) => obj,
        _ => Map::new(),
    }
}

async fn handle_desktop_build(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let dist_dir = desktop_dist_dir(routes);
    let data = tokio::task::spawn_blocking(move || {
        let manifest = load_desktop_dist_manifest(&dist_dir);
        let linux = manifest
            .get("build")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({"state": "idle"}));
        let windows = manifest
            .get("winbuild")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({"state": "idle"}));
        json!({
            "linux": linux,
            "windows": windows,
        })
    })
    .await
    .unwrap_or_else(|_| json!({"linux": {"state": "idle"}, "windows": {"state": "idle"}}));

    v4_conditional_read_response(method, headers, &data, request_id)
}

fn is_safe_dist_artifact_name(filename: &str) -> bool {
    if filename.is_empty() || filename != filename.trim() || filename.len() > 240 {
        return false;
    }
    let lower = filename.to_ascii_lowercase();
    if filename == "."
        || filename == ".."
        || lower == "manifest.json"
        || lower == "manifest.json.lock"
        || lower.ends_with(".part")
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains(':')
        || filename.bytes().any(|b| b < 32)
    {
        return false;
    }
    Path::new(filename).file_name().and_then(|s| s.to_str()) == Some(filename)
}

async fn handle_desktop_download(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    filename: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    if !is_safe_dist_artifact_name(filename) {
        return v4_not_found(method, "not_found", path, request_id);
    }
    let dist_dir = desktop_dist_dir(routes);
    let fname = filename.to_owned();
    let resolved = tokio::task::spawn_blocking(move || {
        let manifest = load_desktop_dist_manifest(&dist_dir);
        let has_entry = manifest
            .get("artifacts")
            .and_then(Value::as_object)
            .and_then(|a| a.get(&fname))
            .is_some_and(|v| !v.is_null());
        if !has_entry {
            return None;
        }
        let target = dist_dir.join(&fname);
        let meta = fs::symlink_metadata(&target).ok()?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return None;
        }
        Some(target)
    })
    .await
    .ok()
    .flatten();

    let Some(file_path) = resolved else {
        return v4_not_found(method, "not_found", path, request_id);
    };
    let mime = crate::routes::guess_mime_type(filename);
    let extra = vec![(
        http::header::CONTENT_DISPOSITION,
        crate::routes::attachment_content_disposition(filename),
    )];
    serve_conditional_file(
        method,
        headers,
        &file_path,
        mime,
        "private, no-cache",
        &extra,
        "not_found",
        path,
        request_id,
    )
    .await
}

fn append_client_diag_line(diag_path: &Path, line: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = diag_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(diag_path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "client-diag log must not be a symlink",
            ));
        }
        if meta.len().saturating_add(line.len() as u64) > DIAG_ROTATE_BYTES {
            let backup = diag_path.with_extension("log.1");
            let _ = fs::copy(diag_path, &backup);
            let _ = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(diag_path);
        }
    }
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(diag_path)?;
    f.write_all(line)?;
    f.flush()?;
    Ok(())
}

async fn handle_client_diag_submit(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["text"])) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let Some(raw_text) = parsed.get("text").and_then(Value::as_str) else {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "bad_diag",
            "bad_diag",
            path,
            request_id,
        );
    };
    let text = raw_text.trim().to_owned();
    let char_len = text.chars().count();
    if char_len > DIAG_MAX_CHARS {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "diag_too_large",
            "diag_too_large",
            path,
            request_id,
        );
    }
    if text.is_empty() {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "empty_diag",
            "empty_diag",
            path,
            request_id,
        );
    }

    let entry = json!({
        "ts": now_seconds(),
        "owner_user_id": owner,
        "text": text,
    });
    let mut line = serde_json::to_string(&entry).unwrap_or_else(|_| "{}".to_owned());
    line.push('\n');
    let diag_path = routes.logs_dir().join("desktop_client_diag.log");
    let write_res =
        tokio::task::spawn_blocking(move || append_client_diag_line(&diag_path, line.as_bytes()))
            .await;

    match write_res {
        Ok(Ok(())) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"received": char_len}),
            request_id,
        ),
        _ => v4_problem_with_code(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "diag_store_failed",
            "diag_store_failed",
            path,
            request_id,
        ),
    }
}
