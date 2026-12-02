//! Native Rust handlers for unified chat-attachment and video-status routes
//! (mirrors `routes/api_v1/media.py` + `routes/api_v1/videos.py` +
//! `lib/media_attachments.py`):
//! - `GET` / `HEAD` `/api/v4/media/attachments/{attachment_id}`
//! - `GET` / `HEAD` `/api/v4/media/attachments/{attachment_id}/source` (raw Range/conditional)
//! - `DELETE` `/api/v4/media/attachments/{attachment_id}`
//! - `GET` / `HEAD` `/api/v4/videos/{video_id}` (falls through when a live
//!   `processing` record requires OS PID liveness or `mark_failed` reconciliation)
//!
//! Intentionally kept proxied to Python:
//! - `POST /api/v4/media/attachments`, `POST /api/v4/media/attachments/archive`,
//!   `POST /api/v4/videos/upload` (streaming multipart uploads, parsers, ffmpeg).

use crate::auth::AuthContext;
use crate::routes::{
    attachment_content_disposition, guess_mime_type, http_idempotency_command_id,
    percent_decode_segment, percent_encode_component, query_param, require_owner_id,
    serve_conditional_file, v4_conditional_read_response, v4_conflict, v4_json_response,
    v4_not_found, v4_service_unavailable, v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::header::{HeaderName, HeaderValue, CONTENT_DISPOSITION};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");

enum MediaRoute {
    AttachmentGet(String),
    AttachmentSource(String),
    AttachmentDelete(String),
    VideoStatus(String),
}

fn match_route(method: &Method, path: &str) -> Option<MediaRoute> {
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
        Some(MediaRoute::AttachmentDelete(_))
    )
}

fn knowledge_source_root(routes: &NativeRoutes, owner_id: i64) -> PathBuf {
    routes
        .data_dir()
        .join("knowledge-files")
        .join(owner_id.to_string())
        .join("sources")
}

fn knowledge_asset_root(routes: &NativeRoutes, owner_id: i64) -> PathBuf {
    routes
        .data_dir()
        .join("knowledge-files")
        .join(owner_id.to_string())
        .join("assets")
}

fn is_safe_basename(name: &str) -> bool {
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

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Mirror `lib/media_attachments.py:attachment_ref`.
pub(crate) fn attachment_ref(doc: &Map<String, Value>) -> Map<String, Value> {
    let metadata = parse_media_metadata(doc);
    let attachment_id = doc
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let media_kind = match metadata.get("media_kind").and_then(Value::as_str) {
        Some("video") => "video",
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
    } else {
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

async fn fetch_doc_metadata(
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
    headers: &HeaderMap,
    request_id: &str,
) -> Result<bool, crate::routes::RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("document_id".to_owned(), Value::String(doc_id.to_owned()));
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
    let src_root = knowledge_source_root(routes, owner_id);
    let asset_root = knowledge_asset_root(routes, owner_id);
    let _ = tokio::task::spawn_blocking(move || {
        if is_safe_basename(&stored_name) {
            let _ = std::fs::remove_file(src_root.join(&stored_name));
        }
        for name in asset_names {
            let _ = std::fs::remove_file(asset_root.join(&name));
        }
    })
    .await;
    Ok(true)
}

fn video_analysis_enabled() -> bool {
    let raw = std::env::var("TOFU_VIDEO_ANALYSIS").unwrap_or_else(|_| "1".to_owned());
    !matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    match route {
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
            if !is_safe_basename(stored_name) {
                return Some(v4_not_found(
                    method,
                    "Attachment source not found",
                    path,
                    request_id,
                ));
            }
            let file_path = knowledge_source_root(routes, owner_id).join(stored_name);
            if !file_path.is_file() {
                return Some(v4_not_found(
                    method,
                    "Attachment source not found",
                    path,
                    request_id,
                ));
            }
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
            Some(
                serve_conditional_file(
                    method,
                    headers,
                    &file_path,
                    mime,
                    "private, no-store",
                    &extra,
                    "Attachment source not found",
                    path,
                    request_id,
                )
                .await,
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
            if draft_only {
                if scope != "draft" {
                    return Some(v4_conflict(
                        method,
                        "Attachment is already retained",
                        path,
                        request_id,
                    ));
                }
                match delete_knowledge_document_and_files(
                    routes,
                    owner_id,
                    &attachment_id,
                    headers,
                    request_id,
                )
                .await
                {
                    Ok(true) => {
                        return Some(v4_json_response(
                            method,
                            StatusCode::OK,
                            &json!({"deleted": true, "attachmentId": attachment_id}),
                            request_id,
                        ));
                    }
                    Ok(false) => {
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
                }
            }

            if scope == "library" {
                return Some(v4_not_found(
                    method,
                    "Attachment not found",
                    path,
                    request_id,
                ));
            }
            if scope == "shared" {
                let mut payload = Map::new();
                payload.insert("user_id".to_owned(), Value::from(owner_id));
                payload.insert(
                    "document_id".to_owned(),
                    Value::String(attachment_id.clone()),
                );
                payload.insert("updates".to_owned(), json!({"scope": "library"}));
                let cmd_id = http_idempotency_command_id(
                    "knowledge.document.scope.patch",
                    owner_id,
                    &attachment_id,
                    headers,
                    request_id,
                );
                match routes
                    .command("knowledge.document.patch", payload, Some(cmd_id))
                    .await
                {
                    Ok(val) if val.is_object() => {
                        return Some(v4_json_response(
                            method,
                            StatusCode::OK,
                            &json!({"deleted": true, "attachmentId": attachment_id}),
                            request_id,
                        ));
                    }
                    Ok(_) => {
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
                }
            }
            match delete_knowledge_document_and_files(
                routes,
                owner_id,
                &attachment_id,
                headers,
                request_id,
            )
            .await
            {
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
            let rec: Option<Map<String, Value>> = tokio::task::spawn_blocking(move || {
                let text = std::fs::read_to_string(&reg_path).ok()?;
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

            // Live `processing` rows require OS PID owner_state reconciliation in Python.
            if rec
                .as_ref()
                .and_then(|r| r.get("status"))
                .and_then(Value::as_str)
                == Some("processing")
            {
                return None;
            }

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
                    // Needs `mark_failed` write reconciliation in Python.
                    return None;
                }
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
