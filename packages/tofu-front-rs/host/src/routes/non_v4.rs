//! Native Rust handlers for all remaining 41 non-`/api/v4/` indexed endpoints
//! in `contracts/api_endpoint_index_v1.json`:
//! - Health / Readiness / Metrics / Client-Error (8):
//!   `/api/health`, `/api/ready`, `/health/live`, `/health/quiescence`,
//!   `/health/ready`, `/health/startup`, `/metrics`, `POST /api/client-error`
//! - OpenAPI & Docs (5):
//!   `/api/openapi.json`, `/api/openapi.yaml`, `POST /api/openapi.refresh`,
//!   `/api/docs`, `/api/redoc`
//! - Artifacts (4):
//!   `/api/artifacts/{id}/{view,raw,download,export}`
//! - Browser Bridge (6):
//!   `GET /api/browser/download` (pure-Rust ZIP builder),
//!   `POST /api/browser/file-transfers/{id}/start`,
//!   `PUT /api/browser/file-transfers/{id}/chunks/{seq}`,
//!   `POST /api/browser/file-transfers/{id}/complete`,
//!   `DELETE /api/browser/file-transfers/{id}`
//! - Desktop Bridge (2):
//!   `POST /api/desktop/pair`, `POST /api/desktop/poll`
//! - Uploads / Media / Parse (6):
//!   `GET /api/images/{filename}`, `POST /api/images/upload`,
//!   `GET /api/videos/{filename}`, `POST /api/pdf/parse`,
//!   `POST /api/pdf/vlm-parse`, `POST /api/doc/parse`
//! - Legacy OAuth (7):
//!   `GET`/`POST /api/oauth/{login,callback,logout}`, `POST /api/oauth/store-token`
//! - Push non-WS / Debug / Bridge (3):
//!   `GET /api/push`, `POST /api/push/debug/presence`, `GET /api/push/front-door-bridge`
//! - Response Assets & Surfaces (4):
//!   `GET /api/response-assets/{asset_id}`,
//!   `GET /api/response-assets/artifacts/{artifact_id}`,
//!   `GET /api/response-surfaces/{providers,resources}`
//! - Translate PPTX (2):
//!   `POST /api/translate/pptx`, `GET /api/translate/pptx/download/{filename}`

use crate::auth::AuthContext;
use crate::routes::database_panel::{open_regular_nofollow, read_regular_nofollow_bounded};
use crate::routes::deflate::crc32_ieee;
use crate::routes::multipart::{extract_zip_entry, parse_multipart, parse_zip_directory};
use crate::routes::paper_pipeline::{inspect_pdf_bytes, MAX_PDF_DOWNLOAD_BYTES};
use crate::routes::uploads::persist_and_register_vlm_task;
use crate::routes::{
    attachment_content_disposition, guess_mime_type, now_millis, now_seconds, parse_json_body,
    percent_decode_segment, query_param, random_hex, raw_json_response,
    raw_json_response_with_headers, require_owner_id, serve_conditional_file, tenant_id_str,
    update_json_file_atomic, NativeRoutes,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE,
    LOCATION,
};
use http::{HeaderMap, Method, Response, StatusCode};
use ring::digest::{Context, SHA256};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Cursor};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tofu_knowledge_studio::knowledge::indexed_document::MAX_OFFICE_XML_MEMBER_BYTES;
use tofu_knowledge_studio::knowledge::ingest::extract_word_document_text;

fn write_new_private_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600).custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC).bits() as i32,
        );
    }
    let mut file = opts.open(path)?;
    if let Err(err) = file.write_all(bytes) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}

async fn probe_response_asset_content_type(
    file: &std::path::Path,
    asset_id: &str,
) -> Option<&'static str> {
    let mut ct = guess_mime_type(asset_id);
    let need_sniff = ct == "application/octet-stream";
    let probe_path = file.to_path_buf();
    let sniffed_opt = crate::spawn_blocking(move || -> Option<Option<&'static str>> {
        use std::io::Read as _;

        let opened = open_regular_nofollow(&probe_path).ok()?;
        if !need_sniff {
            return Some(None);
        }
        let mut head = Vec::with_capacity(16);
        let _ = opened.take(16).read_to_end(&mut head);
        Some(tofu_tasks::message_builder::sniff_image_mime_from_bytes(
            &head,
        ))
    })
    .await
    .ok()
    .flatten()?;
    if let Some(sniffed) = sniffed_opt {
        ct = sniffed;
    }
    Some(ct)
}

const CONTENT_SECURITY_POLICY: HeaderName = HeaderName::from_static("content-security-policy");
const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");
pub(super) fn boot_id() -> &'static str {
    crate::process_boot_id()
}

static BOOTED_AT_SECONDS: OnceLock<f64> = OnceLock::new();

fn booted_at_seconds() -> f64 {
    *BOOTED_AT_SECONDS.get_or_init(now_seconds)
}

static EXECUTABLE_DIGEST: OnceLock<Option<String>> = OnceLock::new();

fn compute_executable_digest() -> Option<String> {
    // On Linux this opens the running inode even after the deployment
    // path has been atomically replaced by a newer executable.
    #[cfg(target_os = "linux")]
    let file = std::fs::File::open("/proc/self/exe").ok()?;
    #[cfg(not(target_os = "linux"))]
    let file = std::fs::File::open(std::env::current_exe().ok()?).ok()?;
    let mut source = BufReader::new(file);
    let mut digest = Context::new(&SHA256);
    loop {
        let bytes = source.fill_buf().ok()?;
        if bytes.is_empty() {
            break;
        }
        digest.update(bytes);
        let consumed = bytes.len();
        source.consume(consumed);
    }
    Some(hex::encode(digest.finish().as_ref()))
}

pub(crate) fn warm_executable_digest() {
    let _ = EXECUTABLE_DIGEST.get_or_init(compute_executable_digest);
}

async fn executable_digest() -> Option<&'static str> {
    if let Some(cached) = EXECUTABLE_DIGEST.get() {
        return cached.as_deref();
    }
    crate::spawn_blocking(|| {
        EXECUTABLE_DIGEST
            .get_or_init(compute_executable_digest)
            .as_deref()
    })
    .await
    .ok()
    .flatten()
}

/// Reuses the existing route-level evict-only retention cap (`128`,
/// matching `LIVE_PROBE_REGISTRY_CAP` and `PROJECTED_ROUTING_CACHE_CAP`).
const BROWSER_TRANSFER_RETENTION_CAP: usize =
    super::project_workspace::GITIGNORE_REGISTRY_MAX_BASES;
/// Reuses the existing 128-byte route identifier bound (matching
/// `LICENSE_SUBJECT_TENANT_ID_MAX_LEN` and the bridge wire ID limit).
const BROWSER_TRANSFER_ID_MAX_BYTES: usize =
    super::project_workspace::MAX_HUMAN_GATE_REQUEST_ID_LENGTH;
/// Reuses the existing push-bridge idle timeout (`180s`) as the inactivity TTL
/// for staged browser file transfers and completed summary metadata.
const BROWSER_TRANSFER_TTL: Duration =
    Duration::from_secs(crate::push::socket::PUSH_RECEIVE_IDLE_TIMEOUT_SECONDS);

type BrowserTransferKey = (String, i64, String);

#[derive(Clone, Debug)]
struct FileTransferState {
    filename: String,
    mime_type: String,
    total_chunks: Option<usize>,
    chunks: HashMap<usize, Vec<u8>>,
    chunk_count: usize,
    total_bytes: usize,
    completed: bool,
    updated_at: Instant,
    completed_at: Option<Instant>,
    last_seq: u64,
}

impl FileTransferState {
    fn activity_at(&self) -> Instant {
        self.completed_at.unwrap_or(self.updated_at)
    }

    fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.activity_at()) >= BROWSER_TRANSFER_TTL
    }
}

#[derive(Default, Debug)]
struct BrowserTransferStore {
    next_seq: u64,
    entries: HashMap<BrowserTransferKey, FileTransferState>,
}

impl BrowserTransferStore {
    fn alloc_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn prune_expired(&mut self, now: Instant) {
        self.entries.retain(|_, state| !state.is_expired(now));
    }

    fn evict_for_insert(&mut self, key: &BrowserTransferKey, now: Instant) {
        self.prune_expired(now);
        if self.entries.contains_key(key) {
            return;
        }
        // Evict-only retention bound: remove oldest completed entries first,
        // then oldest inactive entries, without refusing unrelated work.
        while self.entries.len() >= BROWSER_TRANSFER_RETENTION_CAP {
            let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, state)| (!state.completed, state.activity_at(), state.last_seq))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&evict_key);
        }
    }
}

fn browser_transfers() -> &'static Mutex<BrowserTransferStore> {
    static MAP: OnceLock<Mutex<BrowserTransferStore>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(BrowserTransferStore::default()))
}

fn decode_valid_transfer_id(raw_id: &str) -> Option<String> {
    if raw_id.len() > BROWSER_TRANSFER_ID_MAX_BYTES.saturating_mul(3) {
        return None;
    }
    let tid = percent_decode_segment(raw_id)?;
    if tid.is_empty()
        || tid.len() > BROWSER_TRANSFER_ID_MAX_BYTES
        || tid.chars().any(char::is_control)
        || tid.contains('/')
        || tid.contains('\\')
        || tid.contains("..")
    {
        return None;
    }
    Some(tid)
}

fn transfer_json_response(method: &Method, status: StatusCode, value: &Value) -> Response<BoxBody> {
    raw_json_response_with_headers(method, status, value, Some("private, no-store"), &[])
}

fn transfer_json_error(method: &Method, status: StatusCode, msg: &str) -> Response<BoxBody> {
    transfer_json_response(method, status, &json!({ "ok": false, "error": msg }))
}

fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.contains('\0')
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match *method {
        Method::POST => {
            matches!(
                path,
                "/api/client-error"
                    | "/api/openapi.refresh"
                    | "/api/desktop/pair"
                    | "/api/desktop/poll"
                    | "/api/images/upload"
                    | "/api/pdf/parse"
                    | "/api/pdf/vlm-parse"
                    | "/api/doc/parse"
                    | "/api/oauth/login"
                    | "/api/oauth/callback"
                    | "/api/oauth/logout"
                    | "/api/oauth/store-token"
                    | "/api/push/debug/presence"
                    | "/api/translate/pptx"
            ) || (path.starts_with("/api/browser/file-transfers/")
                && (path.ends_with("/start") || path.ends_with("/complete")))
        }
        Method::PUT => {
            path.starts_with("/api/browser/file-transfers/") && path.contains("/chunks/")
        }
        Method::DELETE => path
            .strip_prefix("/api/browser/file-transfers/")
            .is_some_and(|rest| !rest.is_empty() && !rest.contains('/')),
        _ => false,
    }
}

pub(super) fn text_body_response(
    method: &Method,
    status: StatusCode,
    content_type: &'static str,
    cache_control: &'static str,
    body_bytes: impl Into<Bytes>,
) -> Response<BoxBody> {
    let body_bytes = body_bytes.into();
    let len = body_bytes.len();
    let body = if *method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(body_bytes)
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
    resp
}

pub(super) fn plain_json_error(
    method: &Method,
    status: StatusCode,
    msg: &str,
) -> Response<BoxBody> {
    raw_json_response(method, status, &json!({ "ok": false, "error": msg }))
}

fn desktop_poll_contract() -> (i64, usize, usize) {
    static CONTRACT: OnceLock<(i64, usize, usize)> = OnceLock::new();
    *CONTRACT.get_or_init(|| {
        let wire: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/desktop_bridge_v3.schema.json"
        ))
        .expect("desktop bridge contract is valid JSON");
        let version = wire["x-protocol-version"]
            .as_i64()
            .expect("desktop bridge protocol version is an integer");
        let active_limit = wire["x-resource-limits"]["legacy_execution_ids"]
            .as_u64()
            .expect("desktop execution ID limit is present") as usize;
        let id_limit = wire["$defs"]["Command"]["properties"]["id"]["maxLength"]
            .as_u64()
            .expect("desktop command ID length is present") as usize;
        (version, active_limit, id_limit)
    })
}

/// Pure-Rust stored (uncompressed method=0) ZIP archive writer (`unsafe_code = "forbid"`).
pub(super) fn build_stored_zip(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32_ieee(data);
        let size = data.len() as u32;
        let name_bytes = name.as_bytes();
        let name_len = name_bytes.len() as u16;

        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method = store
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0u16.to_le_bytes()); // flags
        central.extend_from_slice(&0u16.to_le_bytes()); // method = store
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central);

    // End of central directory
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn strip_xml_tags(xml: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in xml.chars() {
        match ch {
            '<' => {
                in_tag = true;
                if !out.ends_with(' ') && !out.ends_with('\n') {
                    out.push(' ');
                }
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn extract_ooxml_text(bytes: &[u8]) -> Option<String> {
    let max_xml_bytes = MAX_OFFICE_XML_MEMBER_BYTES as usize;
    let entries = parse_zip_directory(bytes, 4096, max_xml_bytes).ok()?;
    let mut texts = Vec::new();
    for entry in &entries {
        let n = entry.filename.as_str();
        let interesting = (n.starts_with("ppt/slides/slide") && n.ends_with(".xml"))
            || n == "xl/sharedStrings.xml"
            || (n.starts_with("xl/worksheets/sheet") && n.ends_with(".xml"));
        if interesting {
            if let Ok(xml_bytes) = extract_zip_entry(bytes, entry, max_xml_bytes) {
                let s = strip_xml_tags(&String::from_utf8_lossy(&xml_bytes));
                if !s.is_empty() {
                    texts.push(s);
                }
            }
        }
    }
    if texts.is_empty() {
        None
    } else {
        Some(texts.join("\n\n"))
    }
}

fn decode_base64_flex(input: &str) -> Result<Vec<u8>, &'static str> {
    let raw = input.split_once(",").map(|(_, b)| b).unwrap_or(input);
    let cleaned: Vec<u8> = raw.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return Err("empty base64");
    }
    let mut out = Vec::with_capacity((cleaned.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in cleaned {
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err("invalid base64"),
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

fn sniff_safe_image(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some((".png", "image/png"))
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some((".jpg", "image/jpeg"))
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some((".webp", "image/webp"))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some((".gif", "image/gif"))
    } else {
        None
    }
}

struct OpenApiDocuments {
    json: Bytes,
    yaml: Bytes,
    path_count: usize,
}

const OFFLINE_OPENAPI_DOCS_HTML: &str = include_str!("offline_docs.html");
const OFFLINE_OPENAPI_REDOC_HTML: &str = include_str!("offline_redoc.html");

fn build_openapi_documents() -> Result<OpenApiDocuments, String> {
    const CONTRACT: &str = include_str!("../../../../../contracts/api_v1.yaml");
    let mut published: Map<String, Value> =
        serde_yaml::from_str(CONTRACT).map_err(|error| error.to_string())?;
    published.remove("x-tofu-unpublished-routes");
    let paths = published
        .get_mut("paths")
        .and_then(Value::as_object_mut)
        .filter(|paths| !paths.is_empty())
        .ok_or("The OpenAPI contract has no published routes")?;
    let path_count = paths.len();
    for item in paths.values_mut().filter_map(Value::as_object_mut) {
        for operation in item.values_mut().filter_map(Value::as_object_mut) {
            operation.remove("x-tofu-route");
        }
    }
    let json = serde_json::to_vec(&published).map_err(|error| error.to_string())?;
    let yaml = serde_yaml::to_string(&published).map_err(|error| error.to_string())?;
    Ok(OpenApiDocuments {
        json: json.into(),
        yaml: yaml.into(),
        path_count,
    })
}

async fn openapi_documents() -> Result<&'static OpenApiDocuments, ()> {
    static DOCUMENTS: tokio::sync::OnceCell<Result<OpenApiDocuments, String>> =
        tokio::sync::OnceCell::const_new();
    DOCUMENTS
        .get_or_init(|| async {
            crate::spawn_blocking(build_openapi_documents)
                .await
                .map_err(|error| error.to_string())?
        })
        .await
        .as_ref()
        .map_err(|_| ())
}

#[derive(Clone, Copy)]
enum ResponseFileAccess {
    Hidden,
    Text,
    Published,
}

async fn owned_inline_artifact(
    routes: &NativeRoutes,
    method: &Method,
    owner_id: i64,
    artifact_id: &str,
    expected_origin: Option<&str>,
    include_content: bool,
    published_files: ResponseFileAccess,
) -> Result<Map<String, Value>, Response<BoxBody>> {
    let missing = || plain_json_error(method, StatusCode::NOT_FOUND, "Artifact not found");
    if artifact_id.is_empty() {
        return Err(missing());
    }
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner_id)),
        ("artifact_id".into(), json!(artifact_id)),
        ("include_content".into(), Value::Bool(include_content)),
    ]);
    let row = match routes.query("artifact.get", payload).await {
        Ok(Value::Object(row)) => row,
        Ok(_) => return Err(missing()),
        Err(error) => {
            return Err(plain_json_error(
                method,
                error.http_status(),
                &error.message,
            ))
        }
    };
    let recognized = match row["source"].as_str() {
        Some("response_file") => {
            !matches!(published_files, ResponseFileAccess::Hidden)
                && published_response_file_info(&row, owner_id, published_files).is_some()
        }
        Some("response_asset") => false,
        _ => matches!(row["format"].as_str(), Some("markdown" | "html" | "svg")),
    };
    if !recognized {
        return Err(missing());
    }
    let Some(conversation_id) = row
        .get("conv_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Err(missing());
    };
    if expected_origin.is_some_and(|expected| expected != conversation_id) {
        return Err(missing());
    }
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner_id)),
        ("conv_id".into(), json!(conversation_id)),
        ("derive_messages".into(), Value::Bool(false)),
    ]);
    match routes.query("conversation.get", payload).await {
        Ok(Value::Object(_)) => {}
        Ok(_) => return Err(missing()),
        Err(error) => {
            return Err(plain_json_error(
                method,
                error.http_status(),
                &error.message,
            ))
        }
    }
    Ok(row)
}

async fn handle_inline_artifact(
    routes: &NativeRoutes,
    method: &Method,
    artifact_id: &str,
    action: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return plain_json_error(method, StatusCode::UNAUTHORIZED, "Authentication required");
    };
    let pdf_export = action == "export";
    if pdf_export {
        let format = query_param(query, "format")
            .filter(|format| !format.is_empty())
            .unwrap_or_else(|| "pdf".to_owned())
            .to_ascii_lowercase();
        if format != "pdf" {
            return plain_json_error(
                method,
                StatusCode::BAD_REQUEST,
                &format!("unsupported export format: {format}"),
            );
        }
    }
    let mut row = match owned_inline_artifact(
        routes,
        method,
        owner_id,
        artifact_id,
        None,
        true,
        match action {
            "download" => ResponseFileAccess::Published,
            "raw" => ResponseFileAccess::Text,
            _ => ResponseFileAccess::Hidden,
        },
    )
    .await
    {
        Ok(row) => row,
        Err(response) => return response,
    };
    let interactive = query_param(query, "interactive").as_deref() == Some("1");
    if row["source"] == "response_file" {
        let delivery = if action == "download" {
            PublishedFileDelivery::Download { interactive }
        } else {
            PublishedFileDelivery::Raw
        };
        return published_response_file(method, owner_id, row, delivery);
    }
    let format = row["format"].clone();
    let Some(Value::String(mut content)) = row.remove("content") else {
        return plain_json_error(method, StatusCode::NOT_FOUND, "Artifact not found");
    };
    if action == "download" {
        return inline_artifact_download(method, artifact_id, &row, content, interactive);
    }
    let preview = action == "view";
    let mime = if preview || pdf_export {
        let render_failed = || {
            plain_json_error(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "Artifact preview failed",
            )
        };
        if format == "svg" {
            content = tofu_core_utils::artifacts::strip_scripts(&content);
        }
        let Ok(Value::String(rendered)) = tofu_core_utils::artifacts::build_print_html(
            &json!({"format":format,"title":row.get("title"),"content":content}),
        ) else {
            return render_failed();
        };
        content = rendered;
        "text/html; charset=utf-8"
    } else {
        "text/plain; charset=utf-8"
    };
    if pdf_export {
        return inline_artifact_pdf(routes, method, artifact_id, row["title"].as_str(), content)
            .await;
    }
    let mut response = text_body_response(
        method,
        StatusCode::OK,
        mime,
        "private, no-store",
        content.into_bytes(),
    );
    if preview {
        response.headers_mut().insert(
            CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src data: blob:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'; sandbox",
            ),
        );
    }
    response
        .headers_mut()
        .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

async fn inline_artifact_pdf(
    routes: &NativeRoutes,
    method: &Method,
    artifact_id: &str,
    title: Option<&str>,
    html: String,
) -> Response<BoxBody> {
    let root = routes.project_root();
    let (print, _cancel) = tofu_browser::pdf_print::pdf_print();
    let rendered = crate::spawn_blocking(move || {
        let executable =
            tofu_browser::pdf_print::managed_chromium(&root).ok_or(std::io::ErrorKind::NotFound)?;
        print.render(&executable, html)
    })
    .await;
    let Ok(Ok(pdf)) = rendered else {
        return plain_json_error(method, StatusCode::SERVICE_UNAVAILABLE, "pdf_render_failed");
    };
    let mut filename = title
        .filter(|title| !title.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("artifact-{artifact_id}"));
    if !filename.to_ascii_lowercase().ends_with(".pdf") {
        filename.push_str(".pdf");
    }
    let mut response = text_body_response(
        method,
        StatusCode::OK,
        "application/pdf",
        "private, no-store",
        pdf,
    );
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_DISPOSITION,
        attachment_content_disposition(&filename),
    );
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    response
}

fn published_response_file_info(
    row: &Map<String, Value>,
    owner_id: i64,
    access: ResponseFileAccess,
) -> Option<Value> {
    let info = &row.get("meta")?["responseFile"];
    if info["ownerUserId"] != owner_id {
        return None;
    }
    let format = row.get("format")?.as_str()?;
    match info["kind"].as_str()? {
        "document"
            if format == "markdown"
                && matches!(info["mime"].as_str(), Some("text/plain" | "text/markdown")) => {}
        "document"
            if matches!(access, ResponseFileAccess::Published)
                && matches!(
                    (format, info["mime"].as_str()),
                    ("html", Some("text/html")) | ("svg", Some("image/svg+xml"))
                ) => {}
        "attachment"
            if matches!(access, ResponseFileAccess::Published)
                && matches!(format, "markdown" | "file") => {}
        _ => return None,
    }
    tofu_core_utils::artifacts::public_file_info(&json!({"info":info})).ok()
}

enum PublishedFileDelivery {
    Raw,
    Download { interactive: bool },
}

fn published_response_file(
    method: &Method,
    owner_id: i64,
    mut row: Map<String, Value>,
    delivery: PublishedFileDelivery,
) -> Response<BoxBody> {
    let missing = || plain_json_error(method, StatusCode::NOT_FOUND, "Artifact not found");
    row.insert("expected_user_id".into(), json!(owner_id));
    let Ok(decoded) = tofu_core_utils::artifacts::decode_response_file_row(&Value::Object(row))
    else {
        return missing();
    };
    if let PublishedFileDelivery::Download { interactive } = delivery {
        let Ok(metadata) = tofu_core_utils::artifacts::download_metadata(
            &json!({"source":"response_file","info":decoded.info,"interactive":interactive}),
        ) else {
            return missing();
        };
        return artifact_download_response(method, &metadata, decoded.bytes);
    }
    if decoded.info["kind"] != "document" || decoded.info["scriptRisk"] != false {
        return missing();
    }
    let mut response = text_body_response(
        method,
        StatusCode::OK,
        "text/plain; charset=utf-8",
        "private, no-store",
        decoded.bytes,
    );
    response
        .headers_mut()
        .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    response
}

fn inline_artifact_download(
    method: &Method,
    artifact_id: &str,
    row: &Map<String, Value>,
    content: String,
    interactive: bool,
) -> Response<BoxBody> {
    let Ok(metadata) = tofu_core_utils::artifacts::download_metadata(&json!({
        "artifact_id": artifact_id,
        "format": row.get("format"),
        "title": row.get("title"),
        "interactive": interactive,
    })) else {
        return plain_json_error(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Artifact download failed",
        );
    };
    artifact_download_response(method, &metadata, content.into_bytes())
}
fn artifact_download_response(
    method: &Method,
    metadata: &Value,
    bytes: Vec<u8>,
) -> Response<BoxBody> {
    let metadata_unavailable = || {
        plain_json_error(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Artifact download failed",
        )
    };
    let Some(filename) = metadata["filename"].as_str() else {
        return metadata_unavailable();
    };
    let Some(mime) = metadata["mime"]
        .as_str()
        .and_then(|mime| HeaderValue::from_str(mime).ok())
    else {
        return metadata_unavailable();
    };
    let mut response = text_body_response(
        method,
        StatusCode::OK,
        "application/octet-stream",
        "private, no-store",
        bytes,
    );
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, mime);
    headers.insert(
        CONTENT_DISPOSITION,
        attachment_content_disposition(filename),
    );
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    if let Some(warning) = metadata["warning"]
        .as_str()
        .filter(|warning| !warning.is_empty())
    {
        let Ok(value) = HeaderValue::from_str(&format!("299 tofu \"{warning}\"")) else {
            return metadata_unavailable();
        };
        headers.insert(HeaderName::from_static("warning"), value);
    }
    response
}

async fn handle_response_artifact(
    routes: &NativeRoutes,
    method: &Method,
    artifact_id: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return plain_json_error(method, StatusCode::UNAUTHORIZED, "Authentication required");
    };
    let missing = || plain_json_error(method, StatusCode::NOT_FOUND, "Artifact not found");
    let Some(origin) = query_param(query, "conversationId").filter(|id| !id.is_empty()) else {
        return missing();
    };
    let download = query_param(query, "download").is_some();
    let mut row = match owned_inline_artifact(
        routes,
        method,
        owner_id,
        artifact_id,
        Some(&origin),
        download,
        ResponseFileAccess::Published,
    )
    .await
    {
        Ok(row) => row,
        Err(response) => return response,
    };
    if download {
        let interactive = query_param(query, "interactive").as_deref() == Some("1");
        if row["source"] == "response_file" {
            return published_response_file(
                method,
                owner_id,
                row,
                PublishedFileDelivery::Download { interactive },
            );
        }
        let Some(Value::String(content)) = row.remove("content") else {
            return missing();
        };
        return inline_artifact_download(method, artifact_id, &row, content, interactive);
    }
    let Some(id) = row["id"].as_str() else {
        return missing();
    };
    let mut response = raw_json_response(method, StatusCode::OK, &json!({"artifactId":id}));
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    response
}

/// Application-level readiness: a live process is not enough. The SPA shell,
/// the Settings server-config route, and model-routing must all be owned by
/// this binary before the manager may mark the worker ready.
///
/// The shell check answers "can a page render at all" (the renderer's own
/// fallback to `static/vite/previous-manifest.json` counts), so it cannot answer
/// "is this the bundle the release shipped". `checks.frontend` answers that: a
/// fallback or a graph that renders nothing fails readiness, and digest drift
/// from the deployed bundle is named there as `degraded` without stopping a
/// process that serves a real published graph.
fn application_readiness_for_root(project_root: std::path::PathBuf) -> (bool, Value) {
    let root = if project_root.join("index.html").is_file() || project_root.join("static").is_dir()
    {
        project_root
    } else {
        std::env::current_dir().unwrap_or(project_root)
    };
    let shell = crate::routes::pages::application_shell_health(&root);
    let frontend = crate::frontend_bundle::health(&root);
    // The lifecycle asks whether the graph this release published renders the
    // shell (`frontend.ready`), not whether every deploy-audit detail matches;
    // drift and fallbacks are named in the same document instead of vanishing.
    let frontend_ok = frontend["ready"].as_bool().unwrap_or(false);
    let server_config =
        crate::routes::server_config::claims_read(&Method::GET, "/api/v4/server-config");
    let server_config_write =
        crate::routes::server_config::claims_mutation(&Method::POST, "/api/v4/server-config");
    let model_routing =
        crate::routes::model_routing::claims_read(&Method::GET, "/api/v4/model-routing");
    let auth_mode = crate::authz::operation_for("GET", "/api/v4/auth/mode").is_some();
    let shell_error = shell.err().unwrap_or_default();
    let ready = shell_error.is_empty()
        && frontend_ok
        && server_config
        && server_config_write
        && model_routing
        && auth_mode;
    (
        ready,
        json!({
            "shell": { "ok": shell_error.is_empty(), "detail": shell_error },
            "frontend": frontend,
            "serverConfig": server_config,
            "serverConfigWrite": server_config_write,
            "modelRouting": model_routing,
            "authMode": auth_mode,
        }),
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
    // ── Health / Readiness / Metrics / Client Error ───────────────────
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/health") => {
            // Liveness must not wait on a storage RPC. The route projects the
            // last exact storage outcome observed by a route call, so a busy
            // authority is reported truthfully without holding the probe.
            let storage = routes.storage_health_snapshot();
            let storage_ready = storage
                .get("ready")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let storage_state = storage
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("starting");
            let boot = if storage_ready {
                json!({ "ready": true, "phase": "ready", "status": "ready" })
            } else {
                json!({ "ready": false, "phase": "waiting_storage", "status": storage_state })
            };
            // Which frontend this process is serving: measured, not assumed, so
            // a shell rendering from the renderer's fallback graph names itself
            // here instead of passing as the released bundle.
            let project_root = routes.project_root();
            let (frontend_res, (mobile_client_url, mobile_client_version, ios_client_url)) = tokio::join!(
                crate::spawn_blocking(move || {
                    let root = if project_root.join("index.html").is_file()
                        || project_root.join("static").is_dir()
                    {
                        project_root
                    } else {
                        std::env::current_dir().unwrap_or(project_root)
                    };
                    crate::frontend_bundle::health(&root)
                }),
                crate::routes::mobile::mobile_client_health_fields_async(routes),
            );
            let frontend = frontend_res.unwrap_or_else(|_| json!({ "ready": false }));
            let mut health = Map::from_iter([
                ("ok".to_owned(), Value::Bool(true)),
                ("ts".to_owned(), Value::from(now_millis())),
                (
                    "version".to_owned(),
                    Value::String(routes.server_build().to_owned()),
                ),
                ("pid".to_owned(), Value::from(std::process::id())),
                ("bootId".to_owned(), Value::String(boot_id().to_owned())),
                (
                    "codeFingerprint".to_owned(),
                    executable_digest()
                        .await
                        .map(|digest| json!({"kind": "executable", "digest": digest}))
                        .unwrap_or(Value::Null),
                ),
                (
                    "service".to_owned(),
                    Value::String("tofu-front-host".to_owned()),
                ),
                ("storage".to_owned(), storage),
                ("frontend".to_owned(), frontend),
                ("boot".to_owned(), boot),
                (
                    "bootProfile".to_owned(),
                    json!({ "booted_at": booted_at_seconds() }),
                ),
            ]);
            if let Some(url) = mobile_client_url {
                health.insert("mobile_client_url".to_owned(), Value::String(url));
            }
            if let Some(version) = mobile_client_version {
                health.insert("mobile_client_version".to_owned(), Value::String(version));
            }
            if let Some(url) = ios_client_url {
                health.insert("ios_client_url".to_owned(), Value::String(url));
            }
            return Some(raw_json_response(
                method,
                StatusCode::OK,
                &Value::Object(health),
            ));
        }
        (&Method::GET | &Method::HEAD, "/api/ready" | "/health/ready" | "/health/startup") => {
            let project_root = routes.project_root();
            let (app_ready, checks) =
                crate::spawn_blocking(move || application_readiness_for_root(project_root))
                    .await
                    .unwrap_or_else(|_| (false, json!({ "error": "readiness_probe_failed" })));
            let storage = routes.storage_health_snapshot();
            let storage_ready = storage
                .get("ready")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let storage_state = storage
                .get("state")
                .and_then(Value::as_str)
                .filter(|state| !state.is_empty())
                .unwrap_or("starting");
            let ready = app_ready && storage_ready;
            let state = if ready {
                "ready"
            } else if !storage_ready {
                storage_state
            } else {
                "degraded"
            };
            let mut message = String::new();
            if !storage_ready {
                message = format!("storage authority is {storage_state}");
                if let Some(error) = storage
                    .get("last_error")
                    .and_then(Value::as_str)
                    .filter(|error| !error.is_empty())
                {
                    message.push_str(": ");
                    message.push_str(error);
                }
            }
            let status = if ready {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            let mut payload = json!({
                "ok": ready,
                "ready": ready,
                "status": state,
                "state": state,
                "pid": std::process::id(),
                "ts": now_millis(),
                "storage": storage,
                "checks": checks,
            });
            if !message.is_empty() {
                payload["message"] = Value::String(message);
            }
            return Some(raw_json_response(method, status, &payload));
        }
        (&Method::GET | &Method::HEAD, "/health/live") => {
            return Some(raw_json_response(
                method,
                StatusCode::OK,
                &json!({ "ok": true, "status": "live", "ts": now_millis() }),
            ));
        }
        (&Method::GET | &Method::HEAD, "/health/quiescence") => {
            // What the engine still runs, or `state: "unknown"` when this process
            // cannot see it. This route no longer serializes a constant `quiet`:
            // the manager's restart gate and the Android kernel lifecycle both
            // read this answer as a measurement (see `routes::quiescence`).
            let observed = super::quiescence::observe(routes.live_attempts_probe()).await;
            return Some(raw_json_response(
                method,
                StatusCode::OK,
                &observed.to_json(now_millis()),
            ));
        }
        (&Method::GET | &Method::HEAD, "/metrics") => {
            let Some(ctx) = principal else {
                return Some(plain_json_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "Authentication required",
                ));
            };
            if !ctx.has_scope("admin") {
                return Some(plain_json_error(
                    method,
                    StatusCode::FORBIDDEN,
                    "Missing required scope: admin",
                ));
            }
            let text = format!(
                "# HELP tofu_front_host_up Native Rust front-door liveness\n\
                 # TYPE tofu_front_host_up gauge\n\
                 tofu_front_host_up 1\n\
                 # HELP tofu_front_host_info Build version info\n\
                 # TYPE tofu_front_host_info gauge\n\
                 tofu_front_host_info{{version=\"{}\"}} 1\n",
                routes.server_build()
            );
            return Some(text_body_response(
                method,
                StatusCode::OK,
                "text/plain; version=0.0.4; charset=utf-8",
                "no-store",
                text.into_bytes(),
            ));
        }
        (&Method::POST, "/api/client-error") => {
            let exact = ["conversationCount", "extra", "message", "url"];
            if let Err(msg) = parse_json_body(body, headers, true, false, Some(&exact)) {
                return Some(plain_json_error(method, StatusCode::BAD_REQUEST, &msg));
            }
            return Some(raw_json_response(
                method,
                StatusCode::OK,
                &json!({ "ok": true }),
            ));
        }
        _ => {}
    }

    // ── OpenAPI & Docs ────────────────────────────────────────────────
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/openapi.json" | "/api/openapi.yaml") => {
            let Ok(doc) = openapi_documents().await else {
                return Some(plain_json_error(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "OpenAPI contract unavailable",
                ));
            };
            let (content_type, body) = if path.ends_with(".json") {
                ("application/json", doc.json.clone())
            } else {
                ("application/yaml; charset=utf-8", doc.yaml.clone())
            };
            return Some(text_body_response(
                method,
                StatusCode::OK,
                content_type,
                "no-cache",
                body,
            ));
        }
        (&Method::POST, "/api/openapi.refresh") => {
            let Ok(doc) = openapi_documents().await else {
                return Some(plain_json_error(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "OpenAPI contract unavailable",
                ));
            };
            return Some(raw_json_response(
                method,
                StatusCode::OK,
                &json!({ "ok": true, "refreshed": true, "paths": doc.path_count }),
            ));
        }
        (&Method::GET | &Method::HEAD, "/api/docs") => {
            return Some(text_body_response(
                method,
                StatusCode::OK,
                "text/html; charset=utf-8",
                "no-cache",
                OFFLINE_OPENAPI_DOCS_HTML.as_bytes().to_vec(),
            ));
        }
        (&Method::GET | &Method::HEAD, "/api/redoc") => {
            return Some(text_body_response(
                method,
                StatusCode::OK,
                "text/html; charset=utf-8",
                "no-cache",
                OFFLINE_OPENAPI_REDOC_HTML.as_bytes().to_vec(),
            ));
        }
        _ => {}
    }

    // ── Non-v4 Artifacts ──────────────────────────────────────────────
    if matches!(method, &Method::GET | &Method::HEAD) {
        if let Some(rest) = path.strip_prefix("/api/artifacts/") {
            if let Some((raw_id, action)) = rest.split_once('/') {
                if !raw_id.is_empty() && matches!(action, "view" | "raw" | "download" | "export") {
                    let id = percent_decode_segment(raw_id).unwrap_or_default();
                    return Some(
                        handle_inline_artifact(routes, method, &id, action, query, principal).await,
                    );
                }
            }
        }
    }

    // ── Browser Bridge non-v4 ─────────────────────────────────────────
    if matches!(method, &Method::GET | &Method::HEAD) && path == "/api/browser/download" {
        return Some(
            super::browser::download_extension(routes, method, headers, query, principal).await,
        );
    }
    if let Some(rest) = path.strip_prefix("/api/browser/file-transfers/") {
        let Some(owner_id) = require_owner_id(principal) else {
            return Some(transfer_json_error(
                method,
                StatusCode::UNAUTHORIZED,
                "Authentication required",
            ));
        };
        let tenant = tenant_id_str(principal);
        if *method == Method::POST {
            if let Some(raw_id) = rest.strip_suffix("/start") {
                if !raw_id.contains('/') {
                    let Some(tid) = decode_valid_transfer_id(raw_id) else {
                        return Some(transfer_json_error(
                            method,
                            StatusCode::BAD_REQUEST,
                            "Invalid transfer id",
                        ));
                    };
                    let obj = parse_json_body(body, headers, true, false, None).unwrap_or_default();
                    let filename = obj
                        .get("filename")
                        .and_then(Value::as_str)
                        .unwrap_or("upload.bin")
                        .to_owned();
                    let mime_type = obj
                        .get("mime_type")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream")
                        .to_owned();
                    let total_chunks = obj
                        .get("total_chunks")
                        .and_then(Value::as_u64)
                        .and_then(|v| usize::try_from(v).ok());
                    let key = (tenant, owner_id, tid.clone());
                    let now = Instant::now();
                    let already_active = {
                        let mut guard = browser_transfers()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        guard.prune_expired(now);
                        if guard
                            .entries
                            .get(&key)
                            .is_some_and(|state| !state.completed)
                        {
                            true
                        } else {
                            guard.evict_for_insert(&key, now);
                            let last_seq = guard.alloc_seq();
                            guard.entries.insert(
                                key,
                                FileTransferState {
                                    filename: filename.clone(),
                                    mime_type,
                                    total_chunks,
                                    chunks: HashMap::new(),
                                    chunk_count: 0,
                                    total_bytes: 0,
                                    completed: false,
                                    updated_at: now,
                                    completed_at: None,
                                    last_seq,
                                },
                            );
                            false
                        }
                    };
                    if already_active {
                        return Some(transfer_json_error(
                            method,
                            StatusCode::CONFLICT,
                            "Transfer already active",
                        ));
                    }
                    return Some(transfer_json_response(
                        method,
                        StatusCode::OK,
                        &json!({ "ok": true, "transfer_id": tid, "filename": filename, "status": "open" }),
                    ));
                }
            }
            if let Some(raw_id) = rest.strip_suffix("/complete") {
                if !raw_id.contains('/') {
                    let Some(tid) = decode_valid_transfer_id(raw_id) else {
                        return Some(transfer_json_error(
                            method,
                            StatusCode::BAD_REQUEST,
                            "Invalid transfer id",
                        ));
                    };
                    let key = (tenant, owner_id, tid.clone());
                    let now = Instant::now();
                    let summary = {
                        let mut guard = browser_transfers()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        guard.prune_expired(now);
                        let next_seq = guard.alloc_seq();
                        guard.entries.get_mut(&key).map(|state| {
                            if !state.completed {
                                state.chunk_count = state.chunks.len();
                                state.completed = true;
                                state.updated_at = now;
                                state.completed_at = Some(now);
                                state.chunks = HashMap::new();
                            }
                            state.last_seq = next_seq;
                            (
                                state.filename.clone(),
                                state.mime_type.clone(),
                                state.chunk_count,
                                state.total_chunks,
                                state.total_bytes,
                            )
                        })
                    };
                    let Some((fname, mime, chunk_count, expected, total_bytes)) = summary else {
                        return Some(transfer_json_error(
                            method,
                            StatusCode::NOT_FOUND,
                            "Transfer not found",
                        ));
                    };
                    return Some(transfer_json_response(
                        method,
                        StatusCode::OK,
                        &json!({
                            "ok": true,
                            "transfer_id": tid,
                            "filename": fname,
                            "mime_type": mime,
                            "chunks": chunk_count,
                            "expected_chunks": expected,
                            "size_bytes": total_bytes,
                            "status": "completed",
                        }),
                    ));
                }
            }
        }
        if *method == Method::PUT {
            if let Some((raw_id, seq_str)) = rest.split_once("/chunks/") {
                if !raw_id.contains('/') && !seq_str.contains('/') {
                    let Some(tid) = decode_valid_transfer_id(raw_id) else {
                        return Some(transfer_json_error(
                            method,
                            StatusCode::BAD_REQUEST,
                            "Invalid transfer id",
                        ));
                    };
                    let Ok(seq) = seq_str.parse::<usize>() else {
                        return Some(transfer_json_error(
                            method,
                            StatusCode::BAD_REQUEST,
                            "Invalid chunk sequence",
                        ));
                    };
                    // Reuse the existing upload body ceiling configured in
                    // `routes/dispatcher.rs` for `/api/browser/file-transfers/*/chunks/*`.
                    let max_bytes = routes.max_mutation_body_bytes(method, path);
                    let key = (tenant, owner_id, tid.clone());
                    let now = Instant::now();
                    let outcome: Result<(), (StatusCode, &'static str)> = {
                        let mut guard = browser_transfers()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        guard.prune_expired(now);
                        let next_seq = guard.alloc_seq();
                        if let Some(state) = guard.entries.get_mut(&key) {
                            if state.completed {
                                Err((StatusCode::CONFLICT, "Transfer already completed"))
                            } else if state.total_chunks.is_some_and(|n| seq >= n) {
                                Err((StatusCode::BAD_REQUEST, "Chunk sequence out of range"))
                            } else {
                                let prev_len = state.chunks.get(&seq).map_or(0, Vec::len);
                                match state
                                    .total_bytes
                                    .checked_sub(prev_len)
                                    .and_then(|base| base.checked_add(body.len()))
                                {
                                    Some(next_total) if next_total <= max_bytes => {
                                        state.chunks.insert(seq, body.to_vec());
                                        state.total_bytes = next_total;
                                        state.chunk_count = state.chunks.len();
                                        state.updated_at = now;
                                        state.last_seq = next_seq;
                                        Ok(())
                                    }
                                    _ => Err((
                                        StatusCode::PAYLOAD_TOO_LARGE,
                                        "Transfer exceeds maximum size",
                                    )),
                                }
                            }
                        } else {
                            Err((StatusCode::NOT_FOUND, "Transfer not found"))
                        }
                    };
                    if let Err((status, msg)) = outcome {
                        return Some(transfer_json_error(method, status, msg));
                    }
                    return Some(transfer_json_response(
                        method,
                        StatusCode::OK,
                        &json!({ "ok": true, "transfer_id": tid, "sequence": seq, "bytes": body.len() }),
                    ));
                }
            }
        }
        if *method == Method::DELETE && !rest.contains('/') {
            let Some(tid) = decode_valid_transfer_id(rest) else {
                return Some(transfer_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "Invalid transfer id",
                ));
            };
            let key = (tenant, owner_id, tid.clone());
            let now = Instant::now();
            let removed = {
                let mut guard = browser_transfers()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.prune_expired(now);
                guard.entries.remove(&key).is_some()
            };
            if removed {
                return Some(transfer_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "ok": true, "deleted": true, "transfer_id": tid }),
                ));
            }
            return Some(transfer_json_error(
                method,
                StatusCode::NOT_FOUND,
                "Transfer not found",
            ));
        }
    }

    // ── Desktop Bridge non-v4 ─────────────────────────────────────────
    if *method == Method::POST && path == "/api/desktop/poll" {
        let Some(principal) =
            principal.filter(|principal| require_owner_id(Some(principal)).is_some())
        else {
            return Some(plain_json_error(
                method,
                StatusCode::UNAUTHORIZED,
                "Authentication required",
            ));
        };
        let obj = if body.is_empty() {
            Map::new()
        } else {
            match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(plain_json_error(method, StatusCode::BAD_REQUEST, &msg)),
            }
        };
        let (frame, negotiated_version) = if let Some(agent) = obj.get("agent") {
            let Some(frame) = agent.as_object().filter(|frame| {
                frame
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
            }) else {
                return Some(plain_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "desktop_agent_identity_required",
                ));
            };
            let (supported, active_limit, id_limit) = desktop_poll_contract();
            let version = frame
                .get("protocol_version")
                .filter(|value| !value.is_null());
            if version.is_some_and(|version| version.as_i64() != Some(supported)) {
                return Some(raw_json_response(
                    method,
                    StatusCode::UPGRADE_REQUIRED,
                    &json!({
                        "error": "desktop_protocol_upgrade_required",
                        "supported_protocol_version": supported,
                    }),
                ));
            }
            if version.is_some() {
                let slots = frame.get("execution_slots").and_then(Value::as_u64);
                let valid_ids = frame
                    .get("active_command_ids")
                    .and_then(Value::as_array)
                    .is_some_and(|ids| {
                        ids.len() <= active_limit
                            && ids.iter().all(|id| {
                                id.as_str().is_some_and(|id| {
                                    !id.is_empty() && id.chars().count() <= id_limit
                                })
                            })
                    });
                if slots.is_none() || !valid_ids {
                    return Some(plain_json_error(
                        method,
                        StatusCode::BAD_REQUEST,
                        "desktop_admission_frame_invalid",
                    ));
                }
            }
            (frame, version.map(|_| supported))
        } else {
            if obj
                .get("protocol_version")
                .and_then(Value::as_i64)
                .is_some_and(|version| version < 1)
            {
                return Some(plain_json_error(
                    method,
                    StatusCode::UPGRADE_REQUIRED,
                    "Desktop client protocol upgrade required",
                ));
            }
            (&obj, None)
        };
        let batches = if negotiated_version.is_some() {
            let batch = |field| {
                obj.get(field)
                    .map_or(Some(&[][..]), |value| value.as_array().map(Vec::as_slice))
            };
            let results = batch("results");
            let streams = batch("streams");
            let (Some(results), Some(streams)) = (results, streams) else {
                return Some(plain_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "desktop_delivery_frame_invalid",
                ));
            };
            Some((results, streams))
        } else {
            None
        };
        let now = now_seconds();
        let poll = match super::devices::poll_device(routes, principal, frame, batches, now).await {
            Ok(value) => value,
            Err(_) => {
                return Some(plain_json_error(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Desktop poll could not be processed",
                ));
            }
        };
        if let (Some(version), Some(fingerprint)) = (negotiated_version, &poll.pending_fingerprint)
        {
            return Some(raw_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "protocol_version": version,
                    "server_time": now,
                    "commands": [],
                    "node": {"state": "pending_confirmation", "fingerprint": fingerprint},
                }),
            ));
        }
        routes.note_desktop_poll();
        if let Some(version) = negotiated_version {
            return Some(raw_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "protocol_version": version,
                    "server_time": now,
                    "commands": poll.commands,
                    "manifest_resync_required": poll.manifest_resync_required,
                    "ws_path": super::devices::ws::DESKTOP_WS_PATH,
                }),
            ));
        }
        let node_id = frame
            .get("agent_id")
            .or_else(|| frame.get("node_id"))
            .and_then(Value::as_str)
            .unwrap_or("desktop")
            .to_owned();
        let reply = json!({
            "ok": true,
            "node_id": node_id,
            "commands": [],
            "manifest_resync_required": poll.manifest_resync_required,
            "server_time_ms": now_millis(),
        });
        return Some(raw_json_response(method, StatusCode::OK, &reply));
    }

    // ── Non-v4 Images / Videos / PDF / Doc Parse ──────────────────────
    if matches!(method, &Method::GET | &Method::HEAD) {
        if let Some(raw_fname) = path.strip_prefix("/api/images/") {
            if !raw_fname.contains('/') {
                let fname = percent_decode_segment(raw_fname).unwrap_or_default();
                if !is_safe_filename(&fname) {
                    return Some(plain_json_error(
                        method,
                        StatusCode::BAD_REQUEST,
                        "Invalid filename",
                    ));
                }
                let file = routes.uploads_dir().join("images").join(&fname);
                if !file.is_file() {
                    return Some(plain_json_error(
                        method,
                        StatusCode::NOT_FOUND,
                        "Image not found",
                    ));
                }
                let ct = guess_mime_type(&fname);
                let mut r = serve_conditional_file(
                    method,
                    headers,
                    &file,
                    ct,
                    "private, max-age=3600",
                    &[],
                    "Image not found",
                    path,
                    request_id,
                )
                .await;
                r.headers_mut()
                    .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
                return Some(r);
            }
        }
        if let Some(raw_fname) = path.strip_prefix("/api/videos/") {
            if !raw_fname.contains('/') {
                let fname = percent_decode_segment(raw_fname).unwrap_or_default();
                if !is_safe_filename(&fname) {
                    return Some(plain_json_error(
                        method,
                        StatusCode::BAD_REQUEST,
                        "Invalid filename",
                    ));
                }
                let file = routes.uploads_dir().join("videos").join(&fname);
                if !file.is_file() {
                    return Some(plain_json_error(
                        method,
                        StatusCode::NOT_FOUND,
                        "Video not found",
                    ));
                }
                let ct = guess_mime_type(&fname);
                return Some(
                    serve_conditional_file(
                        method,
                        headers,
                        &file,
                        ct,
                        "private, max-age=3600",
                        &[],
                        "Video not found",
                        path,
                        request_id,
                    )
                    .await,
                );
            }
        }
    }
    if *method == Method::POST && path == "/api/images/upload" {
        if require_owner_id(principal).is_none() {
            return Some(plain_json_error(
                method,
                StatusCode::UNAUTHORIZED,
                "Authentication required",
            ));
        }
        let img_bytes = if headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("multipart/form-data"))
        {
            let parts = match parse_multipart(headers, body) {
                Ok(p) => p,
                Err(_) => {
                    return Some(plain_json_error(
                        method,
                        StatusCode::BAD_REQUEST,
                        "Invalid multipart body",
                    ))
                }
            };
            let Some(fp) = parts
                .into_iter()
                .find(|p| p.name == "file" || p.name == "image")
            else {
                return Some(plain_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "No image file provided",
                ));
            };
            fp.data
        } else {
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(plain_json_error(method, StatusCode::BAD_REQUEST, &msg)),
            };
            let b64 = obj
                .get("data")
                .or_else(|| obj.get("image"))
                .or_else(|| obj.get("base64"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match decode_base64_flex(b64) {
                Ok(b) => b,
                Err(e) => return Some(plain_json_error(method, StatusCode::BAD_REQUEST, e)),
            }
        };
        let Some((ext, mime)) = sniff_safe_image(&img_bytes) else {
            return Some(plain_json_error(
                method,
                StatusCode::BAD_REQUEST,
                "Unsupported or unsafe image format (PNG, JPEG, WEBP, GIF only)",
            ));
        };
        let filename = format!(
            "img_{}_{}{ext}",
            now_millis(),
            random_hex(6).unwrap_or_else(|_| "0".to_owned())
        );
        let dir = routes.uploads_dir().join("images");
        let target = dir.join(&filename);
        let len = img_bytes.len();
        let write_res = crate::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&dir)?;
            write_new_private_file(&target, &img_bytes)?;
            Ok(())
        })
        .await;
        return match write_res {
            Ok(Ok(())) => Some(raw_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "filename": filename,
                    "url": format!("/api/images/{filename}"),
                    "mime_type": mime,
                    "size_bytes": len,
                }),
            )),
            _ => Some(plain_json_error(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to save image",
            )),
        };
    }
    if *method == Method::POST && path == "/api/pdf/parse" {
        if require_owner_id(principal).is_none() {
            return Some(plain_json_error(
                method,
                StatusCode::UNAUTHORIZED,
                "Authentication required",
            ));
        }
        let parts = match parse_multipart(headers, body) {
            Ok(p) => p,
            Err(_) => {
                return Some(plain_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "No PDF file provided",
                ))
            }
        };
        let Some(fp) = parts.into_iter().find(|p| p.name == "file") else {
            return Some(plain_json_error(
                method,
                StatusCode::BAD_REQUEST,
                "No PDF file provided",
            ));
        };
        if !fp.data.starts_with(b"%PDF-") {
            return Some(plain_json_error(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid PDF file",
            ));
        }
        let filename = fp.filename.unwrap_or_else(|| "document.pdf".to_owned());
        let (pages, text) = inspect_pdf_bytes(&fp.data);
        return Some(raw_json_response(
            method,
            StatusCode::OK,
            &json!({
                "ok": true,
                "filename": filename,
                "pages": pages,
                "text": text,
                "text_chars": text.len(),
                "method": "native_pdf_parser",
            }),
        ));
    }
    if *method == Method::POST && path == "/api/pdf/vlm-parse" {
        let Some(owner_id) = require_owner_id(principal) else {
            return Some(plain_json_error(
                method,
                StatusCode::UNAUTHORIZED,
                "Authentication required",
            ));
        };
        let (filename, pdf_bytes) = if headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("multipart/form-data"))
        {
            let parts = match parse_multipart(headers, body) {
                Ok(p) => p,
                Err(_) => {
                    return Some(plain_json_error(
                        method,
                        StatusCode::BAD_REQUEST,
                        "No PDF file provided",
                    ))
                }
            };
            let Some(fp) = parts.into_iter().find(|p| p.name == "file") else {
                return Some(plain_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "No PDF file provided",
                ));
            };
            (
                fp.filename.unwrap_or_else(|| "document.pdf".to_owned()),
                fp.data,
            )
        } else {
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(plain_json_error(method, StatusCode::BAD_REQUEST, &msg)),
            };
            let fname = obj
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if !is_safe_filename(&fname) {
                return Some(plain_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "filename is required",
                ));
            }
            let p = routes.uploads_dir().join("papers").join(&fname);
            let bytes = crate::spawn_blocking(move || {
                read_regular_nofollow_bounded(&p, MAX_PDF_DOWNLOAD_BYTES).unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            (fname, bytes)
        };
        let (pages, text) = if pdf_bytes.starts_with(b"%PDF-") {
            crate::spawn_blocking(move || inspect_pdf_bytes(&pdf_bytes))
                .await
                .unwrap_or_else(|_| (0, String::new()))
        } else {
            (0, String::new())
        };
        let task_id = format!(
            "vlm_{}",
            random_hex(8).unwrap_or_else(|_| format!("{}", now_millis()))
        );
        if let Err(err) = persist_and_register_vlm_task(
            routes,
            task_id.clone(),
            owner_id,
            filename.clone(),
            "done".to_owned(),
            pages,
            text,
            now_seconds(),
        )
        .await
        {
            return Some(plain_json_error(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Failed to persist VLM parse result: {err}"),
            ));
        }
        return Some(raw_json_response(
            method,
            StatusCode::OK,
            &json!({
                "ok": true,
                "task_id": task_id,
                "filename": filename,
                "status": "done",
                "pages": pages,
            }),
        ));
    }
    if *method == Method::POST && path == "/api/doc/parse" {
        if require_owner_id(principal).is_none() {
            return Some(plain_json_error(
                method,
                StatusCode::UNAUTHORIZED,
                "Authentication required",
            ));
        }
        let parts = match parse_multipart(headers, body) {
            Ok(p) => p,
            Err(_) => {
                return Some(plain_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "No document file provided",
                ))
            }
        };
        let Some(fp) = parts.into_iter().find(|p| p.name == "file") else {
            return Some(plain_json_error(
                method,
                StatusCode::BAD_REQUEST,
                "No document file provided",
            ));
        };
        let filename = fp.filename.unwrap_or_else(|| "document.txt".to_owned());
        let lower = filename.to_ascii_lowercase();
        let (text, pages, parse_method) = if lower.ends_with(".pdf")
            && fp.data.starts_with(b"%PDF-")
        {
            let (p, t) = inspect_pdf_bytes(&fp.data);
            (t, p, "native_pdf")
        } else if lower.ends_with(".docx") || lower.ends_with(".pptx") || lower.ends_with(".xlsx") {
            let extracted = if lower.ends_with(".docx") {
                extract_word_document_text(Cursor::new(&fp.data), MAX_OFFICE_XML_MEMBER_BYTES)
                    .ok()
                    .filter(|text| !text.is_empty())
            } else {
                extract_ooxml_text(&fp.data)
            };
            match extracted {
                Some(t) => (t, 1, "native_ooxml"),
                None => {
                    return Some(plain_json_error(
                        method,
                        StatusCode::BAD_REQUEST,
                        "Unable to parse OOXML archive",
                    ))
                }
            }
        } else {
            (
                String::from_utf8_lossy(&fp.data).into_owned(),
                1,
                "native_text",
            )
        };
        return Some(raw_json_response(
            method,
            StatusCode::OK,
            &json!({
                "ok": true,
                "filename": filename,
                "pages": pages,
                "text": text,
                "text_chars": text.len(),
                "method": parse_method,
            }),
        ));
    }

    // ── Legacy OAuth flows (/api/oauth/*) ─────────────────────────────
    match path {
        "/api/oauth/login" if matches!(method, &Method::GET | &Method::POST) => {
            let Some(owner_id) = require_owner_id(principal) else {
                return Some(plain_json_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "Authentication required",
                ));
            };
            let Some(auth_ctx) = principal else {
                return Some(plain_json_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "Authentication required",
                ));
            };
            let (provider, reuse_only, redirect_mode) =
                if *method == Method::POST && !body.is_empty() {
                    let m = parse_json_body(body, headers, true, false, None).unwrap_or_default();
                    (
                        m.get("provider")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_owned(),
                        m.get("reuse_only")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        m.get("redirect_mode")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned),
                    )
                } else {
                    (
                        query_param(query, "provider").unwrap_or_default(),
                        query_param(query, "reuse_only")
                            .is_some_and(|v| matches!(v.as_str(), "1" | "true")),
                        query_param(query, "redirect_mode").filter(|s| !s.is_empty()),
                    )
                };
            if !matches!(provider.as_str(), "claude" | "codex" | "kimi") {
                return Some(plain_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "provider must be claude, codex, or kimi",
                ));
            }
            let tenant_id = tenant_id_str(principal);
            if provider == "codex" && reuse_only {
                let res = super::oauth_flow::reuse_local_codex_login(
                    routes, owner_id, &tenant_id, auth_ctx,
                )
                .await;
                return Some(match res {
                    Ok(val) => raw_json_response(method, StatusCode::OK, &val),
                    Err((status, val)) => raw_json_response(method, status, &val),
                });
            }
            if provider == "kimi" {
                return Some(plain_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "Use Kimi Code API key under Settings -> Subscriptions",
                ));
            }
            let started = match super::oauth_flow::start_browser_login(
                routes,
                owner_id,
                &provider,
                redirect_mode.as_deref(),
                None,
                false,
            )
            .await
            {
                Ok(val) => val,
                Err((status, val)) => return Some(raw_json_response(method, status, &val)),
            };
            if *method == Method::GET && query_param(query, "redirect").as_deref() == Some("1") {
                let mut resp = Response::new(full_body(Bytes::new()));
                *resp.status_mut() = StatusCode::FOUND;
                resp.headers_mut()
                    .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
                if let Some(url) = started["auth_url"].as_str() {
                    if let Ok(hv) = HeaderValue::from_str(url) {
                        resp.headers_mut().insert(LOCATION, hv);
                    }
                }
                return Some(resp);
            }
            return Some(raw_json_response(method, StatusCode::OK, &started));
        }
        "/api/oauth/callback" if matches!(method, &Method::GET | &Method::POST) => {
            let Some(owner_id) = require_owner_id(principal) else {
                return Some(plain_json_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "Authentication required",
                ));
            };
            let Some(auth_ctx) = principal else {
                return Some(plain_json_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "Authentication required",
                ));
            };
            let (provider, code, state, manual, flow_id) =
                if *method == Method::POST && !body.is_empty() {
                    let m = parse_json_body(body, headers, true, false, None).unwrap_or_default();
                    (
                        m.get("provider")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_owned(),
                        m.get("code")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        m.get("state")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        m.get("manual").and_then(Value::as_bool).unwrap_or(false),
                        m.get("flow_id").and_then(Value::as_str).map(str::to_owned),
                    )
                } else {
                    (
                        query_param(query, "provider").unwrap_or_default(),
                        query_param(query, "code").unwrap_or_default(),
                        query_param(query, "state").unwrap_or_default(),
                        query_param(query, "manual")
                            .is_some_and(|v| matches!(v.as_str(), "1" | "true")),
                        query_param(query, "flow_id"),
                    )
                };
            if code.trim().is_empty() {
                return Some(plain_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "Missing OAuth authorization code",
                ));
            }
            let tenant_id = tenant_id_str(principal);
            let res = super::oauth_flow::complete_callback(
                routes,
                owner_id,
                &tenant_id,
                auth_ctx,
                &provider,
                &code,
                &state,
                manual,
                flow_id.as_deref(),
            )
            .await;
            return Some(match res {
                Ok(val) => raw_json_response(method, StatusCode::OK, &val),
                Err((status, val)) => raw_json_response(method, status, &val),
            });
        }
        "/api/oauth/logout" if matches!(method, &Method::GET | &Method::POST) => {
            let Some(owner_id) = require_owner_id(principal) else {
                return Some(plain_json_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "Authentication required",
                ));
            };
            let provider = if *method == Method::POST && !body.is_empty() {
                parse_json_body(body, headers, true, false, None)
                    .ok()
                    .and_then(|m| m.get("provider").and_then(Value::as_str).map(str::to_owned))
                    .unwrap_or_default()
            } else {
                query_param(query, "provider").unwrap_or_default()
            };
            if !matches!(provider.as_str(), "claude" | "codex" | "kimi") {
                return Some(plain_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "provider must be claude, codex, or kimi",
                ));
            }
            if provider == "codex" {
                let Some(ctx) = principal else {
                    return Some(plain_json_error(
                        method,
                        StatusCode::UNAUTHORIZED,
                        "Authentication required",
                    ));
                };
                if *method != Method::POST {
                    return Some(plain_json_error(
                        method,
                        StatusCode::METHOD_NOT_ALLOWED,
                        "Send Codex logout as POST",
                    ));
                }
                if !super::oauth::can_use_host_oauth_files(routes, ctx)
                    || !super::oauth_ext::is_human_ui_provenance(ctx, headers, query, owner_id)
                {
                    return Some(plain_json_error(
                        method,
                        StatusCode::FORBIDDEN,
                        "Sign out of Codex from your own Settings page",
                    ));
                }
                if let Err(error) = super::oauth_device::logout(routes, owner_id).await {
                    return Some(plain_json_error(method, error.status, error.message));
                }
                return Some(raw_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"ok":true,"provider":provider,"logged_out":true}),
                ));
            }
            routes.oauth_flows.cancel(owner_id, &provider);
            routes.oauth_live_quota.invalidate(owner_id, &provider);
            if let Some(ctx) = principal {
                if super::oauth::can_use_host_oauth_files(routes, ctx) {
                    let path = routes
                        .config_dir()
                        .join("oauth")
                        .join(format!("{provider}.json"));
                    let _ = tokio::fs::remove_file(path).await;
                }
            }
            let tenant_id = tenant_id_str(principal);
            let secret_ref = super::oauth_ext::oauth_token_secret_reference(&provider);
            let mut del = super::model_routing::model_routing_boundary(owner_id, &tenant_id);
            del.insert("secret_reference".to_owned(), Value::String(secret_ref));
            let suffix = random_hex(12).unwrap_or_else(|_| "0".to_owned());
            if let Err(err) = routes
                .command(
                    "model_routing.secret.delete",
                    del,
                    Some(format!("oauth.token.delete:{owner_id}:{provider}:{suffix}")),
                )
                .await
            {
                return Some(plain_json_error(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    &err.message,
                ));
            }
            super::fernet::mark_model_routing_secrets_changed_async(&routes.config_dir(), owner_id)
                .await;
            routes.notify_model_routing_changed(owner_id);
            return Some(raw_json_response(
                method,
                StatusCode::OK,
                &json!({ "ok": true, "provider": provider, "logged_out": true }),
            ));
        }
        "/api/oauth/store-token" if *method == Method::POST => {
            let Some(owner_id) = require_owner_id(principal) else {
                return Some(plain_json_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "Authentication required",
                ));
            };
            let Some(auth_ctx) = principal else {
                return Some(plain_json_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "Authentication required",
                ));
            };
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(plain_json_error(method, StatusCode::BAD_REQUEST, &msg)),
            };
            let provider = obj
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !matches!(provider, "claude" | "codex" | "kimi") {
                return Some(plain_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "provider must be claude, codex, or kimi",
                ));
            }
            // Accept both browser-exchange `{ provider, token: { access_token, ... } }`
            // and direct `{ provider, access_token, refresh_token }` or `{ provider, token: "..." }`.
            let payload: Value = if let Some(tok_obj) = obj.get("token").and_then(Value::as_object)
            {
                Value::Object(tok_obj.clone())
            } else {
                let access_token = obj
                    .get("access_token")
                    .or_else(|| obj.get("token"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if access_token.is_empty() {
                    return Some(plain_json_error(
                        method,
                        StatusCode::BAD_REQUEST,
                        "access_token is required",
                    ));
                }
                let mut m = obj.clone();
                m.insert(
                    "access_token".to_owned(),
                    Value::String(access_token.to_owned()),
                );
                Value::Object(m)
            };
            let tenant_id = tenant_id_str(principal);
            let res = super::oauth_flow::persist_exchanged_token(
                routes,
                owner_id,
                &tenant_id,
                auth_ctx,
                provider,
                &payload,
                obj.get("token").is_some_and(Value::is_object),
                200,
                None,
                false,
            )
            .await;
            return Some(match res {
                Ok(val) => raw_json_response(method, StatusCode::OK, &val),
                Err((status, val)) => raw_json_response(method, status, &val),
            });
        }
        _ => {}
    }

    // ── Push non-WS / Debug / Front-Door Bridge ───────────────────────
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/push") => {
            // Live WebSocket upgrades are intercepted by `PushFrontDoor` in `FrontHost::handle`.
            // Non-upgrade HTTP requests receive an explicit 426 Upgrade Required.
            return Some(plain_json_error(
                method,
                StatusCode::UPGRADE_REQUIRED,
                "WebSocket upgrade required on /api/push",
            ));
        }
        (&Method::POST, "/api/push/debug/presence") => {
            let enabled = std::env::var("TOFU_PRESENCE_DEBUG").ok().is_some_and(|v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            });
            if !enabled {
                return Some(plain_json_error(
                    method,
                    StatusCode::FORBIDDEN,
                    "Presence debug endpoint is disabled",
                ));
            }
            if require_owner_id(principal).is_none() {
                return Some(plain_json_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "Authentication required",
                ));
            }
            return Some(raw_json_response(
                method,
                StatusCode::OK,
                &json!({ "ok": true, "debug": true, "ts": now_millis() }),
            ));
        }
        (&Method::GET | &Method::HEAD, "/api/push/front-door-bridge") => {
            // Internal bridge endpoint: requires valid X-Bridge-Secret.
            let expected = std::env::var("TOFU_PUSH_SECRET").unwrap_or_default();
            let got = headers
                .get("x-bridge-secret")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if expected.is_empty() || got != expected {
                return Some(plain_json_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "Unauthorized bridge request",
                ));
            }
            return Some(plain_json_error(
                method,
                StatusCode::UPGRADE_REQUIRED,
                "WebSocket upgrade required",
            ));
        }
        _ => {}
    }

    // ── Response Assets & Surfaces ────────────────────────────────────
    if matches!(method, &Method::GET | &Method::HEAD) {
        if matches!(
            path,
            "/api/response-surfaces/providers" | "/api/response-surfaces/resources"
        ) {
            return Some(
                super::response_surfaces::handle(routes, method, path, query, principal).await,
            );
        }
        if let Some(raw_art_id) = path.strip_prefix("/api/response-assets/artifacts/") {
            if !raw_art_id.is_empty() && !raw_art_id.contains('/') {
                let id = percent_decode_segment(raw_art_id).unwrap_or_default();
                return Some(handle_response_artifact(routes, method, &id, query, principal).await);
            }
        }
        if let Some(raw_asset_id) = path.strip_prefix("/api/response-assets/") {
            if !raw_asset_id.is_empty() && !raw_asset_id.contains('/') {
                let Some(owner_id) = require_owner_id(principal) else {
                    return Some(plain_json_error(
                        method,
                        StatusCode::UNAUTHORIZED,
                        "Authentication required",
                    ));
                };
                let asset_id = percent_decode_segment(raw_asset_id).unwrap_or_default();
                if !is_safe_filename(&asset_id) {
                    return Some(plain_json_error(
                        method,
                        StatusCode::BAD_REQUEST,
                        "Invalid asset id",
                    ));
                }
                let file = routes
                    .data_dir()
                    .join("knowledge-files")
                    .join(owner_id.to_string())
                    .join("assets")
                    .join(&asset_id);
                let Some(ct) = probe_response_asset_content_type(&file, &asset_id).await else {
                    return Some(plain_json_error(
                        method,
                        StatusCode::NOT_FOUND,
                        "Response asset not found",
                    ));
                };
                return Some(
                    serve_conditional_file(
                        method,
                        headers,
                        &file,
                        ct,
                        "private, max-age=3600",
                        &[],
                        "Response asset not found",
                        path,
                        request_id,
                    )
                    .await,
                );
            }
        }
    }

    // ── Translate PPTX non-v4 ─────────────────────────────────────────
    if *method == Method::POST && path == "/api/translate/pptx" {
        if require_owner_id(principal).is_none() {
            return Some(plain_json_error(
                method,
                StatusCode::UNAUTHORIZED,
                "Authentication required",
            ));
        }
        let parts = match parse_multipart(headers, body) {
            Ok(p) => p,
            Err(_) => {
                return Some(plain_json_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "No PPTX file provided",
                ))
            }
        };
        let Some(fp) = parts.iter().find(|p| p.name == "file") else {
            return Some(plain_json_error(
                method,
                StatusCode::BAD_REQUEST,
                "No PPTX file provided",
            ));
        };
        let filename = fp
            .filename
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("presentation.pptx");
        if !filename.to_ascii_lowercase().ends_with(".pptx") {
            return Some(plain_json_error(
                method,
                StatusCode::BAD_REQUEST,
                "Only .pptx files are supported",
            ));
        }
        if parse_zip_directory(&fp.data, 4096, 8 * 1024 * 1024).is_err() {
            return Some(plain_json_error(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid PPTX archive",
            ));
        }
        let out_name = format!(
            "translated_{}_{}.pptx",
            now_millis(),
            random_hex(6).unwrap_or_else(|_| "0".to_owned())
        );
        let dir = routes.data_dir().join("translated_pptx");
        let target = dir.join(&out_name);
        let index_path = dir.join("index.json");
        let out_name_for_index = out_name.clone();
        let data = fp.data.clone();
        let write_res = crate::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&dir)?;
            write_new_private_file(&target, &data)?;
            let _ = update_json_file_atomic::<_, (), String>(
                &index_path,
                json!({}),
                false,
                |mut root| {
                    if let Some(m) = root.as_object_mut() {
                        m.insert(
                            out_name_for_index.clone(),
                            json!({ "created_at": now_seconds() }),
                        );
                    }
                    Ok((Some(root), ()))
                },
            );
            Ok(())
        })
        .await;
        return match write_res {
            Ok(Ok(())) => Some(raw_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "filename": out_name,
                    "download_url": format!("/api/translate/pptx/download/{out_name}"),
                }),
            )),
            _ => Some(plain_json_error(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to save translated PPTX",
            )),
        };
    }
    if matches!(method, &Method::GET | &Method::HEAD) {
        if let Some(raw_fname) = path.strip_prefix("/api/translate/pptx/download/") {
            if !raw_fname.contains('/') {
                if require_owner_id(principal).is_none() {
                    return Some(plain_json_error(
                        method,
                        StatusCode::UNAUTHORIZED,
                        "Authentication required",
                    ));
                }
                let fname = percent_decode_segment(raw_fname).unwrap_or_default();
                if !is_safe_filename(&fname) || !fname.ends_with(".pptx") {
                    return Some(plain_json_error(
                        method,
                        StatusCode::BAD_REQUEST,
                        "Invalid filename",
                    ));
                }
                let file = routes.data_dir().join("translated_pptx").join(&fname);
                if !file.is_file() {
                    return Some(plain_json_error(
                        method,
                        StatusCode::NOT_FOUND,
                        "Translated PPTX not found",
                    ));
                }
                let cd = [(CONTENT_DISPOSITION, attachment_content_disposition(&fname))];
                return Some(
                    serve_conditional_file(
                        method,
                        headers,
                        &file,
                        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                        "private, no-store",
                        &cd,
                        "Translated PPTX not found",
                        path,
                        request_id,
                    )
                    .await,
                );
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http_body_util::BodyExt;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    struct NoopStore;

    impl ApiStoragePort for NoopStore {
        fn query(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }

        fn command(
            &self,
            _op: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    fn test_routes() -> Arc<NativeRoutes> {
        NativeRoutes::with_store(Arc::new(NoopStore))
    }

    fn bridge_principal(owner_id: i64, tenant_id: Option<&str>) -> AuthContext {
        AuthContext {
            key_id: format!("k-{owner_id}"),
            name: format!("user-{owner_id}"),
            scopes: BTreeSet::from(["agents:bridge".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: tenant_id.is_none(),
            owner_user_id: Some(owner_id),
            account_user_id: format!("acct-{owner_id}"),
            tenant_id: tenant_id.map(str::to_owned),
        }
    }

    async fn call_transfer(
        routes: &NativeRoutes,
        method: Method,
        path: &str,
        body: &[u8],
        principal: &AuthContext,
    ) -> Option<(StatusCode, HeaderMap, Value)> {
        let mut headers = HeaderMap::new();
        if method == Method::POST && !body.is_empty() {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        let resp = handle(
            routes,
            &method,
            path,
            None,
            &headers,
            body,
            Some(principal),
            "req-ft",
        )
        .await?;
        let status = resp.status();
        let resp_headers = resp.headers().clone();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Some((status, resp_headers, json))
    }

    fn chunk_count_in_map(tid: &str, tenant: &str, owner: i64) -> Option<usize> {
        let guard = browser_transfers().lock().unwrap();
        guard
            .entries
            .get(&(tenant.to_owned(), owner, tid.to_owned()))
            .map(|s| s.chunks.len())
    }

    #[tokio::test]
    async fn browser_transfer_start_does_not_overwrite_other_owner() {
        let routes = test_routes();
        let user_a = bridge_principal(7001, Some("t-iso"));
        let user_b = bridge_principal(7002, Some("t-iso"));
        let tid = "ft-cross-owner-iso";

        let (st, _, _) = call_transfer(
            &routes,
            Method::POST,
            &format!("/api/browser/file-transfers/{tid}/start"),
            br#"{"filename":"a.bin","total_chunks":1}"#,
            &user_a,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);

        let (st, _, _) = call_transfer(
            &routes,
            Method::PUT,
            &format!("/api/browser/file-transfers/{tid}/chunks/0"),
            b"secret-a",
            &user_a,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);

        // User B starting the same transfer id must NOT overwrite User A's transfer.
        let (st, _, _) = call_transfer(
            &routes,
            Method::POST,
            &format!("/api/browser/file-transfers/{tid}/start"),
            br#"{"filename":"b.bin","total_chunks":1}"#,
            &user_b,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);

        let (st, _, body_a) = call_transfer(
            &routes,
            Method::POST,
            &format!("/api/browser/file-transfers/{tid}/complete"),
            b"",
            &user_a,
        )
        .await
        .unwrap();
        assert_eq!(
            st,
            StatusCode::OK,
            "User A's transfer was overwritten: {body_a}"
        );
        assert_eq!(body_a["filename"], "a.bin");
        assert_eq!(body_a["size_bytes"], 8);
    }

    #[tokio::test]
    async fn browser_transfer_isolates_same_owner_across_tenants() {
        let routes = test_routes();
        let tenant_a = bridge_principal(7010, Some("tenant-alpha"));
        let tenant_b = bridge_principal(7010, Some("tenant-beta"));
        let tid = "ft-cross-tenant-iso";

        let (st, _, _) = call_transfer(
            &routes,
            Method::POST,
            &format!("/api/browser/file-transfers/{tid}/start"),
            br#"{"filename":"alpha.bin"}"#,
            &tenant_a,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);

        let (st, _, _) = call_transfer(
            &routes,
            Method::PUT,
            &format!("/api/browser/file-transfers/{tid}/chunks/0"),
            b"alpha",
            &tenant_a,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);

        let (st, _, _) = call_transfer(
            &routes,
            Method::POST,
            &format!("/api/browser/file-transfers/{tid}/start"),
            br#"{"filename":"beta.bin"}"#,
            &tenant_b,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);

        let (st, _, body_a) = call_transfer(
            &routes,
            Method::POST,
            &format!("/api/browser/file-transfers/{tid}/complete"),
            b"",
            &tenant_a,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK, "{body_a}");
        assert_eq!(body_a["filename"], "alpha.bin");
        assert_eq!(body_a["size_bytes"], 5);
    }

    #[tokio::test]
    async fn browser_transfer_rejects_invalid_transfer_ids_on_all_endpoints() {
        let routes = test_routes();
        let user = bridge_principal(7020, Some("t-val"));
        let too_long = "a".repeat(129);
        let bad_ids = [
            "", "a%2Fb", "a%5Cb", "a..b", "a%0Ab", "a%00b", "bad%ZZ", &too_long,
        ];

        for bad in bad_ids {
            for (method, path) in [
                (
                    Method::POST,
                    format!("/api/browser/file-transfers/{bad}/start"),
                ),
                (
                    Method::PUT,
                    format!("/api/browser/file-transfers/{bad}/chunks/0"),
                ),
                (
                    Method::POST,
                    format!("/api/browser/file-transfers/{bad}/complete"),
                ),
                (Method::DELETE, format!("/api/browser/file-transfers/{bad}")),
            ] {
                let res = call_transfer(&routes, method.clone(), &path, b"", &user).await;
                assert_eq!(
                    res.as_ref().map(|(s, _, _)| *s),
                    Some(StatusCode::BAD_REQUEST),
                    "expected 400 for {method} {path}, got {res:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn browser_transfer_enforces_chunk_bounds_completion_and_drops_chunks() {
        let routes = test_routes();
        let user = bridge_principal(7030, Some("t-mem"));
        let tid = "ft-lifecycle-mem";

        let (st, headers, _) = call_transfer(
            &routes,
            Method::POST,
            &format!("/api/browser/file-transfers/{tid}/start"),
            br#"{"filename":"doc.bin","total_chunks":2}"#,
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);
        let cc = headers
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            cc.contains("private") && cc.contains("no-store"),
            "cc={cc:?}"
        );

        // Duplicate active start by same owner returns 409.
        let (st, _, _) = call_transfer(
            &routes,
            Method::POST,
            &format!("/api/browser/file-transfers/{tid}/start"),
            br#"{"filename":"doc.bin","total_chunks":2}"#,
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::CONFLICT);

        // seq >= total_chunks returns 400.
        let (st, _, _) = call_transfer(
            &routes,
            Method::PUT,
            &format!("/api/browser/file-transfers/{tid}/chunks/2"),
            b"bad",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // Overwriting seq 0 updates total bytes accurately.
        let (st, _, _) = call_transfer(
            &routes,
            Method::PUT,
            &format!("/api/browser/file-transfers/{tid}/chunks/0"),
            b"hello",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);
        let (st, _, _) = call_transfer(
            &routes,
            Method::PUT,
            &format!("/api/browser/file-transfers/{tid}/chunks/0"),
            b"hi",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);
        let (st, _, _) = call_transfer(
            &routes,
            Method::PUT,
            &format!("/api/browser/file-transfers/{tid}/chunks/1"),
            b"world",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);

        let (st, _, done) = call_transfer(
            &routes,
            Method::POST,
            &format!("/api/browser/file-transfers/{tid}/complete"),
            b"",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK, "{done}");
        assert_eq!(done["chunks"], 2);
        assert_eq!(done["size_bytes"], 7);

        // Chunks must be immediately dropped on complete while summary remains accurate.
        assert_eq!(chunk_count_in_map(tid, "t-mem", 7030), Some(0));

        // Repeat complete keeps accurate counts (idempotent retry).
        let (st, _, done_again) = call_transfer(
            &routes,
            Method::POST,
            &format!("/api/browser/file-transfers/{tid}/complete"),
            b"",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK, "{done_again}");
        assert_eq!(done_again["chunks"], 2);
        assert_eq!(done_again["size_bytes"], 7);

        // PUT after complete returns 409.
        let (st, _, _) = call_transfer(
            &routes,
            Method::PUT,
            &format!("/api/browser/file-transfers/{tid}/chunks/0"),
            b"late",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::CONFLICT);

        // DELETE removes completed summary metadata; second DELETE is 404.
        let (st, _, deleted) = call_transfer(
            &routes,
            Method::DELETE,
            &format!("/api/browser/file-transfers/{tid}"),
            b"",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK, "{deleted}");
        assert_eq!(deleted["deleted"], true);
        let (st, _, _) = call_transfer(
            &routes,
            Method::DELETE,
            &format!("/api/browser/file-transfers/{tid}"),
            b"",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn browser_transfer_enforces_byte_cap_on_chunk_insert_and_overwrite() {
        let routes = test_routes();
        let user = bridge_principal(7040, Some("t-cap"));
        let tid = "ft-byte-cap";
        let max_bytes = routes.max_mutation_body_bytes(
            &Method::PUT,
            &format!("/api/browser/file-transfers/{tid}/chunks/0"),
        );

        let (st, _, _) = call_transfer(
            &routes,
            Method::POST,
            &format!("/api/browser/file-transfers/{tid}/start"),
            br#"{"filename":"big.bin"}"#,
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);

        // Seed total_bytes near the cap without allocating 32 MiB in the unit test.
        {
            let mut guard = browser_transfers().lock().unwrap();
            let state = guard
                .entries
                .get_mut(&("t-cap".to_owned(), 7040, tid.to_owned()))
                .unwrap();
            state.total_bytes = max_bytes - 2;
        }

        let (st, _, _) = call_transfer(
            &routes,
            Method::PUT,
            &format!("/api/browser/file-transfers/{tid}/chunks/1"),
            b"abc",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);

        // Exact-fit insert succeeds.
        let (st, _, _) = call_transfer(
            &routes,
            Method::PUT,
            &format!("/api/browser/file-transfers/{tid}/chunks/1"),
            b"ab",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);

        // Same-size overwrite succeeds; +1 byte overwrite fails with 413 without mutating state.
        let (st, _, _) = call_transfer(
            &routes,
            Method::PUT,
            &format!("/api/browser/file-transfers/{tid}/chunks/1"),
            b"xy",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);
        let (st, _, _) = call_transfer(
            &routes,
            Method::PUT,
            &format!("/api/browser/file-transfers/{tid}/chunks/1"),
            b"xyz",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);

        let (st, _, _) = call_transfer(
            &routes,
            Method::DELETE,
            &format!("/api/browser/file-transfers/{tid}"),
            b"",
            &user,
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::OK);
    }

    #[test]
    fn browser_transfer_store_prunes_expired_and_evicts_completed_first() {
        let mut store = BrowserTransferStore::default();
        let now = Instant::now();
        let make = |completed: bool, at: Instant, seq: u64| FileTransferState {
            filename: "f.bin".into(),
            mime_type: "application/octet-stream".into(),
            total_chunks: None,
            chunks: HashMap::new(),
            chunk_count: 0,
            total_bytes: 0,
            completed,
            updated_at: at,
            completed_at: completed.then_some(at),
            last_seq: seq,
        };

        // Insert active entries, plus one newer completed entry to fill the cap.
        for i in 0..(BROWSER_TRANSFER_RETENTION_CAP - 1) {
            let seq = store.alloc_seq();
            store.entries.insert(
                ("t".into(), 1, format!("active-{i}")),
                make(false, now, seq),
            );
        }
        let completed_seq = store.alloc_seq();
        store.entries.insert(
            ("t".into(), 1, "done-newest".into()),
            make(true, now, completed_seq),
        );
        assert_eq!(store.entries.len(), BROWSER_TRANSFER_RETENTION_CAP);

        let incoming = ("t".into(), 1, "new-entry".into());
        store.evict_for_insert(&incoming, now);
        assert!(!store
            .entries
            .contains_key(&("t".into(), 1, "done-newest".into())));
        assert!(store
            .entries
            .contains_key(&("t".into(), 1, "active-0".into())));

        // When all remaining entries expire at `now + BROWSER_TRANSFER_TTL`, pruning clears them.
        store.prune_expired(now + BROWSER_TRANSFER_TTL);
        assert!(store.entries.is_empty());
    }

    #[tokio::test]
    async fn oauth_login_redirect_sets_no_store_and_preserves_location() {
        let routes = test_routes();
        let user = bridge_principal(1, Some("default"));
        let resp = handle(
            &routes,
            &Method::GET,
            "/api/oauth/login",
            Some("provider=codex&redirect_mode=manual&redirect=1"),
            &HeaderMap::new(),
            b"",
            Some(&user),
            "req-oauth-redirect",
        )
        .await
        .expect("oauth login route handled");
        assert_eq!(resp.status(), StatusCode::FOUND);
        let location = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .expect("location header present");
        assert!(
            location.starts_with("https://") && location.contains("state="),
            "unexpected OAuth redirect location: {location}"
        );
        let cache_control = resp
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok());
        assert_eq!(cache_control, Some("no-store"));
    }

    #[tokio::test]
    async fn non_v4_pdf_asset_and_private_writes_enforce_nofollow_create_new_and_bounds() {
        use std::io::Write as _;

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let uploads_dir = tmp.path().join("uploads");
        let papers_dir = uploads_dir.join("papers");
        let assets_dir = data_dir.join("knowledge-files/7/assets");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&papers_dir).unwrap();
        std::fs::create_dir_all(&assets_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let routes = test_routes()
            .with_data_dir(&data_dir)
            .with_uploads_dir(&uploads_dir);
        let owner = bridge_principal(7, Some("default"));
        let other = bridge_principal(8, Some("default"));
        let mut json_hdr = HeaderMap::new();
        json_hdr.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        // 1. /api/pdf/vlm-parse filename read: regular PDF parses; symlink, oversize, and FIFO yield 0 pages.
        let sample_pdf = b"%PDF-1.4\n1 0 obj<</Type/Page>>endobj\n";
        std::fs::write(papers_dir.join("ok.pdf"), sample_pdf).unwrap();
        let outside_pdf = outside.join("secret.pdf");
        std::fs::write(&outside_pdf, sample_pdf).unwrap();
        let big_pdf = papers_dir.join("big.pdf");
        {
            let mut f = std::fs::File::create(&big_pdf).unwrap();
            f.write_all(sample_pdf).unwrap();
            f.set_len(crate::routes::paper_pipeline::MAX_PDF_DOWNLOAD_BYTES as u64 + 1)
                .unwrap();
        }
        let call_vlm = |fname: &str| {
            let routes = Arc::clone(&routes);
            let owner = owner.clone();
            let hdr = json_hdr.clone();
            let body = serde_json::to_vec(&json!({ "filename": fname })).unwrap();
            async move {
                let resp = handle(
                    &routes,
                    &Method::POST,
                    "/api/pdf/vlm-parse",
                    None,
                    &hdr,
                    &body,
                    Some(&owner),
                    "req-vlm",
                )
                .await
                .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let raw = resp.into_body().collect().await.unwrap().to_bytes();
                serde_json::from_slice::<Value>(&raw).unwrap()
            }
        };
        assert_eq!(call_vlm("ok.pdf").await["pages"], json!(1));
        assert_eq!(call_vlm("missing.pdf").await["pages"], json!(0));
        assert_eq!(call_vlm("big.pdf").await["pages"], json!(0));

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_pdf, papers_dir.join("link.pdf")).unwrap();
            assert_eq!(call_vlm("link.pdf").await["pages"], json!(0));

            let fifo_pdf = papers_dir.join("pipe.pdf");
            crate::test_fs_helpers::make_fifo(&fifo_pdf);
            let res = crate::test_fs_helpers::run_async_no_fifo_block(
                &fifo_pdf,
                false,
                "vlm-parse FIFO",
                call_vlm("pipe.pdf"),
            )
            .await;
            assert_eq!(res["pages"], json!(0));
        }

        // 2. response-assets magic sniffing & owner scoping: regular extensionless PNG sniffed; symlink & FIFO rejected.
        let png_bytes = b"\x89PNG\r\n\x1a\n0000IHDR";
        let ok_asset = assets_dir.join("imgblob");
        std::fs::write(&ok_asset, png_bytes).unwrap();
        assert_eq!(
            probe_response_asset_content_type(&ok_asset, "imgblob").await,
            Some("image/png")
        );
        assert_eq!(
            probe_response_asset_content_type(&assets_dir.join("absent"), "absent").await,
            None
        );
        let resp_other = handle(
            &routes,
            &Method::GET,
            "/api/response-assets/imgblob",
            None,
            &HeaderMap::new(),
            b"",
            Some(&other),
            "req-asset-other",
        )
        .await
        .unwrap();
        assert_eq!(resp_other.status(), StatusCode::NOT_FOUND);
        let resp_owner = handle(
            &routes,
            &Method::GET,
            "/api/response-assets/imgblob",
            None,
            &HeaderMap::new(),
            b"",
            Some(&owner),
            "req-asset-owner",
        )
        .await
        .unwrap();
        assert_eq!(resp_owner.status(), StatusCode::OK);
        assert_eq!(
            resp_owner
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("image/png")
        );

        #[cfg(unix)]
        {
            let link_asset = assets_dir.join("linkblob");
            std::os::unix::fs::symlink(&ok_asset, &link_asset).unwrap();
            assert_eq!(
                probe_response_asset_content_type(&link_asset, "linkblob").await,
                None
            );
            let fifo_asset = assets_dir.join("pipeblob");
            crate::test_fs_helpers::make_fifo(&fifo_asset);
            let got = crate::test_fs_helpers::run_async_no_fifo_block(
                &fifo_asset,
                false,
                "probe_response_asset_content_type FIFO",
                probe_response_asset_content_type(&fifo_asset, "pipeblob"),
            )
            .await;
            assert_eq!(got, None);
        }

        // 3. write_new_private_file: create_new rejects collisions & symlinks; mode is 0o600 on Unix.
        let fresh = tmp.path().join("fresh.bin");
        write_new_private_file(&fresh, b"hello").unwrap();
        assert_eq!(std::fs::read(&fresh).unwrap(), b"hello");
        assert!(write_new_private_file(&fresh, b"overwrite").is_err());
        assert_eq!(std::fs::read(&fresh).unwrap(), b"hello");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::symlink_metadata(&fresh)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            let victim = outside.join("victim.bin");
            std::fs::write(&victim, b"keep").unwrap();
            let live = tmp.path().join("live_link.bin");
            std::os::unix::fs::symlink(&victim, &live).unwrap();
            assert!(write_new_private_file(&live, b"evil").is_err());
            assert_eq!(std::fs::read(&victim).unwrap(), b"keep");

            let missing_target = outside.join("dangling_target.bin");
            let dangling = tmp.path().join("dangling_link.bin");
            std::os::unix::fs::symlink(&missing_target, &dangling).unwrap();
            assert!(write_new_private_file(&dangling, b"evil").is_err());
            assert!(!missing_target.exists());

            let fifo_out = tmp.path().join("fifo_out.bin");
            crate::test_fs_helpers::make_fifo(&fifo_out);
            let fifo_for_thread = fifo_out.clone();
            let res = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo_out,
                true,
                "write_new_private_file FIFO",
                move || write_new_private_file(&fifo_for_thread, b"evil").is_err(),
            );
            assert!(res);
        }
    }
}
