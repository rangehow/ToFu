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
use crate::routes::multipart::parse_multipart;
use crate::routes::{
    is_split_execution, parse_json_body, percent_decode_segment, require_owner_id, v4_bad_request,
    v4_json_response, v4_not_found, v4_storage_problem, v4_unauthorized, NativeRoutes,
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

#[allow(clippy::too_many_arguments)]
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
            let target = parsed
                .get("server")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let cfg = load_owner_mcp_config(routes, owner);
            if !target.is_empty() {
                if !cfg.contains_key(target) {
                    return Some(v4_not_found(
                        method,
                        &format!("Server \"{target}\" not in config"),
                        path,
                        request_id,
                    ));
                }
                return None;
            }
            let any_enabled = cfg.values().any(|v| {
                v.as_object()
                    .and_then(|o| o.get("enabled"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
            });
            if !any_enabled && !routes.has_execution_activity() {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "servers": {},
                        "total_tools": 0,
                        "execution": {},
                    }),
                    request_id,
                ));
            }
            None
        }
        McpMediaExtRoute::McpDisconnect => {
            let parsed = match parse_json_body(body, headers, false, false, Some(&["server"])) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if is_split_execution() || routes.has_execution_activity() {
                return None;
            }
            let target = parsed
                .get("server")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !target.is_empty() {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "message": format!("Disconnected from \"{target}\""),
                        "execution": { "state": "not_split" },
                    }),
                    request_id,
                ));
            }
            let cfg = load_owner_mcp_config(routes, owner);
            let mut exec_map = Map::new();
            for name in cfg.keys() {
                exec_map.insert(name.clone(), json!({ "state": "not_split" }));
            }
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "message": "All MCP servers disconnected",
                    "execution": Value::Object(exec_map),
                }),
                request_id,
            ))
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
            None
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
            None
        }
        McpMediaExtRoute::KnowledgeUpload => {
            let parts = match parse_multipart(headers, body) {
                Ok(p) => p,
                Err(_) => {
                    return Some(v4_bad_request(
                        method,
                        "No files provided",
                        path,
                        request_id,
                    ))
                }
            };
            let has_file = parts.iter().any(|p| {
                matches!(p.name.as_str(), "files" | "file")
                    && p.filename.as_deref().is_some_and(|f| !f.trim().is_empty())
            });
            if !has_file {
                return Some(v4_bad_request(
                    method,
                    "No files provided",
                    path,
                    request_id,
                ));
            }
            None
        }
        McpMediaExtRoute::KnowledgeReindex(doc_id) => {
            let mut q = Map::new();
            q.insert("user_id".to_owned(), Value::from(owner));
            q.insert("document_id".to_owned(), Value::String(doc_id));
            match routes.query("knowledge.document.get", q).await {
                Ok(Value::Null) => Some(v4_not_found(
                    method,
                    "Knowledge document not found",
                    path,
                    request_id,
                )),
                Ok(_) => None,
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        McpMediaExtRoute::MediaUpload => {
            let parts = match parse_multipart(headers, body) {
                Ok(p) => p,
                Err(_) => {
                    return Some(v4_bad_request(method, "No file provided", path, request_id))
                }
            };
            let has_file = parts.iter().any(|p| {
                p.name == "file" && p.filename.as_deref().is_some_and(|f| !f.trim().is_empty())
            });
            if !has_file {
                return Some(v4_bad_request(method, "No file provided", path, request_id));
            }
            None
        }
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
            None
        }
    }
}
