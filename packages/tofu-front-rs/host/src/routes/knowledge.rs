//! Native Rust handlers for local knowledge-base read and storage-backed
//! search/settings/delete routes.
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
//! Multipart parsing and reindexing live in the adjacent knowledge routes.

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, parse_json_body, percent_decode_segment, query_param, random_hex,
    require_owner_id, v4_bad_request, v4_conditional_read_response, v4_internal_error,
    v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized,
    NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::header::{HeaderValue, X_CONTENT_TYPE_OPTIONS};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use tofu_knowledge_studio::knowledge::{
    ingest::PLAIN_EXTENSIONS,
    search::{query_terms, QueryTerms, RankedExcerpts, CANDIDATE_LIMIT, MAX_RESULT_CHARS},
};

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

fn supported_extensions() -> Value {
    let office = [".pdf", ".doc", ".docx", ".xls", ".xlsx", ".ppt", ".pptx"];
    let portable = [".rtf", ".eml", ".odt", ".ods", ".odp", ".epub"];
    let images = [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"];
    office
        .into_iter()
        .chain(PLAIN_EXTENSIONS.iter().copied())
        .chain(portable)
        .chain(images)
        .collect()
}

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
            Some(
                handle_asset(
                    routes, method, path, &asset_id, headers, principal, request_id,
                )
                .await,
            )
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
        other if PLAIN_EXTENSIONS.contains(&other) => Some("text"),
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

pub(crate) fn row_to_document(row: &Map<String, Value>) -> Value {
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

    v4_conditional_read_response(method, headers, &catalog_snapshot(raw), request_id)
}

fn catalog_snapshot(raw: Value) -> Value {
    let mut snapshot = match raw {
        Value::Object(map) => map,
        _ => Map::new(),
    };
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

    let privacy = if tofu_contracts::py_compat::py_truthy_opt(snapshot.get("visual_enrichment")) {
        "local_with_opt_in_visual_provider"
    } else {
        "local_only"
    };
    snapshot.insert("supported_extensions".to_owned(), supported_extensions());
    snapshot.insert("privacy".to_owned(), Value::String(privacy.to_owned()));
    snapshot.insert(
        "visual_enrichment_sends_images_to_configured_provider".to_owned(),
        Value::Bool(true),
    );

    Value::Object(snapshot)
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
    headers: &HeaderMap,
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
    let opened = crate::spawn_blocking(move || {
        super::knowledge_source::open_asset(&data_dir, owner, &stored_name)
    })
    .await;
    let file = match opened {
        Ok(Ok(file)) => tokio::fs::File::from_std(file),
        _ => {
            return v4_not_found(method, "Knowledge asset not found", path, request_id);
        }
    };

    let mime = row
        .get("mime_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream");
    let options = crate::static_http::StaticOptions {
        content_type: Some(
            HeaderValue::from_str(mime)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
        ),
        cache_control: "private, no-store",
        is_font: false,
        advertise_accept_ranges: true,
        cache_representation: false,
    };

    match crate::static_http::serve_open_file_result(method, headers, file, options).await {
        Ok(mut response) => {
            response
                .headers_mut()
                .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
            response
        }
        Err(StatusCode::NOT_FOUND) => {
            v4_not_found(method, "Knowledge asset not found", path, request_id)
        }
        Err(_) => v4_internal_error(method, "Internal server error", path, request_id),
    }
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
    Ok(catalog_snapshot(raw))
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

fn is_cjk_normalized_char(ch: char) -> bool {
    ('\u{3400}'..='\u{9fff}').contains(&ch)
}

fn normalize_alnum_cjk(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || is_cjk_normalized_char(c))
        .collect()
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

fn score_candidate(
    row: &Map<String, Value>,
    compact_query: &str,
    tokens: &[String],
    expanded: &[String],
) -> f64 {
    let raw_content = row.get("content").and_then(Value::as_str).unwrap_or("");
    let content = raw_content.to_lowercase();
    let name = row.get("name").and_then(Value::as_str).unwrap_or("");
    let section = row.get("section").and_then(Value::as_str).unwrap_or("");
    let metadata = format!("{name} {section}").to_lowercase();
    let compact_content = normalize_alnum_cjk(raw_content);

    let hits = tokens
        .iter()
        .filter(|t| content.contains(t.as_str()))
        .count() as f64;
    let meta_hits = tokens
        .iter()
        .filter(|t| metadata.contains(t.as_str()))
        .count() as f64;
    let sem_hits = expanded
        .iter()
        .filter(|t| content.contains(t.as_str()))
        .count() as f64;
    let sem_meta_hits = expanded
        .iter()
        .filter(|t| metadata.contains(t.as_str()))
        .count() as f64;
    let coverage = hits / (tokens.len().max(1) as f64);
    let sem_coverage = sem_hits / (expanded.len().max(1) as f64);
    let phrase = if compact_query.chars().count() >= 2 && compact_content.contains(compact_query) {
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

    let compact_query = normalize_alnum_cjk(&query);
    let QueryTerms {
        tokens,
        expanded,
        candidates,
    } = query_terms(&query, &compact_query);
    if candidates.is_empty() {
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({"query": query, "count": 0, "results": []}),
            request_id,
        );
    }
    let query_embedding =
        crate::routes::memory::fetch_front_embedding_if_configured(&routes.data_dir(), &query)
            .await;

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("query".to_owned(), Value::String(query.clone()));
    payload.insert(
        "tokens".to_owned(),
        Value::Array(candidates.into_iter().map(Value::String).collect()),
    );
    payload.insert("limit".to_owned(), Value::from(CANDIDATE_LIMIT));
    if let Some(emb) = query_embedding {
        payload.insert("embedding".to_owned(), json!(emb));
    }

    let raw = match routes.query("knowledge.search.candidates", payload).await {
        Ok(val) => val,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let mut ranked: Vec<_> = raw
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|row| {
            (
                score_candidate(row, &compact_query, &tokens, &expanded),
                row,
            )
        })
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

    let mut results = RankedExcerpts::new(evidence_text);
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
        let context = neighbor_context(row);
        let excerpt_raw = context.trim();
        if excerpt_raw.is_empty() {
            continue;
        }
        let mut public_assets: Vec<Value> = row
            .get("assets")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_object)
                    .map(public_search_asset)
                    .collect()
            })
            .unwrap_or_default();

        if results.merge_duplicate(excerpt_raw, &mut public_assets) {
            continue;
        }

        let remaining = MAX_RESULT_CHARS.saturating_sub(total_chars);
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

        let count = results.push(item);
        total_chars += excerpt_len;
        *per_doc.entry(doc_id).or_insert(0) += 1;
        *per_section.entry(section_key).or_insert(0) += 1;
        if count >= limit {
            break;
        }
    }

    let result_values = results.into_values();
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "query": query,
            "count": result_values.len(),
            "results": result_values,
        }),
        request_id,
    )
}

#[cfg(all(test, unix))]
#[path = "knowledge_asset_rewrite_tests.rs"]
mod knowledge_asset_rewrite_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_uses_ingestion_formats_and_preserves_catalog_fields() {
        let snapshot = catalog_snapshot(json!({"visual_enrichment": true, "total":9}));
        assert_eq!(snapshot["privacy"], "local_with_opt_in_visual_provider");
        assert_eq!(snapshot["documents"], json!([]));
        assert_eq!(snapshot["total"], 9);
        let extensions = snapshot["supported_extensions"].as_array().unwrap();
        assert_eq!(extensions.first().unwrap(), ".pdf");
        assert_eq!(extensions.last().unwrap(), ".bmp");
        assert_eq!(extensions.len(), 62);
        assert_eq!(category_for_kind(".CSV", None), "spreadsheet");
        assert_eq!(category_for_kind(".MD", None), "text");
        assert_eq!(category_for_kind(".txt", Some("manual")), "manual");
        assert_eq!(catalog_snapshot(Value::Null)["privacy"], "local_only");
    }

    #[tokio::test]
    async fn handle_asset_streams_with_range_head_parity_headers_and_isolation() {
        use crate::routes::ApiStoragePort;
        use http::header::{
            HeaderValue, ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH,
            CONTENT_RANGE, CONTENT_TYPE, ETAG, LAST_MODIFIED, RANGE, X_CONTENT_TYPE_OPTIONS,
        };
        use http_body_util::BodyExt;
        use std::collections::BTreeSet;
        use std::sync::Arc;

        struct AssetStore;
        impl ApiStoragePort for AssetStore {
            fn query(
                &self,
                op: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if op != "knowledge.asset.get"
                    || payload.get("user_id").and_then(Value::as_i64) != Some(7)
                {
                    return Ok(Value::Null);
                }
                let asset_id = payload
                    .get("asset_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let row = match asset_id {
                    "a1" => json!({ "stored_name": "sample.png", "mime_type": "image/png" }),
                    "missing" => json!({ "stored_name": "nope.png", "mime_type": "image/png" }),
                    "link" => json!({ "stored_name": "link.png", "mime_type": "image/png" }),
                    "fifo" => json!({ "stored_name": "fifo.png", "mime_type": "image/png" }),
                    _ => return Ok(Value::Null),
                };
                Ok(row)
            }
            fn command(
                &self,
                _: &str,
                _: &Map<String, Value>,
                _: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(json!({ "ok": true }))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let assets_dir = tmp.path().join("knowledge-files").join("7").join("assets");
        std::fs::create_dir_all(&assets_dir).unwrap();
        let payload = b"0123456789abcdef";
        std::fs::write(assets_dir.join("sample.png"), payload).unwrap();

        let routes = NativeRoutes::with_store(Arc::new(AssetStore)).with_data_dir(tmp.path());
        let owner7 = AuthContext {
            key_id: "k7".into(),
            name: "u7".into(),
            scopes: BTreeSet::from(["admin".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let owner8 = AuthContext {
            owner_user_id: Some(8),
            ..owner7.clone()
        };

        let get_resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/knowledge/assets/a1",
            None,
            &HeaderMap::new(),
            &[],
            Some(&owner7),
            "req-get",
        )
        .await
        .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        assert_eq!(
            get_resp.headers().get(CONTENT_TYPE).unwrap(),
            &HeaderValue::from_static("image/png")
        );
        assert_eq!(
            get_resp.headers().get(CACHE_CONTROL).unwrap(),
            &HeaderValue::from_static("private, no-store")
        );
        assert_eq!(
            get_resp.headers().get(X_CONTENT_TYPE_OPTIONS).unwrap(),
            &HeaderValue::from_static("nosniff")
        );
        assert_eq!(
            get_resp.headers().get(ACCEPT_RANGES).unwrap(),
            &HeaderValue::from_static("bytes")
        );
        assert_eq!(
            get_resp.headers().get(CONTENT_LENGTH).unwrap(),
            &HeaderValue::from_static("16")
        );
        assert!(get_resp.headers().get(CONTENT_DISPOSITION).is_none());
        let etag = get_resp.headers().get(ETAG).cloned().unwrap();
        let last_modified = get_resp.headers().get(LAST_MODIFIED).cloned().unwrap();
        assert_eq!(
            get_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            payload
        );

        let head_resp = handle(
            &routes,
            &Method::HEAD,
            "/api/v4/knowledge/assets/a1",
            None,
            &HeaderMap::new(),
            &[],
            Some(&owner7),
            "req-head",
        )
        .await
        .unwrap();
        assert_eq!(head_resp.status(), StatusCode::OK);
        assert_eq!(
            head_resp.headers().get(CONTENT_TYPE).unwrap(),
            &HeaderValue::from_static("image/png")
        );
        assert_eq!(
            head_resp.headers().get(CACHE_CONTROL).unwrap(),
            &HeaderValue::from_static("private, no-store")
        );
        assert_eq!(
            head_resp.headers().get(X_CONTENT_TYPE_OPTIONS).unwrap(),
            &HeaderValue::from_static("nosniff")
        );
        assert_eq!(
            head_resp.headers().get(ACCEPT_RANGES).unwrap(),
            &HeaderValue::from_static("bytes")
        );
        assert_eq!(
            head_resp.headers().get(CONTENT_LENGTH).unwrap(),
            &HeaderValue::from_static("16")
        );
        assert_eq!(head_resp.headers().get(ETAG).unwrap(), &etag);
        assert_eq!(
            head_resp.headers().get(LAST_MODIFIED).unwrap(),
            &last_modified
        );
        assert!(head_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty());

        let mut range_headers = HeaderMap::new();
        range_headers.insert(RANGE, HeaderValue::from_static("bytes=4-9"));
        let partial = handle(
            &routes,
            &Method::GET,
            "/api/v4/knowledge/assets/a1",
            None,
            &range_headers,
            &[],
            Some(&owner7),
            "req-range",
        )
        .await
        .unwrap();
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            partial.headers().get(CONTENT_RANGE).unwrap(),
            &HeaderValue::from_static("bytes 4-9/16")
        );
        assert_eq!(
            partial.headers().get(CONTENT_LENGTH).unwrap(),
            &HeaderValue::from_static("6")
        );
        assert_eq!(
            partial.headers().get(ACCEPT_RANGES).unwrap(),
            &HeaderValue::from_static("bytes")
        );
        assert_eq!(
            partial.headers().get(CACHE_CONTROL).unwrap(),
            &HeaderValue::from_static("private, no-store")
        );
        assert_eq!(
            partial.headers().get(X_CONTENT_TYPE_OPTIONS).unwrap(),
            &HeaderValue::from_static("nosniff")
        );
        assert_eq!(
            partial
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            b"456789"
        );

        let partial_head = handle(
            &routes,
            &Method::HEAD,
            "/api/v4/knowledge/assets/a1",
            None,
            &range_headers,
            &[],
            Some(&owner7),
            "req-range-head",
        )
        .await
        .unwrap();
        assert_eq!(partial_head.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            partial_head.headers().get(CONTENT_RANGE).unwrap(),
            &HeaderValue::from_static("bytes 4-9/16")
        );
        assert_eq!(
            partial_head.headers().get(CONTENT_LENGTH).unwrap(),
            &HeaderValue::from_static("6")
        );
        assert_eq!(
            partial_head.headers().get(X_CONTENT_TYPE_OPTIONS).unwrap(),
            &HeaderValue::from_static("nosniff")
        );
        assert!(partial_head
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty());

        let mut bad_range = HeaderMap::new();
        bad_range.insert(RANGE, HeaderValue::from_static("bytes=99-120"));
        let unsatisfiable = handle(
            &routes,
            &Method::GET,
            "/api/v4/knowledge/assets/a1",
            None,
            &bad_range,
            &[],
            Some(&owner7),
            "req-416",
        )
        .await
        .unwrap();
        assert_eq!(unsatisfiable.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            unsatisfiable.headers().get(X_CONTENT_TYPE_OPTIONS).unwrap(),
            &HeaderValue::from_static("nosniff")
        );

        let other = handle(
            &routes,
            &Method::GET,
            "/api/v4/knowledge/assets/a1",
            None,
            &HeaderMap::new(),
            &[],
            Some(&owner8),
            "req-other",
        )
        .await
        .unwrap();
        assert_eq!(other.status(), StatusCode::NOT_FOUND);

        let unauth = handle(
            &routes,
            &Method::GET,
            "/api/v4/knowledge/assets/a1",
            None,
            &HeaderMap::new(),
            &[],
            None,
            "req-unauth",
        )
        .await
        .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let missing = handle(
            &routes,
            &Method::GET,
            "/api/v4/knowledge/assets/missing",
            None,
            &HeaderMap::new(),
            &[],
            Some(&owner7),
            "req-missing",
        )
        .await
        .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside.png");
            std::fs::write(&outside, b"secret").unwrap();
            std::os::unix::fs::symlink(&outside, assets_dir.join("link.png")).unwrap();
            let link_resp = handle(
                &routes,
                &Method::GET,
                "/api/v4/knowledge/assets/link",
                None,
                &HeaderMap::new(),
                &[],
                Some(&owner7),
                "req-link",
            )
            .await
            .unwrap();
            assert_eq!(link_resp.status(), StatusCode::NOT_FOUND);

            let fifo = assets_dir.join("fifo.png");
            crate::test_fs_helpers::make_fifo(&fifo);
            let fifo_resp = crate::test_fs_helpers::run_async_no_fifo_block(
                &fifo,
                false,
                "knowledge handle_asset FIFO",
                handle(
                    &routes,
                    &Method::GET,
                    "/api/v4/knowledge/assets/fifo",
                    None,
                    &HeaderMap::new(),
                    &[],
                    Some(&owner7),
                    "req-fifo",
                ),
            )
            .await
            .unwrap();
            assert_eq!(fifo_resp.status(), StatusCode::NOT_FOUND);
        }
    }
}
