//! Revocable public deliverable sharing (`network/public_page`).
//!
//! Lets owners publish any deliverable card (reports, slide decks, videos,
//! documents, or published artifacts) as a revocable, read-only public page
//! bound to the host's active Remote Access tunnel URL when online.
//!
//! Authenticated v4 management routes (owner-scoped):
//! - `GET` / `HEAD` `/api/v4/resources/public-pages`
//! - `POST` `/api/v4/resources/public-pages`
//! - `DELETE` `/api/v4/resources/public-pages/{token}`
//!
//! Unauthenticated read-only viewer routes (capability-token gated, strict CSP):
//! - `GET` / `HEAD` `/public/pages/{token}`
//! - `GET` / `HEAD` `/public/pages/{token}/raw`

use crate::auth::AuthContext;
use crate::routes::database_panel::open_regular_nofollow;
use crate::routes::remote_access;
use crate::routes::{
    now_millis, parse_json_body, percent_decode_segment, random_hex, require_owner_id,
    v4_bad_request, v4_conditional_read_response, v4_forbidden, v4_internal_error,
    v4_json_response, v4_not_found, v4_storage_problem, v4_unauthorized, NativeRoutes,
    RouteStorageError,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH,
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
};
use http::{HeaderMap, Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use tofu_storage_client::contract::PUBLIC_PAGES_NAMESPACE;
const PUBLIC_PAGES_API_PATH: &str = "/api/v4/resources/public-pages";
const PUBLIC_PAGES_API_PREFIX: &str = "/api/v4/resources/public-pages/";
const PUBLIC_VIEW_PREFIX: &str = "/public/pages/";

const CREATE_FIELDS: &[&str] = &[
    "artifact_id",
    "media_asset_id",
    "title",
    "content",
    "format",
    "kind",
    "filename",
    "mime",
    "summary",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PublicPageRecord {
    token: String,
    owner_id: i64,
    title: String,
    kind: String,
    format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media_asset_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    created_at_ms: i64,
}

impl PublicPageRecord {
    fn storage_key(owner_id: i64, secret: &str) -> String {
        format!("{owner_id}:{secret}")
    }

    fn to_view(&self, public_base: Option<&str>) -> Value {
        let rel_path = format!("/public/pages/{}", self.token);
        let raw_path = format!("/public/pages/{}/raw", self.token);
        let public_url =
            public_base.map(|base| format!("{}{}", base.trim_end_matches('/'), rel_path));
        json!({
            "token": self.token,
            "title": self.title,
            "kind": self.kind,
            "format": self.format,
            "artifact_id": self.artifact_id,
            "media_asset_id": self.media_asset_id,
            "filename": self.filename,
            "mime": self.mime,
            "path": rel_path,
            "raw_path": raw_path,
            "public_url": public_url,
            "has_public_tunnel": public_base.is_some(),
            "created_at": self.created_at_ms,
            "network_kind": "network/public_page",
        })
    }
}

/// Token format: `<positive_owner_id>-<32_lowercase_hex_secret>`.
/// Keeps every record strictly partitioned under `user_id = owner_id` (no
/// tenant-global scan) while authenticating public readers with 128 bits of CSPRNG entropy.
pub(crate) fn parse_public_token(token: &str) -> Option<(i64, &str)> {
    let (owner_str, secret) = token.split_once('-')?;
    if owner_str.is_empty() || !owner_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let owner_id: i64 = owner_str.parse().ok()?;
    if owner_id <= 0 {
        return None;
    }
    if secret.len() != 32
        || !secret
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some((owner_id, secret))
}

fn json_map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    (*method == Method::POST && path == PUBLIC_PAGES_API_PATH)
        || (*method == Method::DELETE && path.starts_with(PUBLIC_PAGES_API_PREFIX))
}

async fn read_public_record(
    routes: &NativeRoutes,
    token: &str,
) -> Result<Option<(PublicPageRecord, i64)>, RouteStorageError> {
    let Some((owner_id, secret)) = parse_public_token(token) else {
        return Ok(None);
    };
    let key = PublicPageRecord::storage_key(owner_id, secret);
    let row = routes
        .query(
            "record.get",
            json_map(json!({
                "namespace": PUBLIC_PAGES_NAMESPACE,
                "key": key,
                "user_id": owner_id,
            })),
        )
        .await?;
    if row.is_null() {
        return Ok(None);
    }
    let version = row["version"].as_i64().unwrap_or(1);
    let Ok(record) = serde_json::from_value::<PublicPageRecord>(row["value"].clone()) else {
        return Ok(None);
    };
    if record.owner_id != owner_id || record.token != token {
        return Ok(None);
    }
    Ok(Some((record, version)))
}

async fn list_owner_records(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<Vec<PublicPageRecord>, RouteStorageError> {
    let prefix = format!("{owner}:");
    let mut after = String::new();
    let mut out = Vec::new();
    loop {
        let page = routes
            .query(
                "record.list",
                json_map(json!({
                    "namespace": PUBLIC_PAGES_NAMESPACE,
                    "prefix": prefix,
                    "after_key": after,
                    "limit": 256,
                    "user_id": owner,
                })),
            )
            .await?;
        let Some(rows) = page.as_array() else {
            break;
        };
        for row in rows {
            if let Some(k) = row["key"].as_str() {
                after = k.to_owned();
            }
            if let Ok(rec) = serde_json::from_value::<PublicPageRecord>(row["value"].clone()) {
                if rec.owner_id == owner {
                    out.push(rec);
                }
            }
        }
        if rows.len() < 256 {
            break;
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.created_at_ms));
    Ok(out)
}

fn infer_deliverable_kind(format: &str, filename: Option<&str>, mime: Option<&str>) -> String {
    let lower_name = filename.unwrap_or("").to_ascii_lowercase();
    let lower_mime = mime.unwrap_or("").to_ascii_lowercase();
    if format == "video"
        || lower_mime.starts_with("video/")
        || lower_name.ends_with(".mp4")
        || lower_name.ends_with(".webm")
        || lower_name.ends_with(".mov")
    {
        return "video".to_owned();
    }
    if format == "deck"
        || lower_name.ends_with(".pptx")
        || lower_name.ends_with(".ppt")
        || lower_mime.contains("presentation")
    {
        return "slides".to_owned();
    }
    if format == "markdown" || format == "html" || format == "report" {
        return "report".to_owned();
    }
    "document".to_owned()
}

#[inline(never)]
pub(crate) fn handle_api<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_api_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_api_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path == PUBLIC_PAGES_API_PATH {
        return match *method {
            Method::GET | Method::HEAD => {
                Some(handle_list(routes, method, path, headers, principal, request_id).await)
            }
            Method::POST => Some(
                handle_create(routes, method, path, headers, body, principal, request_id).await,
            ),
            _ => None,
        };
    }
    if let Some(rest) = path.strip_prefix(PUBLIC_PAGES_API_PREFIX) {
        if !rest.is_empty() && !rest.contains('/') && *method == Method::DELETE {
            let token = percent_decode_segment(rest)?;
            return Some(handle_delete(routes, method, path, &token, principal, request_id).await);
        }
    }
    None
}

async fn handle_list(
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
    let records = match list_owner_records(routes, owner).await {
        Ok(list) => list,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let base_owned = remote_access::hub_summary(routes, owner)
        .await
        .ok()
        .and_then(|t| t.public_url);
    let base = base_owned.as_deref();
    let shares: Vec<Value> = records.iter().map(|r| r.to_view(base)).collect();
    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "shares": shares,
            "public_base_url": base,
            "has_public_tunnel": base.is_some(),
        }),
        request_id,
    )
}

async fn handle_create(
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
    let parsed = match parse_json_body(body, headers, true, true, Some(CREATE_FIELDS)) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let artifact_id = parsed
        .get("artifact_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let requested_title = parsed
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let requested_content = parsed
        .get("content")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let requested_format = parsed
        .get("format")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    let requested_kind = parsed
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    let requested_filename = parsed
        .get("filename")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let requested_mime = parsed
        .get("mime")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let media_asset_id = parsed
        .get("media_asset_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let summary = parsed
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let (title, format, kind, content, filename, mime) = if let Some(ref mid) = media_asset_id {
        let store =
            tofu_media_studio::generation::state_machine::GenerationStore::open(&routes.data_dir());
        let mid_clone = mid.clone();
        let found_asset = crate::spawn_blocking(move || store.read_asset(owner, &mid_clone))
            .await
            .ok()
            .and_then(|res| res.ok())
            .flatten();
        let Some((asset, _)) = found_asset else {
            return v4_not_found(method, "Media asset not found.", path, request_id);
        };
        let asset_mime = requested_mime.unwrap_or_else(|| asset.mime_type.clone());
        let asset_filename = requested_filename.unwrap_or_else(|| asset.filename.clone());
        let asset_kind = requested_kind.unwrap_or_else(|| {
            if asset_mime.starts_with("video/") {
                "video".to_owned()
            } else if asset_mime.starts_with("audio/") {
                "audio".to_owned()
            } else if asset_mime.starts_with("image/") {
                "image".to_owned()
            } else {
                infer_deliverable_kind("file", Some(&asset_filename), Some(&asset_mime))
            }
        });
        let asset_title = requested_title.unwrap_or_else(|| asset_filename.clone());
        (
            asset_title,
            requested_format.unwrap_or_else(|| "file".to_owned()),
            asset_kind,
            None,
            Some(asset_filename),
            Some(asset_mime),
        )
    } else if let Some(ref art_id) = artifact_id {
        let payload = Map::from_iter([
            ("user_id".into(), json!(owner)),
            ("artifact_id".into(), json!(art_id)),
            ("include_content".into(), Value::Bool(true)),
        ]);
        let row = match routes.query("artifact.get", payload).await {
            Ok(Value::Object(row)) => row,
            Ok(_) => return v4_not_found(method, "Artifact not found.", path, request_id),
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let art_title = requested_title
            .or_else(|| {
                row.get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| "Shared Deliverable".to_owned());
        let art_format = requested_format
            .or_else(|| {
                row.get("format")
                    .and_then(Value::as_str)
                    .map(|s| s.to_ascii_lowercase())
            })
            .unwrap_or_else(|| "markdown".to_owned());
        let rf = row.get("meta").and_then(|m| m.get("responseFile"));
        let art_filename = requested_filename.or_else(|| {
            rf.and_then(|v| v.get("filename"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        });
        let art_mime = requested_mime.or_else(|| {
            rf.and_then(|v| v.get("mime"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        });
        let art_content = if row.get("source").and_then(Value::as_str) == Some("response_file") {
            None
        } else {
            row.get("content")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        };
        let art_kind = requested_kind.unwrap_or_else(|| {
            infer_deliverable_kind(&art_format, art_filename.as_deref(), art_mime.as_deref())
        });
        (
            art_title,
            art_format,
            art_kind,
            art_content,
            art_filename,
            art_mime,
        )
    } else {
        let Some(title) = requested_title else {
            return v4_bad_request(
                method,
                "Either artifact_id or title is required.",
                path,
                request_id,
            );
        };
        let content = requested_content.or_else(|| summary.clone());
        if content.as_deref().is_none_or(|c| c.trim().is_empty()) {
            return v4_bad_request(
                method,
                "content or summary is required when artifact_id is omitted.",
                path,
                request_id,
            );
        }
        let format = requested_format.unwrap_or_else(|| "markdown".to_owned());
        let kind = requested_kind.unwrap_or_else(|| {
            infer_deliverable_kind(
                &format,
                requested_filename.as_deref(),
                requested_mime.as_deref(),
            )
        });
        (
            title,
            format,
            kind,
            content,
            requested_filename,
            requested_mime,
        )
    };

    let secret = match random_hex(16) {
        Ok(hex) => hex,
        Err(err) => return v4_internal_error(method, &err, path, request_id),
    };
    let token = format!("{owner}-{secret}");
    let record = PublicPageRecord {
        token: token.clone(),
        owner_id: owner,
        title,
        kind,
        format,
        artifact_id,
        media_asset_id,
        content,
        filename,
        mime,
        summary,
        created_at_ms: now_millis(),
    };
    let key = PublicPageRecord::storage_key(owner, &secret);
    let value = match serde_json::to_value(&record) {
        Ok(v) => v,
        Err(err) => return v4_internal_error(method, &err.to_string(), path, request_id),
    };
    if let Err(err) = routes
        .command(
            "record.put",
            json_map(json!({
                "namespace": PUBLIC_PAGES_NAMESPACE,
                "key": key,
                "user_id": owner,
                "value": value,
                "expected_version": 0,
            })),
            Some(format!("public-page-create:{token}")),
        )
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    let public_base = remote_access::hub_summary(routes, owner)
        .await
        .ok()
        .and_then(|t| t.public_url);
    v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({ "share": record.to_view(public_base.as_deref()) }),
        request_id,
    )
}

async fn handle_delete(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    token: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some((token_owner, secret)) = parse_public_token(token) else {
        return v4_not_found(method, "Public share not found.", path, request_id);
    };
    if token_owner != owner {
        return v4_forbidden(
            method,
            "Cannot revoke another owner's public share.",
            path,
            request_id,
        );
    }
    let existing = match read_public_record(routes, token).await {
        Ok(found) => found,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some((_, version)) = existing else {
        return v4_not_found(method, "Public share not found.", path, request_id);
    };
    let key = PublicPageRecord::storage_key(owner, secret);
    if let Err(err) = routes
        .command(
            "record.delete",
            json_map(json!({
                "namespace": PUBLIC_PAGES_NAMESPACE,
                "key": key,
                "user_id": owner,
                "expected_version": version,
            })),
            Some(format!("public-page-delete:{token}")),
        )
        .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "revoked": true, "token": token }),
        request_id,
    )
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_safe_markdown_html(src: &str) -> String {
    let mut html = String::new();
    let mut in_code = false;
    let mut in_list = false;
    for line in src.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_list {
                html.push_str("</ul>\n");
                in_list = false;
            }
            if in_code {
                html.push_str("</code></pre>\n");
                in_code = false;
            } else {
                html.push_str("<pre><code>");
                in_code = true;
            }
            continue;
        }
        if in_code {
            html.push_str(&html_escape(line));
            html.push('\n');
            continue;
        }
        if trimmed.is_empty() {
            if in_list {
                html.push_str("</ul>\n");
                in_list = false;
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("### ") {
            if in_list {
                html.push_str("</ul>\n");
                in_list = false;
            }
            html.push_str(&format!("<h3>{}</h3>\n", html_escape(rest)));
        } else if let Some(rest) = trimmed.strip_prefix("## ") {
            if in_list {
                html.push_str("</ul>\n");
                in_list = false;
            }
            html.push_str(&format!("<h2>{}</h2>\n", html_escape(rest)));
        } else if let Some(rest) = trimmed.strip_prefix("# ") {
            if in_list {
                html.push_str("</ul>\n");
                in_list = false;
            }
            html.push_str(&format!("<h1>{}</h1>\n", html_escape(rest)));
        } else if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            if !in_list {
                html.push_str("<ul>\n");
                in_list = true;
            }
            html.push_str(&format!("<li>{}</li>\n", html_escape(rest)));
        } else {
            if in_list {
                html.push_str("</ul>\n");
                in_list = false;
            }
            html.push_str(&format!("<p>{}</p>\n", html_escape(trimmed)));
        }
    }
    if in_code {
        html.push_str("</code></pre>\n");
    }
    if in_list {
        html.push_str("</ul>\n");
    }
    html
}

fn build_response(
    method: &Method,
    status: StatusCode,
    content_type: &str,
    csp: &'static str,
    bytes: Vec<u8>,
    disposition: Option<String>,
) -> Response<BoxBody> {
    let len = bytes.len();
    let body = if *method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from(bytes))
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    let headers = resp.headers_mut();
    if let Ok(ct) = HeaderValue::from_str(content_type) {
        headers.insert(CONTENT_TYPE, ct);
    }
    if let Ok(cl) = HeaderValue::from_str(&len.to_string()) {
        headers.insert(CONTENT_LENGTH, cl);
    }
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(csp));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    if let Some(disp) = disposition.and_then(|d| HeaderValue::from_str(&d).ok()) {
        headers.insert(CONTENT_DISPOSITION, disp);
    }
    resp
}

const RAW_CONTENT_CSP: &str = "default-src 'none'; sandbox";

enum RawPayload {
    File(std::fs::File),
    Bytes(Vec<u8>),
}

fn open_public_media_blob(blob_path: &std::path::Path) -> Option<std::fs::File> {
    open_regular_nofollow(blob_path).ok()
}

async fn resolve_raw_payload(
    routes: &NativeRoutes,
    record: &PublicPageRecord,
) -> Option<(RawPayload, String, String)> {
    if let Some(ref mid) = record.media_asset_id {
        let store =
            tofu_media_studio::generation::state_machine::GenerationStore::open(&routes.data_dir());
        let owner_id = record.owner_id;
        let mid_clone = mid.clone();
        let loaded = crate::spawn_blocking(move || {
            let (asset, blob_path) = store.read_asset(owner_id, &mid_clone).ok()??;
            let file = open_public_media_blob(&blob_path)?;
            Some((file, asset.mime_type, asset.filename))
        })
        .await
        .ok()
        .flatten();
        if let Some((file, mime, filename)) = loaded {
            return Some((
                RawPayload::File(file),
                record.mime.clone().unwrap_or(mime),
                record.filename.clone().unwrap_or(filename),
            ));
        }
        return None;
    }
    if let Some(ref art_id) = record.artifact_id {
        let payload = Map::from_iter([
            ("user_id".into(), json!(record.owner_id)),
            ("artifact_id".into(), json!(art_id)),
            ("include_content".into(), Value::Bool(true)),
        ]);
        if let Ok(Value::Object(mut row)) = routes.query("artifact.get", payload).await {
            if row.get("source").and_then(Value::as_str) == Some("response_file") {
                row.insert("expected_user_id".into(), json!(record.owner_id));
                if let Ok(decoded) =
                    tofu_core_utils::artifacts::decode_response_file_row(&Value::Object(row))
                {
                    let mime = decoded.info["mime"]
                        .as_str()
                        .unwrap_or("application/octet-stream")
                        .to_owned();
                    let filename = decoded.info["filename"]
                        .as_str()
                        .unwrap_or("deliverable")
                        .to_owned();
                    return Some((RawPayload::Bytes(decoded.bytes), mime, filename));
                }
            } else if let Some(text) = row.get("content").and_then(Value::as_str) {
                let (mime, ext) = match record.format.as_str() {
                    "html" => ("text/html; charset=utf-8", "html"),
                    "svg" => ("image/svg+xml", "svg"),
                    _ => ("text/markdown; charset=utf-8", "md"),
                };
                let fname = record
                    .filename
                    .clone()
                    .unwrap_or_else(|| format!("deliverable.{ext}"));
                return Some((
                    RawPayload::Bytes(text.as_bytes().to_vec()),
                    mime.to_owned(),
                    fname,
                ));
            }
        }
    }
    let content = record.content.as_deref()?;
    let (mime, ext) = match record.format.as_str() {
        "html" => ("text/html; charset=utf-8", "html"),
        "svg" => ("image/svg+xml", "svg"),
        _ => ("text/markdown; charset=utf-8", "md"),
    };
    let fname = record
        .filename
        .clone()
        .unwrap_or_else(|| format!("deliverable.{ext}"));
    Some((
        RawPayload::Bytes(content.as_bytes().to_vec()),
        mime.to_owned(),
        fname,
    ))
}

/// Unauthenticated read-only viewer for `/public/pages/{token}` and `/public/pages/{token}/raw`.
#[inline(never)]
pub(crate) fn handle_public<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_public_inner(routes, method, path))
}

async fn handle_public_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    let rest = path.strip_prefix(PUBLIC_VIEW_PREFIX)?;
    let (raw_token, is_raw) = if let Some(tok) = rest.strip_suffix("/raw") {
        (tok, true)
    } else {
        (rest, false)
    };
    if raw_token.is_empty() || raw_token.contains('/') {
        return None;
    }
    let token = percent_decode_segment(raw_token)?;
    let found = match read_public_record(routes, &token).await {
        Ok(Some((record, _))) => record,
        _ => {
            return Some(build_response(
                method,
                StatusCode::NOT_FOUND,
                "text/html; charset=utf-8",
                "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
                b"<!doctype html><html><head><meta charset=\"utf-8\"><title>Share Not Found</title></head><body style=\"font-family:system-ui,sans-serif;max-width:48ch;margin:4rem auto;padding:0 1rem;color:#333\"><h1>Link unavailable</h1><p>This shared deliverable link does not exist or has been revoked by its owner.</p></body></html>".to_vec(),
                None,
            ));
        }
    };

    if is_raw {
        let raw_not_found = || {
            build_response(
                method,
                StatusCode::NOT_FOUND,
                "text/plain; charset=utf-8",
                RAW_CONTENT_CSP,
                b"Deliverable content is no longer available.".to_vec(),
                None,
            )
        };
        let Some((payload, mime, filename)) = resolve_raw_payload(routes, &found).await else {
            return Some(raw_not_found());
        };
        let safe_name: String = filename
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' '))
            .collect();
        let disp = if mime.starts_with("video/")
            || mime.starts_with("audio/")
            || mime.starts_with("image/")
            || mime.starts_with("text/html")
        {
            None
        } else {
            Some(format!(
                "attachment; filename=\"{}\"",
                if safe_name.is_empty() {
                    "deliverable"
                } else {
                    safe_name.as_str()
                }
            ))
        };
        return Some(match payload {
            RawPayload::File(file) => {
                let options =
                    crate::static_http::StaticOptions {
                        content_type: Some(HeaderValue::from_str(&mime).unwrap_or_else(|_| {
                            HeaderValue::from_static("application/octet-stream")
                        })),
                        cache_control: "private, no-store",
                        is_font: false,
                        advertise_accept_ranges: false,
                        cache_representation: false,
                    };
                match crate::static_http::serve_open_file_result(
                    method,
                    &HeaderMap::new(),
                    tokio::fs::File::from_std(file),
                    options,
                )
                .await
                {
                    Ok(mut resp) => {
                        let headers = resp.headers_mut();
                        headers.insert(
                            CONTENT_SECURITY_POLICY,
                            HeaderValue::from_static(RAW_CONTENT_CSP),
                        );
                        headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
                        headers.insert(
                            HeaderName::from_static("referrer-policy"),
                            HeaderValue::from_static("no-referrer"),
                        );
                        if let Some(disp) = disp.and_then(|d| HeaderValue::from_str(&d).ok()) {
                            headers.insert(CONTENT_DISPOSITION, disp);
                        }
                        resp
                    }
                    Err(StatusCode::NOT_FOUND) => raw_not_found(),
                    Err(_) => build_response(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "text/plain; charset=utf-8",
                        RAW_CONTENT_CSP,
                        b"Internal server error.".to_vec(),
                        None,
                    ),
                }
            }
            RawPayload::Bytes(bytes) => {
                build_response(method, StatusCode::OK, &mime, RAW_CONTENT_CSP, bytes, disp)
            }
        });
    }

    let raw_href = format!("/public/pages/{}/raw", html_escape(&found.token));
    let safe_title = html_escape(&found.title);
    let safe_kind = html_escape(&found.kind);
    let main_block = if found.kind == "video" {
        format!(
            r#"<div class="media-card"><video controls playsinline preload="metadata" src="{raw_href}"></video><div class="actions"><a class="btn" href="{raw_href}" download>Download Video</a></div></div>"#
        )
    } else if matches!(found.kind.as_str(), "audio" | "music" | "speech")
        || found
            .mime
            .as_deref()
            .is_some_and(|m| m.starts_with("audio/"))
    {
        format!(
            r#"<div class="media-card"><audio controls preload="metadata" src="{raw_href}" style="width:100%"></audio><div class="actions"><a class="btn" href="{raw_href}" download>Download Audio</a></div></div>"#
        )
    } else if found.format == "html" {
        format!(
            r#"<iframe class="html-frame" sandbox="" src="{raw_href}" title="{safe_title}"></iframe><div class="actions"><a class="btn" href="{raw_href}" download>Download HTML</a></div>"#
        )
    } else if found.format == "svg"
        || found
            .mime
            .as_deref()
            .is_some_and(|m| m.starts_with("image/"))
    {
        format!(
            r#"<div class="media-card"><img src="{raw_href}" alt="{safe_title}"><div class="actions"><a class="btn" href="{raw_href}" download>Download Image</a></div></div>"#
        )
    } else if found.format == "file" || found.kind == "slides" {
        let fname = html_escape(found.filename.as_deref().unwrap_or(&found.title));
        let summary_html = found
            .summary
            .as_deref()
            .map(|s| {
                format!(
                    "<div class=\"doc-body\">{}</div>",
                    render_safe_markdown_html(s)
                )
            })
            .unwrap_or_default();
        format!(
            r#"<div class="file-card"><div class="file-meta"><strong>{fname}</strong><span>{safe_kind}</span></div><div class="actions"><a class="btn" href="{raw_href}" download>Download Deliverable</a></div></div>{summary_html}"#
        )
    } else {
        let md = found
            .content
            .as_deref()
            .or(found.summary.as_deref())
            .unwrap_or("");
        format!(
            r#"<article class="doc-body">{}</article><div class="actions"><a class="btn" href="{raw_href}" download>Download Source</a></div>"#,
            render_safe_markdown_html(md)
        )
    };

    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{safe_title} · ToFu Public Share</title>
<style>
  :root {{ color-scheme: light dark; --bg: #faf7f0; --card: #ffffff; --text: #2e2822; --muted: #6d6552; --border: #e2dac8; --accent: #945933; }}
  @media (prefers-color-scheme: dark) {{ :root {{ --bg: #0f1014; --card: #17181f; --text: #e8e8ed; --muted: #a4a4b2; --border: #2a2a35; --accent: #8a77d8; }} }}
  body {{ margin: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; background: var(--bg); color: var(--text); line-height: 1.65; }}
  .shell {{ max-width: 860px; margin: 0 auto; padding: 32px 20px 56px; }}
  .top {{ display: flex; align-items: baseline; justify-content: space-between; gap: 12px; border-bottom: 1px solid var(--border); padding-bottom: 14px; margin-bottom: 24px; flex-wrap: wrap; }}
  .top h1 {{ margin: 0; font-size: 1.5rem; font-weight: 650; }}
  .badge {{ font-size: 12px; text-transform: uppercase; letter-spacing: .05em; color: var(--accent); border: 1px solid var(--border); border-radius: 999px; padding: 2px 10px; }}
  .doc-body {{ background: var(--card); border: 1px solid var(--border); border-radius: 12px; padding: 24px 28px; }}
  .doc-body pre {{ overflow-x: auto; padding: 14px; border-radius: 8px; background: rgba(128,128,128,.12); }}
  .media-card, .file-card {{ background: var(--card); border: 1px solid var(--border); border-radius: 12px; padding: 20px; }}
  .media-card video, .media-card img {{ width: 100%; max-height: 70vh; border-radius: 8px; display: block; }}
  .html-frame {{ width: 100%; height: 75vh; border: 1px solid var(--border); border-radius: 12px; background: #fff; }}
  .file-meta {{ display: flex; justify-content: space-between; align-items: center; gap: 12px; flex-wrap: wrap; }}
  .actions {{ margin-top: 16px; display: flex; gap: 10px; }}
  .btn {{ display: inline-block; padding: 8px 16px; border-radius: 8px; background: var(--accent); color: #fff; text-decoration: none; font-size: 14px; font-weight: 500; }}
  footer {{ margin-top: 32px; font-size: 12px; color: var(--muted); text-align: center; }}
</style>
</head>
<body>
  <main class="shell">
    <header class="top">
      <h1>{safe_title}</h1>
      <span class="badge">{safe_kind} · network/public_page</span>
    </header>
    {main_block}
    <footer>Shared read-only via ToFu Personal Resource Fabric</footer>
  </main>
</body>
</html>"#
    );

    Some(build_response(
        method,
        StatusCode::OK,
        "text/html; charset=utf-8",
        "default-src 'none'; style-src 'unsafe-inline'; img-src 'self' data:; media-src 'self'; frame-src 'self'; frame-ancestors 'none'",
        html.into_bytes(),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_public_token_validates_owner_and_hex_entropy() {
        let valid = "42-0123456789abcdef0123456789abcdef";
        assert_eq!(
            parse_public_token(valid),
            Some((42, "0123456789abcdef0123456789abcdef"))
        );
        assert_eq!(
            parse_public_token("0-0123456789abcdef0123456789abcdef"),
            None
        );
        assert_eq!(
            parse_public_token("-1-0123456789abcdef0123456789abcdef"),
            None
        );
        assert_eq!(parse_public_token("42-short"), None);
        assert_eq!(
            parse_public_token("42-0123456789ABCDEF0123456789abcdef"),
            None
        );
        assert_eq!(
            parse_public_token("abc-0123456789abcdef0123456789abcdef"),
            None
        );
    }

    #[test]
    fn render_safe_markdown_escapes_script_tags() {
        let html = render_safe_markdown_html("# Report <script>alert(1)</script>\n- item <b>x</b>");
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("<li>item &lt;b&gt;x&lt;/b&gt;</li>"));
    }

    #[test]
    fn infer_deliverable_kind_distinguishes_video_slides_and_reports() {
        assert_eq!(
            infer_deliverable_kind("file", Some("deck.pptx"), None),
            "slides"
        );
        assert_eq!(
            infer_deliverable_kind("file", Some("demo.mp4"), None),
            "video"
        );
        assert_eq!(infer_deliverable_kind("markdown", None, None), "report");
    }

    #[tokio::test]
    async fn media_asset_public_share_serves_audio_player_and_enforces_owner_isolation() {
        use crate::routes::{ApiStoragePort, RouteStorageError};
        use http_body_util::BodyExt;
        use std::collections::{BTreeSet, HashMap};
        use std::sync::{Arc, Mutex};
        use tofu_contracts::generated_media_generation::MediaModality;
        use tofu_media_studio::generation::state_machine::GenerationStore;

        struct MemStore(Mutex<HashMap<(String, String), Value>>);
        impl ApiStoragePort for MemStore {
            fn query(
                &self,
                op: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if op == "record.get" {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let key = payload
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let guard = self.0.lock().unwrap();
                    if let Some(val) = guard.get(&(ns.clone(), key.clone())) {
                        return Ok(
                            json!({ "namespace": ns, "key": key, "value": val, "version": 1 }),
                        );
                    }
                    return Ok(Value::Null);
                }
                Ok(json!({}))
            }
            fn command(
                &self,
                op: &str,
                payload: &Map<String, Value>,
                _: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                if op == "record.put" {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let key = payload
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let val = payload.get("value").cloned().unwrap_or(Value::Null);
                    self.0.lock().unwrap().insert((ns, key), val);
                }
                Ok(json!({"ok": true}))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let gen_store = GenerationStore::open(tmp.path());
        let wav_bytes = b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x80\x3e\x00\x00\x00\x7d\x00\x00\x02\x00\x10\x00data\x00\x00\x00\x00";
        let asset = gen_store
            .save_asset(
                1,
                "mgen_share_1",
                MediaModality::Music,
                wav_bytes,
                Some("audio/wav"),
                Some(1.0),
                1700000000000,
            )
            .unwrap();

        let routes = NativeRoutes::with_store(Arc::new(MemStore(Mutex::new(HashMap::new()))))
            .with_data_dir(tmp.path());
        let owner1 = AuthContext {
            key_id: "s1".into(),
            name: "u1".into(),
            scopes: BTreeSet::from(["admin".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let owner2 = AuthContext {
            owner_user_id: Some(2),
            ..owner1.clone()
        };

        // Owner 2 cannot publish Owner 1's media asset.
        let body = serde_json::to_vec(
            &json!({ "media_asset_id": asset.asset_id, "title": "Stolen Track" }),
        )
        .unwrap();
        let deny = handle_api(
            &routes,
            &Method::POST,
            PUBLIC_PAGES_API_PATH,
            &HeaderMap::new(),
            &body,
            Some(&owner2),
            "r1",
        )
        .await
        .unwrap();
        assert_eq!(deny.status(), StatusCode::NOT_FOUND);

        // Owner 1 publishes and unauthenticated viewer gets <audio controls> + /raw WAV bytes.
        let ok = handle_api(
            &routes,
            &Method::POST,
            PUBLIC_PAGES_API_PATH,
            &HeaderMap::new(),
            &body,
            Some(&owner1),
            "r2",
        )
        .await
        .unwrap();
        assert_eq!(ok.status(), StatusCode::CREATED);
        let created: Value =
            serde_json::from_slice(&ok.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let token = created["data"]["share"]["token"].as_str().unwrap();

        let page = handle_public(&routes, &Method::GET, &format!("/public/pages/{token}"))
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(
            page.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            html.contains("<audio controls"),
            "expected audio player in {html}"
        );

        let raw = handle_public(&routes, &Method::GET, &format!("/public/pages/{token}/raw"))
            .await
            .unwrap();
        assert_eq!(raw.status(), StatusCode::OK);
        assert_eq!(
            raw.into_body().collect().await.unwrap().to_bytes().as_ref(),
            wav_bytes
        );
    }

    #[tokio::test]
    async fn media_asset_public_share_raw_streams_headers_head_and_rejects_symlink_and_fifo() {
        use crate::routes::{ApiStoragePort, RouteStorageError};
        use http::header::{ETAG, LAST_MODIFIED};
        use http_body_util::BodyExt;
        use std::collections::{BTreeSet, HashMap};
        use std::sync::{Arc, Mutex};
        use tofu_contracts::generated_media_generation::MediaModality;
        use tofu_media_studio::generation::state_machine::GenerationStore;

        struct MemStore(Mutex<HashMap<(String, String), Value>>);
        impl ApiStoragePort for MemStore {
            fn query(
                &self,
                op: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if op == "record.get" {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let key = payload
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    if let Some(val) = self.0.lock().unwrap().get(&(ns.clone(), key.clone())) {
                        return Ok(
                            json!({ "namespace": ns, "key": key, "value": val, "version": 1 }),
                        );
                    }
                    return Ok(Value::Null);
                }
                Ok(json!({}))
            }
            fn command(
                &self,
                op: &str,
                payload: &Map<String, Value>,
                _: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                if op == "record.put" {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let key = payload
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let val = payload.get("value").cloned().unwrap_or(Value::Null);
                    self.0.lock().unwrap().insert((ns, key), val);
                }
                Ok(json!({"ok": true}))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let gen_store = GenerationStore::open(tmp.path());
        let blob_bytes = b"RIFF\x24\x00\x00\x00WAVEfmt payload-bytes";
        let asset = gen_store
            .save_asset(
                1,
                "mgen_stream_1",
                MediaModality::Music,
                blob_bytes,
                Some("audio/wav"),
                Some(1.0),
                1_700_000_000_001,
            )
            .unwrap();
        let (_, blob_path) = gen_store.read_asset(1, &asset.asset_id).unwrap().unwrap();

        let store = Arc::new(MemStore(Mutex::new(HashMap::new())));
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(tmp.path());
        let owner1 = AuthContext {
            key_id: "s1".into(),
            name: "u1".into(),
            scopes: BTreeSet::from(["admin".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };

        // 1. Inline audio/wav media share: no Content-Disposition, strict headers, streamed validators, HEAD parity.
        let inline_body = serde_json::to_vec(&json!({
            "media_asset_id": asset.asset_id,
            "title": "Inline Track",
        }))
        .unwrap();
        let created_inline = handle_api(
            &routes,
            &Method::POST,
            PUBLIC_PAGES_API_PATH,
            &HeaderMap::new(),
            &inline_body,
            Some(&owner1),
            "r-inline",
        )
        .await
        .unwrap();
        assert_eq!(created_inline.status(), StatusCode::CREATED);
        let inline_val: Value = serde_json::from_slice(
            &created_inline
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        let inline_token = inline_val["data"]["share"]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let inline_raw_path = format!("/public/pages/{inline_token}/raw");

        let get_inline = handle_public(&routes, &Method::GET, &inline_raw_path)
            .await
            .unwrap();
        assert_eq!(get_inline.status(), StatusCode::OK);
        assert_eq!(
            get_inline.headers().get(CONTENT_TYPE).unwrap(),
            &HeaderValue::from_static("audio/wav")
        );
        assert_eq!(
            get_inline.headers().get(CACHE_CONTROL).unwrap(),
            &HeaderValue::from_static("private, no-store")
        );
        assert_eq!(
            get_inline.headers().get(CONTENT_SECURITY_POLICY).unwrap(),
            &HeaderValue::from_static("default-src 'none'; sandbox")
        );
        assert_eq!(
            get_inline.headers().get(X_CONTENT_TYPE_OPTIONS).unwrap(),
            &HeaderValue::from_static("nosniff")
        );
        assert_eq!(
            get_inline.headers().get("referrer-policy").unwrap(),
            &HeaderValue::from_static("no-referrer")
        );
        assert!(get_inline.headers().get(CONTENT_DISPOSITION).is_none());
        let expected_len = blob_bytes.len().to_string();
        assert_eq!(
            get_inline
                .headers()
                .get(CONTENT_LENGTH)
                .unwrap()
                .to_str()
                .unwrap(),
            expected_len
        );
        let etag = get_inline
            .headers()
            .get(ETAG)
            .cloned()
            .expect("streamed media blob must emit ETag");
        let last_modified = get_inline
            .headers()
            .get(LAST_MODIFIED)
            .cloned()
            .expect("streamed media blob must emit Last-Modified");
        assert_eq!(
            get_inline
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            blob_bytes
        );

        let head_inline = handle_public(&routes, &Method::HEAD, &inline_raw_path)
            .await
            .unwrap();
        assert_eq!(head_inline.status(), StatusCode::OK);
        assert_eq!(
            head_inline.headers().get(CONTENT_TYPE).unwrap(),
            &HeaderValue::from_static("audio/wav")
        );
        assert_eq!(
            head_inline.headers().get(CACHE_CONTROL).unwrap(),
            &HeaderValue::from_static("private, no-store")
        );
        assert_eq!(
            head_inline.headers().get(CONTENT_SECURITY_POLICY).unwrap(),
            &HeaderValue::from_static("default-src 'none'; sandbox")
        );
        assert_eq!(
            head_inline.headers().get(X_CONTENT_TYPE_OPTIONS).unwrap(),
            &HeaderValue::from_static("nosniff")
        );
        assert_eq!(
            head_inline.headers().get("referrer-policy").unwrap(),
            &HeaderValue::from_static("no-referrer")
        );
        assert!(head_inline.headers().get(CONTENT_DISPOSITION).is_none());
        assert_eq!(
            head_inline
                .headers()
                .get(CONTENT_LENGTH)
                .unwrap()
                .to_str()
                .unwrap(),
            expected_len
        );
        assert_eq!(head_inline.headers().get(ETAG).unwrap(), &etag);
        assert_eq!(
            head_inline.headers().get(LAST_MODIFIED).unwrap(),
            &last_modified
        );
        assert!(head_inline
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty());

        // 2. Non-inline MIME sets sanitized Content-Disposition: attachment on both GET and HEAD.
        let dl_body = serde_json::to_vec(&json!({
            "media_asset_id": asset.asset_id,
            "title": "Downloadable",
            "mime": "application/octet-stream",
            "filename": "clip \"1\"/ok.bin",
        }))
        .unwrap();
        let created_dl = handle_api(
            &routes,
            &Method::POST,
            PUBLIC_PAGES_API_PATH,
            &HeaderMap::new(),
            &dl_body,
            Some(&owner1),
            "r-dl",
        )
        .await
        .unwrap();
        assert_eq!(created_dl.status(), StatusCode::CREATED);
        let dl_val: Value =
            serde_json::from_slice(&created_dl.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        let dl_token = dl_val["data"]["share"]["token"].as_str().unwrap();
        let dl_raw_path = format!("/public/pages/{dl_token}/raw");
        for method in [Method::GET, Method::HEAD] {
            let resp = handle_public(&routes, &method, &dl_raw_path).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                resp.headers().get(CONTENT_DISPOSITION).unwrap(),
                &HeaderValue::from_static("attachment; filename=\"clip 1ok.bin\"")
            );
            assert_eq!(
                resp.headers().get(CONTENT_SECURITY_POLICY).unwrap(),
                &HeaderValue::from_static("default-src 'none'; sandbox")
            );
            assert_eq!(
                resp.headers().get(X_CONTENT_TYPE_OPTIONS).unwrap(),
                &HeaderValue::from_static("nosniff")
            );
            assert_eq!(
                resp.headers().get("referrer-policy").unwrap(),
                &HeaderValue::from_static("no-referrer")
            );
            assert_eq!(
                resp.headers().get(CACHE_CONTROL).unwrap(),
                &HeaderValue::from_static("private, no-store")
            );
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            if method == Method::HEAD {
                assert!(body.is_empty());
            } else {
                assert_eq!(body.as_ref(), blob_bytes);
            }
        }

        // 3. Forged record belonging to owner 2 pointing at owner 1's asset is isolated (404).
        let forged_hex = "fedcba9876543210fedcba9876543210";
        let forged_token = format!("2-{forged_hex}");
        store.0.lock().unwrap().insert(
            (PUBLIC_PAGES_NAMESPACE.to_owned(), format!("2:{forged_hex}")),
            serde_json::to_value(PublicPageRecord {
                token: forged_token.clone(),
                owner_id: 2,
                title: "Cross-owner".into(),
                kind: "audio".into(),
                format: "file".into(),
                artifact_id: None,
                media_asset_id: Some(asset.asset_id.clone()),
                content: Some("must not fall through".into()),
                filename: None,
                mime: Some("audio/wav".into()),
                summary: None,
                created_at_ms: 1,
            })
            .unwrap(),
        );
        let forged_resp = handle_public(
            &routes,
            &Method::GET,
            &format!("/public/pages/{forged_token}/raw"),
        )
        .await
        .unwrap();
        assert_eq!(forged_resp.status(), StatusCode::NOT_FOUND);

        // 4. Missing, directory, symlink, and FIFO blobs return 404 without blocking
        // (verified both end-to-end and directly at the blob-open boundary after read_asset).
        assert!(open_public_media_blob(&blob_path).is_some());
        std::fs::remove_file(&blob_path).unwrap();
        assert!(open_public_media_blob(&blob_path).is_none());
        let missing_resp = handle_public(&routes, &Method::GET, &inline_raw_path)
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
        assert!(open_public_media_blob(tmp.path()).is_none());

        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside-secret.bin");
            std::fs::write(&outside, b"top-secret").unwrap();
            std::os::unix::fs::symlink(&outside, &blob_path).unwrap();
            assert!(open_public_media_blob(&blob_path).is_none());
            let sym_resp = handle_public(&routes, &Method::GET, &inline_raw_path)
                .await
                .unwrap();
            assert_eq!(sym_resp.status(), StatusCode::NOT_FOUND);
            std::fs::remove_file(&blob_path).unwrap();

            crate::test_fs_helpers::make_fifo(&blob_path);
            let fifo_direct = blob_path.clone();
            assert!(crate::test_fs_helpers::run_sync_no_fifo_block(
                &blob_path,
                false,
                "open_public_media_blob FIFO",
                move || open_public_media_blob(&fifo_direct).is_none(),
            ));
            let fifo_resp = crate::test_fs_helpers::run_async_no_fifo_block(
                &blob_path,
                false,
                "public_pages handle_public FIFO",
                handle_public(&routes, &Method::GET, &inline_raw_path),
            )
            .await
            .unwrap();
            assert_eq!(fifo_resp.status(), StatusCode::NOT_FOUND);
        }
    }
}
