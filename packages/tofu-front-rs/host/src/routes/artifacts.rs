//! Native Rust handlers for API v4 artifact metadata, preview & lifecycle routes
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-core-utils/src/artifacts/{core,presentation_preview}.py`):
//! - `GET` / `HEAD` `/api/v4/artifacts` (supports `?conv=` and `?limit=`)
//! - `GET` / `HEAD` `/api/v4/artifacts/{artifact_id}`
//! - `GET` / `HEAD` `/api/v4/artifacts/{artifact_id}/versions`
//! - `GET` / `HEAD` `/api/v4/artifacts/{artifact_id}/pages`
//! - `GET` / `HEAD` `/api/v4/artifacts/{artifact_id}/pages/{index}`
//! - `GET` / `HEAD` / `POST` `/api/v4/artifacts/{artifact_id}/review`
//! - `POST` `/api/v4/artifacts/{artifact_id}/pin`
//! - `POST` `/api/v4/artifacts/scan`
//! - `DELETE` `/api/v4/artifacts/{artifact_id}`
//!
//! Presentation pages share the owned response-file lookup and use the
//! server's native slide importer and isolated Chromium renderer.

use crate::auth::AuthContext;
use crate::routes::multipart::{extract_zip_entry, parse_zip_directory};
use crate::routes::review_fact_bindings::{
    capture_review_facts, review_dependencies_current, ReviewFactScope, ReviewFacts,
};
use crate::routes::rsa2::base64_decode_strict;
use crate::routes::turn_review::{
    is_hex64, is_valid_criterion_id, principal_subject_id, project_criteria, put_review_record,
    read_review_record, review_error_response, review_record_key, review_status,
    validate_and_generate_requirements, ReviewError, MAX_REVIEW_REQUEST_BYTES,
};
use crate::routes::{
    is_strict_int, now_millis, parse_json_body, percent_decode_segment, query_param, random_hex,
    require_owner_id, sha256_hex, tenant_id_str, v4_bad_request, v4_conditional_read_response,
    v4_forbidden, v4_internal_error, v4_json_response, v4_not_found, v4_payload_too_large,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

use tofu_contracts::acceptance_records::ARTIFACT as ARTIFACT_REVIEW_NAMESPACE;
pub type PresentationPageHtml =
    dyn Fn(&[u8], usize) -> std::io::Result<(String, u32, u32)> + Send + Sync;
const ARTIFACT_REVIEW_COMMAND_FIELDS: &[&str] = &[
    "action",
    "requirementsRevision",
    "decisionsRevision",
    "objective",
    "criteria",
    "criterionId",
    "criterionDigest",
    "artifactDigest",
    "verdict",
    "note",
    "factBindings",
];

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
    Scan,
    GetOrDelete(String),
    Versions(String),
    Pages(String),
    Page(String, i64),
    Pin(String),
    Review(String),
}

fn match_route(path: &str) -> Option<ArtifactRoute> {
    if path == "/api/v4/artifacts" {
        return Some(ArtifactRoute::List);
    }
    if path == "/api/v4/artifacts/scan" {
        return Some(ArtifactRoute::Scan);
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
        [raw_id, "pages"] => Some(ArtifactRoute::Pages(percent_decode_segment(raw_id)?)),
        [raw_id, "pages", raw_idx] => {
            if raw_idx.is_empty() || !raw_idx.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let idx: i64 = raw_idx.parse().ok()?;
            Some(ArtifactRoute::Page(percent_decode_segment(raw_id)?, idx))
        }
        [raw_id, "pin"] => Some(ArtifactRoute::Pin(percent_decode_segment(raw_id)?)),
        [raw_id, "review"] => Some(ArtifactRoute::Review(percent_decode_segment(raw_id)?)),
        _ => None,
    }
}

async fn render_presentation_page(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    path: &str,
    request_id: &str,
    bytes: Vec<u8>,
    index: i64,
    page_count: usize,
) -> Response<BoxBody> {
    let Some(page_html) = routes.presentation_page_html.clone() else {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "preview_render_unavailable",
            "Rendering a presentation page needs the native preview renderer",
            path,
            request_id,
        );
    };
    let root = routes.project_root();
    let (capture, _cancel) = tofu_browser::pdf_print::pdf_print();
    let rendered = tokio::task::spawn_blocking(move || {
        let executable =
            tofu_browser::pdf_print::managed_chromium(&root).ok_or(std::io::ErrorKind::NotFound)?;
        let (html, width, height) = page_html(&bytes, index as usize)?;
        let output = capture.capture_slide(&executable, html, width, height)?;
        Ok::<_, std::io::Error>(json!({
            "index": index, "page_count": page_count, "width": width,
            "height": height, "png_b64": output.png_base64, "links": output.links,
        }))
    })
    .await;
    if let Ok(Ok(payload)) = rendered {
        if let Ok(page) = tofu_core_utils::artifacts::preview_page_payload(&payload) {
            return v4_conditional_read_response(method, headers, &page, request_id);
        }
    }
    v4_problem_with_code(
        method,
        StatusCode::SERVICE_UNAVAILABLE,
        "preview_render_failed",
        "preview_render_failed",
        path,
        request_id,
    )
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(ArtifactRoute::Scan) => method == Method::POST,
        Some(ArtifactRoute::GetOrDelete(_)) => method == Method::DELETE,
        Some(ArtifactRoute::Pin(_)) => method == Method::POST,
        Some(ArtifactRoute::Review(_)) => method == Method::POST,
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
        ArtifactRoute::Scan => {
            if method != Method::POST {
                return None;
            }
            handle_scan(routes, method, path, headers, body, principal, request_id).await
        }
        ArtifactRoute::Review(artifact_id) => match *method {
            Method::GET | Method::HEAD => {
                handle_read_review(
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
            Method::POST => {
                handle_update_review(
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
            _ => None,
        },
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
        ArtifactRoute::Pages(artifact_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_presentation_pages(
                routes,
                &artifact_id,
                None,
                method,
                path,
                headers,
                principal,
                request_id,
            )
            .await
        }
        ArtifactRoute::Page(artifact_id, index) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_presentation_pages(
                routes,
                &artifact_id,
                Some(index),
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
    payload.insert("derive_messages".to_owned(), Value::Bool(false));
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
        payload.insert("user_id".to_owned(), Value::from(owner_id));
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
            let Some(projected) = project_public_meta(obj) else {
                continue;
            };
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
    payload.insert("user_id".to_owned(), Value::from(owner_id));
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
            // A library row whose conversation cannot be read is not evidence
            // of a broken library; skip that row instead of failing the page.
            Err(_) => continue,
        }
        let Some(projected) = project_public_meta(obj) else {
            continue;
        };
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
    payload.insert("user_id".to_owned(), Value::from(owner_id));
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
    let Some(projected) = project_public_meta(&row) else {
        return Some(v4_internal_error(
            method,
            "Malformed artifact metadata",
            path,
            request_id,
        ));
    };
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
        let Some(projected) = project_public_meta(obj) else {
            return Some(v4_internal_error(
                method,
                "Malformed artifact version metadata",
                path,
                request_id,
            ));
        };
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

const PPTX_MIME: &str = "application/vnd.openxmlformats-officedocument.presentationml.presentation";
const EMU_PER_PT: f64 = 12_700.0;

fn valid_response_file_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn parse_pptx_geometry_bytes(data: &[u8]) -> Result<(usize, f64, f64), String> {
    use tofu_knowledge_studio::knowledge::xml_lite::{parse_xml_bytes, XmlNode};

    let entries = parse_zip_directory(data, 4096, 64 * 1024 * 1024)?;
    let pres_entry = entries
        .iter()
        .find(|e| e.filename == "ppt/presentation.xml")
        .ok_or_else(|| "missing ppt/presentation.xml".to_owned())?;
    let xml_bytes = extract_zip_entry(data, pres_entry, 8 * 1024 * 1024)?;
    let presentation = parse_xml_bytes(&xml_bytes)?;
    if presentation.local_name != "presentation" {
        return Err("invalid presentation.xml root".into());
    }
    let mut children = presentation.children.iter().filter_map(|node| match node {
        XmlNode::Element(element) => Some(element),
        XmlNode::Text(_) => None,
    });
    let page_count = children
        .clone()
        .find(|child| child.local_name == "sldIdLst")
        .map_or(0, |list| {
            list.children.iter().filter(|node| {
                matches!(node, XmlNode::Element(element) if element.local_name == "sldId")
            }).count()
        });
    let size = children.find(|child| child.local_name == "sldSz");
    let coordinate = |name, default| {
        size.and_then(|element| element.attr(name).trim().parse::<i64>().ok())
            .unwrap_or(default)
    };
    let cx = coordinate("cx", 9_144_000);
    let cy = coordinate("cy", 6_858_000);
    let width = ((cx as f64 / EMU_PER_PT) * 100.0).round() / 100.0;
    let height = ((cy as f64 / EMU_PER_PT) * 100.0).round() / 100.0;
    Ok((page_count, width, height))
}

#[allow(clippy::too_many_arguments)]
async fn handle_presentation_pages(
    routes: &NativeRoutes,
    artifact_id: &str,
    page_index: Option<i64>,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !valid_response_file_id(artifact_id) {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }
    let mut payload = Map::new();
    payload.insert(
        "artifact_id".to_owned(),
        Value::String(artifact_id.to_owned()),
    );
    payload.insert("include_content".to_owned(), Value::Bool(true));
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
    let normalized = decode_row_meta(&row);
    if !is_response_file(&normalized) {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }
    let Some(rf) = normalized
        .get("meta")
        .and_then(Value::as_object)
        .and_then(|m| m.get("responseFile"))
        .and_then(Value::as_object)
    else {
        return Some(v4_not_found(method, "not_found", path, request_id));
    };
    if rf.get("ownerUserId").and_then(Value::as_i64) != Some(owner_id) {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }
    let mime = rf.get("mime").and_then(Value::as_str).unwrap_or("");
    if mime != PPTX_MIME {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "preview_unsupported",
            "preview_unsupported",
            path,
            request_id,
        ));
    }
    let content_raw = normalized
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Ok(Value::Object(env)) = serde_json::from_str::<Value>(content_raw) else {
        return Some(v4_not_found(method, "not_found", path, request_id));
    };
    let Some(b64) = env.get("data").and_then(Value::as_str) else {
        return Some(v4_not_found(method, "not_found", path, request_id));
    };
    let Ok(bytes) = base64_decode_strict(b64) else {
        return Some(v4_not_found(method, "not_found", path, request_id));
    };
    let expected_sha = rf.get("sha256").and_then(Value::as_str).unwrap_or("");
    let actual_sha = sha256_hex(&bytes);
    if !expected_sha.is_empty() && actual_sha != expected_sha {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }
    let (page_count, width, height) = match parse_pptx_geometry_bytes(&bytes) {
        Ok(g) => g,
        Err(_) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "preview_render_failed",
                "preview_render_failed",
                path,
                request_id,
            ));
        }
    };
    if let Some(idx) = page_index {
        if idx < 0 || (idx as usize) >= page_count {
            return Some(v4_not_found(method, "not_found", path, request_id));
        }
        return Some(
            render_presentation_page(
                routes, method, headers, path, request_id, bytes, idx, page_count,
            )
            .await,
        );
    }
    if page_count < 1 {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "preview_unsupported",
            "preview_unsupported",
            path,
            request_id,
        ));
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "version": 1,
            "artifactId": artifact_id,
            "sha256": actual_sha,
            "pageCount": page_count,
            "width": width,
            "height": height,
        }),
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
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "response_file_not_pinnable",
            "Response-file artifacts cannot be pinned",
            path,
            request_id,
        ));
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
    let Some(projected) = project_public_meta(&fresh) else {
        return Some(v4_not_found(method, "not_found", path, request_id));
    };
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

// ── GET/HEAD & POST /api/v4/artifacts/{artifact_id}/review ────────────

async fn load_owned_artifact_lineage(
    routes: &NativeRoutes,
    artifact_id: &str,
    owner_id: i64,
) -> Result<(Map<String, Value>, String), ReviewError> {
    let mut cache = HashMap::new();
    let fetch_meta = |aid: String| async move {
        let mut payload = Map::new();
        payload.insert("artifact_id".to_owned(), Value::String(aid));
        payload.insert("include_content".to_owned(), Value::Bool(false));
        match routes.query("artifact.get", payload).await {
            Ok(Value::Object(obj)) => Ok(decode_row_meta(&obj)),
            Ok(_) => Err(ReviewError::NotFound("not_found".to_owned())),
            Err(err)
                if matches!(
                    err.code.as_str(),
                    "database_forbidden" | "database_not_found"
                ) =>
            {
                Err(ReviewError::NotFound("not_found".to_owned()))
            }
            Err(err) => Err(ReviewError::Storage(err)),
        }
    };
    let meta = fetch_meta(artifact_id.to_owned()).await?;
    if meta.get("source").and_then(Value::as_str) == Some("response_asset") {
        return Err(ReviewError::NotFound("not_found".to_owned()));
    }
    let root_conv = meta
        .get("conv_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if !conversation_owned(routes, owner_id, &root_conv, &mut cache)
        .await
        .map_err(ReviewError::Storage)?
    {
        return Err(ReviewError::NotFound("not_found".to_owned()));
    }
    let mut current = meta.clone();
    let mut seen = HashSet::new();
    seen.insert(artifact_id.to_owned());
    while let Some(parent_id) = current
        .get("parent_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    {
        if !seen.insert(parent_id.clone()) {
            return Err(ReviewError::BadRequest(
                "Cyclic artifact lineage".to_owned(),
            ));
        }
        let parent = fetch_meta(parent_id).await?;
        let p_conv = parent.get("conv_id").and_then(Value::as_str).unwrap_or("");
        if p_conv != root_conv
            || !conversation_owned(routes, owner_id, p_conv, &mut cache)
                .await
                .map_err(ReviewError::Storage)?
        {
            return Err(ReviewError::NotFound("not_found".to_owned()));
        }
        current = parent;
    }
    let root_id = current
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(artifact_id)
        .to_owned();
    Ok((meta, root_id))
}

async fn build_artifact_review_view(
    routes: &NativeRoutes,
    scope: ReviewFactScope<'_>,
    meta: &Map<String, Value>,
    root_id: &str,
    (requirements, req_rev): (&Map<String, Value>, i64),
    (decisions, dec_rev): (&Map<String, Value>, i64),
) -> Result<Value, ReviewError> {
    let artifact_id = meta.get("id").and_then(Value::as_str).unwrap_or("");
    let artifact_digest = meta
        .get("content_sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let req_view = project_criteria(requirements, req_rev);
    let criteria = req_view
        .get("criteria")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let items_map = decisions.get("items").and_then(Value::as_object);

    let review_facts = ReviewFacts::load_for_decisions(routes, scope, &criteria, decisions).await?;
    let mut projected = Vec::with_capacity(criteria.len());
    for item in criteria {
        let Some(item_obj) = item.as_object() else {
            continue;
        };
        let cid = item_obj.get("id").and_then(Value::as_str).unwrap_or("");
        let cdigest = item_obj.get("digest").and_then(Value::as_str).unwrap_or("");
        let evidence = items_map.and_then(|m| m.get(cid)).cloned();
        let dependencies = review_facts.project_for_decision(evidence.as_ref())?;
        let state = if let Some(Value::Object(ref ev)) = evidence {
            let valid = ev.get("criterionDigest").and_then(Value::as_str) == Some(cdigest)
                && ev.get("artifactDigest").and_then(Value::as_str) == Some(artifact_digest)
                && ev.get("artifactId").and_then(Value::as_str) == Some(artifact_id)
                && review_dependencies_current(&dependencies);
            if valid {
                ev.get("verdict").and_then(Value::as_str).unwrap_or("stale")
            } else {
                "stale"
            }
        } else {
            "unreviewed"
        };
        projected.push(json!({
            "id": cid,
            "text": item_obj.get("text").cloned().unwrap_or(Value::Null),
            "kind": item_obj.get("kind").cloned().unwrap_or(Value::Null),
            "digest": cdigest,
            "state": state,
            "evidence": evidence.unwrap_or(Value::Null),
            "factDependencies": dependencies,
        }));
    }
    let status = review_status(&projected, true);
    Ok(json!({
        "schemaVersion": 1,
        "artifactId": artifact_id,
        "artifactDigest": artifact_digest,
        "lineageId": root_id,
        "requirementsRevision": req_rev,
        "decisionsRevision": dec_rev,
        "objective": req_view.get("objective").and_then(Value::as_str).unwrap_or(""),
        "criteria": projected,
        "status": status,
        "basis": "owner_attestation",
    }))
}

#[allow(clippy::too_many_arguments)]
async fn handle_read_review(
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
    if principal.is_none_or(|ctx| !ctx.has_scope("chat")) {
        return Some(v4_forbidden(
            method,
            "chat scope required",
            path,
            request_id,
        ));
    }
    let tenant_str = tenant_id_str(principal);
    let tenant_opt = if tenant_str.is_empty() {
        None
    } else {
        Some(tenant_str.as_str())
    };
    let (meta, root_id) = match load_owned_artifact_lineage(routes, artifact_id, owner_id).await {
        Ok(res) => res,
        Err(err) => return review_error_response(method, err, path, request_id),
    };
    let scope = ReviewFactScope {
        owner: owner_id,
        tenant: tenant_opt,
        conversation: meta
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    };
    let req_key = review_record_key(
        owner_id,
        tenant_opt,
        "requirements",
        &Value::String(root_id.clone()),
    );
    let dec_key = review_record_key(
        owner_id,
        tenant_opt,
        "decisions",
        &Value::String(artifact_id.to_owned()),
    );
    let (requirements, req_rev) = match read_review_record(
        routes,
        ARTIFACT_REVIEW_NAMESPACE,
        &req_key,
        owner_id,
        tenant_opt,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => return review_error_response(method, err, path, request_id),
    };
    let (decisions, dec_rev) = match read_review_record(
        routes,
        ARTIFACT_REVIEW_NAMESPACE,
        &dec_key,
        owner_id,
        tenant_opt,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => return review_error_response(method, err, path, request_id),
    };
    match build_artifact_review_view(
        routes,
        scope,
        &meta,
        &root_id,
        (&requirements, req_rev),
        (&decisions, dec_rev),
    )
    .await
    {
        Ok(view) => Some(v4_conditional_read_response(
            method, headers, &view, request_id,
        )),
        Err(err) => review_error_response(method, err, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_update_review(
    routes: &NativeRoutes,
    artifact_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("chat") {
        return Some(v4_forbidden(
            method,
            "chat scope required",
            path,
            request_id,
        ));
    }
    if body.len() > MAX_REVIEW_REQUEST_BYTES {
        return Some(v4_payload_too_large(
            method,
            MAX_REVIEW_REQUEST_BYTES,
            path,
            request_id,
        ));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        false,
        Some(ARTIFACT_REVIEW_COMMAND_FIELDS),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some(action) = parsed
        .get("action")
        .and_then(Value::as_str)
        .filter(|a| matches!(*a, "requirements" | "decision"))
    else {
        return Some(v4_bad_request(
            method,
            "action must be requirements or decision",
            path,
            request_id,
        ));
    };
    let Some(req_rev_cmd) = parsed
        .get("requirementsRevision")
        .and_then(is_strict_int)
        .filter(|&n| n >= 0)
    else {
        return Some(v4_bad_request(
            method,
            "requirementsRevision must be a non-negative integer",
            path,
            request_id,
        ));
    };

    let tenant_str = tenant_id_str(principal);
    let tenant_opt = if tenant_str.is_empty() {
        None
    } else {
        Some(tenant_str.as_str())
    };
    let (meta, root_id) = match load_owned_artifact_lineage(routes, artifact_id, owner_id).await {
        Ok(res) => res,
        Err(err) => return review_error_response(method, err, path, request_id),
    };
    let scope = ReviewFactScope {
        owner: owner_id,
        tenant: tenant_opt,
        conversation: meta
            .get("conv_id")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    };
    let req_key = review_record_key(
        owner_id,
        tenant_opt,
        "requirements",
        &Value::String(root_id.clone()),
    );
    let dec_key = review_record_key(
        owner_id,
        tenant_opt,
        "decisions",
        &Value::String(artifact_id.to_owned()),
    );
    let (requirements, req_rev) = match read_review_record(
        routes,
        ARTIFACT_REVIEW_NAMESPACE,
        &req_key,
        owner_id,
        tenant_opt,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => return review_error_response(method, err, path, request_id),
    };
    let (decisions, dec_rev) = match read_review_record(
        routes,
        ARTIFACT_REVIEW_NAMESPACE,
        &dec_key,
        owner_id,
        tenant_opt,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => return review_error_response(method, err, path, request_id),
    };
    let current = match build_artifact_review_view(
        routes,
        scope,
        &meta,
        &root_id,
        (&requirements, req_rev),
        (&decisions, dec_rev),
    )
    .await
    {
        Ok(v) => v,
        Err(err) => return review_error_response(method, err, path, request_id),
    };
    if req_rev_cmd != req_rev {
        return review_error_response(
            method,
            ReviewError::Conflict("Requirements changed; reload before saving".to_owned()),
            path,
            request_id,
        );
    }

    if action == "requirements" {
        let next_req = match validate_and_generate_requirements(&parsed, &requirements) {
            Ok(m) => m,
            Err(err) => return review_error_response(method, err, path, request_id),
        };
        if let Err(err) = put_review_record(
            routes,
            ARTIFACT_REVIEW_NAMESPACE,
            "artifact-review",
            &req_key,
            owner_id,
            tenant_opt,
            next_req,
            req_rev,
        )
        .await
        {
            return review_error_response(method, err, path, request_id);
        }
    } else {
        let Some(dec_rev_cmd) = parsed
            .get("decisionsRevision")
            .and_then(is_strict_int)
            .filter(|&n| n >= 0)
        else {
            return Some(v4_bad_request(
                method,
                "decisionsRevision must be a non-negative integer",
                path,
                request_id,
            ));
        };
        let Some(criterion_id) = parsed
            .get("criterionId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_criterion_id(s))
        else {
            return Some(v4_bad_request(
                method,
                "criterionId is invalid",
                path,
                request_id,
            ));
        };
        let Some(criterion_digest) = parsed
            .get("criterionDigest")
            .and_then(Value::as_str)
            .filter(|s| is_hex64(s))
        else {
            return Some(v4_bad_request(
                method,
                "criterionDigest must be a 64-char hex digest",
                path,
                request_id,
            ));
        };
        let Some(artifact_digest_cmd) = parsed
            .get("artifactDigest")
            .and_then(Value::as_str)
            .filter(|s| is_hex64(s))
        else {
            return Some(v4_bad_request(
                method,
                "artifactDigest must be a 64-char hex digest",
                path,
                request_id,
            ));
        };
        let Some(verdict) = parsed
            .get("verdict")
            .and_then(Value::as_str)
            .filter(|v| matches!(*v, "pass" | "fail"))
        else {
            return Some(v4_bad_request(
                method,
                "verdict must be pass or fail",
                path,
                request_id,
            ));
        };
        let note = match parsed.get("note") {
            None => "",
            Some(Value::String(s)) if s.chars().count() <= 4000 => s.as_str(),
            _ => {
                return Some(v4_bad_request(
                    method,
                    "note must be a string up to 4000 chars",
                    path,
                    request_id,
                ));
            }
        };
        let current_digest = current
            .get("artifactDigest")
            .and_then(Value::as_str)
            .unwrap_or("");
        let matched_criterion = current
            .get("criteria")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|it| it.get("id").and_then(Value::as_str) == Some(criterion_id))
            });
        let criterion_ok = matched_criterion
            .is_some_and(|it| it.get("digest").and_then(Value::as_str) == Some(criterion_digest));
        if !criterion_ok || current_digest != artifact_digest_cmd {
            return review_error_response(
                method,
                ReviewError::Conflict(
                    "Artifact or requirement changed; reload before deciding".to_owned(),
                ),
                path,
                request_id,
            );
        }
        if dec_rev_cmd != dec_rev {
            return review_error_response(
                method,
                ReviewError::Conflict(
                    "Review decisions changed; reload before deciding".to_owned(),
                ),
                path,
                request_id,
            );
        }
        let mut next_items = decisions
            .get("items")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let fact_bindings = match capture_review_facts(
            routes,
            scope,
            parsed.get("factBindings"),
            next_items.get(criterion_id),
        )
        .await
        {
            Ok(bindings) => bindings,
            Err(error) => return review_error_response(method, error, path, request_id),
        };
        next_items.insert(
            criterion_id.to_owned(),
            json!({
                "criterionId": criterion_id,
                "criterionDigest": criterion_digest,
                "artifactId": artifact_id,
                "artifactDigest": current_digest,
                "verdict": verdict,
                "note": note,
                "factBindings": fact_bindings,
                "reviewedAt": now_millis(),
                "reviewer": principal_subject_id(ctx, owner_id),
                "basis": "owner_attestation",
            }),
        );
        let mut next_dec = Map::new();
        next_dec.insert("items".to_owned(), Value::Object(next_items));
        if let Err(err) = put_review_record(
            routes,
            ARTIFACT_REVIEW_NAMESPACE,
            "artifact-review",
            &dec_key,
            owner_id,
            tenant_opt,
            next_dec,
            dec_rev,
        )
        .await
        {
            return review_error_response(method, err, path, request_id);
        }
    }

    // Re-read fresh view after commit.
    let (requirements, req_rev) = match read_review_record(
        routes,
        ARTIFACT_REVIEW_NAMESPACE,
        &req_key,
        owner_id,
        tenant_opt,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => return review_error_response(method, err, path, request_id),
    };
    let (decisions, dec_rev) = match read_review_record(
        routes,
        ARTIFACT_REVIEW_NAMESPACE,
        &dec_key,
        owner_id,
        tenant_opt,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => return review_error_response(method, err, path, request_id),
    };
    match build_artifact_review_view(
        routes,
        scope,
        &meta,
        &root_id,
        (&requirements, req_rev),
        (&decisions, dec_rev),
    )
    .await
    {
        Ok(view) => Some(v4_json_response(method, StatusCode::OK, &view, request_id)),
        Err(err) => review_error_response(method, err, path, request_id),
    }
}

// ── POST /api/v4/artifacts/scan ───────────────────────────────────────

fn scanner_env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

fn lang_to_format(lang: &str) -> Option<&'static str> {
    let tag = lang.split_whitespace().next()?.to_ascii_lowercase();
    match tag.as_str() {
        "html" | "htm" | "xhtml" => Some("html"),
        "markdown" | "md" | "mdx" => Some("markdown"),
        "svg" => Some("svg"),
        _ => None,
    }
}

fn strip_html_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn extract_title(content: &str, fmt: &str) -> String {
    if fmt == "markdown" {
        for line in content.lines() {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("# ") {
                let title = rest.trim();
                if !title.is_empty() {
                    return title.chars().take(200).collect();
                }
            } else if let Some(rest) = trimmed.strip_prefix("#\t") {
                let title = rest.trim();
                if !title.is_empty() {
                    return title.chars().take(200).collect();
                }
            }
        }
    } else if matches!(fmt, "html" | "svg") {
        let lower = content.to_ascii_lowercase();
        if let Some(open_pos) = lower.find("<title") {
            if let Some(gt_rel) = lower[open_pos..].find('>') {
                let body_start = open_pos + gt_rel + 1;
                if let Some(close_rel) = lower[body_start..].find("</title>") {
                    let raw = &content[body_start..body_start + close_rel];
                    return strip_html_tags(raw).trim().chars().take(200).collect();
                }
            }
        }
    }
    String::new()
}

struct ScannedCandidate {
    format: &'static str,
    content: String,
    title: String,
    source_ref: Value,
    source: &'static str,
}

fn find_all_fences(text: &str) -> Vec<(usize, usize, String, usize, usize)> {
    // Returns (full_start, full_end, lang, body_start, body_end) mirroring `_FENCE_RE`.
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let at_line_start = pos == 0 || bytes[pos - 1] == b'\n';
        if at_line_start && pos + 3 <= bytes.len() {
            let fence = if &bytes[pos..pos + 3] == b"```" {
                Some("```")
            } else if &bytes[pos..pos + 3] == b"~~~" {
                Some("~~~")
            } else {
                None
            };
            if let Some(marker) = fence {
                let full_start = if pos > 0 { pos - 1 } else { 0 };
                let lang_start = pos + 3;
                if let Some(nl_rel) = text[lang_start..].find('\n') {
                    let lang = &text[lang_start..lang_start + nl_rel];
                    if !lang.contains('`') {
                        let body_start = lang_start + nl_rel + 1;
                        let needle = format!("\n{marker}");
                        let mut search_from = body_start;
                        let mut matched_end = None;
                        while let Some(rel) = text[search_from..].find(&needle) {
                            let body_end = search_from + rel;
                            let after_close = body_end + needle.len();
                            if after_close == bytes.len() || bytes[after_close] == b'\n' {
                                matched_end = Some((body_end, after_close));
                                break;
                            }
                            search_from = body_end + 1;
                        }
                        if let Some((body_end, full_end)) = matched_end {
                            out.push((full_start, full_end, lang.to_owned(), body_start, body_end));
                            pos = full_end;
                            continue;
                        }
                    }
                }
            }
        }
        pos += 1;
    }
    out
}

fn scan_message_candidates(text: &str) -> Vec<ScannedCandidate> {
    let min_fence_bytes = scanner_env_usize("TOFU_ARTIFACT_FENCE_MIN_BYTES", 2048);
    let min_fence_lines = scanner_env_usize("TOFU_ARTIFACT_FENCE_MIN_LINES", 80);
    let min_doc_bytes = scanner_env_usize("TOFU_ARTIFACT_DOC_MIN_BYTES", 200);
    let max_bytes = std::env::var("TOFU_ARTIFACT_SCAN_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);

    let fences = find_all_fences(text);
    let mut candidates = Vec::new();
    for (idx, (_, _, lang, body_start, body_end)) in fences.iter().enumerate() {
        let Some(fmt) = lang_to_format(lang) else {
            continue;
        };
        let body = &text[*body_start..*body_end];
        if body.trim().is_empty() {
            continue;
        }
        let size = body.len();
        let line_count = body.bytes().filter(|&b| b == b'\n').count() + 1;
        if size < min_fence_bytes && line_count < min_fence_lines {
            continue;
        }
        if max_bytes > 0 && size > max_bytes {
            continue;
        }
        let mut title = extract_title(body, fmt);
        if title.is_empty() {
            title = format!("inline.{fmt}");
        }
        candidates.push(ScannedCandidate {
            format: fmt,
            content: body.to_owned(),
            title,
            source_ref: json!({
                "kind": "fence",
                "language": lang.trim(),
                "fence_index": idx,
                "start": body_start,
                "end": body_end,
            }),
            source: "inline_fence",
        });
    }

    // Mask all fences + inline code spans (`...`) before scanning bare HTML documents.
    let mut masked: Vec<u8> = text.as_bytes().to_vec();
    let masked_len = masked.len();
    for (s, e, _, _, _) in &fences {
        let end = (*e).min(masked_len);
        for byte in &mut masked[*s..end] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    }
    // Mask inline single-backtick spans on single lines.
    let mut i = 0;
    while i < masked.len() {
        if masked[i] == b'`' {
            let mut j = i + 1;
            while j < masked.len() && masked[j] != b'`' && masked[j] != b'\n' {
                j += 1;
            }
            if j < masked.len() && masked[j] == b'`' && j > i + 1 {
                for byte in &mut masked[i..=j] {
                    *byte = b' ';
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    let masked_str = String::from_utf8_lossy(&masked);
    let lower = masked_str.to_ascii_lowercase();
    let mut seen_spans: Vec<(usize, usize)> = Vec::new();
    for marker in ["<!doctype html", "<html"] {
        let mut cursor = 0;
        while let Some(rel) = lower[cursor..].find(marker) {
            let start = cursor + rel;
            let after_marker = start + marker.len();
            // For `<html`, require `>` or whitespace after `<html`
            if marker == "<html" {
                let next_ok = lower
                    .as_bytes()
                    .get(after_marker)
                    .is_some_and(|b| *b == b'>' || b.is_ascii_whitespace());
                if !next_ok {
                    cursor = after_marker;
                    continue;
                }
            }
            let Some(gt_rel) = lower[start..].find('>') else {
                break;
            };
            let after_open = start + gt_rel + 1;
            let end = if let Some(close_rel) = lower[after_open..].find("</html") {
                let close_start = after_open + close_rel;
                match lower[close_start..].find('>') {
                    Some(cgt) => close_start + cgt + 1,
                    None => masked_str.len(),
                }
            } else {
                masked_str.len()
            };
            cursor = end;
            if seen_spans.iter().any(|&(s, e)| start < e && end > s) {
                continue;
            }
            let body = &masked_str[start..end];
            if body.len() < min_doc_bytes || (max_bytes > 0 && body.len() > max_bytes) {
                continue;
            }
            let mut title = extract_title(body, "html");
            if title.is_empty() {
                title = "inline.html".to_owned();
            }
            candidates.push(ScannedCandidate {
                format: "html",
                content: body.to_owned(),
                title,
                source_ref: json!({
                    "kind": "doc",
                    "start": start,
                    "end": end,
                }),
                source: "inline_doc",
            });
            seen_spans.push((start, end));
        }
    }
    candidates
}

fn new_uuid_v4() -> String {
    let hex = random_hex(16).unwrap_or_else(|_| format!("{:032x}", now_millis()));
    format!(
        "{}-{}-4{}-a{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        &hex[17..20],
        &hex[20..32]
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_scan(
    routes: &NativeRoutes,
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
    let parsed = match parse_json_body(body, headers, false, false, Some(&["conv_id"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let conv_id = parsed
        .get("conv_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if conv_id.is_empty() {
        return Some(v4_bad_request(
            method,
            "conv_id is required",
            path,
            request_id,
        ));
    }

    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(true));
    let conv_row = match routes.query("conversation.get", conv_payload).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return Some(v4_not_found(method, "conv_not_found", path, request_id)),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let messages = conv_row
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut scanned = 0usize;
    let mut created_meta: Vec<Value> = Vec::new();
    for msg in &messages {
        let Some(mobj) = msg.as_object() else {
            continue;
        };
        if mobj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(content) = mobj
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        scanned += 1;
        let msg_id = mobj
            .get("_msgId")
            .or_else(|| mobj.get("_turnId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let cands = scan_message_candidates(content);
        for cand in cands {
            let artifact_id = new_uuid_v4();
            let mut cmd_payload = Map::new();
            cmd_payload.insert("user_id".to_owned(), Value::from(owner_id));
            cmd_payload.insert("artifact_id".to_owned(), Value::String(artifact_id.clone()));
            cmd_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
            cmd_payload.insert("task_id".to_owned(), Value::String(String::new()));
            cmd_payload.insert("msg_id".to_owned(), Value::String(msg_id.to_owned()));
            cmd_payload.insert("source".to_owned(), Value::String(cand.source.to_owned()));
            cmd_payload.insert("source_ref".to_owned(), cand.source_ref);
            cmd_payload.insert("format".to_owned(), Value::String(cand.format.to_owned()));
            cmd_payload.insert(
                "title".to_owned(),
                Value::String(cand.title.trim().chars().take(300).collect()),
            );
            cmd_payload.insert("content".to_owned(), Value::String(cand.content));
            cmd_payload.insert("parent_id".to_owned(), Value::String(String::new()));
            cmd_payload.insert("meta".to_owned(), Value::Object(Map::new()));
            cmd_payload.insert("created_at".to_owned(), Value::from(now_millis()));
            let cmd_id = format!("artifact.create:{artifact_id}");
            match routes
                .command("artifact.create", cmd_payload, Some(cmd_id))
                .await
            {
                Ok(Value::Object(res)) => {
                    if let Some(art) = res.get("artifact").and_then(Value::as_object) {
                        if let Some(projected) = project_public_meta(art) {
                            created_meta.push(projected);
                        }
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            }
        }
    }
    let created_count = created_meta.len();
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "conv_id": conv_id,
            "scanned": scanned,
            "created": created_count,
            "artifacts": created_meta,
        }),
        request_id,
    ))
}
