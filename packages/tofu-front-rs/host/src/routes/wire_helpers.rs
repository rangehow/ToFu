//! Shared wire, crypto, file-serving, path-normalization, atomic JSON file,
//! and civil local-time helpers used across native HTTP route modules.

use crate::routes::{v4_internal_error, v4_not_found};
use crate::BoxBody;
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn is_split_execution() -> bool {
    std::env::var("TOFU_PROCESS_ROLE")
        .ok()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("api"))
}

pub(crate) fn is_personal_deployment() -> bool {
    let mode = std::env::var("TOFU_DEPLOYMENT_MODE").unwrap_or_default();
    let trimmed = mode.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case("personal")
}

pub(crate) fn now_millis() -> i64 {
    tofu_bytes_util::now_unix_ms_i64()
}

pub(crate) fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Cryptographically secure random lowercase hex string (`2 * byte_len` chars)
/// sourced directly from the shared fail-closed OS CSPRNG (`tofu_core_utils::fernet`).
pub(crate) fn random_hex(byte_len: usize) -> Result<String, String> {
    tofu_core_utils::fernet::random_bytes(byte_len).map(hex::encode)
}

pub(crate) use tofu_bytes_util::sha256_hex;

/// Pure safe-Rust FIPS 180-4 SHA-1 hex digest (lowercase 40 hex chars).
/// Used for `project_channel_key` (`sha1(normalized_path)[:16]`), matching
/// `packages/tofu-front-rs/host/src/routes/conversations.rs` with zero extra Cargo crates.
pub(crate) fn sha1_hex(data: &[u8]) -> String {
    use sha1::Digest;
    format!("{:x}", sha1::Sha1::digest(data))
}

/// Mirror `packages/tofu-front-rs/host/src/routes/conversations.rs`.
pub(crate) fn project_channel_key(project_path: &str) -> String {
    let normalized = normalize_project_path(project_path);
    if normalized.is_empty() {
        return String::new();
    }
    sha1_hex(normalized.as_bytes())[..16].to_owned()
}

/// Percent-encode a string matching Python `urllib.parse.quote(s, safe="")`.
pub(crate) fn percent_encode_component(raw: &str) -> String {
    tofu_bytes_util::percent_encode_component(raw)
}

/// Return `true` when any HTTP header named `name` contains the comma-separated
/// ASCII case-insensitive token `token` (RFC 9110 §5.6.1, e.g. `Upgrade: websocket`
/// or `Connection: Upgrade`).
pub(crate) fn header_has_token(headers: &HeaderMap, name: HeaderName, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|item| item.trim().eq_ignore_ascii_case(token))
}

/// Guess MIME type from filename extension (matching Python `mimetypes.guess_type`
/// for common document/media/archive types served by native file routes).
pub(crate) fn guess_mime_type(filename: &str) -> &'static str {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "txt" | "log" | "md" | "markdown" | "rst" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" => "text/javascript",
        "json" | "jsonl" => "application/json",
        "xml" => "application/xml",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "srt" => "application/x-subrip",
        "vtt" => "text/vtt",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "gz" | "tgz" => "application/gzip",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "apk" => "application/vnd.android.package-archive",
        "exe" => "application/vnd.microsoft.portable-executable",
        "msi" => "application/x-msi",
        "dmg" => "application/x-apple-diskimage",
        "deb" => "application/vnd.debian.binary-package",
        "rpm" => "application/x-rpm",
        "appimage" => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

/// Serve a local file via `static_http::serve_file_result` with conditional
/// ETag/Last-Modified (`304`) and Range (`206`/`416`) support, attaching extra
/// response headers and returning RFC 7807 `404`/`500` on failure.
pub(crate) async fn serve_conditional_file(
    method: &Method,
    request_headers: &HeaderMap,
    file: &Path,
    content_type: &str,
    cache_control: &'static str,
    extra_headers: &[(HeaderName, HeaderValue)],
    not_found_detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let ct = HeaderValue::from_str(content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let options = crate::static_http::StaticOptions {
        content_type: Some(ct),
        cache_control,
        is_font: false,
        advertise_accept_ranges: true,
        cache_representation: false,
    };
    match crate::static_http::serve_file_result(method, request_headers, file, options).await {
        Ok(mut response) => {
            if matches!(
                response.status(),
                StatusCode::OK | StatusCode::PARTIAL_CONTENT
            ) {
                for (name, value) in extra_headers {
                    response.headers_mut().insert(name.clone(), value.clone());
                }
            }
            response
        }
        Err(StatusCode::NOT_FOUND) => v4_not_found(method, not_found_detail, instance, request_id),
        Err(_) => v4_internal_error(method, "Internal server error", instance, request_id),
    }
}

/// Format an HTTP `Content-Disposition: attachment` header with both a safe
/// ASCII fallback `filename="..."` and an RFC 5987 `filename*=UTF-8''...`
/// parameter so CJK and Unicode filenames are preserved across browsers while
/// blocking CR/LF/quote/path-separator injection.
pub(crate) fn attachment_content_disposition(download_name: &str) -> HeaderValue {
    let clean: String = download_name
        .chars()
        .filter(|&c| !c.is_control() && c != '"' && c != '\\' && c != '/' && c != '\r' && c != '\n')
        .collect();
    let trimmed = clean.trim();
    let effective = if trimmed.is_empty() {
        "download"
    } else {
        trimmed
    };
    let ascii_fallback: String = effective
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let ascii_fallback = ascii_fallback.trim();
    let fallback = if ascii_fallback.is_empty() || ascii_fallback.bytes().all(|b| b == b'_') {
        "download"
    } else {
        ascii_fallback
    };
    let header_str = if effective.is_ascii() {
        format!("attachment; filename=\"{fallback}\"")
    } else {
        let encoded = rfc5987_encode(effective);
        format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
    };
    HeaderValue::from_str(&header_str).unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

fn rfc5987_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for byte in input.as_bytes() {
        let is_attr_char = byte.is_ascii_alphanumeric()
            || matches!(
                *byte,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            );
        if is_attr_char {
            out.push(*byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

pub(crate) fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    QueryParams::new(query).get(name)
}

/// Typed, single-pass query-string reader shared across native HTTP routes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct QueryParams<'a> {
    raw: Option<&'a str>,
}

impl<'a> QueryParams<'a> {
    pub(crate) const fn new(raw: Option<&'a str>) -> Self {
        Self { raw }
    }

    pub(crate) fn get(&self, name: &str) -> Option<String> {
        let query = self.raw?;
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if key == name {
                return Some(value.into_owned());
            }
        }
        None
    }

    pub(crate) fn int(&self, name: &str) -> Option<i64> {
        self.get(name).and_then(|v| v.trim().parse::<i64>().ok())
    }

    pub(crate) fn int_or(&self, name: &str, default: i64) -> i64 {
        self.int(name).unwrap_or(default)
    }
}

pub(crate) fn parse_query_pairs(query: Option<&str>) -> Vec<(String, String)> {
    let Some(query) = query else {
        return Vec::new();
    };
    if query.is_empty() {
        return Vec::new();
    }
    url::form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

pub(crate) fn is_strict_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(num) => num.as_i64(),
        _ => None,
    }
}

/// Mirror `packages/tofu-front-rs/host/src/routes/conversations.rs`:
/// strip trailing `/` and `\`.
pub(crate) use tofu_bytes_util::normalize_project_path;

/// Resolve symlinks on the longest existing ancestor and append remaining
/// components lexically, matching Python `os.path.realpath` even when leaf
/// directories do not exist yet.
pub(crate) fn resolve_realpath_lexical(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in abs.components() {
        match component {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = normalized.as_path();
    while let Some(parent) = cursor.parent() {
        if let Some(name) = cursor.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut result = canon_parent;
            for part in tail.into_iter().rev() {
                result.push(part);
            }
            return result;
        }
        cursor = parent;
    }
    normalized
}

/// Percent-decode a multi-segment path capture (e.g. Flask `<path:thread_key>`),
/// allowing `/` while rejecting empty strings, NUL bytes, and invalid UTF-8.
pub(crate) fn percent_decode_path(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[index + 1])?;
            let lo = hex_nibble(bytes[index + 2])?;
            out.push((hi << 4) | lo);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    if decoded.is_empty() || decoded.contains('\0') {
        return None;
    }
    Some(decoded)
}

/// Percent-decode a single path segment, rejecting invalid UTF-8, NUL bytes,
/// and encoded slashes.
pub(crate) fn percent_decode_segment(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[index + 1])?;
            let lo = hex_nibble(bytes[index + 2])?;
            out.push((hi << 4) | lo);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    if decoded.is_empty() || decoded.contains('\0') || decoded.contains('/') {
        return None;
    }
    Some(decoded)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Derive a deterministic per-request command id matching
/// `packages/tofu-front-rs/host/src/routes/conversations.rs`.
pub(crate) fn http_idempotency_command_id(
    operation: &str,
    owner_user_id: i64,
    resource_id: &str,
    headers: &HeaderMap,
    request_id: &str,
) -> String {
    let supplied = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            headers
                .get("x-request-id")
                .and_then(|v| v.to_str().ok())
                .filter(|v| !v.is_empty())
        })
        .or_else(|| (!request_id.is_empty()).then_some(request_id))
        .map(str::to_owned)
        .unwrap_or_else(|| random_hex(16).unwrap_or_else(|_| format!("{}", now_millis())));
    let material = format!("{operation}\0{owner_user_id}\0{resource_id}\0{supplied}");
    format!("http:{}", sha256_hex(material.as_bytes()))
}

/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
pub(in crate::routes) const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

/// Preserve `candidate` iff it fits within `MAX_RECEIPT_COMMAND_ID_BYTES` UTF-8
/// bytes and contains no ASCII control bytes; otherwise hash the canonical JSON
/// array `[kind, owner_user_id, ...scope_parts]` with SHA-256 and emit
/// `{safe_kind}:{owner_user_id}:{digest}`.
///
/// If `kind` contains ASCII control bytes or would push the formatted fallback
/// past `MAX_RECEIPT_COMMAND_ID_BYTES` even for `i64::MIN` (20 decimal bytes),
/// `"cmd"` is used as `safe_kind` while the original `kind` stays inside the
/// hashed canonical JSON array.
pub(in crate::routes) fn bounded_receipt_command_id(
    kind: &str,
    owner_user_id: i64,
    candidate: String,
    scope_parts: &[&str],
) -> String {
    if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        return candidate;
    }
    const SHA256_HEX_BYTES: usize = 64;
    const I64_MIN_DECIMAL_BYTES: usize = "-9223372036854775808".len();
    const MAX_SAFE_KIND_BYTES: usize =
        MAX_RECEIPT_COMMAND_ID_BYTES - 1 - I64_MIN_DECIMAL_BYTES - 1 - SHA256_HEX_BYTES;

    let mut scope = Vec::with_capacity(scope_parts.len() + 2);
    scope.push(Value::String(kind.to_owned()));
    scope.push(Value::from(owner_user_id));
    scope.extend(
        scope_parts
            .iter()
            .map(|part| Value::String((*part).to_owned())),
    );
    let digest = crate::routes::sorted_json_sha256_hex(&Value::Array(scope));

    let safe_kind =
        if kind.len() <= MAX_SAFE_KIND_BYTES && !kind.bytes().any(|b| b.is_ascii_control()) {
            kind
        } else {
            "cmd"
        };
    format!("{safe_kind}:{owner_user_id}:{digest}")
}

fn file_mutex_table() -> &'static Mutex<HashMap<PathBuf, std::sync::Weak<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, std::sync::Weak<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct FileMutexEntryKey(PathBuf);

impl Drop for FileMutexEntryKey {
    fn drop(&mut self) {
        let mut guard = file_mutex_table().lock().unwrap_or_else(|p| p.into_inner());
        if guard
            .get(&self.0)
            .is_some_and(|weak| weak.strong_count() == 0)
        {
            guard.remove(&self.0);
        }
    }
}

pub(in crate::routes) struct FileMutexLease {
    // Declared before `_key` so the strong `Arc` drops before the table entry is pruned.
    lock: Arc<Mutex<()>>,
    _key: FileMutexEntryKey,
}

impl FileMutexLease {
    pub(in crate::routes) fn acquire(path: &Path) -> Self {
        let key = resolve_realpath_lexical(path);
        let mut guard = file_mutex_table().lock().unwrap_or_else(|p| p.into_inner());
        let lock = if let Some(existing) = guard.get(&key).and_then(std::sync::Weak::upgrade) {
            existing
        } else {
            guard.retain(|_, weak| weak.strong_count() > 0);
            let created = Arc::new(Mutex::new(()));
            guard.insert(key.clone(), Arc::downgrade(&created));
            created
        };
        Self {
            lock,
            _key: FileMutexEntryKey(key),
        }
    }

    pub(in crate::routes) fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[cfg(test)]
pub(in crate::routes) fn has_file_mutex_entry(path: &Path) -> bool {
    let key = resolve_realpath_lexical(path);
    file_mutex_table()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains_key(&key)
}

#[derive(Debug)]
pub(crate) enum JsonFileError<E> {
    Io(String),
    Corrupt(String),
    Mutator(E),
}

pub(in crate::routes) fn read_json_file_bounded(path: &Path) -> std::io::Result<String> {
    use std::io::Read;

    let max_bytes = crate::MAX_NATIVE_JSON_BODY_BYTES;
    let limit_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};

        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        std::fs::File::from(open(path, flags, Mode::empty()).map_err(std::io::Error::from)?)
    };
    #[cfg(not(unix))]
    let file = {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "JSON store path must not be a symlink",
            ));
        }
        std::fs::File::open(path)?
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "JSON store path is not a regular file",
        ));
    }
    if meta.len() > limit_u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("JSON store exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit_u64.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("JSON store exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

/// Atomically read-modify-write a JSON file serialized per canonical path,
/// writing via a unique sibling temp file (`0o600` on Unix) + `sync_all` +
/// atomic `rename`. Mirrors `packages/tofu-core-utils/src/json_store.rs`.
pub(crate) fn update_json_file_atomic<F, T, E>(
    path: &Path,
    default: Value,
    strict: bool,
    mutator: F,
) -> Result<T, JsonFileError<E>>
where
    F: FnOnce(Value) -> Result<(Option<Value>, T), E>,
{
    let lease = FileMutexLease::acquire(path);
    let _guard = lease.lock();
    #[cfg(unix)]
    let _server_config_lock = if path
        .file_name()
        .is_some_and(|name| name == "server_config.json")
    {
        Some(
            tofu_core_utils::server_config::lock::acquire(path)
                .map_err(|error| JsonFileError::Io(error.to_string()))?,
        )
    } else {
        None
    };

    // The operator CLI and the MCP child can transact these stores
    // independently of the API process.
    let mcp_settings = path
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "mcp_servers");
    let _shared_lock = if mcp_settings
        || path
            .file_name()
            .is_some_and(|name| name == "lifecycle_approvals.json")
    {
        let make_lock = || -> std::io::Result<std::fs::File> {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            let lock_path = path.with_extension("json.lock");
            #[cfg(not(unix))]
            if let Ok(meta) = std::fs::symlink_metadata(&lock_path) {
                if meta.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "shared JSON store lock must not be a symlink",
                    ));
                }
            }
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use rustix::fs::OFlags;
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(
                    (OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC).bits() as i32,
                );
            }
            let file = options.open(&lock_path)?;
            if !file.metadata()?.is_file() {
                let message = if mcp_settings {
                    "MCP settings lock is not a regular file"
                } else {
                    "shared JSON store lock is not a regular file"
                };
                return Err(std::io::Error::other(message));
            }
            fs2::FileExt::lock_exclusive(&file)?;
            Ok(file)
        };
        Some(make_lock().map_err(|err| JsonFileError::Io(err.to_string()))?)
    } else {
        None
    };

    let current = match read_json_file_bounded(path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(val) => val,
            Err(err) if strict => {
                return Err(JsonFileError::Corrupt(format!("corrupt JSON file: {err}")));
            }
            Err(_) => default,
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => default,
        Err(err) => return Err(JsonFileError::Io(err.to_string())),
    };

    let (next_opt, output) = mutator(current).map_err(JsonFileError::Mutator)?;
    let Some(next) = next_opt else {
        return Ok(output);
    };

    tofu_core_utils::json_store::replace_json_atomically(path, &next)
        .map_err(|err| JsonFileError::Io(err.to_string()))?;
    Ok(output)
}

/// Async wrapper around [`update_json_file_atomic`] that offloads blocking
/// filesystem locks and atomic temp-file writes to `spawn_blocking`.
#[allow(dead_code)]
pub(crate) async fn update_json_file_atomic_async<F, T, E>(
    path: PathBuf,
    default: Value,
    strict: bool,
    mutator: F,
) -> Result<T, JsonFileError<E>>
where
    F: FnOnce(Value) -> Result<(Option<Value>, T), E> + Send + 'static,
    T: Send + 'static,
    E: Send + 'static,
{
    crate::spawn_blocking(move || update_json_file_atomic(&path, default, strict, mutator))
        .await
        .map_err(|err| JsonFileError::Io(format!("atomic json file task failed: {err}")))?
}

// ── Pure-Rust local time & RFC 8536 TZif reader (no `unsafe`) ─────────

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CivilDateTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub microsecond: u32,
    /// Python `datetime.weekday()`: Monday = 0 .. Sunday = 6.
    pub weekday: i32,
}

impl CivilDateTime {
    pub fn format_iso_no_micros(&self) -> String {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    pub fn format_iso(&self) -> String {
        if self.microsecond == 0 {
            self.format_iso_no_micros()
        } else {
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}",
                self.year,
                self.month,
                self.day,
                self.hour,
                self.minute,
                self.second,
                self.microsecond
            )
        }
    }
}

/// Howard Hinnant's civil-from-days algorithm (exact proleptic Gregorian).
pub(crate) fn civil_from_unix_secs(local_secs: i64, microsecond: u32) -> CivilDateTime {
    let days = local_secs.div_euclid(86_400);
    // 1970-01-01 was Thursday (Python weekday = 3).
    let weekday = (days + 3).rem_euclid(7) as i32;
    let (year, month, day, hour, minute, second) = tofu_bytes_util::civil::utc_ymdhms(local_secs);

    CivilDateTime {
        year: year as i32,
        month,
        day,
        hour,
        minute,
        second,
        microsecond,
        weekday,
    }
}

pub(crate) fn unix_secs_from_civil(dt: &CivilDateTime) -> i64 {
    let days = tofu_bytes_util::civil::days_from_civil(i64::from(dt.year), dt.month, dt.day);
    days * 86_400 + i64::from(dt.hour) * 3_600 + i64::from(dt.minute) * 60 + i64::from(dt.second)
}

pub(crate) use tofu_contracts::utc::local_utc_offset_seconds;

pub(crate) fn local_now() -> CivilDateTime {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let unix_secs = duration.as_secs() as i64;
    let micros = duration.subsec_micros();
    let offset = local_utc_offset_seconds(unix_secs);
    civil_from_unix_secs(unix_secs.saturating_add(offset), micros)
}

pub(crate) fn local_iso_now() -> String {
    local_now().format_iso()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_segment_rejects_slashes_and_nul() {
        assert_eq!(percent_decode_segment("conv-123"), Some("conv-123".into()));
        assert_eq!(percent_decode_segment("a%20b"), Some("a b".into()));
        assert_eq!(percent_decode_segment("a%2Fb"), None);
        assert_eq!(percent_decode_segment("a%00b"), None);
        assert_eq!(percent_decode_segment(""), None);
    }

    #[test]
    fn attachment_content_disposition_emits_rfc5987_for_unicode_and_blocks_injection() {
        let ascii = attachment_content_disposition("report-2026.pdf");
        assert_eq!(
            ascii.to_str().unwrap(),
            "attachment; filename=\"report-2026.pdf\""
        );

        let cjk = attachment_content_disposition("论文报告.pdf");
        let cjk_str = cjk.to_str().unwrap();
        assert!(cjk_str.starts_with("attachment; filename=\""));
        assert!(cjk_str.contains("filename*=UTF-8''"));
        assert!(cjk_str.contains("%E8%AE%BA%E6%96%87%E6%8A%A5%E5%91%8A.pdf"));

        let injected = attachment_content_disposition("a\"\r\nX-Evil: 1/b.txt");
        let inj_str = injected.to_str().unwrap();
        assert!(!inj_str.contains('\r'));
        assert!(!inj_str.contains('\n'));
        assert!(!inj_str.contains('/'));
    }

    #[tokio::test]
    async fn update_json_file_atomic_async_persists_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let written: i64 = update_json_file_atomic_async(
            path.clone(),
            serde_json::json!({"count": 0}),
            true,
            |mut current| -> Result<(Option<Value>, i64), ()> {
                let next = current["count"].as_i64().unwrap_or(0) + 1;
                current["count"] = serde_json::json!(next);
                Ok((Some(current), next))
            },
        )
        .await
        .unwrap();
        assert_eq!(written, 1);
        let on_disk: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(on_disk["count"], 1);
    }

    #[test]
    fn civil_datetime_round_trip_and_weekday_match_python() {
        // 2026-11-30 09:30:00 is a Monday (weekday = 0).
        let dt = CivilDateTime {
            year: 2026,
            month: 11,
            day: 30,
            hour: 9,
            minute: 30,
            second: 0,
            microsecond: 0,
            weekday: 0,
        };
        let secs = unix_secs_from_civil(&dt);
        let back = civil_from_unix_secs(secs, 0);
        assert_eq!(back, dt);
        assert_eq!(back.format_iso_no_micros(), "2026-11-30T09:30:00");

        // 1970-01-01 00:00:00 is a Thursday (weekday = 3).
        let epoch = civil_from_unix_secs(0, 0);
        assert_eq!(epoch.year, 1970);
        assert_eq!(epoch.month, 1);
        assert_eq!(epoch.day, 1);
        assert_eq!(epoch.weekday, 3);
    }

    #[test]
    fn sha1_hex_and_project_channel_key_match_python() {
        // Known FIPS 180-4 test vectors.
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        // `project_channel_key('/tmp/demo/')` normalizes trailing slash and
        // returns the first 16 hex chars of SHA-1 (matching `packages/tofu-front-rs/host/src/routes/conversations.rs`).
        let key_a = project_channel_key("/tmp/demo");
        let key_b = project_channel_key("/tmp/demo/");
        assert_eq!(key_a, key_b);
        assert_eq!(key_a, sha1_hex(b"/tmp/demo")[..16]);
    }

    #[test]
    fn file_mutex_lease_prunes_dead_entries_on_drop() {
        let path = PathBuf::from("/tmp/tofu-weak-file-mutex-prune-test.json");
        let canonical = resolve_realpath_lexical(&path);
        {
            let lease_a = FileMutexLease::acquire(&path);
            let lease_b = FileMutexLease::acquire(&path);
            assert!(file_mutex_table().lock().unwrap().contains_key(&canonical));
            drop(lease_a);
            // Still held by `lease_b`.
            assert!(file_mutex_table().lock().unwrap().contains_key(&canonical));
            drop(lease_b);
        }
        assert!(
            !file_mutex_table().lock().unwrap().contains_key(&canonical),
            "file mutex entry must be pruned once all leases drop"
        );
    }

    #[cfg(unix)]
    #[test]
    fn update_json_file_atomic_lifecycle_approvals_rejects_symlinks_and_oversized_sparse_file() {
        use serde_json::json;
        use std::os::unix::fs::{symlink, PermissionsExt};

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let approvals = data.join("lifecycle_approvals.json");
        let lock_path = approvals.with_extension("json.lock");

        // 1. Symlink lock file is rejected without invoking mutator.
        let victim_lock = tmp.path().join("victim.lock");
        std::fs::write(&victim_lock, "").unwrap();
        symlink(&victim_lock, &lock_path).unwrap();
        let mut called = false;
        let err = update_json_file_atomic::<_, (), ()>(&approvals, json!({}), true, |_| {
            called = true;
            Ok((None, ()))
        })
        .unwrap_err();
        assert!(matches!(err, JsonFileError::Io(_)), "{err:?}");
        assert!(!called);
        std::fs::remove_file(&lock_path).unwrap();

        // 2. Non-regular lock file (directory) is rejected.
        std::fs::create_dir(&lock_path).unwrap();
        let err = update_json_file_atomic::<_, (), ()>(&approvals, json!({}), true, |_| {
            called = true;
            Ok((None, ()))
        })
        .unwrap_err();
        assert!(matches!(err, JsonFileError::Io(_)), "{err:?}");
        assert!(!called);
        std::fs::remove_dir(&lock_path).unwrap();

        // 3. Symlink target is rejected even for a read-only mutator (returns None).
        let victim_json = tmp.path().join("victim.json");
        std::fs::write(&victim_json, r#"{"secret":true}"#).unwrap();
        symlink(&victim_json, &approvals).unwrap();
        let err = update_json_file_atomic::<_, (), ()>(&approvals, json!({}), false, |_| {
            called = true;
            Ok((None, ()))
        })
        .unwrap_err();
        assert!(matches!(err, JsonFileError::Io(_)), "{err:?}");
        assert!(!called);
        std::fs::remove_file(&approvals).unwrap();

        // 4. Dangling symlink target is rejected (not treated as NotFound).
        symlink(tmp.path().join("missing.json"), &approvals).unwrap();
        let err = update_json_file_atomic::<_, (), ()>(&approvals, json!({}), false, |_| {
            called = true;
            Ok((None, ()))
        })
        .unwrap_err();
        assert!(matches!(err, JsonFileError::Io(_)), "{err:?}");
        assert!(!called);
        std::fs::remove_file(&approvals).unwrap();

        // 5. Lock file created on regular update uses 0o600 permissions.
        std::fs::remove_file(&lock_path).unwrap();
        let out = update_json_file_atomic::<_, i64, ()>(&approvals, json!({"n": 1}), true, |v| {
            Ok((Some(json!({"n": v["n"].as_i64().unwrap() + 1})), 2))
        })
        .unwrap();
        assert_eq!(out, 2);
        let lock_mode = std::fs::symlink_metadata(&lock_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lock_mode, 0o600, "lock mode was {lock_mode:o}");

        // 6. Oversized sparse file (> MAX_NATIVE_JSON_BODY_BYTES) is rejected for both strict modes.
        let file = std::fs::File::create(&approvals).unwrap();
        file.set_len(crate::MAX_NATIVE_JSON_BODY_BYTES as u64 + 1)
            .unwrap();
        drop(file);
        for strict in [true, false] {
            let err = update_json_file_atomic::<_, (), ()>(&approvals, json!({}), strict, |_| {
                called = true;
                Ok((None, ()))
            })
            .unwrap_err();
            assert!(
                matches!(err, JsonFileError::Io(_)),
                "strict={strict}: {err:?}"
            );
            assert!(!called);
        }
    }

    #[test]
    fn bounded_receipt_command_id_preserves_valid_and_hashes_overflow_or_control() {
        use serde_json::json;

        assert_eq!(MAX_RECEIPT_COMMAND_ID_BYTES, 200);
        assert_eq!(i64::MIN.to_string().len(), 20);

        let is_hex_64 =
            |s: &str| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));

        // Short ASCII candidate is preserved verbatim.
        assert_eq!(
            bounded_receipt_command_id(
                "queue-remove",
                7,
                "queue-remove:conv-1:q-1".to_owned(),
                &["conv-1", "q-1"],
            ),
            "queue-remove:conv-1:q-1"
        );

        // Exact 200-byte ASCII and multi-byte UTF-8 candidates are preserved.
        let exact_ascii = "a".repeat(MAX_RECEIPT_COMMAND_ID_BYTES);
        assert_eq!(
            bounded_receipt_command_id("k", 7, exact_ascii.clone(), &["s"]),
            exact_ascii
        );
        let exact_utf8 = format!("aa{}", "中".repeat(66));
        assert_eq!(exact_utf8.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
        assert_eq!(
            bounded_receipt_command_id("k", 7, exact_utf8.clone(), &["s"]),
            exact_utf8
        );

        // 201-byte ASCII and UTF-8 candidates fall back to `{kind}:{owner}:{64-hex}`.
        let over_ascii = "a".repeat(MAX_RECEIPT_COMMAND_ID_BYTES + 1);
        let expected_digest =
            crate::routes::sorted_json_sha256_hex(&json!(["queue-clear", 7, "conv-1", "q-1"]));
        let hashed = bounded_receipt_command_id("queue-clear", 7, over_ascii, &["conv-1", "q-1"]);
        assert_eq!(hashed, format!("queue-clear:7:{expected_digest}"));
        assert!(hashed.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(!hashed.bytes().any(|b| b.is_ascii_control()));

        let over_utf8 = "中".repeat(67);
        assert_eq!(over_utf8.len(), MAX_RECEIPT_COMMAND_ID_BYTES + 1);
        let hashed_utf8 = bounded_receipt_command_id("queue-clear", 7, over_utf8, &["conv-1"]);
        assert!(hashed_utf8.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(hashed_utf8.starts_with("queue-clear:7:"));
        assert!(is_hex_64(&hashed_utf8["queue-clear:7:".len()..]));

        // ASCII control bytes trigger fallback even when short.
        for ctrl in [
            "ok\r\nbad",
            "ok\nbad",
            "ok\rbad",
            "ok\0bad",
            "ok\x1fbad",
            "ok\x7fbad",
        ] {
            let out = bounded_receipt_command_id("headless-task", 7, ctrl.to_owned(), &[ctrl]);
            assert!(out.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{ctrl:?}");
            assert!(!out.bytes().any(|b| b.is_ascii_control()), "{ctrl:?}");
            let rest = out
                .strip_prefix("headless-task:7:")
                .expect("expected kind:owner prefix");
            assert!(is_hex_64(rest), "{out:?}");
        }

        // Distinct owners and distinct JSON-array scope boundaries yield distinct digests.
        let over = "x".repeat(MAX_RECEIPT_COMMAND_ID_BYTES + 1);
        let owner_7 = bounded_receipt_command_id("k", 7, over.clone(), &["a", "b"]);
        let owner_8 = bounded_receipt_command_id("k", 8, over.clone(), &["a", "b"]);
        assert_ne!(
            owner_7.strip_prefix("k:7:").unwrap(),
            owner_8.strip_prefix("k:8:").unwrap()
        );
        assert_ne!(
            bounded_receipt_command_id("k", 7, over.clone(), &["a:b", "c"]),
            bounded_receipt_command_id("k", 7, over.clone(), &["a", "b:c"]),
        );
        assert_ne!(
            bounded_receipt_command_id("k", 7, over.clone(), &["a,b", "c"]),
            bounded_receipt_command_id("k", 7, over.clone(), &["a", "b,c"]),
        );
        assert_ne!(
            bounded_receipt_command_id("k", 7, over.clone(), &["a\0b", "c"]),
            bounded_receipt_command_id("k", 7, over.clone(), &["a", "b\0c"]),
        );

        // `safe_kind` boundary against `i64::MIN` (114 kept -> exact 200; 115 -> "cmd").
        let max_kind = "k".repeat(114);
        let at_limit = bounded_receipt_command_id(&max_kind, i64::MIN, over.clone(), &["s"]);
        assert_eq!(at_limit.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(at_limit.starts_with(&format!("{max_kind}:{}:", i64::MIN)));

        let too_long_kind_a = "a".repeat(115);
        let too_long_kind_b = "b".repeat(250);
        let fallback_a =
            bounded_receipt_command_id(&too_long_kind_a, i64::MIN, over.clone(), &["s"]);
        let fallback_b =
            bounded_receipt_command_id(&too_long_kind_b, i64::MIN, over.clone(), &["s"]);
        assert!(fallback_a.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(fallback_b.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(is_hex_64(
            fallback_a
                .strip_prefix(&format!("cmd:{}:", i64::MIN))
                .unwrap()
        ));
        assert!(is_hex_64(
            fallback_b
                .strip_prefix(&format!("cmd:{}:", i64::MIN))
                .unwrap()
        ));
        // Original `kind` remains hashed inside canonical JSON.
        assert_ne!(fallback_a, fallback_b);
        let expected_a =
            crate::routes::sorted_json_sha256_hex(&json!([too_long_kind_a, i64::MIN, "s"]));
        assert_eq!(fallback_a, format!("cmd:{}:{expected_a}", i64::MIN));

        // Multi-byte `kind` exceeding 114 UTF-8 bytes and control-byte `kind` use "cmd".
        let utf8_kind = "中".repeat(39);
        assert_eq!(utf8_kind.len(), 117);
        let fallback_utf8_kind =
            bounded_receipt_command_id(&utf8_kind, i64::MIN, over.clone(), &["s"]);
        assert!(fallback_utf8_kind.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(fallback_utf8_kind.starts_with(&format!("cmd:{}:", i64::MIN)));

        let ctrl_kind_a = bounded_receipt_command_id("bad\nkind", i64::MIN, over.clone(), &["s"]);
        let ctrl_kind_b = bounded_receipt_command_id("bad\0kind", i64::MIN, over, &["s"]);
        for out in [&ctrl_kind_a, &ctrl_kind_b] {
            assert!(out.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!out.bytes().any(|b| b.is_ascii_control()));
            assert!(out.starts_with(&format!("cmd:{}:", i64::MIN)));
        }
        assert_ne!(ctrl_kind_a, ctrl_kind_b);
    }

    #[test]
    fn header_has_token_matches_case_insensitively_across_multi_value_headers() {
        let mut headers = HeaderMap::new();
        headers.append(
            http::header::CONNECTION,
            HeaderValue::from_static("keep-alive, Upgrade"),
        );
        headers.append(http::header::UPGRADE, HeaderValue::from_static("WebSocket"));
        assert!(header_has_token(
            &headers,
            http::header::CONNECTION,
            "upgrade"
        ));
        assert!(header_has_token(
            &headers,
            http::header::CONNECTION,
            "KEEP-ALIVE"
        ));
        assert!(header_has_token(
            &headers,
            http::header::UPGRADE,
            "websocket"
        ));
        assert!(!header_has_token(
            &headers,
            http::header::CONNECTION,
            "close"
        ));
        assert!(!header_has_token(
            &headers,
            http::header::HOST,
            "example.com"
        ));
    }

    #[test]
    fn query_params_parses_strings_and_integers() {
        let params = QueryParams::new(Some("limit=25&offset=%20-4%20&bad=abc&q=hello+world"));
        assert_eq!(params.get("q").as_deref(), Some("hello world"));
        assert_eq!(params.get("missing"), None);
        assert_eq!(params.int("limit"), Some(25));
        assert_eq!(params.int("offset"), Some(-4));
        assert_eq!(params.int("bad"), None);
        assert_eq!(params.int_or("limit", 10), 25);
        assert_eq!(params.int_or("bad", 10), 10);
        assert_eq!(QueryParams::new(None).int_or("limit", 10), 10);
    }
}
