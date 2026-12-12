//! Native Rust handlers for paired desktop/mobile device directory, device
//! policy, device waits, desktop distribution downloads, and client
//! diagnostics routes
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-front-rs/host/src/routes` +
//! `packages/tofu-front-rs/host/src/desktop_domain/{device_policy,device_waits,node_registry}.py` +
//! `packages/tofu-runtime-ops/src/{store,builder,winbuilder}.py`):
//! - `GET` / `HEAD` `/api/v4/devices/defaults`
//! - `GET` / `HEAD` `/api/v4/devices/permissions` (falls through to Python while
//!   a live desktop bridge poll is active within the liveness window)
//! - `GET` / `HEAD` `/api/v4/desktop/device-waits`
//! - `POST` `/api/v4/desktop/device-waits/{wait_id}/cancel`
//! - `GET` / `HEAD` `/api/v4/desktop/nodes` (registered nodes and native v3 presence)
//! - `GET` / `HEAD` `/api/v4/desktop/devices` (native v3 agents and bridge credential metadata)
//! - `GET` / `HEAD` `/api/v4/desktop/client-diag`
//! - `POST` `/api/v4/desktop/client-diag`
//! - `POST` `/api/v4/desktop/token`
//! - `GET` / `HEAD` `/api/v4/desktop/build`
//! - `GET` / `HEAD` `/api/v4/desktop/status` (native presence and local installer manifest)
//! - `GET` / `HEAD` `/api/v4/desktop/download/{filename}` (RAW conditional/Range)
//!
//! Intentionally kept proxied to Python:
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
    v4_json_response, v4_json_response_with_headers, v4_not_found, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tofu_contracts::desktop_pairing::CEILING_TIERS;
use tofu_resource_fabric::network::public_page::PEER_PAGE_PATH;

mod dispatch;
mod distribution;
pub(in crate::routes) mod fabric;
pub(crate) mod pairing_redeem;
mod poll;
mod wake;
#[cfg(unix)]
pub(in crate::routes) use dispatch::CommandFailure;
pub(in crate::routes) use dispatch::DesktopCommands;
pub(super) use fabric::ResourcePresence;
pub(super) use poll::poll_device;

const DEVICE_POLICY_NAMESPACE: &str = "desktop.device_policy.v1";
const NODE_REGISTRY_NAMESPACE: &str = "desktop.node.v1";
const PAIRING_NAMESPACE: &str = "desktop.pairing.v1";
const PAIRING_INDEX_NAMESPACE: &str = "desktop.pairing.index.v1";
const PAIRING_TTL_S: i64 = 300;
const DEVICE_WAIT_NAMESPACE: &str = "desktop.device_wait.v1";
const DEVICE_WAIT_PENDING_NAMESPACE: &str = "desktop.device_wait.pending.v1";
const BRIDGE_SCOPE: &str = "agents:bridge";
const TOKEN_PREFIX_DISPLAY_LEN: usize = 16;
const LIVENESS_WINDOW_S: i64 = 15;
use tofu_contracts::desktop_pairing::DESKTOP_RECORD_LIST_LIMIT as RECORD_LIST_LIMIT;
const DEVICE_WAIT_PAGE_ROWS: usize = 32;
const DIAG_LIST_LIMIT: usize = 20;
const DIAG_MAX_CHARS: usize = 200_000;
const DIAG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;
const DIAG_SEEK_THRESHOLD_BYTES: u64 = 2_000_000;
const DIAG_TAIL_WINDOW_BYTES: u64 = 1_000_000;

const DEFAULT_KINDS: [&str; 3] = tofu_contracts::desktop_pairing::DEVICE_KINDS;

enum DevicesRoute {
    Defaults,
    Ceiling(String),
    Permissions,
    DeviceWaits,
    DeviceWaitCancel(String),
    DesktopStatus,
    DesktopStream(String),
    DesktopNodes,
    DesktopNode(String),
    DesktopNodeConfirm(String),
    DesktopNodeReject(String),
    DesktopDevices,
    DesktopPairCode,
    DesktopToken,
    DesktopTokenRevoke(String),
    DesktopBuild,
    DesktopDownload(String),
    ClientDiag,
    Fabric,
    FabricObservations,
    FabricNetworkRoute,
    FabricWorkspaceMove,
    FabricConfig,
    FabricPeerPublicPage,
    #[cfg(unix)]
    FabricTcpForward,
    FabricSshDiscover(String),
    FabricChangeCreate,
    FabricChange(String),
    FabricChangeConfirm(String),
    FabricChangePrepare(String),
}

fn match_route(path: &str) -> Option<DevicesRoute> {
    match path {
        "/api/v4/devices/defaults" => Some(DevicesRoute::Defaults),
        "/api/v4/devices/permissions" => Some(DevicesRoute::Permissions),
        "/api/v4/devices/fabric" | "/api/v4/resources" => Some(DevicesRoute::Fabric),
        "/api/v4/resources/observations" => Some(DevicesRoute::FabricObservations),
        "/api/v4/resources/network-route" => Some(DevicesRoute::FabricNetworkRoute),
        "/api/v4/resources/workspace-move" => Some(DevicesRoute::FabricWorkspaceMove),
        "/api/v4/devices/fabric/config" => Some(DevicesRoute::FabricConfig),
        PEER_PAGE_PATH => Some(DevicesRoute::FabricPeerPublicPage),
        #[cfg(unix)]
        tofu_resource_fabric::network::tcp_service::OPEN_PATH => {
            Some(DevicesRoute::FabricTcpForward)
        }
        "/api/v4/resources/changes" => Some(DevicesRoute::FabricChangeCreate),
        "/api/v4/desktop/status" => Some(DevicesRoute::DesktopStatus),
        "/api/v4/desktop/device-waits" => Some(DevicesRoute::DeviceWaits),
        "/api/v4/desktop/nodes" => Some(DevicesRoute::DesktopNodes),
        "/api/v4/desktop/devices" => Some(DevicesRoute::DesktopDevices),
        "/api/v4/desktop/pair-code" => Some(DevicesRoute::DesktopPairCode),
        "/api/v4/desktop/token" => Some(DevicesRoute::DesktopToken),
        "/api/v4/desktop/build" => Some(DevicesRoute::DesktopBuild),
        "/api/v4/desktop/client-diag" => Some(DevicesRoute::ClientDiag),
        _ => {
            if let Some(rest) = path.strip_prefix("/api/v4/resources/changes/") {
                if let Some(id) = rest.strip_suffix("/prepare") {
                    if !id.is_empty() && !id.contains('/') {
                        return Some(DevicesRoute::FabricChangePrepare(id.into()));
                    }
                    return None;
                }
                let (id, confirm) = rest
                    .strip_suffix("/confirm")
                    .map_or((rest, false), |id| (id, true));
                if !id.is_empty() && !id.contains('/') {
                    return Some(if confirm {
                        DevicesRoute::FabricChangeConfirm(id.into())
                    } else {
                        DevicesRoute::FabricChange(id.into())
                    });
                }
                return None;
            }
            if let Some(rest) = path.strip_prefix("/api/v4/devices/fabric/ssh-hosts/") {
                if let Some(raw_id) = rest.strip_suffix("/discover") {
                    if !raw_id.is_empty() && !raw_id.contains('/') {
                        return Some(DevicesRoute::FabricSshDiscover(percent_decode_segment(
                            raw_id,
                        )?));
                    }
                }
                return None;
            }
            if let Some(rest) = path.strip_prefix("/api/v4/devices/") {
                if let Some(raw_id) = rest.strip_suffix("/ceiling") {
                    if !raw_id.is_empty() && !raw_id.contains('/') {
                        return Some(DevicesRoute::Ceiling(percent_decode_segment(raw_id)?));
                    }
                }
                return None;
            }
            if let Some(raw_cmd) = path.strip_prefix("/api/v4/desktop/streams/") {
                if !raw_cmd.is_empty() && !raw_cmd.contains('/') {
                    return Some(DevicesRoute::DesktopStream(percent_decode_segment(
                        raw_cmd,
                    )?));
                }
                return None;
            }
            if let Some(rest) = path.strip_prefix("/api/v4/desktop/nodes/") {
                if let Some(raw_id) = rest.strip_suffix("/confirm") {
                    if !raw_id.is_empty() && !raw_id.contains('/') {
                        return Some(DevicesRoute::DesktopNodeConfirm(percent_decode_segment(
                            raw_id,
                        )?));
                    }
                    return None;
                }
                if let Some(raw_id) = rest.strip_suffix("/reject") {
                    if !raw_id.is_empty() && !raw_id.contains('/') {
                        return Some(DevicesRoute::DesktopNodeReject(percent_decode_segment(
                            raw_id,
                        )?));
                    }
                    return None;
                }
                if !rest.is_empty() && !rest.contains('/') {
                    return Some(DevicesRoute::DesktopNode(percent_decode_segment(rest)?));
                }
                return None;
            }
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
        #[cfg(unix)]
        Some(DevicesRoute::FabricTcpForward) => *method == Method::POST,
        Some(
            DevicesRoute::DeviceWaitCancel(_)
            | DevicesRoute::DesktopNodeConfirm(_)
            | DevicesRoute::DesktopNodeReject(_)
            | DevicesRoute::DesktopPairCode
            | DevicesRoute::DesktopToken
            | DevicesRoute::DesktopBuild
            | DevicesRoute::ClientDiag
            | DevicesRoute::FabricPeerPublicPage
            | DevicesRoute::FabricWorkspaceMove
            | DevicesRoute::FabricSshDiscover(_)
            | DevicesRoute::FabricChangeCreate
            | DevicesRoute::FabricChangeConfirm(_)
            | DevicesRoute::FabricChangePrepare(_),
        ) => *method == Method::POST,
        Some(DevicesRoute::Defaults | DevicesRoute::Ceiling(_) | DevicesRoute::FabricConfig) => {
            *method == Method::PUT
        }
        Some(DevicesRoute::DesktopNode(_)) => {
            matches!(*method, Method::PATCH | Method::DELETE)
        }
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
        DevicesRoute::Defaults => match *method {
            Method::GET | Method::HEAD => {
                Some(handle_defaults(routes, method, path, headers, principal, request_id).await)
            }
            Method::PUT => {
                handle_defaults_put(routes, method, path, headers, body, principal, request_id)
                    .await
            }
            _ => None,
        },
        DevicesRoute::Fabric => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(fabric::get(routes, method, path, headers, principal, request_id).await)
        }
        DevicesRoute::FabricObservations if matches!(method, &Method::GET | &Method::HEAD) => {
            Some(fabric::get_observations(routes, method, path, query, principal, request_id).await)
        }
        DevicesRoute::FabricObservations => None,
        DevicesRoute::FabricNetworkRoute if matches!(method, &Method::GET | &Method::HEAD) => Some(
            fabric::get_network_route(routes, method, path, query, principal, request_id).await,
        ),
        DevicesRoute::FabricNetworkRoute => None,
        DevicesRoute::FabricWorkspaceMove
            if matches!(method, &Method::GET | &Method::HEAD | &Method::POST) =>
        {
            let input = (method == Method::POST).then_some((headers, body));
            Some(
                fabric::workspace_move_preflight(
                    routes, method, path, query, input, principal, request_id,
                )
                .await,
            )
        }
        DevicesRoute::FabricWorkspaceMove => None,
        DevicesRoute::FabricConfig => {
            if *method != Method::PUT {
                return None;
            }
            Some(fabric::put(routes, method, path, headers, body, principal, request_id).await)
        }
        DevicesRoute::FabricPeerPublicPage => {
            if method != Method::POST {
                return None;
            }
            Some(
                fabric::peer_public_page(routes, method, headers, body, principal, request_id)
                    .await,
            )
        }
        #[cfg(unix)]
        DevicesRoute::FabricTcpForward => {
            if method != Method::POST {
                return None;
            }
            Some(fabric::tcp::open(routes, method, body, principal, request_id).await)
        }
        DevicesRoute::FabricChangeCreate if method == Method::POST => {
            // A draft can collect the complete resource inventory. Keep its
            // pending state out of the shared device router's stack frame.
            Some(
                Box::pin(fabric::changes_api::create(
                    routes, method, path, headers, body, principal, request_id,
                ))
                .await,
            )
        }
        DevicesRoute::FabricChange(id) if matches!(method, &Method::GET | &Method::HEAD) => {
            Some(fabric::changes_api::view(routes, method, path, &id, principal, request_id).await)
        }
        DevicesRoute::FabricChangeConfirm(id) if method == Method::POST => {
            // Approval reads and settles full change records. Keep that state
            // local to this request instead of growing every device route.
            Some(
                Box::pin(fabric::changes_api::confirm(
                    routes, method, path, &id, body, principal, request_id,
                ))
                .await,
            )
        }
        DevicesRoute::FabricChangePrepare(id) if method == Method::POST => Some(
            fabric::changes_api::prepare(routes, method, path, &id, principal, request_id).await,
        ),
        DevicesRoute::FabricChangeCreate
        | DevicesRoute::FabricChange(_)
        | DevicesRoute::FabricChangeConfirm(_)
        | DevicesRoute::FabricChangePrepare(_) => None,
        DevicesRoute::FabricSshDiscover(node_id) => {
            if *method != Method::POST {
                return None;
            }
            Some(fabric::discover_ssh(routes, method, path, &node_id, principal, request_id).await)
        }
        DevicesRoute::Ceiling(node_id) => {
            if *method != Method::PUT {
                return None;
            }
            handle_ceiling_put(
                routes, method, path, &node_id, headers, body, principal, request_id,
            )
            .await
        }
        DevicesRoute::DesktopStatus => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_desktop_status(routes, method, path, query, headers, principal, request_id).await
        }
        DevicesRoute::DesktopStream(cmd_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let Some(owner) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let stream =
                routes
                    .desktop_commands
                    .command_stream(owner, &tenant_id_str(principal), &cmd_id);
            Some(match stream {
                Ok(stream) if !stream.is_null() => v4_json_response_with_headers(
                    method,
                    StatusCode::OK,
                    &stream,
                    request_id,
                    Some("private, no-store"),
                    &[],
                ),
                Ok(_) => v4_problem_with_code(
                    method,
                    StatusCode::NOT_FOUND,
                    "not_found",
                    "unknown or expired command stream",
                    path,
                    request_id,
                ),
                Err(_) => v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "desktop_stream_unavailable",
                    "desktop command stream unavailable",
                    path,
                    request_id,
                ),
            })
        }
        DevicesRoute::DesktopNode(node_id) => match *method {
            Method::PATCH => {
                handle_desktop_node_rename(
                    routes, method, path, &node_id, headers, body, principal, request_id,
                )
                .await
            }
            Method::DELETE => {
                handle_desktop_node_remove(routes, method, path, &node_id, principal, request_id)
                    .await
            }
            _ => None,
        },
        DevicesRoute::DesktopNodeConfirm(node_id) => {
            if *method != Method::POST {
                return None;
            }
            handle_desktop_node_confirm(
                routes, method, path, &node_id, headers, body, principal, request_id,
            )
            .await
        }
        DevicesRoute::DesktopNodeReject(node_id) => {
            if *method != Method::POST {
                return None;
            }
            handle_desktop_node_reject(routes, method, path, &node_id, principal, request_id).await
        }
        DevicesRoute::Permissions => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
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
            Some(handle_desktop_nodes(routes, method, path, headers, principal, request_id).await)
        }
        DevicesRoute::DesktopDevices => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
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
        DevicesRoute::DesktopBuild => match *method {
            Method::GET | Method::HEAD => Some(
                handle_desktop_build(routes, method, path, headers, principal, request_id).await,
            ),
            Method::POST => Some(
                handle_desktop_build_start(
                    routes, method, path, headers, body, principal, request_id,
                )
                .await,
            ),
            _ => None,
        },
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
    read_device_policy_from_store(routes.route_store(), owner).await
}

async fn read_device_policy_from_store(
    store: &super::RouteStore,
    owner: i64,
) -> Result<(Map<String, Value>, i64), RouteStorageError> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(DEVICE_POLICY_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(owner.to_string()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = store.query("record.get", payload).await?;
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

    // Strict validation matching `packages/tofu-front-rs/host/src/routes`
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
    if let Err(error) = read_device_policy(routes, owner).await {
        return v4_storage_problem(method, &error, path, request_id, false);
    }
    let presence = match read_desktop_presence(routes, owner, &tenant_id_str(principal)).await {
        Ok(presence) => presence,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &json!({"nodes": presence.nodes}),
        request_id,
    )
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
    let presence = match read_desktop_presence(routes, owner, &tenant_id_str(principal)).await {
        Ok(presence) => presence,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let tokens: Vec<Value> = presence
        .credentials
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
            "agents": presence.agents,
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

    let Some(ctx) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let (returned_id, plaintext) = match mint_bridge_credential(routes, ctx, owner, &name).await {
        Ok(minted) => minted,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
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

pub(super) async fn mint_bridge_credential(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    name: &str,
) -> Result<(Value, String), RouteStorageError> {
    let unavailable =
        |message| RouteStorageError::new("database_unavailable", message, true, Some(100), None);
    let token_rand = random_hex(16).map_err(unavailable)?;
    let key_rand = random_hex(8).map_err(unavailable)?;
    let plaintext = format!("tofu_live_{token_rand}");
    let prefix = plaintext[..TOKEN_PREFIX_DISPLAY_LEN].to_owned();
    let key_id = format!("k_{key_rand}");
    let secret_hash = sha256_hex(plaintext.as_bytes());
    let tenant_id = tenant_id_str(Some(principal));
    let account_user_id = principal.account_user_id.trim().to_owned();

    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id));
    payload.insert("credential_id".to_owned(), Value::String(key_id.clone()));
    payload.insert("account_user_id".to_owned(), Value::String(account_user_id));
    payload.insert("name".to_owned(), Value::String(name.to_owned()));
    payload.insert("prefix".to_owned(), Value::String(prefix));
    payload.insert("secret_hash".to_owned(), Value::String(secret_hash));
    payload.insert("scopes".to_owned(), json!([BRIDGE_SCOPE]));
    payload.insert("rate_limit_rpm".to_owned(), Value::from(0));
    payload.insert("rate_limit_tpd".to_owned(), Value::from(0));
    payload.insert("created_at".to_owned(), Value::from(now_seconds()));
    payload.insert("expires_at".to_owned(), Value::Null);
    payload.insert("metadata".to_owned(), Value::Object(Map::new()));

    let row = routes
        .command(
            "credential.create",
            payload,
            Some(format!("credential.create:{key_id}")),
        )
        .await?;
    if !row.is_object() {
        return Err(integrity_err("credential.create returned no credential"));
    }
    let returned_id = row
        .get("id")
        .cloned()
        .unwrap_or_else(|| Value::String(key_id));
    Ok((returned_id, plaintext))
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
    let current = match routes.query("record.get", get_payload).await {
        Ok(current) => current,
        Err(err) if err.code == "database_conflict" => return Ok(false),
        Err(err) => return Err(err),
    };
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
    let command = format!("tofu node --join {}", shlex_quote(&link));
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

struct DesktopDetachment {
    credentials: Vec<String>,
    disconnected: Vec<String>,
}

#[allow(clippy::result_large_err)]
async fn detach_desktop_tokens(
    routes: &NativeRoutes,
    owner: i64,
    detach: tofu_contracts::desktop_pairing::TokenDetach,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Result<Option<DesktopDetachment>, Response<BoxBody>> {
    use tofu_contracts::desktop_pairing::{DETACH, RECORDS};

    if !detach.valid() {
        return Ok(None);
    }
    let suffix = random_hex(8).map_err(|message| {
        v4_storage_problem(
            method,
            &RouteStorageError::new("database_unavailable", message, true, Some(100), None),
            path,
            request_id,
            false,
        )
    })?;
    let key_id = detach.credential_id.as_str();
    let payload = json!({"namespace": RECORDS, "user_id":owner, (DETACH):detach});
    let receipt = match routes
        .command(
            "record.put",
            payload.as_object().unwrap().clone(),
            Some(format!("desktop.token.detach:{owner}:{key_id}:{suffix}")),
        )
        .await
    {
        Ok(receipt) => receipt,
        Err(error) if error.code == "database_conflict" && detach.removal.is_some() => {
            use tofu_contracts::desktop_pairing::NodeCredentialSlot;
            let detail = match detach.removal.as_ref().map(|witness| witness.slot) {
                Some(NodeCredentialSlot::Replacement) => {
                    "Device changed during rejection. Refresh before trying again."
                }
                _ => "Device changed during removal. Refresh before trying again.",
            };
            return Err(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "conflict",
                detail,
                path,
                request_id,
            ));
        }
        Err(error) => return Err(v4_storage_problem(method, &error, path, request_id, false)),
    };
    if receipt["revoked"] == false {
        return Ok(None);
    }
    let detached = serde_json::from_value::<Vec<String>>(receipt["revoked_credentials"].clone());
    let Some(credentials) = detached.ok().filter(|credentials| {
        receipt["revoked"] == true && credentials.iter().any(|id| id == key_id)
    }) else {
        return Err(v4_storage_problem(
            method,
            &RouteStorageError::new(
                "database_protocol_error",
                "Invalid desktop token detachment receipt",
                false,
                None,
                None,
            ),
            path,
            request_id,
            false,
        ));
    };
    let scope = dispatch::CommandBinding::owner_scope(owner, &detach.tenant);
    let mut disconnected = std::collections::BTreeSet::new();
    for credential in &credentials {
        #[cfg(unix)]
        routes
            .workspace_bridge
            .close_tcp_credential(owner, credential);
        routes
            .resource_presence
            .forget_credential(owner, credential);
        match routes
            .desktop_commands
            .engine
            .disconnect_credential(credential, &scope)
        {
            Ok(report) => disconnected.extend(
                report["wire_agent_ids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned),
            ),
            Err(_) => {
                return Err(v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "desktop_engine_unavailable",
                    "The desktop command queue is unavailable",
                    path,
                    request_id,
                ));
            }
        }
    }
    routes.desktop_commands.completed.notify_waiters();
    routes.notify_devices_changed(owner);
    Ok(Some(DesktopDetachment {
        credentials,
        disconnected: disconnected.into_iter().collect(),
    }))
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
    let detach = tofu_contracts::desktop_pairing::TokenDetach {
        credential_id: key_id.to_owned(),
        tenant: tenant_id_str(principal),
        removal: None,
    };
    Some(
        match detach_desktop_tokens(routes, owner, detach, method, path, request_id).await {
            Ok(Some(result)) => v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "revoked": key_id, "disconnected": result.disconnected,
                }),
                request_id,
            ),
            Ok(None) => v4_not_found(method, "bridge token not found", path, request_id),
            Err(response) => response,
        },
    )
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

#[allow(clippy::too_many_arguments)]
async fn handle_desktop_build_start(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, true, None) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let raw_os = match parsed.get("os") {
        None | Some(Value::Null) => "linux".to_owned(),
        Some(Value::String(s)) => {
            let trimmed = s.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                "linux".to_owned()
            } else {
                trimmed
            }
        }
        Some(_) => {
            return v4_bad_request(
                method,
                "os must be one of: linux, windows",
                path,
                request_id,
            )
        }
    };
    if !matches!(raw_os.as_str(), "linux" | "windows") {
        return v4_bad_request(
            method,
            "os must be one of: linux, windows",
            path,
            request_id,
        );
    }
    let kind = if raw_os == "linux" {
        "full".to_owned()
    } else {
        match parsed.get("kind") {
            None | Some(Value::Null) => "full".to_owned(),
            Some(Value::String(s)) => {
                let trimmed = s.trim().to_ascii_lowercase();
                if trimmed.is_empty() {
                    "full".to_owned()
                } else {
                    trimmed
                }
            }
            Some(_) => {
                return v4_bad_request(method, "kind must be one of: full", path, request_id)
            }
        }
    };
    if kind != "full" {
        return v4_bad_request(method, "kind must be one of: full", path, request_id);
    }

    let dist_dir = desktop_dist_dir(routes);
    let version = routes.server_build().to_owned();
    let manifest_key = if raw_os == "windows" {
        "winbuild"
    } else {
        "build"
    };
    let build_state = json!({
        "state": "queued",
        "os": raw_os,
        "kind": kind,
        "version": version,
        "reason": "api",
        "started_at": now_millis() as f64 / 1000.0,
    });
    let state_clone = build_state.clone();
    let manifest_path = dist_dir.join("manifest.json");
    let _ = tokio::task::spawn_blocking(move || {
        let _ =
            crate::routes::update_json_file_atomic(&manifest_path, json!({}), false, |current| {
                let mut obj = current.as_object().cloned().unwrap_or_default();
                obj.insert(manifest_key.to_owned(), state_clone);
                Ok::<(Option<Value>, ()), String>((Some(Value::Object(obj)), ()))
            });
    })
    .await;

    v4_json_response(method, StatusCode::ACCEPTED, &build_state, request_id)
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

fn resolve_dist_artifact(dist_dir: &Path, filename: &str) -> Option<(PathBuf, u64)> {
    if !is_safe_dist_artifact_name(filename) {
        return None;
    }
    let target = dist_dir.join(filename);
    let metadata = fs::symlink_metadata(&target).ok()?;
    metadata.is_file().then_some((target, metadata.len()))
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
        resolve_dist_artifact(&dist_dir, &fname).map(|(target, _)| target)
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
    if let Some(parent) = diag_path.parent().filter(|p| !p.as_os_str().is_empty()) {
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

// ── Wave 6 Desktop Status, Node Mutations & Device Policy Writes ──────

fn detect_visitor_os(ua: &str) -> &'static str {
    let lower = ua.to_ascii_lowercase();
    if lower.is_empty() {
        return "";
    }
    if lower.contains("android")
        || lower.contains("iphone")
        || lower.contains("ipad")
        || lower.contains("ipod")
    {
        return "";
    }
    if lower.contains("windows") {
        return "windows";
    }
    if lower.contains("mac os x") || lower.contains("macintosh") {
        return "macos";
    }
    if lower.contains("linux") || lower.contains("x11") {
        return "linux";
    }
    ""
}

fn server_bind_class() -> &'static str {
    let raw = std::env::var("_TOFU_RUNTIME_HOST")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("BIND_HOST").ok())
        .unwrap_or_else(|| "0.0.0.0".to_owned());
    let host = raw.trim().to_ascii_lowercase();
    if matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        "loopback"
    } else if matches!(host.as_str(), "" | "0.0.0.0" | "::") {
        "all"
    } else {
        "specific"
    }
}

fn host_reachability(host_header: &str) -> &'static str {
    let stripped = host_header.trim();
    let h = if let Some(rest) = stripped.strip_prefix('[') {
        rest.split(']')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    } else {
        stripped
            .split(':')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    };
    if matches!(h.as_str(), "" | "localhost" | "localhost.localdomain") {
        return "loopback";
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        if ip.is_loopback() {
            return "loopback";
        }
        match ip {
            std::net::IpAddr::V4(v4) if v4.is_private() || v4.is_link_local() => {
                return "private";
            }
            std::net::IpAddr::V6(v6) if (v6.segments()[0] & 0xfe00) == 0xfc00 => {
                return "private";
            }
            _ => return "public",
        }
    }
    "public"
}

fn desktop_download_url() -> String {
    let repo = std::env::var("TOFU_UPDATE_REPO")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "rangehow/ToFu".to_owned());
    format!("https://github.com/{repo}/releases/latest")
}

fn read_server_version(routes: &NativeRoutes) -> String {
    let version_file = crate::routes::site_packs::repo_root_dir(routes).join("VERSION");
    fs::read_to_string(version_file)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "0.0.0-dev".to_owned())
}

struct DesktopPresence {
    nodes: Vec<Value>,
    agents: Vec<Value>,
    credentials: Vec<Map<String, Value>>,
    pending_commands: usize,
    observed_at: f64,
}

async fn read_desktop_presence(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
) -> Result<DesktopPresence, RouteStorageError> {
    let credentials = list_bridge_credentials(routes, owner, tenant).await?;
    let credential_rows = credentials
        .iter()
        .filter_map(|credential| {
            let id = credential.get("id")?.as_str()?;
            Some((
                id,
                json!({
                    "id": id,
                    "name": credential.get("name"),
                    "created_at": credential.get("created_at"),
                }),
            ))
        })
        .collect::<HashMap<_, _>>();
    let records = list_node_records(routes, owner).await?;
    // The retained node record is owner-keyed. Its current bridge credential
    // is the tenant boundary, including for offline and pending nodes.
    let records = records
        .iter()
        .filter(|record| {
            record["credentialId"]
                .as_str()
                .is_some_and(|id| credential_rows.contains_key(id))
        })
        .collect::<Vec<_>>();
    let observed_at = now_seconds();
    let owner_scope = dispatch::CommandBinding::owner_scope(owner, tenant);
    let engine = &routes.desktop_commands.engine;
    let mut by_binding = engine
        .list_agents(observed_at, Some(&owner_scope))
        .into_iter()
        .filter_map(|agent| Some((agent["agent_id"].as_str()?.to_owned(), agent)))
        .collect::<HashMap<_, _>>();

    let mut live_by_node = HashMap::new();
    let mut bindings = HashSet::new();
    for record in &records {
        if record["state"] != "active"
            || record
                .get("conflict")
                .is_some_and(|conflict| !conflict.is_null())
        {
            continue;
        }
        let node = record["nodeId"].as_str().expect("validated node identity");
        let credential = record["credentialId"]
            .as_str()
            .expect("validated node credential");
        let binding = dispatch::CommandBinding::new(owner, tenant, node, credential);
        if let Some(mut agent) = by_binding
            .remove(&binding.agent_key)
            .filter(|agent| agent["key_id"] == credential)
        {
            agent["agent_id"] = json!(node);
            agent["user_id"] = json!(owner.to_string());
            live_by_node.insert(node, agent);
        }
        bindings.insert(binding.agent_key);
    }
    let by_id = records
        .iter()
        .map(|record| {
            (
                record["nodeId"].as_str().expect("validated node identity"),
                *record,
            )
        })
        .collect::<HashMap<_, _>>();
    let mut bound_credentials = HashSet::new();
    let mut nodes = Vec::with_capacity(records.len());
    let mut agents = Vec::new();
    for record in records {
        let node = record["nodeId"].as_str().expect("validated node identity");
        let credential = record["credentialId"]
            .as_str()
            .expect("validated node credential");
        bound_credentials.insert(credential);
        if let Some(replacement) = record
            .get("replacement")
            .and_then(|replacement| replacement["credentialId"].as_str())
        {
            bound_credentials.insert(replacement);
        }
        let predecessor = record
            .get("predecessor")
            .and_then(Value::as_str)
            .and_then(|id| {
                by_id.get(id).map(|record| {
                    json!({"node_id":id,"name":record.get("name"),
                    "online":live_by_node.get(id).is_some_and(|agent| agent["online"] == true)})
                })
            });
        let mut row = node_row_from_record(record, credential_rows.get(credential), predecessor);
        if let Some(agent) = live_by_node.get(node) {
            for field in ["online", "last_seen", "version", "system", "share_roots"] {
                row[field] = agent[field].clone();
            }
            if agent["platform"]
                .as_str()
                .is_some_and(|platform| !platform.is_empty())
            {
                row["platform"] = agent["platform"].clone();
            }
            agents.push(agent.clone());
        }
        nodes.push(row);
    }
    for credential in &credentials {
        let Some(id) = credential.get("id").and_then(Value::as_str) else {
            continue;
        };
        if bound_credentials.insert(id) {
            nodes.push(node_row_from_unbound_credential(&credential_rows[id]));
        }
    }

    Ok(DesktopPresence {
        nodes,
        agents,
        credentials,
        pending_commands: engine.pending_commands_for_agents(&owner_scope, &bindings),
        observed_at,
    })
}

#[allow(clippy::too_many_arguments)]
async fn handle_desktop_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let ua = headers
        .get(http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let visitor_os = detect_visitor_os(ua);
    let arch_query = query_param(query, "arch").unwrap_or_default();
    let arch_hint = if arch_query.trim().is_empty() {
        headers
            .get("sec-ch-ua-arch")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    } else {
        &arch_query
    };
    let visitor_arch = distribution::visitor_arch(ua, arch_hint);

    let tenant_id = tenant_id_str(principal);
    if let Err(error) = read_device_policy(routes, owner).await {
        return Some(v4_storage_problem(method, &error, path, request_id, false));
    }
    let presence = match read_desktop_presence(routes, owner, &tenant_id).await {
        Ok(presence) => presence,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let connected = presence.agents.iter().any(|agent| agent["online"] == true);
    let last_poll = presence
        .agents
        .iter()
        .filter_map(|agent| agent["last_seen"].as_f64())
        .reduce(f64::max);
    let seconds_ago =
        last_poll.map(|last| ((presence.observed_at - last).max(0.0) * 10.0).round() / 10.0);

    let host = headers
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| *s == "http" || *s == "https")
        .unwrap_or("http");
    let server_url = format!("{scheme}://{host}");
    let reachability = host_reachability(host);
    let server_version = read_server_version(routes);
    let dist_dir = desktop_dist_dir(routes);
    let download_base = server_url.clone();
    let download_version = server_version.clone();
    let downloads = tokio::task::spawn_blocking(move || {
        distribution::downloads(
            &dist_dir,
            visitor_os,
            visitor_arch,
            &download_base,
            &download_version,
        )
    })
    .await
    .unwrap_or_default();

    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "connected": connected,
            "last_poll": last_poll.unwrap_or(0.0),
            "visitor_os": visitor_os,
            "secondsAgo": seconds_ago,
            "pending_commands": presence.pending_commands,
            "agents": presence.agents,
            "nodes": presence.nodes,
            "setup_state": if connected { "connected" } else { "pair" },
            "download_url": desktop_download_url(),
            "downloads": downloads,
            "server_version": server_version,
            "installers_refreshing": false,
            "server_url": server_url,
            "server_url_reachability": reachability,
            "bridge_tokens_issued": presence.credentials.len(),
            "server_bind": server_bind_class(),
        }),
        request_id,
    ))
}

pub(super) async fn online_adapter_agents(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
) -> Result<Vec<Value>, RouteStorageError> {
    let owner_scope = dispatch::CommandBinding::owner_scope(owner, tenant);
    if !routes
        .desktop_commands
        .engine
        .list_agents(now_seconds(), Some(&owner_scope))
        .iter()
        .any(|agent| agent["online"] == true)
    {
        return Ok(Vec::new());
    }
    let (policy, _) = read_device_policy(routes, owner).await?;
    let mut presence = read_desktop_presence(routes, owner, tenant).await?;
    presence.agents.retain(|agent| {
        let Some(id) = agent["agent_id"].as_str() else {
            return false;
        };
        let egress = &agent["capabilities"]["egress"];
        agent["online"] == true
            && (egress == true || egress.as_u64().is_some_and(|value| value > 0))
            && ceiling_tiers(&policy, id)["egress"] == true
    });
    Ok(presence.agents)
}

#[cfg(unix)]
pub(crate) async fn resource_node_link(
    routes: &NativeRoutes,
    principal: &AuthContext,
    node: &str,
) -> Result<Option<(super::desktop_workspace::Link, Value)>, RouteStorageError> {
    let Some(owner) = require_owner_id(Some(principal)) else {
        return Ok(None);
    };
    if !principal.scopes.contains(BRIDGE_SCOPE) {
        return Ok(None);
    }
    let Some(link) =
        registered_resource_node_link(routes, owner, &tenant_id_str(Some(principal)), node).await?
    else {
        return Ok(None);
    };
    if link.credential != principal.key_id {
        return Ok(None);
    }
    let (policy, _) = read_device_policy(routes, owner).await?;
    Ok(Some((link, ceiling_tiers(&policy, node))))
}

#[cfg(unix)]
pub(crate) async fn registered_resource_node_link(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    node: &str,
) -> Result<Option<super::desktop_workspace::Link>, RouteStorageError> {
    let Some((record, _)) = read_node_row(routes, owner, node).await? else {
        return Ok(None);
    };
    let Some(credential) = record["credentialId"]
        .as_str()
        .filter(|_| record["state"] == "active")
    else {
        return Ok(None);
    };
    Ok(Some(super::desktop_workspace::Link {
        owner,
        tenant: tenant.into(),
        node: node.into(),
        credential: credential.into(),
    }))
}

async fn read_node_row(
    routes: &NativeRoutes,
    owner: i64,
    node_id: &str,
) -> Result<Option<(Map<String, Value>, i64)>, RouteStorageError> {
    read_node_row_from_store(routes.route_store(), owner, node_id).await
}

async fn read_node_row_from_store(
    store: &super::RouteStore,
    owner: i64,
    node_id: &str,
) -> Result<Option<(Map<String, Value>, i64)>, RouteStorageError> {
    if !valid_node_id(node_id) {
        return Ok(None);
    }
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(NODE_REGISTRY_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(format!("{owner}:{node_id}")),
    );
    payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = store.query("record.get", payload).await?;
    if raw.is_null() {
        return Ok(None);
    }
    let Some(obj) = raw.as_object() else {
        return Err(integrity_err("Invalid node registry record"));
    };
    let Some(version) = obj
        .get("version")
        .and_then(Value::as_i64)
        .filter(|v| *v >= 1)
    else {
        return Err(integrity_err("Invalid node registry record"));
    };
    let Some(val) = obj.get("value") else {
        return Err(integrity_err("Invalid node registry record"));
    };
    let rec = validate_node_record(val, owner)?;
    Ok(Some((rec, version)))
}

fn node_policy_witness(
    node_id: &str,
    row: Option<(&Map<String, Value>, i64)>,
    active: bool,
    next: Option<Value>,
) -> Value {
    let mut w = Map::new();
    w.insert("id".to_owned(), Value::String(node_id.to_owned()));
    w.insert(
        "version".to_owned(),
        Value::from(row.map(|(_, v)| v).unwrap_or(0)),
    );
    w.insert(
        "credential".to_owned(),
        row.and_then(|(rec, _)| rec.get("credentialId").cloned())
            .unwrap_or(Value::Null),
    );
    w.insert("active".to_owned(), Value::Bool(active));
    if let Some(next_val) = next {
        w.insert("next".to_owned(), next_val);
    }
    Value::Object(w)
}

async fn commit_device_policy(
    routes: &NativeRoutes,
    owner: i64,
    updated: &Map<String, Value>,
    expected_version: i64,
    nodes: Vec<Value>,
    check_only: bool,
) -> Result<i64, RouteStorageError> {
    let suffix = random_hex(16).map_err(|msg| {
        RouteStorageError::new("database_unavailable", msg, true, Some(100), None)
    })?;
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(DEVICE_POLICY_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(owner.to_string()));
    payload.insert("value".to_owned(), Value::Object(updated.clone()));
    payload.insert("expected_version".to_owned(), Value::from(expected_version));
    let op = if nodes.is_empty() {
        "record.put"
    } else {
        payload.insert("owner".to_owned(), Value::from(owner));
        payload.insert("nodes".to_owned(), Value::Array(nodes));
        payload.insert("check_only".to_owned(), Value::Bool(check_only));
        "record.device_policy_commit"
    };
    let receipt = routes
        .command(op, payload, Some(format!("device-policy:{suffix}")))
        .await?;
    let rev = receipt
        .get("version")
        .and_then(Value::as_i64)
        .unwrap_or(expected_version + 1);
    #[cfg(unix)]
    if !check_only {
        routes
            .workspace_bridge
            .recheck_tcp_ceilings(owner, |node| ceiling_tiers(updated, node)["egress"] == true);
    }
    routes.notify_devices_changed(owner);
    Ok(rev)
}

fn policy_forget_node_in_place(record: &mut Map<String, Value>, node_id: &str) {
    tofu_contracts::desktop_pairing::reset_node_policy(record, node_id);
}

fn desktop_node_detachment(
    node_id: &str,
    credential: &str,
    version: i64,
    tenant: String,
    slot: tofu_contracts::desktop_pairing::NodeCredentialSlot,
) -> tofu_contracts::desktop_pairing::TokenDetach {
    use tofu_contracts::desktop_pairing::{NodeRemovalWitness, TokenDetach};
    TokenDetach {
        credential_id: credential.to_owned(),
        tenant,
        removal: Some(NodeRemovalWitness {
            node_id: node_id.to_owned(),
            version: version as u64,
            slot,
        }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_desktop_node_rename(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    node_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["name"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let name = match optional_str(&parsed, "name", "", Some(80)) {
        Ok(s) => s.trim().to_owned(),
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    if name.is_empty() {
        return Some(v4_bad_request(method, "name is required", path, request_id));
    }

    for _ in 0..4 {
        let Some((mut rec, row_ver)) = (match read_node_row(routes, owner, node_id).await {
            Ok(opt) => opt,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }) else {
            return Some(v4_problem_with_code(
                method,
                StatusCode::NOT_FOUND,
                "not_found",
                "node not found",
                path,
                request_id,
            ));
        };
        let state = rec
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("pending")
            .to_owned();
        let trimmed_80: String = name.chars().take(80).collect();
        if rec.get("name").and_then(Value::as_str) == Some(trimmed_80.as_str()) {
            routes.notify_devices_changed(owner);
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"node_id": node_id, "state": state}),
                request_id,
            ));
        }
        let orig_rec = rec.clone();
        rec.insert("name".to_owned(), Value::String(trimmed_80));
        let witness = node_policy_witness(
            node_id,
            Some((&orig_rec, row_ver)),
            state == "active",
            Some(Value::Object(rec)),
        );
        let (policy, pol_ver) = match read_device_policy(routes, owner).await {
            Ok(pair) => pair,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        match commit_device_policy(routes, owner, &policy, pol_ver, vec![witness], true).await {
            Ok(_) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"node_id": node_id, "state": state}),
                    request_id,
                ));
            }
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    Some(v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "conflict",
        "Device changed during rename. Refresh before retrying.",
        path,
        request_id,
    ))
}

async fn handle_desktop_node_remove(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    node_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let (node, version) = match read_node_row(routes, owner, node_id).await {
        Ok(Some(row)) => row,
        Ok(None) => return Some(v4_not_found(method, "node not found", path, request_id)),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    use tofu_contracts::desktop_pairing::NodeCredentialSlot;
    let slot = NodeCredentialSlot::Primary;
    let credential = slot.credential(&node).expect("validated node credential");
    let detach =
        desktop_node_detachment(node_id, credential, version, tenant_id_str(principal), slot);
    let credential = detach.credential_id.clone();
    Some(
        match detach_desktop_tokens(routes, owner, detach, method, path, request_id).await {
            Ok(Some(result)) => v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "removed": node_id, "credential": credential, "disconnected": result.disconnected,
                }),
                request_id,
            ),
            Ok(None) => v4_not_found(method, "node credential unavailable", path, request_id),
            Err(response) => response,
        },
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_desktop_node_confirm(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    node_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["name"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let name_opt = match optional_str(&parsed, "name", "", Some(80)) {
        Ok(s) => {
            let t = s.trim().to_owned();
            (!t.is_empty()).then_some(t)
        }
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some((orig_rec, row_ver)) = (match read_node_row(routes, owner, node_id).await {
        Ok(opt) => opt,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    }) else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::NOT_FOUND,
            "not_found",
            "node not found",
            path,
            request_id,
        ));
    };

    let predecessor = orig_rec
        .get("predecessor")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    if let Some(predecessor) = predecessor {
        let unavailable = || {
            Some(v4_not_found(
                method,
                "This confirmation requires a current online predecessor.",
                path,
                request_id,
            ))
        };
        let Some(credential) = orig_rec
            .get("predecessorCredentialId")
            .and_then(Value::as_str)
        else {
            return unavailable();
        };
        if orig_rec.get("state").and_then(Value::as_str) != Some("pending") {
            return unavailable();
        }
        let previous = match read_node_row(routes, owner, predecessor).await {
            Ok(previous) => previous,
            Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
        };
        if !previous.is_some_and(|(record, _)| {
            record.get("state").and_then(Value::as_str) == Some("active")
                && record.get("credentialId").and_then(Value::as_str) == Some(credential)
        }) {
            return unavailable();
        }
        let binding = dispatch::CommandBinding::new(
            owner,
            &tenant_id_str(principal),
            predecessor,
            credential,
        );
        // A live predecessor stays registered alongside the confirmed node.
        if routes
            .desktop_commands
            .engine
            .online_connection(&binding.agent_key, &binding.owner_scope, now_seconds())
            .is_null()
        {
            return unavailable();
        }
    }

    let mut updated = orig_rec.clone();
    let orig_state = orig_rec
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("pending")
        .to_owned();
    let orig_cred = orig_rec
        .get("credentialId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let now = now_seconds();

    if orig_state == "pending" {
        updated.insert("state".to_owned(), Value::String("active".to_owned()));
        updated.insert("confirmedAt".to_owned(), Value::from(now));
        if predecessor.is_some() {
            updated.insert("predecessor".to_owned(), Value::Null);
            updated.remove("predecessorCredentialId");
        }
    } else if let ("active", Some(replacement)) = (
        orig_state.as_str(),
        orig_rec.get("replacement").and_then(Value::as_object),
    ) {
        use tofu_contracts::desktop_pairing::{Replacement, RECORDS, REPLACE};
        let Some(credential) = replacement.get("credentialId").and_then(Value::as_str) else {
            let error = integrity_err("Pending desktop replacement has no credential");
            return Some(v4_storage_problem(method, &error, path, request_id, false));
        };
        let suffix = match random_hex(16) {
            Ok(suffix) => suffix,
            Err(message) => {
                let error =
                    RouteStorageError::new("database_unavailable", message, true, Some(100), None);
                return Some(v4_storage_problem(method, &error, path, request_id, false));
            }
        };
        let request = Replacement {
            node_id: node_id.to_owned(),
            node_version: row_ver as u64,
            old_credential: orig_cred,
            pending_credential: credential.to_owned(),
            tenant: tenant_id_str(principal),
            name: name_opt,
        };
        let payload = json!({"namespace": RECORDS, (REPLACE): request});
        let result = routes
            .command(
                "record.put",
                payload.as_object().unwrap().clone(),
                Some(format!("desktop-replacement:{suffix}")),
            )
            .await;
        return Some(match result {
            Ok(receipt) => {
                #[cfg(unix)]
                routes
                    .workspace_bridge
                    .close_tcp_credential(owner, &request.old_credential);
                routes.notify_devices_changed(owner);
                v4_json_response(method, StatusCode::OK, &receipt, request_id)
            }
            Err(error) if error.code == "database_conflict" => v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "conflict",
                "Device changed during confirmation. Refresh before retrying.",
                path,
                request_id,
            ),
            Err(error) => v4_storage_problem(method, &error, path, request_id, false),
        });
    } else if orig_rec.get("conflict").is_none_or(Value::is_null) && name_opt.is_none() {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "conflict",
            "This node is already confirmed.",
            path,
            request_id,
        ));
    }
    updated.insert("conflict".to_owned(), Value::Null);
    if let Some(n) = name_opt {
        let trimmed: String = n.chars().take(80).collect();
        updated.insert("name".to_owned(), Value::String(trimmed));
    }

    let new_state = updated
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("active")
        .to_owned();
    let new_cred = updated
        .get("credentialId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let state_or_cred_changed = orig_state != new_state || orig_cred != new_cred;

    let witness = node_policy_witness(
        node_id,
        Some((&orig_rec, row_ver)),
        orig_state == "active",
        Some(Value::Object(updated)),
    );
    let (mut policy, pol_ver) = match read_device_policy(routes, owner).await {
        Ok(pair) => pair,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let check_only = if state_or_cred_changed {
        policy_forget_node_in_place(&mut policy, node_id);
        false
    } else {
        true
    };
    match commit_device_policy(routes, owner, &policy, pol_ver, vec![witness], check_only).await {
        Ok(_) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "node_id": node_id,
                "state": new_state,
                "revoked_credentials": [],
                "disconnected": [],
            }),
            request_id,
        )),
        Err(err) if err.code == "database_conflict" => Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "conflict",
            "Device changed during confirmation. Refresh before retrying.",
            path,
            request_id,
        )),
        Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
}

async fn handle_desktop_node_reject(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    node_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant_id = tenant_id_str(principal);
    let Some((orig_rec, row_ver)) = (match read_node_row(routes, owner, node_id).await {
        Ok(opt) => opt,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    }) else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::NOT_FOUND,
            "not_found",
            "node not found",
            path,
            request_id,
        ));
    };
    use tofu_contracts::desktop_pairing::NodeCredentialSlot;
    let (slot, state) = if orig_rec.get("state").and_then(Value::as_str) == Some("pending") {
        (NodeCredentialSlot::Primary, "removed")
    } else {
        (NodeCredentialSlot::Replacement, "active")
    };
    let Some(credential) = slot.credential(&orig_rec) else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "conflict",
            "This node has no pairing waiting for confirmation.",
            path,
            request_id,
        ));
    };
    let detach = desktop_node_detachment(node_id, credential, row_ver, tenant_id, slot);
    Some(
        match detach_desktop_tokens(routes, owner, detach, method, path, request_id).await {
            Ok(Some(result)) => v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "node_id": node_id, "state": state, "revoked_credentials": result.credentials,
                    "disconnected": result.disconnected,
                }),
                request_id,
            ),
            Ok(None) => v4_not_found(method, "node credential unavailable", path, request_id),
            Err(response) => response,
        },
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_defaults_put(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&DEFAULT_KINDS)) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let mut witnesses: HashMap<String, Value> = HashMap::new();
    for (kind, val) in &parsed {
        match val {
            Value::Null => {}
            Value::String(node_id) if !node_id.is_empty() && node_id.chars().count() <= 256 => {
                if kind == "browser" {
                    match super::browser::bridge_status(routes, owner).await {
                        Ok(status)
                            if status["clients"].as_array().is_some_and(|clients| {
                                clients.iter().any(|client| client["client_id"] == *node_id)
                            }) =>
                        {
                            continue
                        }
                        Err(_) => {
                            return Some(v4_problem_with_code(
                                method,
                                StatusCode::SERVICE_UNAVAILABLE,
                                "browser_bridge_unavailable",
                                "Browser device status is unavailable.",
                                path,
                                request_id,
                            ))
                        }
                        _ => {}
                    }
                    return Some(v4_not_found(
                        method,
                        "Device not found for browser",
                        path,
                        request_id,
                    ));
                }
                let row = match read_node_row(routes, owner, node_id).await {
                    Ok(opt) => opt,
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                };
                let Some((rec, ver)) =
                    row.filter(|(r, _)| r.get("state").and_then(Value::as_str) == Some("active"))
                else {
                    return Some(v4_not_found(
                        method,
                        &format!("Device not found for {kind}"),
                        path,
                        request_id,
                    ));
                };
                witnesses
                    .entry(node_id.clone())
                    .or_insert_with(|| node_policy_witness(node_id, Some((&rec, ver)), true, None));
            }
            _ => {
                return Some(v4_bad_request(
                    method,
                    &format!("Invalid device policy DefaultsRequest ({kind})"),
                    path,
                    request_id,
                ));
            }
        }
    }

    let witness_list: Vec<Value> = witnesses.into_values().collect();
    for _ in 0..4 {
        let (mut record, version) = match read_device_policy(routes, owner).await {
            Ok(pair) => pair,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let orig = record.clone();
        if let Some(defaults) = record.get_mut("defaults").and_then(Value::as_object_mut) {
            for (kind, val) in &parsed {
                defaults.insert(kind.clone(), val.clone());
            }
        }
        let unchanged = record == orig;
        if unchanged && witness_list.is_empty() {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "defaults": record.get("defaults").cloned().unwrap_or_else(|| json!({})),
                    "rev": version,
                    "execution": "not_split",
                }),
                request_id,
            ));
        }
        let check_only = unchanged && !witness_list.is_empty();
        if !check_only {
            record.remove("last_ceiling_write");
        }
        let commit_doc = if check_only { &orig } else { &record };
        match commit_device_policy(
            routes,
            owner,
            commit_doc,
            version,
            witness_list.clone(),
            check_only,
        )
        .await
        {
            Ok(rev) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "defaults": commit_doc.get("defaults").cloned().unwrap_or_else(|| json!({})),
                        "rev": rev,
                        "execution": "not_split",
                    }),
                    request_id,
                ));
            }
            Err(err) if err.code == "database_conflict" => {
                if witness_list.is_empty() {
                    continue;
                }
                if let Ok((_, next_ver)) = read_device_policy(routes, owner).await {
                    if next_ver != version {
                        continue;
                    }
                }
                return Some(v4_storage_problem(method, &err, path, request_id, false));
            }
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    Some(crate::routes::v4_conflict(
        method,
        "Device policy changed concurrently; retry.",
        path,
        request_id,
    ))
}
#[allow(clippy::too_many_arguments)]
async fn handle_ceiling_put(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    node_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["tiers", "expected_revision"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let row = match read_node_row(routes, owner, node_id).await {
        Ok(opt) => opt,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some((rec, node_ver)) =
        row.filter(|(r, _)| r.get("state").and_then(Value::as_str) == Some("active"))
    else {
        return Some(v4_not_found(method, "Device not found", path, request_id));
    };

    let Some(expected_rev) = parsed
        .get("expected_revision")
        .and_then(crate::routes::is_strict_int)
        .filter(|&v| v >= 0)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid device policy CeilingRequest (expected_revision)",
            path,
            request_id,
        ));
    };
    let Some(tiers_obj) = parsed.get("tiers").and_then(Value::as_object) else {
        return Some(v4_bad_request(
            method,
            "Invalid device policy CeilingRequest (tiers)",
            path,
            request_id,
        ));
    };
    for (k, v) in tiers_obj {
        if k == "read" {
            if v.as_bool() != Some(true) {
                return Some(v4_bad_request(
                    method,
                    "Invalid device policy CeilingRequest (tiers.read)",
                    path,
                    request_id,
                ));
            }
        } else if CEILING_TIERS.contains(&k.as_str()) {
            if !v.is_boolean() {
                return Some(v4_bad_request(
                    method,
                    &format!("Invalid device policy CeilingRequest (tiers.{k})"),
                    path,
                    request_id,
                ));
            }
        } else {
            return Some(v4_bad_request(
                method,
                &format!("Invalid device policy CeilingRequest (tiers.{k})"),
                path,
                request_id,
            ));
        }
    }

    let mut ceiling = Map::new();
    for tier in CEILING_TIERS {
        let enabled = tiers_obj
            .get(tier)
            .and_then(Value::as_bool)
            .unwrap_or(false);
        ceiling.insert(tier.to_owned(), Value::Bool(enabled));
    }
    let ceiling_val = Value::Object(ceiling);
    let witness = node_policy_witness(node_id, Some((&rec, node_ver)), true, None);

    for _ in 0..4 {
        let (mut record, version) = match read_device_policy(routes, owner).await {
            Ok(pair) => pair,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        if version != expected_rev {
            let is_replay = version == expected_rev + 1
                && record.get("last_ceiling_write").and_then(Value::as_str) == Some(node_id)
                && record
                    .get("ceilings")
                    .and_then(Value::as_object)
                    .and_then(|c| c.get(node_id))
                    == Some(&ceiling_val);
            if is_replay {
                return match commit_device_policy(
                    routes,
                    owner,
                    &record,
                    version,
                    vec![witness],
                    true,
                )
                .await
                {
                    Ok(rev) => {
                        let mut view = offline_permissions_view(&record, node_id, rev);
                        if let Some(obj) = view.as_object_mut() {
                            obj.insert(
                                "execution".to_owned(),
                                Value::String("not_split".to_owned()),
                            );
                        }
                        Some(v4_json_response(method, StatusCode::OK, &view, request_id))
                    }
                    Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
                };
            }
            return Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "stale_device_policy",
                "Device permissions changed; reread before saving.",
                path,
                request_id,
            ));
        }
        let orig = record.clone();
        if let Some(ceilings) = record.get_mut("ceilings").and_then(Value::as_object_mut) {
            ceilings.insert(node_id.to_owned(), ceiling_val.clone());
        }
        let unchanged = record == orig;
        let check_only = unchanged;
        if !check_only {
            record.insert(
                "last_ceiling_write".to_owned(),
                Value::String(node_id.to_owned()),
            );
        }
        let commit_doc = if check_only { &orig } else { &record };
        match commit_device_policy(
            routes,
            owner,
            commit_doc,
            version,
            vec![witness.clone()],
            check_only,
        )
        .await
        {
            Ok(rev) => {
                let mut view = offline_permissions_view(commit_doc, node_id, rev);
                if let Some(obj) = view.as_object_mut() {
                    obj.insert(
                        "execution".to_owned(),
                        Value::String("not_split".to_owned()),
                    );
                }
                return Some(v4_json_response(method, StatusCode::OK, &view, request_id));
            }
            Err(err) if err.code == "database_conflict" => {
                if let Ok((_, next_ver)) = read_device_policy(routes, owner).await {
                    if next_ver != version {
                        continue;
                    }
                }
                return Some(v4_storage_problem(method, &err, path, request_id, false));
            }
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    Some(crate::routes::v4_conflict(
        method,
        "Device policy changed concurrently; retry.",
        path,
        request_id,
    ))
}
