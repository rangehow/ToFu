//! Native Rust handlers for paired desktop/mobile device directory, device
//! policy, device waits, resource fabric, desktop bridge poll/WS, desktop
//! distribution downloads, and client diagnostics routes:
//! - `GET` / `HEAD` / `PUT` `/api/v4/devices/defaults`
//! - `PUT` `/api/v4/devices/{id}/ceiling`
//! - `GET` / `HEAD` `/api/v4/devices/permissions`
//! - `GET` / `HEAD` `/api/v4/desktop/device-waits`
//! - `POST` `/api/v4/desktop/device-waits/{wait_id}/cancel`
//! - `GET` / `HEAD` / `POST` / `PATCH` / `DELETE` `/api/v4/desktop/nodes*`
//! - `GET` / `HEAD` `/api/v4/desktop/devices`
//! - `GET` / `HEAD` `/api/v4/desktop/streams/{cmd_id}`
//! - `GET` / `HEAD` / `POST` `/api/v4/desktop/client-diag`
//! - `POST` `/api/v4/desktop/pair-code`, `POST` `/api/v4/desktop/token`,
//!   `DELETE` `/api/v4/desktop/token/{id}`
//! - `GET` / `HEAD` / `POST` `/api/v4/desktop/build`
//! - `GET` / `HEAD` `/api/v4/desktop/status`
//! - `GET` / `HEAD` `/api/v4/desktop/download/{filename}` (conditional/Range)
//! - Resource fabric routes (`/api/v4/devices/fabric*`, `/api/v4/resources*`)
//! - Bridge transport (`/api/desktop/{pair,poll,ws}`)

use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, percent_decode_path, percent_decode_segment, random_hex, require_owner_id,
    sha256_hex, tenant_id_str, v4_json_response_with_headers, v4_problem_with_code,
    v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use tofu_resource_fabric::network::public_page::PEER_PAGE_PATH;

mod client_diag;
mod desktop_release;
mod dispatch;
mod distribution;
pub(in crate::routes) mod fabric;
mod node_lifecycle;
mod node_registry;
pub(crate) mod pairing_redeem;
mod pairing_tokens;
mod policy;
mod poll;
mod waits;
mod wake;
pub(crate) mod ws;

#[cfg(unix)]
pub(in crate::routes) use dispatch::CommandFailure;
pub(in crate::routes) use dispatch::DesktopCommands;
pub(super) use fabric::ResourcePresence;
pub(super) use poll::poll_device;

// Cross-module and sibling-submodule re-exports
use desktop_release::{load_desktop_dist_manifest, resolve_dist_artifact};
pub(super) use node_registry::online_adapter_agents;
#[cfg(test)]
use node_registry::NODE_REGISTRY_NAMESPACE;
use node_registry::{list_node_records, read_node_row, read_node_row_from_store};
#[cfg(unix)]
pub(crate) use node_registry::{registered_resource_node_link, resource_node_link};
pub(super) use pairing_tokens::mint_bridge_credential;
use pairing_tokens::pairing_digest;
use policy::{ceiling_tiers, read_device_policy, read_device_policy_from_store, BRIDGE_SCOPE};
#[cfg(test)]
use policy::{empty_policy_record, DEVICE_POLICY_NAMESPACE};
use waits::DEVICE_WAIT_PAGE_ROWS;

use client_diag::{handle_client_diag, handle_client_diag_submit};
use desktop_release::{
    handle_desktop_build, handle_desktop_build_start, handle_desktop_download,
    handle_desktop_status,
};
use node_lifecycle::{
    handle_desktop_node_confirm, handle_desktop_node_reject, handle_desktop_node_remove,
    handle_desktop_node_rename,
};
use node_registry::{handle_desktop_devices, handle_desktop_nodes};
use pairing_tokens::{
    handle_desktop_pair_code_mint, handle_desktop_token_mint, handle_desktop_token_revoke,
};
use policy::{handle_ceiling_put, handle_defaults, handle_defaults_put, handle_permissions};
use waits::{handle_device_wait_cancel, handle_device_waits};

pub(super) const LIVENESS_WINDOW_S: i64 = 15;
use tofu_contracts::desktop_pairing::DESKTOP_RECORD_LIST_LIMIT as RECORD_LIST_LIMIT;

pub(super) enum DevicesRoute {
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

pub(super) fn match_route(path: &str) -> Option<DevicesRoute> {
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
                if let Some(raw_id) = rest.strip_suffix("/prepare") {
                    if !raw_id.is_empty() && !raw_id.contains('/') {
                        return Some(DevicesRoute::FabricChangePrepare(percent_decode_segment(
                            raw_id,
                        )?));
                    }
                    return None;
                }
                let (raw_id, confirm) = rest
                    .strip_suffix("/confirm")
                    .map_or((rest, false), |id| (id, true));
                if !raw_id.is_empty() && !raw_id.contains('/') {
                    let id = percent_decode_segment(raw_id)?;
                    return Some(if confirm {
                        DevicesRoute::FabricChangeConfirm(id)
                    } else {
                        DevicesRoute::FabricChange(id)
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

pub(super) fn integrity_err(message: impl Into<String>) -> RouteStorageError {
    RouteStorageError::new("database_integrity", message, false, None, None)
}

#[cfg(test)]
mod route_match_tests {
    use super::*;

    #[test]
    fn fabric_change_route_percent_decodes_id_segments() {
        assert!(matches!(
            match_route("/api/v4/resources/changes/chg%2D123"),
            Some(DevicesRoute::FabricChange(id)) if id == "chg-123"
        ));
        assert!(matches!(
            match_route("/api/v4/resources/changes/chg%2D123/confirm"),
            Some(DevicesRoute::FabricChangeConfirm(id)) if id == "chg-123"
        ));
        assert!(matches!(
            match_route("/api/v4/resources/changes/chg%2D123/prepare"),
            Some(DevicesRoute::FabricChangePrepare(id)) if id == "chg-123"
        ));
        assert!(match_route("/api/v4/resources/changes/bad%2Fslash").is_none());
    }
}
