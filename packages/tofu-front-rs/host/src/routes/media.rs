//! Native Rust handlers for unified chat-attachment and video-status routes
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-front-rs/host/src/routes` +
//! `packages/tofu-core-rs/src/engine/serve/attachment_input.rs` + `packages/tofu-core-utils/src`):
//! - `GET` / `HEAD` `/api/v4/media/attachments/{attachment_id}`
//! - `GET` / `HEAD` `/api/v4/media/attachments/{attachment_id}/source` (raw Range/conditional)
//! - `DELETE` `/api/v4/media/attachments/{attachment_id}`
//! - `POST` `/api/v4/media/attachments/archive` (verbatim archive workspace drop)
//! - `GET` / `HEAD` `/api/v4/videos/{video_id}` (falls through when a live
//!   `processing` record requires OS PID liveness or `mark_failed` reconciliation)

use crate::auth::AuthContext;
use crate::routes::knowledge_source::open_document_source;
use crate::routes::multipart::parse_multipart;
use crate::routes::{
    attachment_content_disposition, guess_mime_type, http_idempotency_command_id,
    percent_decode_segment, percent_encode_component, query_param, random_hex, require_owner_id,
    v4_bad_request, v4_conditional_read_response, v4_conflict, v4_internal_error, v4_json_response,
    v4_not_found, v4_problem_with_code, v4_service_unavailable, v4_storage_problem,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::header::{HeaderName, HeaderValue, CONTENT_DISPOSITION};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;

const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");

const ARCHIVE_SUFFIXES: [&str; 11] = [
    ".tar.gz", ".tar.bz2", ".tar.xz", ".tgz", ".tbz2", ".txz", ".tar", ".zip", ".gz", ".bz2", ".xz",
];
const MAX_ARCHIVE_NAME_CHARS: usize = 160;
const MAX_DIRECTORY_STEM_CHARS: usize = 80;
const MAX_DIRECTORY_SUFFIX_ATTEMPTS: usize = 1000;

enum MediaRoute {
    AttachmentArchivePost,
    AttachmentGet(String),
    AttachmentSource(String),
    AttachmentDelete(String),
    VideoStatus(String),
}

fn match_route(method: &Method, path: &str) -> Option<MediaRoute> {
    if path == "/api/v4/media/attachments/archive" && *method == Method::POST {
        return Some(MediaRoute::AttachmentArchivePost);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/media/attachments/") {
        if rest == "archive" || rest.is_empty() {
            return None;
        }
        if let Some(raw_id) = rest.strip_suffix("/source") {
            if matches!(method, &Method::GET | &Method::HEAD)
                && !raw_id.is_empty()
                && !raw_id.contains('/')
            {
                let id = percent_decode_segment(raw_id)?;
                return Some(MediaRoute::AttachmentSource(id));
            }
            return None;
        }
        if !rest.contains('/') {
            let id = percent_decode_segment(rest)?;
            if matches!(method, &Method::GET | &Method::HEAD) {
                return Some(MediaRoute::AttachmentGet(id));
            }
            if *method == Method::DELETE {
                return Some(MediaRoute::AttachmentDelete(id));
            }
        }
        return None;
    }
    if matches!(method, &Method::GET | &Method::HEAD) {
        if let Some(raw_id) = path.strip_prefix("/api/v4/videos/") {
            if !raw_id.is_empty() && raw_id != "upload" && !raw_id.contains('/') {
                let id = percent_decode_segment(raw_id)?;
                return Some(MediaRoute::VideoStatus(id));
            }
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(
        match_route(method, path),
        Some(MediaRoute::AttachmentDelete(_) | MediaRoute::AttachmentArchivePost)
    )
}

fn archive_name_and_stem(filename: &str) -> Result<(String, String), (&'static str, &'static str)> {
    let normalized = filename.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|&c| !c.is_control())
        .collect::<String>();
    let name = cleaned.trim_matches(|c| c == ' ' || c == '.');
    let lowered = name.to_ascii_lowercase();
    let suffix = ARCHIVE_SUFFIXES
        .iter()
        .copied()
        .find(|s| lowered.ends_with(s))
        .unwrap_or("");
    let stem = if !suffix.is_empty() && name.len() >= suffix.len() {
        name[..name.len() - suffix.len()].trim_matches(|c| c == ' ' || c == '.')
    } else {
        ""
    };
    if stem.is_empty() {
        return Err((
            "archive-invalid",
            "Only .zip, .tar, .tar.gz, .tgz, .tar.bz2 and .tar.xz archives are accepted",
        ));
    }
    let max_stem = MAX_ARCHIVE_NAME_CHARS.saturating_sub(suffix.len());
    let truncated_stem: String = stem.chars().take(max_stem).collect();
    let orig_suffix = &name[name.len() - suffix.len()..];
    let final_name = format!("{truncated_stem}{orig_suffix}");
    let raw_dir_stem: String = truncated_stem
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | ' ') {
                c
            } else {
                '-'
            }
        })
        .take(MAX_DIRECTORY_STEM_CHARS)
        .collect();
    let trimmed_dir = raw_dir_stem.trim_matches(|c| c == '.' || c == ' ');
    let directory_stem = if trimmed_dir.is_empty() {
        "archive".to_owned()
    } else {
        trimmed_dir.to_owned()
    };
    Ok((final_name, directory_stem))
}

#[cfg(unix)]
fn create_dir_0700(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(path)
}

#[cfg(not(unix))]
fn create_dir_0700(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir(path)
}

fn fresh_workspace_dir(root: &Path, stem: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(root)?;
    for attempt in 0..MAX_DIRECTORY_SUFFIX_ATTEMPTS {
        let candidate = if attempt == 0 {
            root.join(stem)
        } else {
            root.join(format!("{stem} ({attempt})"))
        };
        match create_dir_0700(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("No free workspace directory name for '{stem}'"),
    ))
}

fn store_archive_blocking(
    uploads_dir: &Path,
    filename: &str,
    data: &[u8],
) -> Result<(PathBuf, PathBuf, usize), (&'static str, String)> {
    let (name, directory_stem) =
        archive_name_and_stem(filename).map_err(|(k, m)| (k, m.to_owned()))?;
    let root = uploads_dir.join("workspaces");
    let directory = fresh_workspace_dir(&root, &directory_stem)
        .map_err(|e| ("io", format!("Cannot store the archive: {e}")))?;
    let result = (|| -> Result<(PathBuf, usize), (&'static str, String)> {
        if data.is_empty() {
            return Err(("archive-empty", "The uploaded archive is empty".to_owned()));
        }
        let rand_id = random_hex(16).unwrap_or_else(|_| "0".to_owned());
        let partial = directory.join(format!(".{rand_id}.part"));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)
            .map_err(|e| ("io", e.to_string()))?;
        file.write_all(data).map_err(|e| ("io", e.to_string()))?;
        file.flush().map_err(|e| ("io", e.to_string()))?;
        file.sync_all().map_err(|e| ("io", e.to_string()))?;
        drop(file);
        let archive = directory.join(&name);
        std::fs::rename(&partial, &archive).map_err(|e| ("io", e.to_string()))?;
        Ok((archive, data.len()))
    })();
    match result {
        Ok((archive, written)) => Ok((directory, archive, written)),
        Err(err) => {
            let _ = std::fs::remove_dir_all(&directory);
            Err(err)
        }
    }
}

pub(super) fn is_safe_basename(name: &str) -> bool {
    !name.is_empty()
        && Path::new(name)
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|base| base == name)
        && !name.contains('/')
        && !name.contains('\\')
        && name != "."
        && name != ".."
}

fn parse_media_metadata(doc: &Map<String, Value>) -> Map<String, Value> {
    if let Some(Value::Object(map)) = doc.get("media_metadata") {
        return map.clone();
    }
    if let Some(Value::String(raw)) = doc.get("media_metadata_json") {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) {
            return map;
        }
    }
    Map::new()
}

fn val_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn val_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

use tofu_bytes_util::truncate_chars;

/// Mirror `packages/tofu-core-rs/src/engine/serve/attachment_input.rs`.
pub(crate) fn attachment_ref(doc: &Map<String, Value>) -> Map<String, Value> {
    let metadata = parse_media_metadata(doc);
    let attachment_id = doc
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let media_kind = match metadata.get("media_kind").and_then(Value::as_str) {
        Some("video") => "video",
        Some("image") => "image",
        _ => "document",
    };
    let status = match metadata.get("status").and_then(Value::as_str) {
        Some("processing") => "processing",
        Some("ready") | None => "ready",
        Some("failed") => "failed",
        Some("unavailable") => "unavailable",
        _ => "unavailable",
    };
    let raw_name = doc
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("attachment");
    let mut mime_type = metadata
        .get("mime_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if mime_type.is_empty() {
        let guessed = guess_mime_type(raw_name);
        if guessed != "application/octet-stream" {
            mime_type = guessed.to_owned();
        }
    }
    let source_url = format!(
        "/api/v4/media/attachments/{}/source",
        percent_encode_component(&attachment_id)
    );

    let mut result = Map::new();
    result.insert("attachmentId".to_owned(), Value::String(attachment_id));
    result.insert("kind".to_owned(), Value::String(media_kind.to_owned()));
    result.insert(
        "name".to_owned(),
        Value::String(truncate_chars(raw_name, 240)),
    );
    result.insert("status".to_owned(), Value::String(status.to_owned()));
    result.insert(
        "mimeType".to_owned(),
        Value::String(truncate_chars(&mime_type, 255)),
    );
    result.insert(
        "sizeBytes".to_owned(),
        Value::from(val_i64(doc.get("size_bytes"))),
    );
    if media_kind == "image" {
        result.insert("previewUrl".to_owned(), Value::String(source_url.clone()));
    }
    result.insert("sourceUrl".to_owned(), Value::String(source_url));

    if media_kind == "document" {
        result.insert("pages".to_owned(), Value::from(val_i64(doc.get("pages"))));
        result.insert(
            "textChars".to_owned(),
            Value::from(val_i64(doc.get("text_chars"))),
        );
        let method_str = doc.get("method").and_then(Value::as_str).unwrap_or("");
        result.insert(
            "method".to_owned(),
            Value::String(truncate_chars(method_str, 255)),
        );
    } else if media_kind == "video" {
        result.insert(
            "durationSeconds".to_owned(),
            Value::from(val_f64(metadata.get("duration_s"))),
        );
        result.insert(
            "width".to_owned(),
            Value::from(val_i64(metadata.get("width"))),
        );
        result.insert(
            "height".to_owned(),
            Value::from(val_i64(metadata.get("height"))),
        );
        result.insert(
            "frameCount".to_owned(),
            Value::from(val_i64(metadata.get("frame_count"))),
        );
        result.insert(
            "avgFrameBytes".to_owned(),
            Value::from(val_i64(metadata.get("avg_frame_bytes"))),
        );
        let transcript_status = metadata
            .get("transcript_status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("none");
        result.insert(
            "transcriptStatus".to_owned(),
            Value::String(truncate_chars(transcript_status, 32)),
        );
        if let Some(poster) = metadata
            .get("poster_asset_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            result.insert(
                "previewUrl".to_owned(),
                Value::String(format!("/api/v4/knowledge/assets/{poster}?thumbnail=1")),
            );
        }
    }

    if let Some(err) = metadata
        .get("error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        result.insert("error".to_owned(), Value::String(truncate_chars(err, 2000)));
    }
    result
}

pub(super) async fn fetch_doc_metadata(
    routes: &NativeRoutes,
    owner_id: i64,
    doc_id: &str,
) -> Result<Option<Map<String, Value>>, crate::routes::RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("document_id".to_owned(), Value::String(doc_id.to_owned()));
    let raw = routes.query("knowledge.document.metadata", payload).await?;
    Ok(raw.as_object().cloned())
}

pub(crate) async fn delete_knowledge_document_and_files(
    routes: &NativeRoutes,
    owner_id: i64,
    doc_id: &str,
    expected_scope: Option<&str>,
    headers: &HeaderMap,
    request_id: &str,
) -> Result<bool, crate::routes::RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("document_id".to_owned(), Value::String(doc_id.to_owned()));
    if let Some(scope) = expected_scope {
        payload.insert("expected_scope".into(), Value::String(scope.to_owned()));
    }
    let cmd_id = http_idempotency_command_id(
        "knowledge.document.delete",
        owner_id,
        doc_id,
        headers,
        request_id,
    );
    let result = routes
        .command("knowledge.document.delete", payload, Some(cmd_id))
        .await?;
    if result["scope_mismatch"] == true {
        return Err(crate::routes::RouteStorageError::new(
            "database_conflict",
            "Knowledge document scope changed before deletion",
            false,
            None,
            None,
        ));
    }
    if expected_scope == Some("library") && result["library_membership_removed"] == true {
        return Ok(true);
    }
    let Some(deleted) = result.get("document").and_then(Value::as_object) else {
        return Ok(false);
    };
    let stored_name = deleted
        .get("source")
        .or_else(|| deleted.get("stored_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut asset_names: Vec<String> = Vec::new();
    if let Some(assets) = deleted.get("assets").and_then(Value::as_array) {
        for item in assets {
            let name = item
                .as_object()
                .and_then(|o| o.get("stored_name"))
                .and_then(Value::as_str)
                .or_else(|| item.as_str())
                .unwrap_or("");
            if is_safe_basename(name) {
                asset_names.push(name.to_owned());
            }
        }
    }
    let data_dir = routes.data_dir().to_path_buf();
    let _ = crate::spawn_blocking(move || {
        if is_safe_basename(&stored_name) {
            let _ = super::knowledge_source::unlink_original(&data_dir, owner_id, &stored_name);
        }
        for name in asset_names {
            let _ = super::knowledge_source::unlink_asset(&data_dir, owner_id, &name);
        }
    })
    .await;
    Ok(true)
}

pub(crate) fn video_analysis_enabled() -> bool {
    let raw = std::env::var("TOFU_VIDEO_ANALYSIS").unwrap_or_else(|_| "1".to_owned());
    !matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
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
    let route = match_route(method, path)?;
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    match route {
        MediaRoute::AttachmentArchivePost => {
            let parts = match parse_multipart(headers, body) {
                Ok(p) => p,
                Err(_) => {
                    return Some(v4_bad_request(method, "No file provided", path, request_id));
                }
            };
            let Some(file_part) = parts.into_iter().find(|p| p.name == "file") else {
                return Some(v4_bad_request(method, "No file provided", path, request_id));
            };
            let filename = file_part.filename.unwrap_or_default();
            if filename.is_empty() {
                return Some(v4_bad_request(method, "No file provided", path, request_id));
            }
            let uploads_dir = routes.uploads_dir();
            let data = file_part.data;
            let stored = crate::spawn_blocking(move || {
                store_archive_blocking(&uploads_dir, &filename, &data)
            })
            .await;
            match stored {
                Ok(Ok((directory, archive, bytes_written))) => {
                    let dir_name = directory
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_owned();
                    let archive_name = archive
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_owned();
                    Some(v4_json_response(
                        method,
                        StatusCode::OK,
                        &json!({
                            "ok": true,
                            "action": "store_archive",
                            "directory": dir_name,
                            "path": directory.to_string_lossy(),
                            "archiveName": archive_name,
                            "archivePath": archive.to_string_lossy(),
                            "bytes": bytes_written,
                        }),
                        request_id,
                    ))
                }
                Ok(Err(("io", _))) | Err(_) => Some(v4_internal_error(
                    method,
                    "Cannot store the archive",
                    path,
                    request_id,
                )),
                Ok(Err((kind, msg))) => Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    kind,
                    &msg,
                    path,
                    request_id,
                )),
            }
        }
        MediaRoute::AttachmentGet(attachment_id) => {
            let doc = match fetch_doc_metadata(routes, owner_id, &attachment_id).await {
                Ok(Some(d)) => d,
                Ok(None) => {
                    return Some(v4_not_found(
                        method,
                        "Attachment not found",
                        path,
                        request_id,
                    ));
                }
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            let att = Value::Object(attachment_ref(&doc));
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"attachment": att}),
                request_id,
            ))
        }
        MediaRoute::AttachmentSource(attachment_id) => {
            let doc = match fetch_doc_metadata(routes, owner_id, &attachment_id).await {
                Ok(Some(d)) => d,
                Ok(None) => {
                    return Some(v4_not_found(
                        method,
                        "Attachment source not found",
                        path,
                        request_id,
                    ));
                }
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            let stored_name = doc.get("stored_name").and_then(Value::as_str).unwrap_or("");
            let data_dir = routes.data_dir().to_path_buf();
            let stored_name = stored_name.to_owned();
            let file = match crate::spawn_blocking(move || {
                open_document_source(&data_dir, owner_id, &stored_name)
            })
            .await
            {
                Ok(Ok(file)) => tokio::fs::File::from_std(file),
                _ => {
                    return Some(v4_not_found(
                        method,
                        "Attachment source not found",
                        path,
                        request_id,
                    ))
                }
            };
            let meta = parse_media_metadata(&doc);
            let name = doc
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("attachment");
            let mime = meta
                .get("mime_type")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| guess_mime_type(name));

            let download = query_param(query, "download")
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false);
            let mut extra = vec![(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))];
            if download {
                extra.push((CONTENT_DISPOSITION, attachment_content_disposition(name)));
            }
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
            Some(
                match crate::static_http::serve_open_file_result(method, headers, file, options)
                    .await
                {
                    Ok(mut response) => {
                        response.headers_mut().extend(extra);
                        response
                    }
                    Err(StatusCode::NOT_FOUND) => {
                        v4_not_found(method, "Attachment source not found", path, request_id)
                    }
                    Err(_) => v4_internal_error(method, "Internal server error", path, request_id),
                },
            )
        }
        MediaRoute::AttachmentDelete(attachment_id) => {
            let draft_only = query_param(query, "draft")
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false);
            let doc = match fetch_doc_metadata(routes, owner_id, &attachment_id).await {
                Ok(d) => d,
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            let Some(doc) = doc else {
                return Some(v4_not_found(
                    method,
                    "Attachment not found",
                    path,
                    request_id,
                ));
            };
            let scope = doc
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("library");
            if draft_only && scope != "draft" {
                return Some(v4_conflict(
                    method,
                    "Attachment is already retained",
                    path,
                    request_id,
                ));
            }
            if !matches!(scope, "draft" | "attachment" | "shared") {
                return Some(v4_not_found(
                    method,
                    "Attachment not found",
                    path,
                    request_id,
                ));
            }

            let removed = if scope == "shared" {
                let Some(digest) = doc.get("sha256").and_then(Value::as_str) else {
                    return Some(v4_internal_error(
                        method,
                        "Attachment has no source digest",
                        path,
                        request_id,
                    ));
                };
                let payload = Map::from_iter([
                    ("user_id".into(), json!(owner_id)),
                    ("document_id".into(), json!(attachment_id)),
                    ("expected_scope".into(), json!("shared")),
                    ("expected_sha256".into(), json!(digest)),
                    ("updates".into(), json!({"scope":"library"})),
                ]);
                let cmd_id = http_idempotency_command_id(
                    "knowledge.document.scope.patch",
                    owner_id,
                    &attachment_id,
                    headers,
                    request_id,
                );
                routes
                    .command("knowledge.document.patch", payload, Some(cmd_id))
                    .await
                    .map(|updated| updated["scope"] == "library")
            } else {
                delete_knowledge_document_and_files(
                    routes,
                    owner_id,
                    &attachment_id,
                    Some(scope),
                    headers,
                    request_id,
                )
                .await
            };
            match removed {
                Ok(true) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"deleted": true, "attachmentId": attachment_id}),
                    request_id,
                )),
                Ok(false) => Some(v4_not_found(
                    method,
                    "Attachment not found",
                    path,
                    request_id,
                )),
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        MediaRoute::VideoStatus(video_id) => {
            if !video_analysis_enabled() {
                return Some(v4_service_unavailable(
                    method,
                    "Video analysis is disabled on this server",
                    path,
                    request_id,
                ));
            }
            let reg_path = routes.data_dir().join("video_analysis.json");
            let vid_clone = video_id.clone();
            let rec: Option<Map<String, Value>> = crate::spawn_blocking(move || {
                let text = read_regular_nofollow_to_string_bounded(&reg_path, MAX_FRAME_BODY_BYTES)
                    .ok()?;
                let Value::Object(reg) = serde_json::from_str::<Value>(&text).ok()? else {
                    return None;
                };
                let entry = reg.get(&vid_clone)?.as_object()?;
                if val_i64(entry.get("user_id")) != owner_id {
                    return None;
                }
                Some(entry.clone())
            })
            .await
            .ok()
            .flatten();

            let doc = match fetch_doc_metadata(routes, owner_id, &video_id).await {
                Ok(d) => d,
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            let attachment = doc.as_ref().map(attachment_ref);

            if rec.is_none() && attachment.is_none() {
                return Some(v4_not_found(method, "video_not_found", path, request_id));
            }
            if rec.is_none() {
                let att = attachment.expect("checked above");
                let mut out = att.clone();
                out.insert("video_id".to_owned(), Value::String(video_id));
                out.insert(
                    "status".to_owned(),
                    att.get("status").cloned().unwrap_or(Value::Null),
                );
                out.insert("attachment".to_owned(), Value::Object(att));
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &Value::Object(out),
                    request_id,
                ));
            }

            let mut rec_map = rec.expect("checked above");
            if let Some(att) = attachment {
                let rec_status = rec_map.get("status").and_then(Value::as_str);
                let att_status = att.get("status").and_then(Value::as_str);
                if rec_status == Some("failed") && att_status == Some("processing") {
                    // Reconcile stale processing attachment with failed local status.
                    let mut att_fixed = att.clone();
                    att_fixed.insert("status".to_owned(), Value::String("failed".to_owned()));
                    rec_map.insert("attachment".to_owned(), Value::Object(att_fixed));
                } else {
                    rec_map.insert("attachment".to_owned(), Value::Object(att.clone()));
                    if matches!(att_status, Some("ready" | "failed")) {
                        if let Some(s) = att.get("status") {
                            rec_map.insert("status".to_owned(), s.clone());
                        }
                        for (k, v) in att {
                            rec_map.insert(k, v);
                        }
                    }
                }
            }
            rec_map.remove("process_owner");
            Some(v4_conditional_read_response(
                method,
                headers,
                &Value::Object(rec_map),
                request_id,
            ))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::sync::Arc;

    struct NullStore;

    impl ApiStoragePort for NullStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    #[tokio::test]
    async fn video_status_rejects_symlink_fifo_and_oversized_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let routes = NativeRoutes::with_store(Arc::new(NullStore)).with_data_dir(data.clone());
        let principal = crate::auth::local_admin_context();
        let headers = HeaderMap::new();
        let path = "/api/v4/videos/vid1";
        let reg_path = data.join("video_analysis.json");
        let valid = r#"{"vid1":{"user_id":1,"status":"ready"}}"#;

        let target = tmp.path().join("real-registry.json");
        std::fs::write(&target, valid).unwrap();
        std::os::unix::fs::symlink(&target, &reg_path).unwrap();
        let resp = handle(
            &routes,
            &Method::GET,
            path,
            None,
            &headers,
            b"",
            Some(&principal),
            "registry-symlink",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        std::fs::remove_file(&reg_path).unwrap();

        std::fs::write(&reg_path, valid).unwrap();
        let resp = handle(
            &routes,
            &Method::GET,
            path,
            None,
            &headers,
            b"",
            Some(&principal),
            "registry-valid",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        std::fs::remove_file(&reg_path).unwrap();

        crate::test_fs_helpers::make_fifo(&reg_path);
        let resp = crate::test_fs_helpers::run_async_no_fifo_block(
            &reg_path,
            false,
            "media video status FIFO",
            handle(
                &routes,
                &Method::GET,
                path,
                None,
                &headers,
                b"",
                Some(&principal),
                "registry-fifo",
            ),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        std::fs::remove_file(&reg_path).unwrap();

        let mut payload =
            serde_json::to_string(&json!({"vid1":{"user_id":1,"status":"ready"}})).unwrap();
        payload.push_str(&" ".repeat(
            tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1 - payload.len(),
        ));
        std::fs::write(&reg_path, payload).unwrap();
        let resp = handle(
            &routes,
            &Method::GET,
            path,
            None,
            &headers,
            b"",
            Some(&principal),
            "registry-oversize",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}
