//! Native Rust handlers for remaining MCP lifecycle and Knowledge/Media upload routes:
//! - `POST` `/api/v4/mcp/connect`
//! - `POST` `/api/v4/mcp/disconnect`
//! - `POST` `/api/v4/mcp/catalog/install`
//! - `POST` `/api/v4/mcp/updates/apply`
//! - `POST` `/api/v4/knowledge/documents`
//! - `POST` `/api/v4/knowledge/documents/{document_id}/reindex`
//! - `POST` `/api/v4/media/attachments`

use crate::auth::AuthContext;
use crate::routes::mcp;
use crate::routes::{
    is_split_execution, parse_json_body, percent_decode_segment, raw_json_response,
    require_owner_id, update_json_file_atomic, v4_bad_request, v4_internal_error, v4_json_response,
    v4_not_found, v4_problem_with_code, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

enum McpMediaExtRoute {
    McpConnect,
    McpDisconnect,
    McpCatalogInstall,
    McpUpdatesApply,
    KnowledgeUpload,
    KnowledgeReindex(String),
    MediaUpload,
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

fn mcp_connect_unavailable(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::SERVICE_UNAVAILABLE,
        "mcp_runtime_unavailable",
        "The resident MCP owner could not confirm a connection.",
        path,
        request_id,
    )
}

fn mcp_live_settings_required(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "mcp_live_state_unavailable",
        "The native MCP owner cannot save Overleaf or Xuecheng settings.",
        path,
        request_id,
    )
}

fn build_catalog_server_config(
    entry: &Map<String, Value>,
    merged_env: &Map<String, Value>,
    existing: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut config = Map::new();
    let transport = mcp::normalize_transport(entry);
    config.insert("transport".to_owned(), Value::String(transport.clone()));
    config.insert("enabled".to_owned(), Value::Bool(true));
    let desc = entry
        .get("description")
        .or_else(|| entry.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    config.insert("description".to_owned(), Value::String(desc));
    if let Some(timeout) = entry.get("timeout").filter(|v| !v.is_null()) {
        config.insert("timeout".to_owned(), timeout.clone());
    }

    if !mcp::is_stdio(&transport) {
        let endpoint = entry
            .get("endpoint")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        config.insert("url".to_owned(), Value::String(endpoint));
        if let Some(headers) = entry.get("headers").and_then(Value::as_object) {
            if !headers.is_empty() {
                config.insert("headers".to_owned(), Value::Object(headers.clone()));
            }
        }
    } else {
        if let Some(cmd) = entry.get("command") {
            config.insert("command".to_owned(), cmd.clone());
        }
        let args = entry
            .get("args")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        config.insert("args".to_owned(), Value::Array(args));
    }

    let env_specs = entry
        .get("env_specs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut spec_keys: HashSet<String> = HashSet::new();
    let mut env = Map::new();
    let mut extra_args: Vec<Value> = Vec::new();

    for spec in env_specs {
        let Some(key) = spec.get("key").and_then(Value::as_str) else {
            continue;
        };
        if key.is_empty() {
            continue;
        }
        spec_keys.insert(key.to_owned());
        let val = merged_env
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if val.is_empty() {
            continue;
        }
        match key {
            "FILESYSTEM_ALLOWED_DIRS" => {
                for dir in val.split(',') {
                    let dir = dir.trim();
                    if !dir.is_empty() {
                        extra_args.push(Value::String(dir.to_owned()));
                    }
                }
            }
            "POSTGRES_CONNECTION_STRING" | "SQLITE_DB_PATH" | "REDIS_URL" | "MONGODB_URI" => {
                extra_args.push(Value::String(val.to_owned()));
            }
            "ZAPIER_MCP_URL" => {
                config.insert("url".to_owned(), Value::String(val.to_owned()));
            }
            "SUPABASE_ACCESS_TOKEN" => {
                extra_args.push(Value::String("--access-token".to_owned()));
                extra_args.push(Value::String(val.to_owned()));
            }
            _ => {
                env.insert(key.to_owned(), Value::String(val.to_owned()));
            }
        }
    }

    for (k, v) in merged_env {
        if !spec_keys.contains(k) {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                env.insert(k.clone(), Value::String(s.to_owned()));
            }
        }
    }

    if !extra_args.is_empty() {
        let entry_args = config
            .entry("args".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(arr) = entry_args.as_array_mut() {
            arr.extend(extra_args);
        }
    }
    if !env.is_empty() {
        config.insert("env".to_owned(), Value::Object(env));
    }
    if let Some(disabled) = existing
        .and_then(|ex| ex.get("disabled_tools"))
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
    {
        config.insert("disabled_tools".to_owned(), Value::Array(disabled.clone()));
    }
    config
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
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
                let Some(config) = mcp::load_config_async(routes, owner).await else {
                    return Some(mcp_connect_unavailable(method, path, request_id));
                };
                if !mcp::has_any_enabled_server(&config) {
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
            let result = crate::spawn_blocking(move || {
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
                    && mcp::load_config_async(routes, owner)
                        .await
                        .is_some_and(|config| config.is_empty())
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
            let result = crate::spawn_blocking(move || {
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
            let user_env = match parsed.get("env") {
                None | Some(Value::Null) => None,
                Some(Value::Object(obj)) => Some(obj),
                _ => {
                    return Some(v4_bad_request(
                        method,
                        "env must be an object",
                        path,
                        request_id,
                    ))
                }
            };
            let Some(entry) = mcp::catalog_entry(server_id) else {
                return Some(v4_not_found(
                    method,
                    &format!("Unknown server: {server_id}"),
                    path,
                    request_id,
                ));
            };
            if mcp::is_overleaf_or_xuecheng(server_id, &entry) {
                return Some(mcp_live_settings_required(method, path, request_id));
            }
            let Some(config) = mcp::load_config_async(routes, owner).await else {
                return Some(mcp_connect_unavailable(method, path, request_id));
            };
            let existing = config.get(server_id).and_then(Value::as_object);
            if existing.is_some_and(|ex| mcp::is_overleaf_or_xuecheng(server_id, ex)) {
                return Some(mcp_live_settings_required(method, path, request_id));
            }

            let mut merged_env = existing
                .and_then(|ex| ex.get("env"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if server_id == "zapier" && !merged_env.contains_key("ZAPIER_MCP_URL") {
                if let Some(prev_url) = existing
                    .and_then(|ex| ex.get("url"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    merged_env.insert(
                        "ZAPIER_MCP_URL".to_owned(),
                        Value::String(prev_url.to_owned()),
                    );
                }
            }
            if let Some(provided) = user_env {
                for (k, v) in provided {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        merged_env.insert(k.clone(), Value::String(s.to_owned()));
                    }
                }
            }

            if let Some(specs) = entry.get("env_specs").and_then(Value::as_array) {
                for spec in specs {
                    let required = spec
                        .get("required")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !required {
                        continue;
                    }
                    let key = spec.get("key").and_then(Value::as_str).unwrap_or("");
                    if key.is_empty() {
                        continue;
                    }
                    let present = merged_env
                        .get(key)
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty());
                    if !present {
                        let label = spec.get("label").and_then(Value::as_str).unwrap_or(key);
                        return Some(v4_bad_request(
                            method,
                            &format!("Required: {label}"),
                            path,
                            request_id,
                        ));
                    }
                }
            }

            let server_cfg = build_catalog_server_config(&entry, &merged_env, existing);
            let cpath = mcp::config_path(routes, owner);
            let sid_for_save = server_id.to_owned();
            let save_res = crate::spawn_blocking(move || {
                update_json_file_atomic(
                    &cpath,
                    Value::Object(Map::new()),
                    true,
                    move |current| -> Result<(Option<Value>, ()), String> {
                        let Value::Object(mut map) = current else {
                            return Err("MCP config is not a JSON object".to_owned());
                        };
                        map.insert(sid_for_save, Value::Object(server_cfg));
                        Ok((Some(Value::Object(map)), ()))
                    },
                )
            })
            .await;
            if !matches!(save_res, Ok(Ok(()))) {
                return Some(v4_internal_error(
                    method,
                    "Failed to save MCP server configuration",
                    path,
                    request_id,
                ));
            }

            let (Some(principal), Some(port)) = (principal, routes.task_execution()) else {
                return Some(mcp_connect_unavailable(method, path, request_id));
            };
            let display_name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(server_id);
            let principal = principal.clone();
            let port = port.clone();
            let sid = server_id.to_owned();
            let connect_res =
                crate::spawn_blocking(move || port.connect_configured_mcp(&principal, Some(&sid)))
                    .await;
            Some(match connect_res {
                Ok(Ok(receipt)) => {
                    let tools_count = receipt
                        .get("tools_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let tool_names = receipt
                        .get("tool_names")
                        .cloned()
                        .unwrap_or_else(|| json!([]));
                    let execution = receipt
                        .get("execution")
                        .cloned()
                        .unwrap_or_else(|| json!({ "state": "connected" }));
                    v4_json_response(
                        method,
                        StatusCode::OK,
                        &json!({
                            "status": "ready",
                            "server": server_id,
                            "message": format!("{display_name} installed and connected"),
                            "tools_count": tools_count,
                            "tool_names": tool_names,
                            "execution": execution,
                        }),
                        request_id,
                    )
                }
                Ok(Err(error)) => raw_json_response(
                    method,
                    StatusCode::BAD_GATEWAY,
                    &json!({
                        "error": format!("Config saved but connection failed: {}", error.detail),
                        "code": error.code,
                        "config_saved": true,
                    }),
                ),
                Err(_) => raw_json_response(
                    method,
                    StatusCode::BAD_GATEWAY,
                    &json!({
                        "error": "Config saved but MCP connection task failed",
                        "code": "mcp_connect_failed",
                        "config_saved": true,
                    }),
                ),
            })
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
            let Some(cfg) = mcp::load_config_async(routes, owner).await else {
                return Some(mcp_connect_unavailable(method, path, request_id));
            };
            let Some(existing) = cfg.get(server_id).and_then(Value::as_object) else {
                return Some(v4_not_found(
                    method,
                    &format!("Server \"{server_id}\" not in config"),
                    path,
                    request_id,
                ));
            };
            let reference = match mcp::parse_package_ref(existing) {
                Ok(r) => r,
                Err(reason) => {
                    return Some(v4_bad_request(
                        method,
                        &format!("Server \"{server_id}\" is not updatable: {reason}"),
                        path,
                        request_id,
                    ));
                }
            };
            let latest =
                mcp::fetch_latest_version(&reference.source, &reference.package, true).await;
            if latest.is_empty() {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "updated": false,
                        "error": "lookup-failed",
                        "package": reference.package,
                        "source": reference.source,
                        "reconnected": false,
                    }),
                    request_id,
                ));
            }
            let current = reference.current.clone();
            if !current.is_empty()
                && mcp::compare_versions(&latest, &current).is_none_or(|n| n <= 0)
            {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "updated": false,
                        "already_latest": true,
                        "version": latest,
                        "package": reference.package,
                        "source": reference.source,
                        "reconnected": false,
                    }),
                    request_id,
                ));
            }

            let new_args = mcp::build_updated_args(existing, &reference, &latest);
            let cpath = mcp::config_path(routes, owner);
            let sid_for_save = server_id.to_owned();
            let save_res = crate::spawn_blocking(move || {
                update_json_file_atomic(
                    &cpath,
                    Value::Object(Map::new()),
                    true,
                    move |current_doc| -> Result<(Option<Value>, bool), String> {
                        let Value::Object(mut map) = current_doc else {
                            return Err("MCP config is not a JSON object".to_owned());
                        };
                        let Some(Value::Object(row)) = map.get_mut(&sid_for_save) else {
                            return Ok((None, false));
                        };
                        row.insert(
                            "args".to_owned(),
                            Value::Array(new_args.into_iter().map(Value::String).collect()),
                        );
                        Ok((Some(Value::Object(map)), true))
                    },
                )
            })
            .await;
            match save_res {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    return Some(v4_not_found(
                        method,
                        &format!("Server \"{server_id}\" not in config"),
                        path,
                        request_id,
                    ));
                }
                _ => {
                    return Some(v4_internal_error(
                        method,
                        "Failed to update MCP server configuration",
                        path,
                        request_id,
                    ));
                }
            }

            let is_enabled = existing
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if is_enabled {
                if let (Some(principal), Some(port)) = (principal, routes.task_execution()) {
                    let principal = principal.clone();
                    let port = port.clone();
                    let sid = server_id.to_owned();
                    let reconnect = crate::spawn_blocking(move || {
                        let _ = port.disconnect_configured_mcp(&principal, Some(&sid));
                        port.connect_configured_mcp(&principal, Some(&sid))
                    })
                    .await;
                    return Some(match reconnect {
                        Ok(Ok(receipt)) => {
                            let tools_count = receipt
                                .get("tools_count")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let tool_names = receipt
                                .get("tool_names")
                                .cloned()
                                .unwrap_or_else(|| json!([]));
                            v4_json_response(
                                method,
                                StatusCode::OK,
                                &json!({
                                    "updated": true,
                                    "version": latest,
                                    "previous": current,
                                    "package": reference.package,
                                    "source": reference.source,
                                    "reconnected": true,
                                    "tools_count": tools_count,
                                    "tool_names": tool_names,
                                }),
                                request_id,
                            )
                        }
                        Ok(Err(error)) => raw_json_response(
                            method,
                            StatusCode::BAD_GATEWAY,
                            &json!({
                                "error": format!("Config saved but reconnect failed: {}", error.detail),
                                "code": error.code,
                                "config_saved": true,
                                "updated": true,
                                "version": latest,
                                "previous": current,
                                "package": reference.package,
                                "source": reference.source,
                                "reconnected": false,
                            }),
                        ),
                        Err(_) => raw_json_response(
                            method,
                            StatusCode::BAD_GATEWAY,
                            &json!({
                                "error": "Config saved but MCP reconnect task failed",
                                "code": "mcp_connect_failed",
                                "config_saved": true,
                                "updated": true,
                                "version": latest,
                                "previous": current,
                                "package": reference.package,
                                "source": reference.source,
                                "reconnected": false,
                            }),
                        ),
                    });
                }
            }

            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "updated": true,
                    "version": latest,
                    "previous": current,
                    "package": reference.package,
                    "source": reference.source,
                    "reconnected": false,
                }),
                request_id,
            ))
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
    }
}
