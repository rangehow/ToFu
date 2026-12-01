//! Native Rust handlers for local knowledge-base read routes
//! (mirrors `routes/api_v1/knowledge.py` + `lib/knowledge/{store,repository,ingest}.py`):
//! - `GET` / `HEAD` `/api/v4/knowledge`
//! - `GET` / `HEAD` `/api/v4/knowledge/activity`
//! - `GET` / `HEAD` `/api/v4/knowledge/documents/{document_id}/content`
//! - `GET` / `HEAD` `/api/v4/knowledge/assets/{asset_id}` (raw non-thumbnail reads;
//!   `?thumbnail=1|true|yes` falls through to Python for Pillow resizing)
//!
//! Intentionally kept proxied to Python:
//! - `POST /api/v4/knowledge/documents` (multipart ingest, PDF/OOXML/OCR/HTML parsing)
//! - `POST /api/v4/knowledge/documents/{id}/reindex` (re-parsing + HTML projector)
//! - `DELETE /api/v4/knowledge/documents/{id}` (source & extracted asset file cleanup)
//! - `POST /api/v4/knowledge/settings` (starts/stops background visual enrichment thread)
//! - `POST /api/v4/knowledge/search` (BM25/ranking snippet scorer)

use crate::auth::AuthContext;
use crate::routes::{
    percent_decode_segment, query_param, require_owner_id, v4_bad_request,
    v4_conditional_read_response, v4_not_found, v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::path::Path;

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
/// PORTABLE_EXTENSIONS + IMAGE_EXTENSIONS` in `lib/knowledge/ingest.py`.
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
    if let Some(rest) = path.strip_prefix("/api/v4/knowledge/documents/") {
        if let Some(raw_doc) = rest.strip_suffix("/content") {
            if !raw_doc.is_empty() && !raw_doc.contains('/') {
                let doc_id = percent_decode_segment(raw_doc)?;
                return Some(KnowledgeRoute::DocumentContent(doc_id));
            }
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

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    match match_route(path)? {
        KnowledgeRoute::Status => {
            Some(handle_status(routes, method, path, query, headers, principal, request_id).await)
        }
        KnowledgeRoute::Activity => {
            Some(handle_activity(routes, method, path, headers, principal, request_id).await)
        }
        KnowledgeRoute::DocumentContent(doc_id) => Some(
            handle_document_content(
                routes, method, path, &doc_id, query, headers, principal, request_id,
            )
            .await,
        ),
        KnowledgeRoute::Asset(asset_id) => {
            handle_asset(
                routes, method, path, &asset_id, query, principal, request_id,
            )
            .await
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

fn row_to_document(row: &Map<String, Value>) -> Value {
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

#[allow(clippy::too_many_arguments)]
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

#[allow(clippy::too_many_arguments)]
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
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    // Thumbnail generation uses Pillow in Python; proxy cleanly when requested.
    if let Some(thumb) = query_param(query, "thumbnail") {
        if matches!(thumb.to_ascii_lowercase().as_str(), "1" | "true" | "yes") {
            return None;
        }
    }

    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("asset_id".to_owned(), Value::String(asset_id.to_owned()));

    let raw = match routes.query("knowledge.asset.get", payload).await {
        Ok(value) => value,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };

    let Some(row) = raw.as_object() else {
        return Some(v4_not_found(
            method,
            "Knowledge asset not found",
            path,
            request_id,
        ));
    };
    let stored_name = row.get("stored_name").and_then(Value::as_str).unwrap_or("");
    if stored_name.is_empty()
        || stored_name.contains('/')
        || stored_name.contains('\\')
        || stored_name.contains('\0')
        || Path::new(stored_name).file_name().and_then(|n| n.to_str()) != Some(stored_name)
    {
        return Some(v4_not_found(
            method,
            "Knowledge asset not found",
            path,
            request_id,
        ));
    }

    let asset_path = routes
        .data_dir()
        .join("knowledge-files")
        .join(owner.to_string())
        .join("assets")
        .join(stored_name);

    let bytes = match tokio::fs::read(&asset_path).await {
        Ok(data) => data,
        Err(_) => {
            return Some(v4_not_found(
                method,
                "Knowledge asset not found",
                path,
                request_id,
            ));
        }
    };

    let mime = row
        .get("mime_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream");

    let len = bytes.len();
    let body = if method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from(bytes))
    };
    let mut response = Response::new(body);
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
    Some(response)
}
