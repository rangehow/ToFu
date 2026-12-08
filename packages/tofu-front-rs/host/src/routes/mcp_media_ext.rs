//! Native Rust handlers for remaining MCP lifecycle, Knowledge/Media upload,
//! and Desktop Build routes:
//! - `POST` `/api/v4/mcp/connect`
//! - `POST` `/api/v4/mcp/disconnect`
//! - `POST` `/api/v4/mcp/catalog/install`
//! - `POST` `/api/v4/mcp/updates/apply`
//! - `POST` `/api/v4/knowledge/documents`
//! - `POST` `/api/v4/knowledge/documents/{document_id}/reindex`
//! - `POST` `/api/v4/media/attachments`
//! - `POST` `/api/v4/desktop/build`

use crate::auth::AuthContext;
use crate::routes::{
    is_split_execution, parse_json_body, percent_decode_segment, require_owner_id, v4_bad_request,
    v4_json_response, v4_not_found, v4_problem_with_code, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

const MCP_CATALOG_JSON: &str = include_str!("mcp_catalog.json");

fn mcp_catalog_ids() -> &'static HashSet<String> {
    static IDS: OnceLock<HashSet<String>> = OnceLock::new();
    IDS.get_or_init(|| {
        let mut out = HashSet::new();
        if let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(MCP_CATALOG_JSON) {
            if let Some(arr) = doc.get("catalog").and_then(Value::as_array) {
                for entry in arr {
                    if let Some(id) = entry.get("id").and_then(Value::as_str) {
                        out.insert(id.to_owned());
                    }
                }
            }
        }
        out
    })
}

enum McpMediaExtRoute {
    McpConnect,
    McpDisconnect,
    McpCatalogInstall,
    McpUpdatesApply,
    KnowledgeUpload,
    KnowledgeReindex(String),
    MediaUpload,
    DesktopBuild,
}

fn match_route(method: &Method, path: &str) -> Option<McpMediaExtRoute> {
    if *method != Method::POST {
        return None;
    }
    match path {
        "/api/v4/mcp/connect" => Some(McpMediaExtRoute::McpConnect),
        "/api/v4/mcp/disconnect" => Some(McpMediaExtRoute::McpDisconnect),
        "/api/v4/mcp/catalog/install" => Some(McpMediaExtRoute::McpCatalogInstall),
        "/api/v4/mcp/updates/apply" => Some(McpMediaExtRoute::McpUpdatesApply),
        "/api/v4/knowledge/documents" => Some(McpMediaExtRoute::KnowledgeUpload),
        "/api/v4/media/attachments" => Some(McpMediaExtRoute::MediaUpload),
        "/api/v4/desktop/build" => Some(McpMediaExtRoute::DesktopBuild),
        _ => {
            let rest = path.strip_prefix("/api/v4/knowledge/documents/")?;
            let raw_id = rest.strip_suffix("/reindex")?;
            if raw_id.is_empty() || raw_id.contains('/') {
                return None;
            }
            Some(McpMediaExtRoute::KnowledgeReindex(percent_decode_segment(
                raw_id,
            )?))
        }
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match_route(method, path).is_some()
}

fn load_owner_mcp_config(routes: &NativeRoutes, owner: i64) -> Map<String, Value> {
    let base = routes.config_dir();
    let candidates = [
        base.join("users")
            .join(owner.to_string())
            .join("mcp_servers.json"),
        base.join("mcp_servers.json"),
    ];
    for p in candidates {
        if let Ok(text) = std::fs::read_to_string(&p) {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) {
                return obj;
            }
        }
    }
    Map::new()
}

fn mcp_runtime_unavailable(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "mcp_runtime_unavailable",
        "This MCP operation needs the resident MCP runtime",
        path,
        request_id,
    )
}

fn mcp_connect_unavailable(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    crate::routes::v4_problem_with_code(
        method,
        StatusCode::SERVICE_UNAVAILABLE,
        "mcp_runtime_unavailable",
        "The resident MCP owner could not confirm a connection.",
        path,
        request_id,
    )
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    match route {
        McpMediaExtRoute::McpConnect => {
            let parsed = match parse_json_body(body, headers, false, false, Some(&["server"])) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let target = match parsed.get("server") {
                Some(Value::String(name)) => Some(name.trim()).filter(|name| !name.is_empty()),
                None => None,
                _ => {
                    return Some(v4_bad_request(
                        method,
                        "The MCP server name must be a string.",
                        path,
                        request_id,
                    ))
                }
            };
            if target.is_none() {
                let Some(config) = crate::routes::mcp::load_config(routes, owner) else {
                    return Some(mcp_connect_unavailable(method, path, request_id));
                };
                if !crate::routes::mcp::has_any_enabled_server(&config) {
                    if crate::routes::mcp::has_any_enabled_server(&load_owner_mcp_config(
                        routes, owner,
                    )) {
                        return Some(mcp_connect_unavailable(method, path, request_id));
                    }
                    return Some(v4_json_response(
                        method,
                        StatusCode::OK,
                        &json!({"servers": {}, "total_tools": 0, "execution": {}}),
                        request_id,
                    ));
                }
            }
            let (Some(principal), Some(port)) = (principal, routes.task_execution()) else {
                return Some(mcp_connect_unavailable(method, path, request_id));
            };
            let principal = principal.clone();
            let port = port.clone();
            let target = target.map(str::to_owned);
            let result = tokio::task::spawn_blocking(move || {
                port.connect_configured_mcp(&principal, target.as_deref())
            })
            .await;
            Some(match result {
                Ok(Ok(receipt)) => v4_json_response(method, StatusCode::OK, &receipt, request_id),
                Ok(Err(error)) => crate::routes::v4_problem(
                    method,
                    error.status,
                    &error.code,
                    &error.title,
                    &error.detail,
                    path,
                    request_id,
                ),
                Err(_) => mcp_connect_unavailable(method, path, request_id),
            })
        }
        McpMediaExtRoute::McpDisconnect => {
            let parsed = match parse_json_body(body, headers, false, false, Some(&["server"])) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let target = match parsed.get("server") {
                Some(Value::String(name)) => Some(name.trim()).filter(|name| !name.is_empty()),
                None => None,
                _ => {
                    return Some(v4_bad_request(
                        method,
                        "The MCP server name must be a string.",
                        path,
                        request_id,
                    ))
                }
            };
            let unavailable = || {
                crate::routes::v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "mcp_runtime_unavailable",
                    "The resident MCP owner could not confirm disconnection.",
                    path,
                    request_id,
                )
            };
            let (Some(principal), Some(port)) = (principal, routes.task_execution()) else {
                if target.is_none()
                    && !is_split_execution()
                    && crate::routes::mcp::load_config(routes, owner)
                        .is_some_and(|config| config.is_empty())
                    && load_owner_mcp_config(routes, owner).is_empty()
                {
                    return Some(v4_json_response(
                        method,
                        StatusCode::OK,
                        &json!({"message":"All MCP servers disconnected","execution":{}}),
                        request_id,
                    ));
                }
                return Some(unavailable());
            };
            let principal = principal.clone();
            let port = port.clone();
            let target = target.map(str::to_owned);
            let result = tokio::task::spawn_blocking(move || {
                port.disconnect_configured_mcp(&principal, target.as_deref())
            })
            .await;
            Some(match result {
                Ok(Ok(receipt)) => v4_json_response(method, StatusCode::OK, &receipt, request_id),
                Ok(Err(error)) => crate::routes::v4_problem(
                    method,
                    error.status,
                    &error.code,
                    &error.title,
                    &error.detail,
                    path,
                    request_id,
                ),
                Err(_) => unavailable(),
            })
        }
        McpMediaExtRoute::McpCatalogInstall => {
            let parsed = match parse_json_body(body, headers, false, false, Some(&["env", "id"])) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let server_id = parsed
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if server_id.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "server id is required",
                    path,
                    request_id,
                ));
            }
            if !mcp_catalog_ids().contains(server_id) {
                return Some(v4_not_found(
                    method,
                    &format!("Unknown server: {server_id}"),
                    path,
                    request_id,
                ));
            }
            Some(mcp_runtime_unavailable(method, path, request_id))
        }
        McpMediaExtRoute::McpUpdatesApply => {
            let parsed = match parse_json_body(body, headers, false, false, Some(&["id"])) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let server_id = parsed
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if server_id.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "server id is required",
                    path,
                    request_id,
                ));
            }
            let cfg = load_owner_mcp_config(routes, owner);
            if !cfg.contains_key(server_id) {
                return Some(v4_not_found(
                    method,
                    &format!("Server \"{server_id}\" not in config"),
                    path,
                    request_id,
                ));
            }
            Some(mcp_runtime_unavailable(method, path, request_id))
        }
        McpMediaExtRoute::KnowledgeUpload => Some(
            super::knowledge_batch_upload::upload(
                routes, owner, method, path, headers, body, request_id,
            )
            .await,
        ),
        McpMediaExtRoute::KnowledgeReindex(doc_id) => Some(
            super::knowledge_reindex::reindex(
                routes, owner, &doc_id, method, path, headers, request_id,
            )
            .await,
        ),
        McpMediaExtRoute::MediaUpload => Some(
            super::media_document_upload::upload(
                routes, owner, method, path, headers, body, request_id,
            )
            .await,
        ),
        McpMediaExtRoute::DesktopBuild => {
            let parsed = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let os_key = parsed
                .get("os")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "linux".to_owned());
            if !matches!(os_key.as_str(), "linux" | "windows") {
                return Some(v4_bad_request(
                    method,
                    "os must be one of: linux, windows",
                    path,
                    request_id,
                ));
            }
            if os_key == "windows" {
                let kind = parsed
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "full".to_owned());
                if !matches!(kind.as_str(), "full" | "agent") {
                    return Some(v4_bad_request(
                        method,
                        "kind must be one of: full, agent",
                        path,
                        request_id,
                    ));
                }
            }
            Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "desktop_build_unavailable",
                "Building the desktop app needs the desktop builder",
                path,
                request_id,
            ))
        }
    }
}
