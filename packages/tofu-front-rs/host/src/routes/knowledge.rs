//! Native Rust handlers for local knowledge-base read and storage-backed
//! search/settings/delete routes
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-knowledge-studio/src/{store,search,repository,ingest}.py`):
//! - `GET` / `HEAD` `/api/v4/knowledge`
//! - `GET` / `HEAD` `/api/v4/knowledge/activity`
//! - `POST` `/api/v4/knowledge/settings` updates retrieval and revokes stored
//!   visual-enrichment consent. Enabling visual enrichment needs a resident worker.
//! - `POST` `/api/v4/knowledge/search` (deterministic lexical BM25 + 5-shingle
//!   near-duplicate suppression over `knowledge.search.candidates`)
//! - `GET` / `HEAD` `/api/v4/knowledge/documents/{document_id}/content`
//! - `DELETE` `/api/v4/knowledge/documents/{document_id}` (unshares `shared`
//!   docs to `attachment`, or removes `library` docs + files cleanly)
//! - `GET` / `HEAD` `/api/v4/knowledge/assets/{asset_id}` serves the original for asset and preview URLs.
//!
//! Intentionally kept proxied to Python:
//! - `POST /api/v4/knowledge/documents` (multipart ingest, PDF/OOXML/OCR/HTML parsing)
//! - `POST /api/v4/knowledge/documents/{id}/reindex` (re-parsing + HTML projector)

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, parse_json_body, percent_decode_segment, query_param, random_hex,
    require_owner_id, v4_bad_request, v4_conditional_read_response, v4_json_response, v4_not_found,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;

const DOCUMENT_CATEGORIES: [&str; 10] = [
    "all",
    "pdf",
    "document",
    "spreadsheet",
    "presentation",
    "image",
    "email",
    "ebook",
    "text",
    "other",
];

const DOCUMENT_SORTS: [&str; 4] = ["updated_desc", "created_desc", "name_asc", "size_desc"];

/// Exact concatenation of `OFFICE_EXTENSIONS + PLAIN_EXTENSIONS +
/// PORTABLE_EXTENSIONS + IMAGE_EXTENSIONS` in `packages/tofu-knowledge-studio/src`.
const SUPPORTED_EXTENSIONS: &[&str] = &[
    // OFFICE_EXTENSIONS
    ".pdf",
    ".doc",
    ".docx",
    ".xls",
    ".xlsx",
    ".ppt",
    ".pptx",
    // PLAIN_EXTENSIONS
    ".txt",
    ".md",
    ".markdown",
    ".csv",
    ".tsv",
    ".json",
    ".jsonl",
    ".xml",
    ".html",
    ".htm",
    ".yaml",
    ".yml",
    ".toml",
    ".ini",
    ".cfg",
    ".rst",
    ".log",
    ".tex",
    ".bib",
    ".srt",
    ".vtt",
    ".sql",
    ".py",
    ".js",
    ".ts",
    ".java",
    ".c",
    ".cpp",
    ".h",
    ".hpp",
    ".go",
    ".rs",
    ".rb",
    ".php",
    ".sh",
    ".bash",
    ".zsh",
    ".css",
    ".scss",
    ".less",
    ".r",
    ".m",
    ".swift",
    // PORTABLE_EXTENSIONS
    ".rtf",
    ".eml",
    ".odt",
    ".ods",
    ".odp",
    ".epub",
    // IMAGE_EXTENSIONS
    ".png",
    ".jpg",
    ".jpeg",
    ".gif",
    ".webp",
    ".bmp",
];

const TEXT_CATEGORY_KINDS: &[&str] = &[
    ".txt",
    ".md",
    ".markdown",
    ".json",
    ".jsonl",
    ".xml",
    ".html",
    ".htm",
    ".yaml",
    ".yml",
    ".toml",
    ".ini",
    ".cfg",
    ".rst",
    ".log",
    ".tex",
    ".bib",
    ".srt",
    ".vtt",
    ".sql",
    ".py",
    ".js",
    ".ts",
    ".java",
    ".c",
    ".cpp",
    ".h",
    ".hpp",
    ".go",
    ".rs",
    ".rb",
    ".php",
    ".sh",
    ".bash",
    ".zsh",
    ".css",
    ".scss",
    ".less",
    ".r",
    ".m",
    ".swift",
];

enum KnowledgeRoute {
    Status,
    Activity,
    Settings,
    Search,
    DocumentDelete(String),
    DocumentContent(String),
    Asset(String),
}

fn match_route(path: &str) -> Option<KnowledgeRoute> {
    if path == "/api/v4/knowledge" {
        return Some(KnowledgeRoute::Status);
    }
    if path == "/api/v4/knowledge/activity" {
        return Some(KnowledgeRoute::Activity);
    }
    if path == "/api/v4/knowledge/settings" {
        return Some(KnowledgeRoute::Settings);
    }
    if path == "/api/v4/knowledge/search" {
        return Some(KnowledgeRoute::Search);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/knowledge/documents/") {
        if let Some(raw_doc) = rest.strip_suffix("/content") {
            if !raw_doc.is_empty() && !raw_doc.contains('/') {
                let doc_id = percent_decode_segment(raw_doc)?;
                return Some(KnowledgeRoute::DocumentContent(doc_id));
            }
            return None;
        }
        if !rest.is_empty() && !rest.contains('/') {
            let doc_id = percent_decode_segment(rest)?;
            return Some(KnowledgeRoute::DocumentDelete(doc_id));
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/knowledge/assets/") {
        if !rest.is_empty() && !rest.contains('/') {
            let asset_id = percent_decode_segment(rest)?;
            return Some(KnowledgeRoute::Asset(asset_id));
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(KnowledgeRoute::Settings | KnowledgeRoute::Search) => *method == Method::POST,
        Some(KnowledgeRoute::DocumentDelete(_)) => *method == Method::DELETE,
        _ => false,
    }
}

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
        KnowledgeRoute::Status => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_status(routes, method, path, query, headers, principal, request_id).await)
        }
        KnowledgeRoute::Activity => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_activity(routes, method, path, headers, principal, request_id).await)
        }
        KnowledgeRoute::Settings => {
            if *method != Method::POST {
                return None;
            }
            handle_settings(routes, method, path, headers, body, principal, request_id).await
        }
        KnowledgeRoute::Search => {
            if *method != Method::POST {
                return None;
            }
            Some(handle_search(routes, method, path, headers, body, principal, request_id).await)
        }
        KnowledgeRoute::DocumentDelete(doc_id) => {
            if *method != Method::DELETE {
                return None;
            }
            Some(
                handle_delete_document(
                    routes, method, path, &doc_id, headers, principal, request_id,
                )
                .await,
            )
        }
        KnowledgeRoute::DocumentContent(doc_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                handle_document_content(
                    routes, method, path, &doc_id, query, headers, principal, request_id,
                )
                .await,
            )
        }
        KnowledgeRoute::Asset(asset_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_asset(routes, method, path, &asset_id, principal, request_id).await)
        }
    }
}

fn parse_query_int_or_default(query: Option<&str>, name: &str, default: i64) -> Result<i64, ()> {
    match query_param(query, name) {
        None => Ok(default),
        Some(raw) => raw.trim().parse::<i64>().map_err(|_| ()),
    }
}

fn category_for_kind(kind: &str, explicit: Option<&str>) -> String {
    let lower = kind.to_ascii_lowercase();
    let inferred = match lower.as_str() {
        ".pdf" => Some("pdf"),
        ".doc" | ".docx" | ".odt" | ".rtf" => Some("document"),
        ".xls" | ".xlsx" | ".ods" | ".csv" | ".tsv" => Some("spreadsheet"),
        ".ppt" | ".pptx" | ".odp" => Some("presentation"),
        ".png" | ".jpg" | ".jpeg" | ".gif" | ".webp" | ".bmp" => Some("image"),
        ".eml" => Some("email"),
        ".epub" => Some("ebook"),
        other if TEXT_CATEGORY_KINDS.contains(&other) => Some("text"),
        _ => None,
    };
    if let Some(cat) = explicit.filter(|s| !s.is_empty()) {
        return cat.to_owned();
    }
    inferred.unwrap_or("other").to_owned()
}

fn json_int_default_zero(val: Option<&Value>) -> i64 {
    match val {
        Some(Value::Number(num)) => num
            .as_i64()
            .or_else(|| num.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

pub(super) fn row_to_document(row: &Map<String, Value>) -> Value {
    let warnings = row
        .get("warnings_json")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| Value::Array(Vec::new()));

    let media_metadata = row
        .get("media_metadata_json")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()));

    let kind_str = row.get("kind").and_then(Value::as_str).unwrap_or("");
    let explicit_category = row.get("category").and_then(Value::as_str);
    let category = category_for_kind(kind_str, explicit_category);
    let scope = row
        .get("scope")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("library");

    let mut out = Map::new();
    out.insert(
        "id".to_owned(),
        row.get("id").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "name".to_owned(),
        row.get("name").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "kind".to_owned(),
        row.get("kind").cloned().unwrap_or(Value::Null),
    );
    out.insert("category".to_owned(), Value::String(category));
    out.insert(
        "size_bytes".to_owned(),
        row.get("size_bytes").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "method".to_owned(),
        row.get("method").cloned().unwrap_or(Value::Null),
    );
    out.insert("warnings".to_owned(), warnings);
    out.insert(
        "text_chars".to_owned(),
        row.get("text_chars").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "chunk_count".to_owned(),
        row.get("chunk_count").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "asset_count".to_owned(),
        Value::from(json_int_default_zero(row.get("asset_count"))),
    );
    out.insert(
        "pending_asset_count".to_owned(),
        Value::from(json_int_default_zero(row.get("pending_asset_count"))),
    );
    out.insert(
        "asset_issue_count".to_owned(),
        Value::from(json_int_default_zero(row.get("asset_issue_count"))),
    );
    out.insert(
        "pages".to_owned(),
        row.get("pages").cloned().unwrap_or(Value::Null),
    );
    out.insert("scope".to_owned(), Value::String(scope.to_owned()));
    out.insert("media_metadata".to_owned(), media_metadata);
    out.insert(
        "created_at".to_owned(),
        row.get("created_at").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "updated_at".to_owned(),
        row.get("updated_at").cloned().unwrap_or(Value::Null),
    );
    Value::Object(out)
}

fn public_document(row: &Map<String, Value>) -> Value {
    let mut enriched = row.clone();
    if let Some(assets_val) = row.get("assets") {
        let assets = assets_val.as_array().map(Vec::as_slice).unwrap_or(&[]);
        let asset_count = assets.len() as i64;
        let pending_count = assets
            .iter()
            .filter(|a| {
                matches!(
                    a.get("enrichment_status").and_then(Value::as_str),
                    Some("pending" | "running")
                )
            })
            .count() as i64;
        let issue_count = assets
            .iter()
            .filter(|a| {
                matches!(
                    a.get("enrichment_status").and_then(Value::as_str),
                    Some("no_vision" | "failed")
                )
            })
            .count() as i64;
        enriched.insert("asset_count".to_owned(), Value::from(asset_count));
        enriched.insert("pending_asset_count".to_owned(), Value::from(pending_count));
        enriched.insert("asset_issue_count".to_owned(), Value::from(issue_count));
    }
    row_to_document(&enriched)
}

fn value_is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

async fn handle_status(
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

    let search_query = query_param(query, "query")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let category = query_param(query, "category")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "all".to_owned())
        .to_ascii_lowercase();
    let sort = query_param(query, "sort")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "updated_desc".to_owned())
        .to_ascii_lowercase();

    if search_query.chars().count() > 200 {
        return v4_bad_request(
            method,
            "query is too long (max 200 characters)",
            path,
            request_id,
        );
    }
    if !DOCUMENT_CATEGORIES.contains(&category.as_str()) {
        return v4_bad_request(method, "unsupported document category", path, request_id);
    }
    if !DOCUMENT_SORTS.contains(&sort.as_str()) {
        return v4_bad_request(method, "unsupported document sort", path, request_id);
    }

    let Ok(page) = parse_query_int_or_default(query, "page", 1) else {
        return v4_bad_request(
            method,
            "page and page_size must be integers",
            path,
            request_id,
        );
    };
    let Ok(page_size) = parse_query_int_or_default(query, "page_size", 30) else {
        return v4_bad_request(
            method,
            "page and page_size must be integers",
            path,
            request_id,
        );
    };
    if page < 1 {
        return v4_bad_request(method, "page must be at least 1", path, request_id);
    }
    if !(1..=100).contains(&page_size) {
        return v4_bad_request(method, "page_size must be from 1 to 100", path, request_id);
    }

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("page".to_owned(), Value::from(page));
    payload.insert("page_size".to_owned(), Value::from(page_size));
    payload.insert("query".to_owned(), Value::String(search_query));
    payload.insert("category".to_owned(), Value::String(category));
    payload.insert("sort".to_owned(), Value::String(sort));

    let raw = match routes.query("knowledge.catalog", payload).await {
        Ok(value) => value,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let mut snapshot = raw.as_object().cloned().unwrap_or_default();
    let projected_docs: Vec<Value> = snapshot
        .get("documents")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_object)
                .map(row_to_document)
                .collect()
        })
        .unwrap_or_default();
    snapshot.insert("documents".to_owned(), Value::Array(projected_docs));

    let privacy = if value_is_truthy(snapshot.get("visual_enrichment")) {
        "local_with_opt_in_visual_provider"
    } else {
        "local_only"
    };
    snapshot.insert(
        "supported_extensions".to_owned(),
        json!(SUPPORTED_EXTENSIONS),
    );
    snapshot.insert("privacy".to_owned(), Value::String(privacy.to_owned()));
    snapshot.insert(
        "visual_enrichment_sends_images_to_configured_provider".to_owned(),
        Value::Bool(true),
    );

    v4_conditional_read_response(method, headers, &Value::Object(snapshot), request_id)
}

async fn handle_activity(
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

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));

    let raw = match routes.query("knowledge.enrichment.activity", payload).await {
        Ok(value) => value,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let data = match raw {
        Value::Object(map) => Value::Object(map),
        _ => Value::Object(Map::new()),
    };
    v4_conditional_read_response(method, headers, &data, request_id)
}

async fn handle_document_content(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    document_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };

    let Ok(offset) = parse_query_int_or_default(query, "offset", 0) else {
        return v4_bad_request(
            method,
            "offset and limit must be integers",
            path,
            request_id,
        );
    };
    let Ok(limit) = parse_query_int_or_default(query, "limit", 80) else {
        return v4_bad_request(
            method,
            "offset and limit must be integers",
            path,
            request_id,
        );
    };
    if offset < 0 {
        return v4_bad_request(method, "offset must be at least 0", path, request_id);
    }
    if !(1..=200).contains(&limit) {
        return v4_bad_request(method, "limit must be from 1 to 200", path, request_id);
    }

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert(
        "document_id".to_owned(),
        Value::String(document_id.to_owned()),
    );
    payload.insert("offset".to_owned(), Value::from(offset));
    payload.insert("limit".to_owned(), Value::from(limit));

    let raw = match routes.query("knowledge.document.content", payload).await {
        Ok(value) => value,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let Some(mut page) = raw.as_object().cloned() else {
        return v4_not_found(method, "Knowledge document not found", path, request_id);
    };
    if let Some(doc_obj) = page.get("document").and_then(Value::as_object) {
        let projected = public_document(doc_obj);
        page.insert("document".to_owned(), projected);
    }
    v4_conditional_read_response(method, headers, &Value::Object(page), request_id)
}

async fn handle_asset(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    asset_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("asset_id".to_owned(), Value::String(asset_id.to_owned()));

    let raw = match routes.query("knowledge.asset.get", payload).await {
        Ok(value) => value,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let Some(row) = raw.as_object() else {
        return v4_not_found(method, "Knowledge asset not found", path, request_id);
    };
    let stored_name = row
        .get("stored_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let data_dir = routes.data_dir().to_path_buf();
    let headers_only = method == Method::HEAD;
    let result = crate::spawn_blocking(move || {
        let mut file = super::knowledge_source::open_asset(&data_dir, owner, &stored_name)?;
        if headers_only {
            return Ok::<_, std::io::Error>((file.metadata()?.len(), Bytes::new()));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok((bytes.len() as u64, Bytes::from(bytes)))
    })
    .await;
    let (len, bytes) = match result {
        Ok(Ok(original)) => original,
        _ => {
            return v4_not_found(method, "Knowledge asset not found", path, request_id);
        }
    };

    let mime = row
        .get("mime_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream");

    let mut response = Response::new(full_body(bytes));
    *response.status_mut() = StatusCode::OK;
    if let Ok(value) = HeaderValue::from_str(mime) {
        response.headers_mut().insert(CONTENT_TYPE, value);
    }
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response.headers_mut().insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}

// ── Knowledge writes & lexical search ──────────────────────────────────

pub(super) async fn fetch_default_status_payload(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<Value, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("page".to_owned(), Value::from(1));
    payload.insert("page_size".to_owned(), Value::from(30));
    payload.insert("query".to_owned(), Value::String(String::new()));
    payload.insert("category".to_owned(), Value::String("all".to_owned()));
    payload.insert("sort".to_owned(), Value::String("updated_desc".to_owned()));
    let raw = routes.query("knowledge.catalog", payload).await?;
    let mut snapshot = raw.as_object().cloned().unwrap_or_default();
    let projected_docs: Vec<Value> = snapshot
        .get("documents")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_object)
                .map(row_to_document)
                .collect()
        })
        .unwrap_or_default();
    snapshot.insert("documents".to_owned(), Value::Array(projected_docs));
    let privacy = if value_is_truthy(snapshot.get("visual_enrichment")) {
        "local_with_opt_in_visual_provider"
    } else {
        "local_only"
    };
    snapshot.insert(
        "supported_extensions".to_owned(),
        json!(SUPPORTED_EXTENSIONS),
    );
    snapshot.insert("privacy".to_owned(), Value::String(privacy.to_owned()));
    snapshot.insert(
        "visual_enrichment_sends_images_to_configured_provider".to_owned(),
        Value::Bool(true),
    );
    Ok(Value::Object(snapshot))
}

async fn handle_settings(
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
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["enabled", "visual_enrichment"]),
    ) {
        Ok(map) => map,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let has_enabled = parsed.contains_key("enabled");
    let has_visual = parsed.contains_key("visual_enrichment");
    if !has_enabled && !has_visual {
        return Some(v4_bad_request(
            method,
            "enabled or visual_enrichment is required",
            path,
            request_id,
        ));
    }
    if has_enabled && !matches!(parsed.get("enabled"), Some(Value::Bool(_))) {
        return Some(v4_bad_request(
            method,
            "enabled must be a boolean",
            path,
            request_id,
        ));
    }
    if has_visual && !matches!(parsed.get("visual_enrichment"), Some(Value::Bool(_))) {
        return Some(v4_bad_request(
            method,
            "visual_enrichment must be a boolean",
            path,
            request_id,
        ));
    }
    if parsed.get("visual_enrichment") == Some(&Value::Bool(true))
        && routes.knowledge_enrichment_wake(owner).is_none()
    {
        return Some(v4_problem_with_code(
            method,
            StatusCode::NOT_IMPLEMENTED,
            "visual_enrichment_unavailable",
            "Starting knowledge visual enrichment requires a native worker.",
            path,
            request_id,
        ));
    }
    let mut patch_payload = parsed;
    patch_payload.insert("user_id".to_owned(), Value::from(owner));
    let cmd_id = random_hex(12)
        .ok()
        .map(|s| format!("knowledge.settings:{owner}:{s}"));
    if let Err(err) = routes
        .command("knowledge.settings.patch", patch_payload, cmd_id)
        .await
    {
        return Some(v4_storage_problem(method, &err, path, request_id, false));
    }
    match fetch_default_status_payload(routes, owner).await {
        Ok(status) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &status,
            request_id,
        )),
        Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
    }
}

async fn handle_delete_document(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    document_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let missing = || v4_not_found(method, "Knowledge document not found", path, request_id);
    let doc = match super::media::fetch_doc_metadata(routes, owner, document_id).await {
        Ok(Some(doc)) => doc,
        Ok(None) => return missing(),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    match doc.get("scope").and_then(Value::as_str) {
        Some("shared") => {
            let Some(digest) = doc.get("sha256").and_then(Value::as_str) else {
                return super::v4_internal_error(
                    method,
                    "Knowledge document has no source digest",
                    path,
                    request_id,
                );
            };
            let patch = Map::from_iter([
                ("user_id".into(), json!(owner)),
                ("document_id".into(), json!(document_id)),
                ("expected_scope".into(), json!("shared")),
                ("expected_sha256".into(), json!(digest)),
                ("updates".into(), json!({"scope":"attachment"})),
            ]);
            let command = super::http_idempotency_command_id(
                "knowledge.document.remove_library_membership",
                owner,
                document_id,
                headers,
                request_id,
            );
            match routes
                .command("knowledge.document.patch", patch, Some(command))
                .await
            {
                Ok(updated) if updated["scope"] == "attachment" => {}
                Ok(_) => return missing(),
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            }
        }
        Some("library") => {
            match super::media::delete_knowledge_document_and_files(
                routes,
                owner,
                document_id,
                Some("library"),
                headers,
                request_id,
            )
            .await
            {
                Ok(true) => {}
                Ok(false) => return missing(),
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            }
        }
        _ => return missing(),
    }
    match fetch_default_status_payload(routes, owner).await {
        Ok(status) => v4_json_response(method, StatusCode::OK, &status, request_id),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

// ── Lexical Knowledge Search (mirrors packages/tofu-knowledge-studio/src/{store,search}.py) ──

const KNOWLEDGE_MAX_TERM_CHARS: usize = 128;
const KNOWLEDGE_CANDIDATE_LIMIT: i64 = 80;
const KNOWLEDGE_MAX_RESULT_CHARS: usize = 14_000;

const QUESTION_FILLERS: &[&str] = &[
    "能不能",
    "可不可以",
    "有没有",
    "是什么",
    "有哪些",
    "怎么样",
    "请问",
    "麻烦",
    "帮我",
    "告诉我",
    "我想知道",
    "关于",
    "一下",
    "什么",
    "哪些",
    "哪个",
    "怎么",
    "如何",
    "是否",
    "为何",
    "为什么",
    "需要",
    "应该",
    "可以",
    "能够",
];

const QUERY_EXPANSION_GROUPS: &[(&[&str], &[&str])] = &[
    (
        &["软件", "应用程序", "software", "application"],
        &["客户端", "应用", "app", "工具", "系统", "程序", "软件"],
    ),
    (
        &[
            "安装", "配置", "下载", "部署", "设置", "添加", "install", "setup",
        ],
        &["安装", "配置", "下载", "部署", "设置", "添加"],
    ),
];

fn is_cjk_char(ch: char) -> bool {
    ('\u{3400}'..='\u{4dbf}').contains(&ch) || ('\u{4e00}'..='\u{9fff}').contains(&ch)
}

fn is_cjk_normalized_char(ch: char) -> bool {
    ('\u{3400}'..='\u{9fff}').contains(&ch)
}

fn normalize_alnum_cjk(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || is_cjk_normalized_char(c))
        .collect()
}

fn knowledge_search_tokens(text: &str, cap: Option<usize>) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |raw: &str| {
        let val = raw.trim().to_lowercase();
        if !val.is_empty()
            && val.chars().count() <= KNOWLEDGE_MAX_TERM_CHARS
            && !seen.contains(&val)
            && cap.is_none_or(|c| tokens.len() < c)
        {
            seen.insert(val.clone());
            tokens.push(val);
        }
    };

    // Match `[A-Za-z0-9][A-Za-z0-9_.+/#-]*`
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i].is_ascii_alphanumeric() {
            let start = i;
            i += 1;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric()
                    || matches!(chars[i], '_' | '.' | '+' | '/' | '#' | '-'))
            {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            add(&word);
            for part in word.split(['_', '.', '+', '/', '#', '-']) {
                if part.chars().count() >= 2 {
                    add(part);
                }
            }
        } else {
            i += 1;
        }
    }

    // Match `[\u3400-\u4dbf\u4e00-\u9fff]+`
    let mut j = 0usize;
    while j < chars.len() {
        if is_cjk_char(chars[j]) {
            let start = j;
            while j < chars.len() && is_cjk_char(chars[j]) {
                j += 1;
            }
            let run = &chars[start..j];
            if run.len() == 1 {
                let s: String = run.iter().collect();
                add(&s);
            } else {
                for n in [2usize, 3usize] {
                    if run.len() >= n {
                        for k in 0..=run.len() - n {
                            let gram: String = run[k..k + n].iter().collect();
                            add(&gram);
                        }
                    }
                }
            }
        } else {
            j += 1;
        }
    }
    tokens
}

fn focus_tokens(query: &str, fallback: &[String]) -> Vec<String> {
    let mut fillers: Vec<&str> = QUESTION_FILLERS.to_vec();
    fillers.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
    let mut focused = query.to_owned();
    for filler in fillers {
        focused = focused.replace(filler, " ");
    }
    let tokens = knowledge_search_tokens(&focused, Some(32));
    if tokens.is_empty() {
        fallback.to_vec()
    } else {
        tokens
    }
}

fn expanded_tokens(query: &str, original: &[String]) -> Vec<String> {
    let compact = normalize_alnum_cjk(query);
    let mut expanded = Vec::new();
    let mut seen: HashSet<String> = original.iter().cloned().collect();
    for &(triggers, related) in QUERY_EXPANSION_GROUPS {
        if !triggers
            .iter()
            .any(|t| compact.contains(&normalize_alnum_cjk(t)))
        {
            continue;
        }
        for term in related {
            for token in knowledge_search_tokens(term, Some(16)) {
                if seen.insert(token.clone()) {
                    expanded.push(token);
                }
            }
        }
    }
    expanded.truncate(32);
    expanded
}

fn evidence_text(text: &str) -> String {
    let lower = text.to_lowercase();
    // Strip markdown link URLs: `[label](url)` -> `label`, `![alt](url)` -> `alt`
    let mut out = String::with_capacity(lower.len());
    let chars: Vec<char> = lower.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let is_img = chars[i] == '!' && i + 1 < chars.len() && chars[i + 1] == '[';
        if is_img || chars[i] == '[' {
            let bracket_start = if is_img { i + 1 } else { i };
            if let Some(close_bracket) = chars[bracket_start + 1..].iter().position(|&c| c == ']') {
                let close_idx = bracket_start + 1 + close_bracket;
                if close_idx + 1 < chars.len() && chars[close_idx + 1] == '(' {
                    if let Some(close_paren) = chars[close_idx + 2..].iter().position(|&c| c == ')')
                    {
                        for &ch in &chars[bracket_start + 1..close_idx] {
                            out.push(ch);
                        }
                        i = close_idx + 2 + close_paren + 1;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    // Strip http(s)://\S+
    let mut no_urls = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(pos) = rest.find("http://").or_else(|| rest.find("https://")) {
        // Choose earliest occurrence of either prefix.
        let p_http = rest.find("http://").unwrap_or(usize::MAX);
        let p_https = rest.find("https://").unwrap_or(usize::MAX);
        let start = p_http.min(p_https).min(pos);
        no_urls.push_str(&rest[..start]);
        let after = &rest[start..];
        let end = after
            .find(|c: char| c.is_whitespace())
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    no_urls.push_str(rest);
    // Strip first `visual evidence:...ocr text:`
    if let Some(ve_start) = no_urls.find("visual evidence:") {
        if let Some(ocr_rel) = no_urls[ve_start..].find("ocr text:") {
            let ocr_end = ve_start + ocr_rel + "ocr text:".len();
            no_urls.replace_range(ve_start..ocr_end, "");
        }
    }
    normalize_alnum_cjk(&no_urls)
}

fn char_shingles(value: &str, width: usize) -> HashSet<String> {
    let chars: Vec<char> = value.chars().take(6000).collect();
    if chars.is_empty() {
        return HashSet::new();
    }
    if chars.len() <= width {
        let mut s = HashSet::new();
        s.insert(chars.into_iter().collect());
        return s;
    }
    let mut out = HashSet::with_capacity(chars.len() - width + 1);
    for idx in 0..=chars.len() - width {
        out.insert(chars[idx..idx + width].iter().collect());
    }
    out
}

fn near_duplicate(left: &str, right: &str) -> bool {
    let a = evidence_text(left);
    let b = evidence_text(right);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let (shorter, longer) = if a.chars().count() <= b.chars().count() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    if shorter.chars().count() >= 80 && longer.contains(shorter.as_str()) {
        return true;
    }
    let a_sh = char_shingles(&a, 5);
    let b_sh = char_shingles(&b, 5);
    if a_sh.is_empty() || b_sh.is_empty() {
        return a == b;
    }
    let overlap = a_sh.intersection(&b_sh).count() as f64;
    let min_len = a_sh.len().min(b_sh.len()) as f64;
    let union_len = (a_sh.len() + b_sh.len()) as f64 - overlap;
    let containment = overlap / min_len;
    let jaccard = overlap / union_len;
    containment >= 0.84 || jaccard >= 0.72
}

fn score_candidate(
    row: &Map<String, Value>,
    query: &str,
    tokens: &[String],
    expanded: &[String],
) -> f64 {
    let raw_content = row.get("content").and_then(Value::as_str).unwrap_or("");
    let content = raw_content.to_lowercase();
    let name = row.get("name").and_then(Value::as_str).unwrap_or("");
    let section = row.get("section").and_then(Value::as_str).unwrap_or("");
    let metadata = format!("{name} {section}").to_lowercase();
    let compact_query = normalize_alnum_cjk(query);
    let compact_content = normalize_alnum_cjk(raw_content);

    let hits = tokens
        .iter()
        .filter(|t| content.contains(t.to_lowercase().as_str()))
        .count() as f64;
    let meta_hits = tokens
        .iter()
        .filter(|t| metadata.contains(t.to_lowercase().as_str()))
        .count() as f64;
    let sem_hits = expanded
        .iter()
        .filter(|t| content.contains(t.to_lowercase().as_str()))
        .count() as f64;
    let sem_meta_hits = expanded
        .iter()
        .filter(|t| metadata.contains(t.to_lowercase().as_str()))
        .count() as f64;
    let coverage = hits / (tokens.len().max(1) as f64);
    let sem_coverage = sem_hits / (expanded.len().max(1) as f64);
    let phrase = if compact_query.chars().count() >= 2 && compact_content.contains(&compact_query) {
        1.0
    } else {
        0.0
    };
    let bm25_raw = row.get("bm25_score").and_then(Value::as_f64).unwrap_or(0.0);
    let bm25 = (-bm25_raw).max(0.0);
    let vector_score = row
        .get("vector_score")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    let rrf_score = row
        .get("rrf_score")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        .max(0.0);
    let evidence_score = (bm25 * 1_000_000.0).ln_1p()
        + coverage * 4.0
        + phrase * 4.0
        + meta_hits * 0.9
        + sem_coverage * 1.8
        + sem_meta_hits * 0.25
        + vector_score * 5.0
        + (rrf_score * 60.0);
    let has_assets = row
        .get("assets")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let is_visual_proxy = has_assets && content.starts_with("visual evidence:");
    evidence_score * if is_visual_proxy { 0.8 } else { 1.0 }
}

fn neighbor_context(row: &Map<String, Value>) -> String {
    let content = row.get("content").and_then(Value::as_str).unwrap_or("");
    if content.chars().count() >= 900 {
        return content.to_owned();
    }
    let neighbor = row
        .get("next_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !neighbor.is_empty() && row.get("next_section") == row.get("section") {
        let combined = format!("{content}\n\n{neighbor}");
        return combined.chars().take(2400).collect();
    }
    content.to_owned()
}

fn public_search_asset(asset: &Map<String, Value>) -> Value {
    let asset_id = asset.get("id").and_then(Value::as_str).unwrap_or("");
    let pages = asset
        .get("pages_json")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_array)
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let bbox = asset
        .get("bbox_json")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_array)
        .unwrap_or_else(|| Value::Array(Vec::new()));
    json!({
        "id": asset_id,
        "kind": asset.get("kind").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("image"),
        "mime_type": asset.get("mime_type").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("image/jpeg"),
        "width": json_int_default_zero(asset.get("width")),
        "height": json_int_default_zero(asset.get("height")),
        "page": json_int_default_zero(asset.get("page")),
        "pages": pages,
        "bbox": bbox,
        "caption": asset.get("caption").and_then(Value::as_str).unwrap_or(""),
        "description": asset.get("description").and_then(Value::as_str).unwrap_or(""),
        "enrichment_status": asset.get("enrichment_status").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("not_requested"),
        "url": format!("/api/v4/knowledge/assets/{asset_id}"),
        "thumbnail_url": format!("/api/v4/knowledge/assets/{asset_id}?thumbnail=1"),
    })
}

async fn handle_search(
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
    let parsed = match parse_json_body(body, headers, false, false, Some(&["limit", "query"])) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let query = match parsed.get("query") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(other) => other.to_string().trim().to_owned(),
    };
    if query.is_empty() {
        return v4_bad_request(method, "query is required", path, request_id);
    }
    if query.chars().count() > 1000 {
        return v4_bad_request(
            method,
            "query is too long (max 1000 characters)",
            path,
            request_id,
        );
    }
    let limit = match parsed.get("limit") {
        None => 6usize,
        Some(val) if is_strict_int(val).is_some() => match is_strict_int(val) {
            Some(v) if (1..=10).contains(&v) => v as usize,
            _ => {
                return v4_bad_request(
                    method,
                    "limit must be an integer from 1 to 10",
                    path,
                    request_id,
                )
            }
        },
        Some(Value::String(s)) => match s.trim().parse::<i64>().ok() {
            Some(v) if (1..=10).contains(&v) => v as usize,
            _ => {
                return v4_bad_request(
                    method,
                    "limit must be an integer from 1 to 10",
                    path,
                    request_id,
                )
            }
        },
        Some(_) => {
            return v4_bad_request(
                method,
                "limit must be an integer from 1 to 10",
                path,
                request_id,
            )
        }
    };

    let original_tokens = knowledge_search_tokens(&query, Some(32));
    if original_tokens.is_empty() {
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({"query": query, "count": 0, "results": []}),
            request_id,
        );
    }
    let tokens = focus_tokens(&query, &original_tokens);
    let expanded = expanded_tokens(&query, &original_tokens);
    let mut candidate_tokens: Vec<String> = Vec::new();
    let mut seen_cand: HashSet<String> = HashSet::new();
    for t in tokens
        .iter()
        .chain(expanded.iter())
        .chain(original_tokens.iter())
    {
        if seen_cand.insert(t.clone()) {
            candidate_tokens.push(t.clone());
        }
    }

    let query_embedding =
        crate::routes::memory::fetch_front_embedding_if_configured(&routes.data_dir(), &query)
            .await;

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("query".to_owned(), Value::String(query.clone()));
    payload.insert(
        "tokens".to_owned(),
        Value::Array(candidate_tokens.into_iter().map(Value::String).collect()),
    );
    payload.insert("limit".to_owned(), Value::from(KNOWLEDGE_CANDIDATE_LIMIT));
    if let Some(emb) = query_embedding {
        payload.insert("embedding".to_owned(), json!(emb));
    }

    let raw = match routes.query("knowledge.search.candidates", payload).await {
        Ok(val) => val,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let rows: Vec<Map<String, Value>> = raw
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();

    let mut ranked: Vec<(f64, Map<String, Value>)> = rows
        .into_iter()
        .map(|row| (score_candidate(&row, &query, &tokens, &expanded), row))
        .collect();
    ranked.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| {
                let na = a.1.get("name").and_then(Value::as_str).unwrap_or("");
                let nb = b.1.get("name").and_then(Value::as_str).unwrap_or("");
                na.cmp(nb)
            })
            .then_with(|| {
                let oa = json_int_default_zero(a.1.get("ordinal"));
                let ob = json_int_default_zero(b.1.get("ordinal"));
                oa.cmp(&ob)
            })
    });

    let distinct_docs: HashSet<&str> = ranked
        .iter()
        .filter_map(|(_, r)| r.get("document_id").and_then(Value::as_str))
        .collect();
    let candidate_doc_count = distinct_docs.len().max(1);
    let per_doc_limit = 2usize.max(limit.div_ceil(candidate_doc_count));

    let mut results: Vec<Map<String, Value>> = Vec::new();
    let mut per_doc: HashMap<String, usize> = HashMap::new();
    let mut per_section: HashMap<(String, String), usize> = HashMap::new();
    let mut total_chars = 0usize;

    for (score, row) in ranked {
        if score <= 0.0 {
            continue;
        }
        let doc_id = row
            .get("document_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if *per_doc.get(&doc_id).unwrap_or(&0) >= per_doc_limit {
            continue;
        }
        let section_norm =
            normalize_alnum_cjk(row.get("section").and_then(Value::as_str).unwrap_or(""));
        let section_key = (doc_id.clone(), section_norm);
        if !section_key.1.is_empty() && *per_section.get(&section_key).unwrap_or(&0) >= 2 {
            continue;
        }
        let excerpt_raw = neighbor_context(&row).trim().to_owned();
        if excerpt_raw.is_empty() {
            continue;
        }
        let public_assets: Vec<Value> = row
            .get("assets")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_object)
                    .map(public_search_asset)
                    .collect()
            })
            .unwrap_or_default();

        if let Some(dup) = results.iter_mut().find(|r| {
            let prev_excerpt = r.get("excerpt").and_then(Value::as_str).unwrap_or("");
            near_duplicate(&excerpt_raw, prev_excerpt)
        }) {
            if let Some(target_assets) = dup.get_mut("assets").and_then(Value::as_array_mut) {
                let mut seen_ids: HashSet<String> = target_assets
                    .iter()
                    .filter_map(|a| a.get("id").and_then(Value::as_str).map(str::to_owned))
                    .collect();
                for asset in public_assets {
                    if let Some(aid) = asset.get("id").and_then(Value::as_str) {
                        if !aid.is_empty() && seen_ids.insert(aid.to_owned()) {
                            target_assets.push(asset);
                        }
                    }
                }
            }
            continue;
        }

        let remaining = KNOWLEDGE_MAX_RESULT_CHARS.saturating_sub(total_chars);
        if remaining < 300 {
            break;
        }
        let excerpt: String = excerpt_raw.chars().take(remaining.min(2600)).collect();
        let excerpt_len = excerpt.chars().count();
        let ordinal = json_int_default_zero(row.get("ordinal"));
        let rounded_score = (score * 10_000.0).round() / 10_000.0;

        let mut item = Map::new();
        item.insert(
            "evidence_id".to_owned(),
            Value::String(format!("{doc_id}:{ordinal}")),
        );
        item.insert(
            "source".to_owned(),
            row.get("name").cloned().unwrap_or_else(|| json!("")),
        );
        item.insert(
            "section".to_owned(),
            row.get("section").cloned().unwrap_or_else(|| json!("")),
        );
        item.insert(
            "location".to_owned(),
            row.get("location").cloned().unwrap_or_else(|| json!("")),
        );
        item.insert("excerpt".to_owned(), Value::String(excerpt));
        item.insert("score".to_owned(), json!(rounded_score));
        item.insert("assets".to_owned(), Value::Array(public_assets));

        results.push(item);
        total_chars += excerpt_len;
        *per_doc.entry(doc_id).or_insert(0) += 1;
        *per_section.entry(section_key).or_insert(0) += 1;
        if results.len() >= limit {
            break;
        }
    }

    let count = results.len();
    let result_values: Vec<Value> = results.into_iter().map(Value::Object).collect();
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "query": query,
            "count": count,
            "results": result_values,
        }),
        request_id,
    )
}
