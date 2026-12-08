//! Native Rust handlers for owner-scoped MCP server configuration & idle
//! introspection routes (mirrors `routes/api_v1/mcp.py` + `lib/mcp/{config,transport}.py`):
//! - `GET` / `HEAD` `/api/v4/mcp/servers` (when 0 servers configured or all
//!   configured servers are disabled and no recent bridge activity)
//! - `POST` `/api/v4/mcp/servers` (owner config upsert; the live bridge must
//!   own Overleaf and Xuecheng settings)
//! - `DELETE` `/api/v4/mcp/servers/{name}` (when non-split and server is absent
//!   or disabled with no recent bridge activity)
//! - `PUT` `/api/v4/mcp/servers/{name}/tools` (when non-split and server is
//!   absent -> 404 or disabled with no recent bridge activity)
//! - `GET` / `HEAD` `/api/v4/mcp/tools` (when 0 enabled servers and no recent
//!   bridge activity)
//! - `GET` / `HEAD` `/api/v4/mcp/catalog` (curated catalog + custom cards when
//!   0 enabled servers and no recent bridge activity)
//!
//! Any enabled MCP server or recent connect/install activity falls through
//! cleanly to Python's live `MCPBridge`.

use crate::auth::AuthContext;
use crate::routes::execution::McpSettingsSnapshot;
use crate::routes::{
    now_seconds, parse_json_body, percent_decode_segment, query_param, require_owner_id,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_internal_error,
    v4_json_response, v4_not_found, v4_problem_with_code, v4_unauthorized, JsonFileError,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::OnceLock;

const MCP_CATALOG_JSON: &str = include_str!("mcp_catalog.json");

const PUBLIC_CONFIG_FIELDS: &[&str] = &[
    "command",
    "args",
    "transport",
    "enabled",
    "description",
    "timeout",
];

fn catalog_doc() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(|| serde_json::from_str(MCP_CATALOG_JSON).unwrap_or_else(|_| json!({})))
}

fn config_path(routes: &NativeRoutes, owner_user_id: i64) -> PathBuf {
    routes
        .config_dir()
        .join("mcp_servers")
        .join(format!("{owner_user_id}.json"))
}

async fn settings_snapshot(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    config: &Map<String, Value>,
) -> Option<McpSettingsSnapshot> {
    let snapshot = match (principal, routes.task_execution()) {
        (Some(principal), Some(port)) => {
            let principal = principal.clone();
            let port = port.clone();
            tokio::task::spawn_blocking(move || port.mcp_settings_snapshot(&principal))
                .await
                .ok()?
                .ok()?
        }
        _ => None,
    };
    snapshot.or_else(|| (!has_any_enabled_server(config)).then(McpSettingsSnapshot::default))
}

fn settings_unavailable(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    crate::routes::v4_problem_with_code(
        method,
        StatusCode::SERVICE_UNAVAILABLE,
        "mcp_runtime_unavailable",
        "The owner MCP Settings snapshot is unavailable.",
        path,
        request_id,
    )
}

fn live_settings_required(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    crate::routes::v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "mcp_live_state_unavailable",
        "The native MCP owner cannot save Overleaf or Xuecheng settings.",
        path,
        request_id,
    )
}

fn apply_cached_status(row: &mut Value, settings: &McpSettingsSnapshot, name: &str) {
    if let Some(live) = settings.servers.get(name) {
        row["connected"] = json!(true);
        row["parked"] = json!(live.parked);
        row["tools_count"] = json!(live.tool_names.len());
        row["server_version"] = json!(live.server_version);
        row["server_impl_name"] = json!(live.server_impl_name);
        row["protocol_version"] = json!(live.protocol_version);
        row["compatibility_notice"] = json!(live.compatibility_notice);
    }
    row["breaker"] = settings.breaker.get(name).cloned().unwrap_or(Value::Null);
    row["cred_health"] = settings
        .cred_health
        .get(name)
        .cloned()
        .unwrap_or(Value::Null);
}

pub(super) fn load_config(routes: &NativeRoutes, owner_user_id: i64) -> Option<Map<String, Value>> {
    let path = config_path(routes, owner_user_id);
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => Some(map),
            _ => None,
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(Map::new()),
        Err(_) => None,
    }
}

fn is_overleaf_or_xuecheng(name: &str, cfg: &Map<String, Value>) -> bool {
    let lowered = name.to_ascii_lowercase();
    if lowered.contains("overleaf") || lowered.contains("xuecheng") {
        return true;
    }
    let cmd = cfg
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let url = cfg
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    cmd.contains("overleaf")
        || cmd.contains("xuecheng")
        || url.contains("overleaf")
        || url.contains("xuecheng")
}

pub(super) fn has_any_enabled_server(config: &Map<String, Value>) -> bool {
    config.values().any(|v| {
        v.as_object()
            .map(|o| o.get("enabled").and_then(Value::as_bool).unwrap_or(true))
            .unwrap_or(true)
    })
}

fn normalize_transport(cfg: &Map<String, Value>) -> String {
    let raw = cfg
        .get("transport")
        .and_then(Value::as_str)
        .unwrap_or("stdio")
        .trim()
        .to_ascii_lowercase();
    let raw = if raw.is_empty() {
        "stdio"
    } else {
        raw.as_str()
    };
    match raw {
        "http" | "https" | "streamable_http" | "streamablehttp" => "streamable-http".to_owned(),
        other => other.to_owned(),
    }
}

fn is_valid_transport(t: &str) -> bool {
    matches!(t, "stdio" | "sse" | "streamable-http")
}

fn is_stdio(t: &str) -> bool {
    !matches!(t, "sse" | "streamable-http")
}

fn extract_placeholders(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == b'$' && bytes[i + 1] == b'{' {
            if let Some(rel_end) = raw[i + 2..].find('}') {
                let var = &raw[i + 2..i + 2 + rel_end];
                if is_valid_placeholder_name(var) {
                    out.push(var.to_owned());
                    i = i + 2 + rel_end + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

fn is_valid_placeholder_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_exact_placeholder(raw: &str) -> bool {
    let t = raw.trim();
    t.starts_with("${") && t.ends_with('}') && is_valid_placeholder_name(&t[2..t.len() - 1])
}

fn redact_url(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_owned();
    };
    if query.is_empty() {
        return base.to_owned();
    }
    let mut parts = Vec::new();
    for pair in query.split('&') {
        if let Some((key, val)) = pair.split_once('=') {
            if is_exact_placeholder(val) {
                parts.push(format!("{key}={val}"));
            } else if val.is_empty() {
                parts.push(format!("{key}="));
            } else {
                parts.push(format!("{key}=***"));
            }
        } else {
            parts.push(pair.to_owned());
        }
    }
    format!("{base}?{}", parts.join("&"))
}

fn mask_header_literal(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::new();
    let mut chunk_start = 0usize;
    let mut i = 0usize;
    while i + 3 < bytes.len() {
        if bytes[i] == b'$' && bytes[i + 1] == b'{' {
            if let Some(rel_end) = value[i + 2..].find('}') {
                let var = &value[i + 2..i + 2 + rel_end];
                if is_valid_placeholder_name(var) {
                    let chunk = &value[chunk_start..i];
                    if !chunk.is_empty() {
                        if chunk.chars().count() <= 8 && chunk.contains(' ') {
                            out.push_str(chunk);
                        } else {
                            out.push_str("***");
                        }
                    }
                    out.push_str("${");
                    out.push_str(var);
                    out.push('}');
                    i = i + 2 + rel_end + 1;
                    chunk_start = i;
                    continue;
                }
            }
        }
        i += 1;
    }
    let tail = &value[chunk_start..];
    if !tail.is_empty() {
        if tail.chars().count() <= 8 && tail.contains(' ') {
            out.push_str(tail);
        } else {
            out.push_str("***");
        }
    }
    out
}

fn redact_config(cfg: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in cfg {
        if PUBLIC_CONFIG_FIELDS.contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
        }
    }
    if let Some(Value::Object(headers)) = cfg.get("headers") {
        if !headers.is_empty() {
            let mut hmap = Map::new();
            for (k, v) in headers {
                let raw = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                hmap.insert(k.clone(), Value::String(mask_header_literal(&raw)));
            }
            out.insert("headers".to_owned(), Value::Object(hmap));
        }
    }
    if let Some(url) = cfg
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.insert("url".to_owned(), Value::String(redact_url(url)));
    }
    out
}

fn header_env_keys(cfg: &Map<String, Value>) -> Vec<String> {
    let mut keys = BTreeSet::new();
    if let Some(Value::Object(headers)) = cfg.get("headers") {
        for v in headers.values() {
            let raw = match v {
                Value::String(s) => s.as_str(),
                _ => continue,
            };
            for k in extract_placeholders(raw) {
                keys.insert(k);
            }
        }
    }
    if let Some(url) = cfg.get("url").and_then(Value::as_str) {
        for k in extract_placeholders(url) {
            keys.insert(k);
        }
    }
    keys.into_iter().collect()
}

fn stored_env_keys(cfg: &Map<String, Value>) -> Vec<String> {
    cfg.get("env")
        .and_then(Value::as_object)
        .map(|env| {
            env.iter()
                .filter_map(|(k, v)| {
                    v.as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(|_| k.clone())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn disabled_tools_list(cfg: &Map<String, Value>) -> Vec<String> {
    cfg.get("disabled_tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn owner_has_enabled_servers(routes: &NativeRoutes, owner_user_id: i64) -> Option<bool> {
    let config = load_config(routes, owner_user_id)?;
    Some(has_any_enabled_server(&config))
}

pub fn claims_mutation(method: &Method, path: &str) -> bool {
    if *method == Method::POST
        && (path == "/api/v4/mcp/servers" || path == "/api/v4/mcp/catalog/uninstall")
    {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/mcp/servers/") {
        if *method == Method::DELETE && !rest.is_empty() && !rest.contains('/') {
            return true;
        }
        if *method == Method::PUT {
            if let Some(name) = rest.strip_suffix("/tools") {
                return !name.is_empty() && !name.contains('/');
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
pub async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    // GET /api/v4/mcp/catalog/install/status
    if path == "/api/v4/mcp/catalog/install/status"
        && matches!(method, &Method::GET | &Method::HEAD)
    {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let server_id = query_param(query, "id")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        if server_id.is_empty() {
            return Some(v4_bad_request(
                method,
                "server id is required",
                path,
                request_id,
            ));
        }
        let Some(config) = load_config(routes, owner) else {
            return Some(settings_unavailable(method, path, request_id));
        };
        if !config.contains_key(&server_id) {
            return Some(v4_not_found(
                method,
                &format!("Unknown server: {server_id}"),
                path,
                request_id,
            ));
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "status": "unknown", "id": server_id }),
            request_id,
        ));
    }

    // GET /api/v4/mcp/updates
    if path == "/api/v4/mcp/updates" && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(_owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "updates": {}, "checked_at": now_seconds() }),
            request_id,
        ));
    }

    // POST /api/v4/mcp/catalog/uninstall
    if path == "/api/v4/mcp/catalog/uninstall" && *method == Method::POST {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let data = match parse_json_body(body, headers, false, false, Some(&["id", "purge"])) {
            Ok(m) => m,
            Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
        };
        let server_id = data
            .get("id")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let purge = match data.get("purge") {
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
            Some(Value::String(s)) => !s.is_empty(),
            _ => false,
        };
        if server_id.is_empty() {
            return Some(v4_bad_request(
                method,
                "server id is required",
                path,
                request_id,
            ));
        }
        let Some(config) = load_config(routes, owner) else {
            return Some(settings_unavailable(method, path, request_id));
        };
        if let Some(existing) = config.get(&server_id).and_then(Value::as_object) {
            if existing
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true)
                || is_overleaf_or_xuecheng(&server_id, existing)
            {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "mcp_live_state_unavailable",
                    "Manage this enabled server through its native MCP runtime",
                    path,
                    request_id,
                ));
            }
        }
        let cpath = config_path(routes, owner);
        let sid_clone = server_id.clone();
        if purge {
            match update_json_file_atomic(
                &cpath,
                Value::Object(Map::new()),
                true,
                move |current| -> Result<(Option<Value>, ()), String> {
                    let mut map = match current {
                        Value::Object(m) => m,
                        _ => return Err("MCP config is not a JSON object".to_owned()),
                    };
                    if map.remove(&sid_clone).is_some() {
                        Ok((Some(Value::Object(map)), ()))
                    } else {
                        Ok((None, ()))
                    }
                },
            ) {
                Ok(()) => {
                    return Some(v4_json_response(
                        method,
                        StatusCode::OK,
                        &json!({
                            "message": format!("Uninstalled {server_id}"),
                            "purged": true,
                        }),
                        request_id,
                    ));
                }
                Err(_) => {
                    return Some(v4_internal_error(
                        method,
                        "Failed to remove MCP server configuration",
                        path,
                        request_id,
                    ));
                }
            }
        }
        match update_json_file_atomic(
            &cpath,
            Value::Object(Map::new()),
            true,
            move |current| -> Result<(Option<Value>, bool), String> {
                let mut map = match current {
                    Value::Object(m) => m,
                    _ => return Err("MCP config is not a JSON object".to_owned()),
                };
                let Some(Value::Object(row)) = map.get_mut(&sid_clone) else {
                    return Ok((None, false));
                };
                row.insert("enabled".to_owned(), Value::Bool(false));
                Ok((Some(Value::Object(map)), true))
            },
        ) {
            Ok(true) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "message": format!("{server_id} disabled (credentials kept for re-enable)"),
                        "purged": false,
                    }),
                    request_id,
                ));
            }
            Ok(false) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "message": format!("{server_id} was not installed"),
                        "purged": false,
                    }),
                    request_id,
                ));
            }
            Err(_) => {
                return Some(v4_internal_error(
                    method,
                    "Failed to update MCP server configuration",
                    path,
                    request_id,
                ));
            }
        }
    }
    // GET /api/v4/mcp/servers
    if path == "/api/v4/mcp/servers" && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let Some(config) = load_config(routes, owner) else {
            return Some(settings_unavailable(method, path, request_id));
        };
        let Some(settings) = settings_snapshot(routes, principal, &config).await else {
            return Some(settings_unavailable(method, path, request_id));
        };
        let mut servers = Vec::with_capacity(config.len());
        for (name, val) in &config {
            let Some(srv_cfg) = val.as_object() else {
                continue;
            };
            let has_env = srv_cfg
                .get("env")
                .and_then(Value::as_object)
                .is_some_and(|e| !e.is_empty());
            let disabled = disabled_tools_list(srv_cfg);
            let mut row = json!({
                "name": name,
                "config": Value::Object(redact_config(srv_cfg)),
                "has_env": has_env,
                "header_env_keys": header_env_keys(srv_cfg),
                "enabled": srv_cfg.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                "connected": false,
                "parked": false,
                "tools_count": 0,
                "tool_names": [],
                "disabled_tools": disabled,
                "enabled_tools_count": 0,
                "server_version": "",
                "server_impl_name": "",
                "protocol_version": "",
                "compatibility_notice": null,
                "breaker": null,
                "cred_health": null,
            });
            if let Some(live) = settings.servers.get(name) {
                row["tool_names"] = json!(live.tool_names);
                row["enabled_tools_count"] = json!(live
                    .tool_names
                    .iter()
                    .filter(|tool| !disabled.contains(tool))
                    .count());
            }
            apply_cached_status(&mut row, &settings, name);
            servers.push(row);
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "servers": servers }),
            request_id,
        ));
    }

    // GET /api/v4/mcp/tools
    if path == "/api/v4/mcp/tools" && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let inventory = match (
            load_config(routes, owner),
            principal,
            routes.task_execution(),
        ) {
            (Some(config), _, _) if !has_any_enabled_server(&config) => {
                Some(crate::routes::execution::McpToolInventory::default())
            }
            (Some(_), Some(principal), Some(port)) => {
                let principal = principal.clone();
                let port = port.clone();
                tokio::task::spawn_blocking(move || port.mcp_tool_inventory(&principal))
                    .await
                    .ok()
                    .flatten()
            }
            _ => None,
        };
        let Some(inventory) = inventory else {
            return Some(crate::routes::v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "mcp_runtime_unavailable",
                "The owner MCP tool inventory is unavailable.",
                path,
                request_id,
            ));
        };
        let server = query_param(query, "server").unwrap_or_default();
        let server = server.trim();
        let tools: Vec<_> = inventory
            .tools
            .into_iter()
            .filter(|tool| server.is_empty() || tool.server == server)
            .collect();
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "tools": tools,
                "total": tools.len(),
                "servers_connected": inventory.servers_connected,
            }),
            request_id,
        ));
    }

    // GET /api/v4/mcp/catalog
    if path == "/api/v4/mcp/catalog" && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let Some(config) = load_config(routes, owner) else {
            return Some(settings_unavailable(method, path, request_id));
        };
        let Some(settings) = settings_snapshot(routes, principal, &config).await else {
            return Some(settings_unavailable(method, path, request_id));
        };
        let doc = catalog_doc();
        let curated = doc
            .get("catalog")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let cat_custom = doc
            .get("cat_custom")
            .and_then(Value::as_str)
            .unwrap_or("custom");
        let health_probe = doc
            .get("health_probe_contract")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let mut entries = Vec::with_capacity(curated.len() + config.len());
        let mut catalog_ids = HashSet::new();
        for item in curated {
            let Some(mut obj) = item.as_object().cloned() else {
                continue;
            };
            let sid = obj
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            catalog_ids.insert(sid.clone());
            let srv_cfg = config.get(&sid).and_then(Value::as_object);
            let installed = srv_cfg.is_some();
            let env_keys = srv_cfg.map(stored_env_keys).unwrap_or_default();
            let disabled = srv_cfg.map(disabled_tools_list).unwrap_or_default();
            obj.insert("installed".to_owned(), Value::Bool(installed));
            obj.insert("connected".to_owned(), Value::Bool(false));
            obj.insert("parked".to_owned(), Value::Bool(false));
            obj.insert("tools_count".to_owned(), Value::from(0));
            obj.insert(
                "disabled_tools".to_owned(),
                Value::Array(disabled.into_iter().map(Value::String).collect()),
            );
            obj.insert("server_version".to_owned(), Value::String(String::new()));
            obj.insert("server_impl_name".to_owned(), Value::String(String::new()));
            obj.insert("protocol_version".to_owned(), Value::String(String::new()));
            obj.insert("compatibility_notice".to_owned(), Value::Null);
            obj.insert(
                "stored_env_keys".to_owned(),
                Value::Array(env_keys.into_iter().map(Value::String).collect()),
            );
            obj.insert("breaker".to_owned(), Value::Null);
            obj.insert("cred_health".to_owned(), Value::Null);
            let mut row = Value::Object(obj);
            apply_cached_status(&mut row, &settings, &sid);
            entries.push(row);
        }
        for (sid, val) in &config {
            if catalog_ids.contains(sid) {
                continue;
            }
            let Some(srv_cfg) = val.as_object() else {
                continue;
            };
            let env_keys = stored_env_keys(srv_cfg);
            let env_specs: Vec<Value> = env_keys
                .iter()
                .map(|k| json!({ "key": k, "label": k, "required": false, "secret": true }))
                .collect();
            let redacted = redact_config(srv_cfg);
            let desc = srv_cfg
                .get("description")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Custom MCP server (from mcp_servers.json)");
            let mut row = json!({
                "id": sid,
                "name": sid,
                "description": desc,
                "icon": "🔌",
                "category": cat_custom,
                "command": srv_cfg.get("command").and_then(Value::as_str).unwrap_or(""),
                "args": srv_cfg.get("args").cloned().unwrap_or_else(|| json!([])),
                "transport": srv_cfg.get("transport").and_then(Value::as_str).unwrap_or("stdio"),
                "env_specs": env_specs,
                "url": srv_cfg.get("url").and_then(Value::as_str).unwrap_or(""),
                "headers": redacted.get("headers").cloned().unwrap_or_else(|| json!({})),
                "tags": ["custom"],
                "custom": true,
                "installed": true,
                "connected": false,
                "parked": false,
                "tools_count": 0,
                "disabled_tools": disabled_tools_list(srv_cfg),
                "server_version": "",
                "server_impl_name": "",
                "protocol_version": "",
                "compatibility_notice": null,
                "stored_env_keys": env_keys,
                "breaker": null,
                "cred_health": null,
            });
            apply_cached_status(&mut row, &settings, sid);
            entries.push(row);
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "catalog": entries,
                "health_probe_contract": health_probe,
                "mcp_tool_summary": settings.tool_summary,
            }),
            request_id,
        ));
    }

    // POST /api/v4/mcp/servers
    if path == "/api/v4/mcp/servers" && *method == Method::POST {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let mut data = match parse_json_body(body, headers, false, false, None) {
            Ok(m) => m,
            Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
        };
        let name = data
            .remove("name")
            .and_then(|v| v.as_str().map(|s| s.trim().to_owned()))
            .unwrap_or_default();
        if name.is_empty() {
            return Some(v4_bad_request(
                method,
                "Server name is required",
                path,
                request_id,
            ));
        }
        let transport = normalize_transport(&data);
        if !is_valid_transport(&transport) {
            return Some(v4_bad_request(
                method,
                &format!(
                    "Unknown transport '{transport}'. Expected one of: sse, stdio, streamable-http"
                ),
                path,
                request_id,
            ));
        }
        data.insert("transport".to_owned(), Value::String(transport.clone()));
        if is_stdio(&transport)
            && !data
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        {
            return Some(v4_bad_request(
                method,
                "command is required for stdio transport",
                path,
                request_id,
            ));
        }
        if !is_stdio(&transport)
            && !data
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        {
            return Some(v4_bad_request(
                method,
                &format!("url is required for {transport} transport"),
                path,
                request_id,
            ));
        }
        if let Some(hdrs) = data.get("headers") {
            if !hdrs.is_null() && !hdrs.is_object() {
                return Some(v4_bad_request(
                    method,
                    "headers must be an object",
                    path,
                    request_id,
                ));
            }
        }
        if is_overleaf_or_xuecheng(&name, &data) {
            return Some(live_settings_required(method, path, request_id));
        }

        enum SaveError {
            BadConfig,
            NeedsLiveState,
        }
        let cpath = config_path(routes, owner);
        let name_clone = name.clone();
        match update_json_file_atomic(
            &cpath,
            Value::Object(Map::new()),
            true,
            move |current| -> Result<(Option<Value>, ()), SaveError> {
                let Value::Object(mut map) = current else {
                    return Err(SaveError::BadConfig);
                };
                if map
                    .get(&name_clone)
                    .and_then(Value::as_object)
                    .is_some_and(|existing| is_overleaf_or_xuecheng(&name_clone, existing))
                {
                    return Err(SaveError::NeedsLiveState);
                }
                map.insert(name_clone, Value::Object(data));
                Ok((Some(Value::Object(map)), ()))
            },
        ) {
            Ok(()) => {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "message": format!("Server \"{name}\" configured") }),
                    request_id,
                ));
            }
            Err(JsonFileError::Mutator(SaveError::NeedsLiveState)) => {
                return Some(live_settings_required(method, path, request_id));
            }
            Err(JsonFileError::Mutator(SaveError::BadConfig)) => {
                return Some(v4_bad_request(
                    method,
                    "MCP config is not a JSON object",
                    path,
                    request_id,
                ));
            }
            Err(_) => {
                return Some(v4_internal_error(
                    method,
                    "Failed to save MCP server configuration",
                    path,
                    request_id,
                ));
            }
        }
    }

    // DELETE /api/v4/mcp/servers/{name}
    if *method == Method::DELETE {
        if let Some(raw_name) = path.strip_prefix("/api/v4/mcp/servers/") {
            if !raw_name.is_empty() && !raw_name.contains('/') {
                let name = percent_decode_segment(raw_name)?;
                let Some(owner) = require_owner_id(principal) else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                if let (Some(principal), Some(port)) = (principal, routes.task_execution()) {
                    let principal = principal.clone();
                    let port = port.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        port.remove_mcp_server(&principal, &name)
                    })
                    .await;
                    return Some(match result {
                        Ok(Ok(receipt)) => {
                            v4_json_response(method, StatusCode::OK, &receipt, request_id)
                        }
                        Ok(Err(error)) => crate::routes::v4_problem(
                            method,
                            error.status,
                            &error.code,
                            &error.title,
                            &error.detail,
                            path,
                            request_id,
                        ),
                        Err(_) => settings_unavailable(method, path, request_id),
                    });
                }
                let Some(config) = load_config(routes, owner) else {
                    return Some(settings_unavailable(method, path, request_id));
                };
                if let Some(existing) = config.get(&name).and_then(Value::as_object) {
                    if existing
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true)
                        || is_overleaf_or_xuecheng(&name, existing)
                    {
                        return Some(v4_problem_with_code(
                            method,
                            StatusCode::CONFLICT,
                            "mcp_live_state_unavailable",
                            "Manage this enabled server through its native MCP runtime",
                            path,
                            request_id,
                        ));
                    }
                }
                let cpath = config_path(routes, owner);
                let name_clone = name.clone();
                match update_json_file_atomic(
                    &cpath,
                    Value::Object(Map::new()),
                    true,
                    move |current| -> Result<(Option<Value>, ()), String> {
                        let mut map = match current {
                            Value::Object(m) => m,
                            _ => return Err("MCP config is not a JSON object".to_owned()),
                        };
                        if map.remove(&name_clone).is_some() {
                            Ok((Some(Value::Object(map)), ()))
                        } else {
                            Ok((None, ()))
                        }
                    },
                ) {
                    Ok(()) => {
                        return Some(v4_json_response(
                            method,
                            StatusCode::OK,
                            &json!({
                                "message": format!("Server \"{name}\" removed"),
                                "execution": { "state": "not_split" },
                            }),
                            request_id,
                        ));
                    }
                    Err(_) => {
                        return Some(v4_internal_error(
                            method,
                            "Failed to remove MCP server configuration",
                            path,
                            request_id,
                        ));
                    }
                }
            }
        }
    }

    // PUT /api/v4/mcp/servers/{name}/tools
    if *method == Method::PUT {
        if let Some(rest) = path.strip_prefix("/api/v4/mcp/servers/") {
            if let Some(raw_name) = rest.strip_suffix("/tools") {
                if !raw_name.is_empty() && !raw_name.contains('/') {
                    let name = percent_decode_segment(raw_name)?;
                    let Some(owner) = require_owner_id(principal) else {
                        return Some(v4_unauthorized(method, path, request_id));
                    };
                    let data = match parse_json_body(
                        body,
                        headers,
                        false,
                        false,
                        Some(&["disabled_tools"]),
                    ) {
                        Ok(m) => m,
                        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
                    };
                    let disabled_raw = match data.get("disabled_tools") {
                        None => Vec::new(),
                        Some(Value::Array(arr)) => {
                            let mut set = BTreeSet::new();
                            for item in arr {
                                let Some(s) = item.as_str() else {
                                    return Some(v4_bad_request(
                                        method,
                                        "disabled_tools must be a list of tool names",
                                        path,
                                        request_id,
                                    ));
                                };
                                if s.trim().is_empty() {
                                    return Some(v4_bad_request(
                                        method,
                                        "disabled_tools must be a list of tool names",
                                        path,
                                        request_id,
                                    ));
                                }
                                set.insert(s.to_owned());
                            }
                            set.into_iter().collect::<Vec<_>>()
                        }
                        _ => {
                            return Some(v4_bad_request(
                                method,
                                "disabled_tools must be a list of tool names",
                                path,
                                request_id,
                            ));
                        }
                    };
                    if let (Some(principal), Some(port)) = (principal, routes.task_execution()) {
                        let principal = principal.clone();
                        let port = port.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            port.replace_mcp_tool_filter(&principal, &name, &disabled_raw)
                        })
                        .await;
                        return Some(match result {
                            Ok(Ok(receipt)) => {
                                v4_json_response(method, StatusCode::OK, &receipt, request_id)
                            }
                            Ok(Err(error)) => crate::routes::v4_problem(
                                method,
                                error.status,
                                &error.code,
                                &error.title,
                                &error.detail,
                                path,
                                request_id,
                            ),
                            Err(_) => settings_unavailable(method, path, request_id),
                        });
                    }
                    let Some(config) = load_config(routes, owner) else {
                        return Some(settings_unavailable(method, path, request_id));
                    };
                    let Some(existing) = config.get(&name).and_then(Value::as_object) else {
                        return Some(v4_not_found(
                            method,
                            &format!("Server \"{name}\" not in config"),
                            path,
                            request_id,
                        ));
                    };
                    if has_any_enabled_server(&config) || is_overleaf_or_xuecheng(&name, existing) {
                        return Some(v4_problem_with_code(
                            method,
                            StatusCode::CONFLICT,
                            "mcp_live_state_unavailable",
                            "Manage enabled servers through the native MCP runtime",
                            path,
                            request_id,
                        ));
                    }
                    let cpath = config_path(routes, owner);
                    let name_clone = name.clone();
                    let disabled_clone = disabled_raw.clone();
                    match update_json_file_atomic(
                        &cpath,
                        Value::Object(Map::new()),
                        true,
                        move |current| -> Result<(Option<Value>, bool), String> {
                            let mut map = match current {
                                Value::Object(m) => m,
                                _ => return Err("MCP config is not a JSON object".to_owned()),
                            };
                            let Some(Value::Object(row)) = map.get_mut(&name_clone) else {
                                return Ok((None, false));
                            };
                            row.insert(
                                "disabled_tools".to_owned(),
                                Value::Array(
                                    disabled_clone.into_iter().map(Value::String).collect(),
                                ),
                            );
                            Ok((Some(Value::Object(map)), true))
                        },
                    ) {
                        Ok(true) => {
                            return Some(v4_json_response(
                                method,
                                StatusCode::OK,
                                &json!({
                                    "server": name,
                                    "disabled_tools": disabled_raw,
                                    "mcp_tool_summary": { "servers": [], "total": 0 },
                                    "execution": { "state": "not_split" },
                                }),
                                request_id,
                            ));
                        }
                        Ok(false) => {
                            return Some(v4_not_found(
                                method,
                                &format!("Server \"{name}\" not in config"),
                                path,
                                request_id,
                            ));
                        }
                        Err(_) => {
                            return Some(v4_internal_error(
                                method,
                                "Failed to update MCP tool filter",
                                path,
                                request_id,
                            ));
                        }
                    }
                }
            }
        }
    }

    None
}
