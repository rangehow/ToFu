//! True streaming bounded-memory multipart upload handler for
//! `POST /api/v4/videos/upload` (mirrors `packages/tofu-front-rs/host/src/routes`).
//!
//! Invariant:
//! - Incoming HTTP body chunks from `hyper::body::Incoming` are parsed through
//!   a bounded sliding-window RFC 7578 multipart state machine and streamed
//!   directly into `<data_dir>/video_scratch/job_<rand>/upload.<ext>` via
//!   `tokio::fs::File`, computing SHA-256 and sniffing the 32-byte header on
//!   the fly.
//! - Peak in-memory buffer stays strictly bounded (< 256 KiB) regardless of
//!   video file size; multi-hundred-MB videos are NEVER buffered into a `Vec<u8>`.
//! - Every error path cleans up its scratch directory immediately.

use crate::auth::AuthContext;
use crate::routes::media::{attachment_ref, video_analysis_enabled};
use crate::routes::multipart::multipart_boundary;
use crate::routes::{
    guess_mime_type, http_idempotency_command_id, now_seconds, random_hex, require_owner_id,
    update_json_file_atomic, v4_bad_request, v4_internal_error, v4_json_response,
    v4_service_unavailable, v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

const MAX_PART_HEADER_BYTES: usize = 16 * 1024;
const MAX_FIELD_VALUE_BYTES: usize = 64 * 1024;
const MIN_VIDEO_BYTES: u64 = 1024;

const ALLOWED_VIDEO_EXTS: &[(&str, &str)] = &[
    (".mp4", "mp4"),
    (".m4v", "mp4"),
    (".mov", "mp4"),
    (".webm", "webm"),
    (".mkv", "webm"),
    (".avi", "avi"),
];

pub(crate) fn is_video_upload_path(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == "/api/v4/videos/upload"
}

fn container_for_ext(ext: &str) -> Option<&'static str> {
    ALLOWED_VIDEO_EXTS
        .iter()
        .find(|(e, _)| *e == ext)
        .map(|(_, c)| *c)
}

pub(crate) use tofu_contracts::video_attachments::sniff_video_container;

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_disposition_attr(header_val: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    for seg in header_val.split(';') {
        let trimmed = seg.trim();
        if trimmed
            .as_bytes()
            .get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix.as_bytes()))
        {
            let raw = trimmed[prefix.len()..].trim();
            let unquoted = raw
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(raw);
            return Some(unquoted.replace("\\\"", "\""));
        }
    }
    None
}

struct ParsedPartMeta {
    name: String,
    filename: Option<String>,
}

fn parse_part_headers_bytes(raw: &[u8]) -> ParsedPartMeta {
    let text = String::from_utf8_lossy(raw);
    let mut name = String::new();
    let mut filename = None;
    for line in text.split("\r\n") {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-disposition") {
                if let Some(n) = parse_disposition_attr(v, "name") {
                    name = n;
                }
                if let Some(f) = parse_disposition_attr(v, "filename") {
                    filename = Some(f);
                }
            }
        }
    }
    ParsedPartMeta { name, filename }
}

fn sanitize_video_filename(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("").trim();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\')
        .take(200)
        .collect();
    if cleaned.is_empty() {
        "video.mp4".to_owned()
    } else {
        cleaned
    }
}

fn extract_ext(filename: &str) -> String {
    Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default()
}

struct StreamedVideoFile {
    scratch_dir: PathBuf,
    tmp_path: PathBuf,
    filename: String,
    ext: String,
    total_bytes: u64,
    sha256_hex: String,
    head: Vec<u8>,
}

#[allow(clippy::large_enum_variant)] // one live parse buffer; variants are phases
enum MultipartState {
    SeekInitialBoundary,
    ReadHeaders,
    StreamFile {
        file: tokio::fs::File,
        hasher: Sha256,
        head: Vec<u8>,
        total_bytes: u64,
        filename: String,
        ext: String,
        tmp_path: PathBuf,
    },
    SkipOrField {
        discarded: usize,
    },
    Done,
}

/// Streaming RFC 7578 multipart receiver writing the `file` part directly to
/// `scratch_dir/upload<ext>` with strictly bounded memory.
struct StreamingMultipartSink {
    scratch_dir: PathBuf,
    boundary_dash: Vec<u8>, // b"--<boundary>"
    part_delim: Vec<u8>,    // b"\r\n--<boundary>"
    buf: Vec<u8>,
    state: MultipartState,
    captured: Option<StreamedVideoFile>,
    saw_file_field: bool,
    missing_filename: bool,
    bad_ext: Option<String>,
}

impl StreamingMultipartSink {
    fn new(scratch_dir: PathBuf, boundary: &str) -> Self {
        Self {
            scratch_dir,
            boundary_dash: format!("--{boundary}").into_bytes(),
            part_delim: format!("\r\n--{boundary}").into_bytes(),
            buf: Vec::with_capacity(64 * 1024),
            state: MultipartState::SeekInitialBoundary,
            captured: None,
            saw_file_field: false,
            missing_filename: false,
            bad_ext: None,
        }
    }

    async fn push_chunk(&mut self, chunk: &[u8]) -> Result<(), String> {
        if matches!(self.state, MultipartState::Done) {
            return Ok(());
        }
        self.buf.extend_from_slice(chunk);
        self.advance().await
    }

    async fn advance(&mut self) -> Result<(), String> {
        loop {
            match &mut self.state {
                MultipartState::Done => return Ok(()),
                MultipartState::SeekInitialBoundary => {
                    let Some(pos) = find_subslice(&self.buf, &self.boundary_dash) else {
                        let keep = self.boundary_dash.len();
                        if self.buf.len() > keep {
                            let drop_n = self.buf.len() - keep;
                            self.buf.drain(..drop_n);
                        }
                        return Ok(());
                    };
                    let after = pos + self.boundary_dash.len();
                    if self.buf.len() < after + 2 {
                        return Ok(());
                    }
                    if &self.buf[after..after + 2] == b"--" {
                        self.state = MultipartState::Done;
                        self.buf.clear();
                        return Ok(());
                    }
                    if &self.buf[after..after + 2] == b"\r\n" {
                        self.buf.drain(..after + 2);
                        self.state = MultipartState::ReadHeaders;
                        continue;
                    }
                    return Err("Malformed multipart boundary".to_owned());
                }
                MultipartState::ReadHeaders => {
                    let Some(end_pos) = find_subslice(&self.buf, b"\r\n\r\n") else {
                        if self.buf.len() > MAX_PART_HEADER_BYTES {
                            return Err("Multipart part headers too large".to_owned());
                        }
                        return Ok(());
                    };
                    let header_bytes: Vec<u8> = self.buf.drain(..end_pos).collect();
                    self.buf.drain(..4); // \r\n\r\n
                    let meta = parse_part_headers_bytes(&header_bytes);
                    if meta.name == "file" && self.captured.is_none() {
                        self.saw_file_field = true;
                        let raw_fname = meta.filename.unwrap_or_default();
                        if raw_fname.trim().is_empty() {
                            self.missing_filename = true;
                            self.state = MultipartState::SkipOrField { discarded: 0 };
                            continue;
                        }
                        let filename = sanitize_video_filename(&raw_fname);
                        let ext = extract_ext(&filename);
                        if container_for_ext(&ext).is_none() {
                            self.bad_ext = Some(ext);
                            self.state = MultipartState::SkipOrField { discarded: 0 };
                            continue;
                        }
                        let tmp_path = self.scratch_dir.join(format!("upload{ext}"));
                        let file = create_video_scratch_file(&tmp_path)
                            .await
                            .map_err(|e| format!("Failed to create video scratch file: {e}"))?;
                        self.state = MultipartState::StreamFile {
                            file,
                            hasher: Sha256::new(),
                            head: Vec::with_capacity(32),
                            total_bytes: 0,
                            filename,
                            ext,
                            tmp_path,
                        };
                    } else {
                        self.state = MultipartState::SkipOrField { discarded: 0 };
                    }
                }
                MultipartState::StreamFile {
                    file,
                    hasher,
                    head,
                    total_bytes,
                    ..
                } => {
                    if let Some(pos) = find_subslice(&self.buf, &self.part_delim) {
                        let after = pos + self.part_delim.len();
                        if self.buf.len() < after + 2 {
                            return Ok(());
                        }
                        if pos > 0 {
                            let data = &self.buf[..pos];
                            if head.len() < 32 {
                                let take = (32 - head.len()).min(data.len());
                                head.extend_from_slice(&data[..take]);
                            }
                            hasher.update(data);
                            file.write_all(data)
                                .await
                                .map_err(|e| format!("Failed writing video scratch: {e}"))?;
                            *total_bytes += data.len() as u64;
                        }
                        file.flush()
                            .await
                            .map_err(|e| format!("Failed flushing video scratch: {e}"))?;
                        let is_closing = &self.buf[after..after + 2] == b"--";
                        if !is_closing && &self.buf[after..after + 2] != b"\r\n" {
                            return Err("Malformed multipart closing boundary".to_owned());
                        }
                        self.buf.drain(..after + 2);

                        let finished = std::mem::replace(
                            &mut self.state,
                            if is_closing {
                                MultipartState::Done
                            } else {
                                MultipartState::ReadHeaders
                            },
                        );
                        if let MultipartState::StreamFile {
                            hasher,
                            head,
                            total_bytes,
                            filename,
                            ext,
                            tmp_path,
                            ..
                        } = finished
                        {
                            self.captured = Some(StreamedVideoFile {
                                scratch_dir: self.scratch_dir.clone(),
                                tmp_path,
                                filename,
                                ext,
                                total_bytes,
                                sha256_hex: hex::encode(hasher.finalize()),
                                head,
                            });
                        }
                        continue;
                    }
                    // Boundary not yet found: flush everything except a tail of
                    // `part_delim.len() + 2` bytes so split boundaries are preserved
                    // while RAM stays strictly O(chunk_size + boundary_len).
                    let keep = self.part_delim.len() + 2;
                    if self.buf.len() > keep {
                        let flush_n = self.buf.len() - keep;
                        let data = &self.buf[..flush_n];
                        if head.len() < 32 {
                            let take = (32 - head.len()).min(data.len());
                            head.extend_from_slice(&data[..take]);
                        }
                        hasher.update(data);
                        file.write_all(data)
                            .await
                            .map_err(|e| format!("Failed writing video scratch: {e}"))?;
                        *total_bytes += flush_n as u64;
                        self.buf.drain(..flush_n);
                    }
                    return Ok(());
                }
                MultipartState::SkipOrField { discarded } => {
                    if let Some(pos) = find_subslice(&self.buf, &self.part_delim) {
                        let after = pos + self.part_delim.len();
                        if self.buf.len() < after + 2 {
                            return Ok(());
                        }
                        let is_closing = &self.buf[after..after + 2] == b"--";
                        self.buf.drain(..after + 2);
                        self.state = if is_closing {
                            MultipartState::Done
                        } else {
                            MultipartState::ReadHeaders
                        };
                        continue;
                    }
                    let keep = self.part_delim.len() + 2;
                    if self.buf.len() > keep {
                        let drop_n = self.buf.len() - keep;
                        *discarded = discarded.saturating_add(drop_n);
                        self.buf.drain(..drop_n);
                        if *discarded > MAX_FIELD_VALUE_BYTES && !self.saw_file_field {
                            return Err("Non-file multipart field exceeds size limit".to_owned());
                        }
                    }
                    return Ok(());
                }
            }
        }
    }
}

async fn create_video_scratch_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        options
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::CLOEXEC).bits() as i32);
    }
    #[cfg(not(unix))]
    {
        if matches!(
            tokio::fs::symlink_metadata(path).await,
            Ok(meta) if meta.file_type().is_symlink()
        ) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to follow symlink at video scratch file path",
            ));
        }
    }
    options.open(path).await
}

fn cleanup_dir(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

fn knowledge_source_root(routes: &NativeRoutes, owner_id: i64) -> PathBuf {
    routes
        .data_dir()
        .join("knowledge-files")
        .join(owner_id.to_string())
        .join("sources")
}

async fn finalize_streamed_video(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    owner_id: i64,
    sink: StreamingMultipartSink,
    request_id: &str,
) -> Response<BoxBody> {
    if !sink.saw_file_field {
        cleanup_dir(&sink.scratch_dir);
        return v4_bad_request(method, "No file", path, request_id);
    }
    if sink.missing_filename {
        cleanup_dir(&sink.scratch_dir);
        return v4_bad_request(method, "No filename", path, request_id);
    }
    if let Some(bad_ext) = sink.bad_ext {
        cleanup_dir(&sink.scratch_dir);
        let allowed = ALLOWED_VIDEO_EXTS
            .iter()
            .map(|(e, _)| *e)
            .collect::<Vec<_>>()
            .join(", ");
        return v4_bad_request(
            method,
            &format!("Unsupported video type '{bad_ext}'. Allowed: {allowed}"),
            path,
            request_id,
        );
    }
    let Some(streamed) = sink.captured else {
        cleanup_dir(&sink.scratch_dir);
        return v4_bad_request(method, "Truncated multipart upload", path, request_id);
    };

    if streamed.total_bytes < MIN_VIDEO_BYTES {
        cleanup_dir(&streamed.scratch_dir);
        return v4_bad_request(method, "Empty or truncated video upload", path, request_id);
    }

    let expected_container = container_for_ext(&streamed.ext);
    let sniffed = sniff_video_container(&streamed.head);
    if sniffed.is_none() || sniffed != expected_container {
        cleanup_dir(&streamed.scratch_dir);
        return v4_bad_request(
            method,
            "Payload does not match the declared video format",
            path,
            request_id,
        );
    }

    // Check for existing duplicate document by SHA-256 digest.
    let mut find_payload = Map::new();
    find_payload.insert("user_id".to_owned(), Value::from(owner_id));
    find_payload.insert(
        "sha256".to_owned(),
        Value::String(streamed.sha256_hex.clone()),
    );
    let existing_doc = match routes
        .query("knowledge.document.find_digest", find_payload)
        .await
    {
        Ok(Value::Object(map)) => Some(map),
        Ok(_) => None,
        Err(err) => {
            cleanup_dir(&streamed.scratch_dir);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };

    let (doc_map, duplicate) = if let Some(existing) = existing_doc {
        cleanup_dir(&streamed.scratch_dir);
        (existing, true)
    } else {
        let doc_id = random_hex(16).unwrap_or_else(|_| format!("vid_{}", now_seconds() as u64));
        let ext_no_dot = streamed.ext.trim_start_matches('.');
        let stored_name = format!(
            "{}_{}.{ext_no_dot}",
            &streamed.sha256_hex[..16.min(streamed.sha256_hex.len())],
            &doc_id[..12.min(doc_id.len())]
        );
        let src_root = knowledge_source_root(routes, owner_id);
        let final_path = src_root.join(&stored_name);
        let tmp_src = streamed.tmp_path.clone();
        let scratch = streamed.scratch_dir.clone();
        let move_res = crate::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&src_root)?;
            if std::fs::rename(&tmp_src, &final_path).is_err() {
                std::fs::copy(&tmp_src, &final_path)?;
            }
            let _ = std::fs::remove_dir_all(&scratch);
            Ok(())
        })
        .await;
        match move_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                cleanup_dir(&streamed.scratch_dir);
                return v4_internal_error(
                    method,
                    &format!("Could not store the video attachment: {e}"),
                    path,
                    request_id,
                );
            }
            Err(e) => {
                cleanup_dir(&streamed.scratch_dir);
                return v4_internal_error(method, &e.to_string(), path, request_id);
            }
        }

        let now = now_seconds();
        let mime_type = guess_mime_type(&streamed.filename);
        let media_metadata = json!({
            "media_kind": "video",
            "status": "ready",
            "phase": "complete",
            "mime_type": if mime_type == "application/octet-stream" { "video/mp4" } else { mime_type },
            "received_size_bytes": streamed.total_bytes,
            "duration_s": 0.0,
            "width": 0,
            "height": 0,
            "frame_count": 0,
        });
        let media_metadata_json =
            serde_json::to_string(&media_metadata).unwrap_or_else(|_| "{}".to_owned());

        let mut doc = Map::new();
        doc.insert("id".to_owned(), Value::String(doc_id.clone()));
        doc.insert(
            "sha256".to_owned(),
            Value::String(streamed.sha256_hex.clone()),
        );
        doc.insert("name".to_owned(), Value::String(streamed.filename.clone()));
        doc.insert("stored_name".to_owned(), Value::String(stored_name));
        doc.insert("kind".to_owned(), Value::String(ext_no_dot.to_owned()));
        doc.insert("size_bytes".to_owned(), Value::from(streamed.total_bytes));
        doc.insert(
            "method".to_owned(),
            Value::String("media_pipeline".to_owned()),
        );
        doc.insert("warnings_json".to_owned(), Value::String("[]".to_owned()));
        doc.insert("text_chars".to_owned(), Value::from(0));
        doc.insert("chunk_count".to_owned(), Value::from(0));
        doc.insert("pages".to_owned(), Value::from(0));
        doc.insert("scope".to_owned(), Value::String("draft".to_owned()));
        doc.insert(
            "media_metadata_json".to_owned(),
            Value::String(media_metadata_json),
        );
        doc.insert("created_at".to_owned(), Value::from(now));
        doc.insert("updated_at".to_owned(), Value::from(now));
        doc.insert("chunks".to_owned(), Value::Array(Vec::new()));
        doc.insert("assets".to_owned(), Value::Array(Vec::new()));

        let mut cmd_payload = Map::new();
        cmd_payload.insert("user_id".to_owned(), Value::from(owner_id));
        cmd_payload.insert("document_id".to_owned(), Value::String(doc_id.clone()));
        cmd_payload.insert("document".to_owned(), Value::Object(doc.clone()));
        let cmd_id = http_idempotency_command_id(
            "knowledge.document.media.create",
            owner_id,
            &streamed.sha256_hex,
            headers,
            request_id,
        );
        match routes
            .command("knowledge.document.create", cmd_payload, Some(cmd_id))
            .await
        {
            Ok(val) => {
                let inserted = val.get("inserted").and_then(Value::as_bool).unwrap_or(true);
                let persisted = val
                    .get("document")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or(doc);
                (persisted, !inserted)
            }
            Err(err) => {
                return v4_storage_problem(method, &err, path, request_id, false);
            }
        }
    };

    let attachment = attachment_ref(&doc_map);
    let video_id = attachment
        .get("attachmentId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let status = attachment
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("ready")
        .to_owned();

    // Update <data_dir>/video_analysis.json atomically for GET /api/v4/videos/{video_id}.
    let reg_path = routes.data_dir().join("video_analysis.json");
    let vid_clone = video_id.clone();
    let att_clone = attachment.clone();
    let status_clone = status.clone();
    let fname_clone = streamed.filename.clone();
    let total_bytes = streamed.total_bytes;
    let _ = crate::spawn_blocking(move || {
        let _ =
            update_json_file_atomic::<_, (), String>(&reg_path, json!({}), false, |mut root| {
                let obj = match root.as_object_mut() {
                    Some(m) => m,
                    None => {
                        root = Value::Object(Map::new());
                        root.as_object_mut().expect("object")
                    }
                };
                let mut rec = att_clone.clone();
                rec.insert("video_id".to_owned(), Value::String(vid_clone.clone()));
                rec.insert("user_id".to_owned(), Value::from(owner_id));
                rec.insert("name".to_owned(), Value::String(fname_clone));
                rec.insert("size_bytes".to_owned(), Value::from(total_bytes));
                rec.insert("status".to_owned(), Value::String(status_clone));
                rec.insert("attachment".to_owned(), Value::Object(att_clone));
                rec.insert("updated_at".to_owned(), Value::from(now_seconds()));
                obj.insert(vid_clone, Value::Object(rec));
                Ok((Some(root), ()))
            });
    })
    .await;

    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "video_id": video_id,
            "attachmentId": video_id,
            "attachment": Value::Object(attachment),
            "status": status,
            "poll": format!("/api/v4/videos/{video_id}"),
            "duplicate": duplicate,
        }),
        request_id,
    )
}

/// True streaming entry point called directly from `FrontHost::handle` BEFORE
/// `collect_bounded_body` so large video payloads NEVER accumulate in RAM.
pub(crate) async fn handle_streaming_video_upload(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    mut incoming: Incoming,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !video_analysis_enabled() {
        return v4_service_unavailable(
            method,
            "Video analysis is disabled on this server",
            path,
            request_id,
        );
    }
    let Some(boundary) = multipart_boundary(headers) else {
        return v4_bad_request(method, "No file", path, request_id);
    };

    let scratch_root = routes.data_dir().join("video_scratch");
    let scratch_dir = scratch_root.join(format!(
        "job_{}",
        random_hex(12).unwrap_or_else(|_| format!("{}", std::process::id()))
    ));
    if let Err(e) = tokio::fs::create_dir_all(&scratch_dir).await {
        return v4_internal_error(
            method,
            &format!("Failed to prepare video scratch directory: {e}"),
            path,
            request_id,
        );
    }

    let mut sink = StreamingMultipartSink::new(scratch_dir.clone(), &boundary);
    while let Some(frame_res) = incoming.frame().await {
        match frame_res {
            Ok(frame) => {
                if let Ok(chunk) = frame.into_data() {
                    if let Err(err) = sink.push_chunk(&chunk).await {
                        cleanup_dir(&scratch_dir);
                        return v4_bad_request(method, &err, path, request_id);
                    }
                }
            }
            Err(_) => {
                cleanup_dir(&scratch_dir);
                return v4_internal_error(method, "Failed to receive the upload", path, request_id);
            }
        }
    }

    finalize_streamed_video(routes, method, path, headers, owner_id, sink, request_id).await
}

/// Direct `NativeRoutes::handle_with_peer` fallback (used by unit tests that
/// feed `Bytes` directly without a live `hyper::body::Incoming` socket).
#[inline(never)]
pub(crate) fn handle_buffered_video_upload<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DirectResponseFuture<'a> {
    Box::pin(handle_buffered_video_upload_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_buffered_video_upload_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !video_analysis_enabled() {
        return v4_service_unavailable(
            method,
            "Video analysis is disabled on this server",
            path,
            request_id,
        );
    }
    let Some(boundary) = multipart_boundary(headers) else {
        return v4_bad_request(method, "No file", path, request_id);
    };
    let scratch_dir = routes.data_dir().join("video_scratch").join(format!(
        "job_{}",
        random_hex(12).unwrap_or_else(|_| format!("{}", std::process::id()))
    ));
    if let Err(e) = tokio::fs::create_dir_all(&scratch_dir).await {
        return v4_internal_error(
            method,
            &format!("Failed to prepare video scratch directory: {e}"),
            path,
            request_id,
        );
    }
    let mut sink = StreamingMultipartSink::new(scratch_dir.clone(), &boundary);
    // Feed in 32 KiB chunks to exercise the exact same streaming chunk boundary logic.
    for chunk in body.chunks(32 * 1024) {
        if let Err(err) = sink.push_chunk(chunk).await {
            cleanup_dir(&scratch_dir);
            return v4_bad_request(method, &err, path, request_id);
        }
    }
    finalize_streamed_video(routes, method, path, headers, owner_id, sink, request_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_disposition_attr_handles_multibyte_chinese_parameters() {
        let header = r#"form-data; 中文参数="测试"; filename="测试视频.mp4""#;
        assert_eq!(
            parse_disposition_attr(header, "filename").as_deref(),
            Some("测试视频.mp4")
        );
        assert_eq!(parse_disposition_attr(header, "name"), None);
    }

    #[tokio::test]
    async fn video_upload_refuses_preexisting_symlink_scratch_file() {
        let boundary = "----tofu-video-test-boundary";
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"clip.mp4\"\r\nContent-Type: video/mp4\r\n\r\nhello-video\r\n--{boundary}--\r\n"
        );

        #[cfg(unix)]
        {
            let outside_dir = tempfile::tempdir().unwrap();
            let outside_file = outside_dir.path().join("outside.mp4");
            std::fs::write(&outside_file, b"keep-original").unwrap();

            let scratch_dir = tempfile::tempdir().unwrap();
            let link_path = scratch_dir.path().join("upload.mp4");
            std::os::unix::fs::symlink(&outside_file, &link_path).unwrap();

            let mut sink = StreamingMultipartSink::new(scratch_dir.path().to_path_buf(), boundary);
            assert!(
                sink.push_chunk(body.as_bytes()).await.is_err(),
                "pre-existing symlink at scratch_dir/upload.mp4 must be rejected"
            );
            assert_eq!(std::fs::read(&outside_file).unwrap(), b"keep-original");
            assert!(std::fs::symlink_metadata(&link_path)
                .unwrap()
                .file_type()
                .is_symlink());
        }

        let clean_dir = tempfile::tempdir().unwrap();
        let mut sink = StreamingMultipartSink::new(clean_dir.path().to_path_buf(), boundary);
        sink.push_chunk(body.as_bytes()).await.unwrap();
        let captured = sink.captured.expect("clean video upload captured");
        assert_eq!(std::fs::read(&captured.tmp_path).unwrap(), b"hello-video");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&captured.tmp_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
