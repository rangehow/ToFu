//! Native Rust handlers for API v4 artifact metadata & lifecycle routes
//! (mirrors `routes/api_v1/artifacts.py` + `lib/artifacts/core.py`):
//! - `GET` / `HEAD` `/api/v4/artifacts` (supports `?conv=` and `?limit=`)
//! - `GET` / `HEAD` `/api/v4/artifacts/{artifact_id}`
//! - `GET` / `HEAD` `/api/v4/artifacts/{artifact_id}/versions`
//! - `POST` `/api/v4/artifacts/{artifact_id}/pin`
//! - `DELETE` `/api/v4/artifacts/{artifact_id}`
//!
//! Dynamic fallthrough to Python:
//! - Any artifact with `source == "response_file"` falls through cleanly to
//!   Python so `lib.artifacts.response_files.public_file_info` performs full
//!   JSON Schema validation and provenance enforcement.
//!
//! Intentionally kept proxied to Python:
//! - `/api/v4/artifacts/{id}/review`, `/pages`, `/pages/{n}`, `/scan`
//!   (Playwright/pptx rendering, workspace scanning, review evidence).

use crate::auth::AuthContext;
use crate::routes::{
    now_millis, parse_json_body, percent_decode_segment, query_param, random_hex, require_owner_id,
    v4_bad_request, v4_conditional_read_response, v4_json_response, v4_not_found,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const PUBLIC_META_FIELDS: &[&str] = &[
    "id",
    "conv_id",
    "task_id",
    "msg_id",
    "source",
    "source_ref",
    "format",
    "title",
    "content_sha256",
    "size_bytes",
    "version",
    "parent_id",
    "pinned",
    "created_at",
    "content",
];

const RESERVED_SINGLE_SEGMENTS: [&str; 1] = ["scan"];

enum ArtifactRoute {
    List,
    GetOrDelete(String),
    Versions(String),
    Pin(String),
}

fn match_route(path: &str) -> Option<ArtifactRoute> {
    if path == "/api/v4/artifacts" {
        return Some(ArtifactRoute::List);
    }
    let rest = path.strip_prefix("/api/v4/artifacts/")?;
    if rest.is_empty() {
        return None;
    }
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        [raw_id] => {
            if RESERVED_SINGLE_SEGMENTS.contains(raw_id) {
                return None;
            }
            Some(ArtifactRoute::GetOrDelete(percent_decode_segment(raw_id)?))
        }
        [raw_id, "versions"] => Some(ArtifactRoute::Versions(percent_decode_segment(raw_id)?)),
        [raw_id, "pin"] => Some(ArtifactRoute::Pin(percent_decode_segment(raw_id)?)),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(ArtifactRoute::GetOrDelete(_)) => method == Method::DELETE,
        Some(ArtifactRoute::Pin(_)) => method == Method::POST,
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
        ArtifactRoute::List => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_list(routes, method, path, query, headers, principal, request_id).await
        }
        ArtifactRoute::GetOrDelete(artifact_id) => match *method {
            Method::GET | Method::HEAD => {
                handle_get(
                    routes,
                    &artifact_id,
                    method,
                    path,
                    headers,
                    principal,
                    request_id,
                )
                .await
            }
            Method::DELETE => {
                handle_delete(routes, &artifact_id, method, path, principal, request_id).await
            }
            _ => None,
        },
        ArtifactRoute::Versions(artifact_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_versions(
                routes,
                &artifact_id,
                method,
                path,
                headers,
                principal,
                request_id,
            )
            .await
        }
        ArtifactRoute::Pin(artifact_id) => {
            if method != Method::POST {
                return None;
            }
            handle_pin(
                routes,
                &artifact_id,
                method,
                path,
                headers,
                body,
                principal,
                request_id,
            )
            .await
        }
    }
}

fn is_response_file(row: &Map<String, Value>) -> bool {
    row.get("source").and_then(Value::as_str) == Some("response_file")
}

fn decode_row_meta(row: &Map<String, Value>) -> Map<String, Value> {
    let mut out = row.clone();
    // Mirror `_row_to_meta` + `_presentation_artifact`: normalize JSON-encoded
    // `meta` / `source_ref` if returned as strings, and promote rich_response.
    for col in ["meta", "source_ref"] {
        if let Some(Value::String(raw)) = out.get(col) {
            if raw.is_empty() {
                out.insert(col.to_owned(), Value::Object(Map::new()));
            } else if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
                out.insert(col.to_owned(), parsed);
            } else {
                out.insert(col.to_owned(), Value::Object(Map::new()));
            }
        }
    }
    if out.get("source").and_then(Value::as_str) == Some("rich_response")
        && out
            .get("meta")
            .and_then(Value::as_object)
            .and_then(|m| m.get("richResponse"))
            .is_some_and(Value::is_object)
    {
        out.insert("format".to_owned(), Value::String("rich".to_owned()));
    }
    out
}

fn project_public_meta(row: &Map<String, Value>) -> Option<Value> {
    if is_response_file(row) {
        return None;
    }
    let normalized = decode_row_meta(row);
    let mut result = Map::new();
    for field in PUBLIC_META_FIELDS {
        if let Some(val) = normalized.get(*field) {
            result.insert((*field).to_owned(), val.clone());
        }
    }
    if normalized.get("format").and_then(Value::as_str) == Some("rich") {
        if let Some(rich) = normalized
            .get("meta")
            .and_then(Value::as_object)
            .and_then(|m| m.get("richResponse"))
            .and_then(Value::as_object)
        {
            if rich.get("version").and_then(Value::as_i64) == Some(1) {
                result.insert(
                    "meta".to_owned(),
                    json!({"richResponse": Value::Object(rich.clone())}),
                );
            }
        }
    }
    Some(Value::Object(result))
}

async fn conversation_owned(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
    cache: &mut HashMap<String, bool>,
) -> Result<bool, RouteStorageError> {
    if conv_id.is_empty() {
        return Ok(false);
    }
    if let Some(&cached) = cache.get(conv_id) {
        return Ok(cached);
    }
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("include_messages".to_owned(), Value::Bool(false));
    let owned = match routes.query("conversation.get", payload).await? {
        Value::Null => false,
        Value::Object(_) => true,
        _ => false,
    };
    cache.insert(conv_id.to_owned(), owned);
    Ok(owned)
}

async fn handle_list(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut cache = HashMap::new();
    let conv = query_param(query, "conv")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if !conv.is_empty() {
        match conversation_owned(routes, owner_id, &conv, &mut cache).await {
            Ok(true) => {}
            Ok(false) => return Some(v4_not_found(method, "conv_not_found", path, request_id)),
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
        let mut payload = Map::new();
        payload.insert("conv_id".to_owned(), Value::String(conv.clone()));
        payload.insert("include_deleted".to_owned(), Value::Bool(false));
        let rows = match routes.query("artifact.list", payload).await {
            Ok(Value::Array(items)) => items,
            Ok(_) => Vec::new(),
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let mut artifacts = Vec::with_capacity(rows.len());
        for row in &rows {
            let Some(obj) = row.as_object() else {
                continue;
            };
            if obj.get("source").and_then(Value::as_str) == Some("response_asset") {
                continue;
            }
            let projected = project_public_meta(obj)?;
            artifacts.push(projected);
        }
        let count = artifacts.len();
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({"conv_id": conv, "count": count, "artifacts": artifacts}),
            request_id,
        ));
    }

    let limit = query_param(query, "limit")
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(50)
        .clamp(1, 200);
    let mut payload = Map::new();
    payload.insert("limit".to_owned(), Value::from(limit));
    let rows = match routes.query("artifact.library", payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let mut artifacts = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        if obj.get("source").and_then(Value::as_str) == Some("response_asset") {
            continue;
        }
        let conv_id = obj.get("conv_id").and_then(Value::as_str).unwrap_or("");
        match conversation_owned(routes, owner_id, conv_id, &mut cache).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
        let projected = project_public_meta(obj)?;
        artifacts.push(projected);
    }
    let count = artifacts.len();
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"count": count, "artifacts": artifacts}),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_get(
    routes: &NativeRoutes,
    artifact_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut payload = Map::new();
    payload.insert(
        "artifact_id".to_owned(),
        Value::String(artifact_id.to_owned()),
    );
    payload.insert("include_content".to_owned(), Value::Bool(false));
    let row = match routes.query("artifact.get", payload).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return Some(v4_not_found(method, "not_found", path, request_id)),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let conv_id = row.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let mut cache = HashMap::new();
    match conversation_owned(routes, owner_id, conv_id, &mut cache).await {
        Ok(true) => {}
        Ok(false) => return Some(v4_not_found(method, "not_found", path, request_id)),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
    let projected = project_public_meta(&row)?;
    Some(v4_conditional_read_response(
        method, headers, &projected, request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_versions(
    routes: &NativeRoutes,
    artifact_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut payload = Map::new();
    payload.insert(
        "artifact_id".to_owned(),
        Value::String(artifact_id.to_owned()),
    );
    let rows = match routes.query("artifact.versions", payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let mut cache = HashMap::new();
    let mut versions = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let conv_id = obj.get("conv_id").and_then(Value::as_str).unwrap_or("");
        match conversation_owned(routes, owner_id, conv_id, &mut cache).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
        let projected = project_public_meta(obj)?;
        versions.push(projected);
    }
    if versions.is_empty() {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }
    let count = versions.len();
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"count": count, "versions": versions}),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_pin(
    routes: &NativeRoutes,
    artifact_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["pinned"])) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let pinned = match parsed.get("pinned") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(Value::Null) => false,
        Some(Value::Number(n)) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    };

    // Verify artifact exists and belongs to an owned conversation.
    let mut get_payload = Map::new();
    get_payload.insert(
        "artifact_id".to_owned(),
        Value::String(artifact_id.to_owned()),
    );
    get_payload.insert("include_content".to_owned(), Value::Bool(false));
    let row = match routes.query("artifact.get", get_payload.clone()).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            return Some(v4_not_found(
                method,
                "not_found_or_failed",
                path,
                request_id,
            ))
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    if is_response_file(&row) {
        return None;
    }
    let conv_id = row.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let mut cache = HashMap::new();
    match conversation_owned(routes, owner_id, conv_id, &mut cache).await {
        Ok(true) => {}
        Ok(false) => {
            return Some(v4_not_found(
                method,
                "not_found_or_failed",
                path,
                request_id,
            ));
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    }

    let mut cmd_payload = Map::new();
    cmd_payload.insert(
        "artifact_id".to_owned(),
        Value::String(artifact_id.to_owned()),
    );
    cmd_payload.insert("pinned".to_owned(), Value::Bool(pinned));
    let cmd_id = random_hex(12).ok().map(|h| format!("artifact.pin:{h}"));
    let updated = match routes.command("artifact.pin", cmd_payload, cmd_id).await {
        Ok(Value::Object(obj)) => obj.get("updated").and_then(Value::as_bool) == Some(true),
        Ok(_) => false,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    if !updated {
        return Some(v4_not_found(
            method,
            "not_found_or_failed",
            path,
            request_id,
        ));
    }

    let fresh = match routes.query("artifact.get", get_payload).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return Some(v4_not_found(method, "not_found", path, request_id)),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let projected = project_public_meta(&fresh)?;
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &projected,
        request_id,
    ))
}

async fn handle_delete(
    routes: &NativeRoutes,
    artifact_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut get_payload = Map::new();
    get_payload.insert(
        "artifact_id".to_owned(),
        Value::String(artifact_id.to_owned()),
    );
    get_payload.insert("include_content".to_owned(), Value::Bool(false));
    let row = match routes.query("artifact.get", get_payload).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            return Some(v4_not_found(
                method,
                "not_found_or_failed",
                path,
                request_id,
            ));
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let conv_id = row.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let mut cache = HashMap::new();
    match conversation_owned(routes, owner_id, conv_id, &mut cache).await {
        Ok(true) => {}
        Ok(false) => {
            return Some(v4_not_found(
                method,
                "not_found_or_failed",
                path,
                request_id,
            ));
        }
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    }

    let mut cmd_payload = Map::new();
    cmd_payload.insert(
        "artifact_id".to_owned(),
        Value::String(artifact_id.to_owned()),
    );
    cmd_payload.insert("deleted_at".to_owned(), Value::from(now_millis()));
    let cmd_id = random_hex(12).ok().map(|h| format!("artifact.delete:{h}"));
    let deleted = match routes.command("artifact.delete", cmd_payload, cmd_id).await {
        Ok(Value::Object(obj)) => obj.get("deleted").and_then(Value::as_bool) == Some(true),
        Ok(_) => false,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    if !deleted {
        return Some(v4_not_found(
            method,
            "not_found_or_failed",
            path,
            request_id,
        ));
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"deleted": true}),
        request_id,
    ))
}
