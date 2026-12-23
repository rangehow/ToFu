//! HTTP JSON envelope, RFC 7807 `application/problem+json`, ETag /
//! `If-None-Match` conditional read, request JSON parser, and principal
//! fail-closed guard helpers for native routes.

use crate::auth::AuthContext;
use crate::routes::{now_millis, RouteStorageError};
use crate::static_http::{accepts_gzip, gzip_if_smaller};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, ETAG,
    IF_NONE_MATCH, RETRY_AFTER, VARY,
};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Write;

/// Extract explicit `owner_user_id` from the validated principal.
/// Never falls back to personal user id `1`.
pub(crate) fn require_owner_id(principal: Option<&AuthContext>) -> Option<i64> {
    principal
        .and_then(|context| context.owner_user_id)
        .filter(|owner| *owner > 0)
}

/// Require a validated [`AuthContext`] with a positive `owner_user_id`,
/// returning a fail-closed `401 Unauthorized` response otherwise.
pub(crate) fn require_principal<'a>(
    principal: Option<&'a AuthContext>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Result<&'a AuthContext, Response<BoxBody>> {
    principal
        .filter(|context| context.owner_user_id.is_some_and(|owner| owner > 0))
        .ok_or_else(|| v4_unauthorized(method, path, request_id))
}

pub(crate) fn tenant_id_str(principal: Option<&AuthContext>) -> String {
    principal
        .and_then(|context| context.tenant_id.as_deref())
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

pub(crate) fn v4_envelope_json(data_json: &str, request_id: &str, server_time_ms: i64) -> String {
    let rid = if request_id.is_empty() {
        "unassigned"
    } else {
        request_id
    };
    let rid_json = serde_json::to_string(rid).unwrap_or_else(|_| "\"unassigned\"".to_owned());
    format!(
        "{{\"data\":{data_json},\"meta\":{{\"requestId\":{rid_json},\"serverTimeMs\":{server_time_ms}}}}}"
    )
}

/// Build a JSON response with `Content-Type: application/json`, exact
/// `Content-Length`, and empty wire body for `HEAD`.
///
/// When `cache_control` is `None`, `4xx`/`5xx` responses default to
/// `Cache-Control: private, no-store` unless `extra_headers` already sets
/// `Cache-Control`; `1xx`/`2xx`/`3xx` responses omit the header when `None`.
pub(crate) fn json_bytes_response(
    method: &Method,
    status: StatusCode,
    bytes: impl Into<Bytes>,
    cache_control: Option<&str>,
    extra_headers: &[(HeaderName, HeaderValue)],
) -> Response<BoxBody> {
    let bytes: Bytes = bytes.into();
    let len = bytes.len();
    let body = if method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(bytes)
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    if let Some(cc) = cache_control {
        if let Ok(value) = HeaderValue::from_str(cc) {
            response.headers_mut().insert(CACHE_CONTROL, value);
        }
    } else if (status.is_client_error() || status.is_server_error())
        && !extra_headers.iter().any(|(name, _)| *name == CACHE_CONTROL)
    {
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    }
    for (name, value) in extra_headers {
        response.headers_mut().insert(name.clone(), value.clone());
    }
    response
}

/// Recursively sort every JSON object's keys in UTF-8/code-point order so wire
/// output and ETag digests match Quart's `DefaultJSONProvider(sort_keys=True)`
/// even when workspace feature unification enables `serde_json/preserve_order`.
pub(crate) fn sort_json_value(value: &Value) -> Value {
    tofu_contracts::py_compat::sort_json_value(value)
}

/// Write recursively key-sorted compact UTF-8 JSON directly from `&Value`
/// without cloning any `Value` or `String` keys, reusing a single scratch
/// stack across nested objects to avoid per-object `Vec` allocations.
fn write_sorted_json_utf8_with_scratch<'a>(
    value: &'a Value,
    out: &mut Vec<u8>,
    scratch: &mut Vec<(&'a str, &'a Value)>,
) {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Number(num) => {
            let _ = serde_json::to_writer(&mut *out, num);
        }
        Value::String(s) => {
            let _ = serde_json::to_writer(&mut *out, s);
        }
        Value::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_sorted_json_utf8_with_scratch(item, out, scratch);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            let start = scratch.len();
            scratch.extend(map.iter().map(|(k, v)| (k.as_str(), v)));
            scratch[start..].sort_unstable_by(|a, b| a.0.cmp(b.0));
            let end = scratch.len();
            out.push(b'{');
            for idx in start..end {
                if idx > start {
                    out.push(b',');
                }
                let (k, v) = scratch[idx];
                let _ = serde_json::to_writer(&mut *out, k);
                out.push(b':');
                write_sorted_json_utf8_with_scratch(v, out, scratch);
            }
            out.push(b'}');
            scratch.truncate(start);
        }
    }
}

fn write_sorted_json_utf8(value: &Value, out: &mut Vec<u8>) {
    let mut scratch = Vec::with_capacity(32);
    write_sorted_json_utf8_with_scratch(value, out, &mut scratch);
}

/// Write a JSON string into UTF-8 `out` while simultaneously hashing its
/// ASCII-escaped (`ensure_ascii=True`) form into `hasher` in a single pass.
fn write_utf8_and_hash_ascii_str(s: &str, out: &mut Vec<u8>, hasher: &mut Sha256) {
    if s.is_ascii() {
        let start = out.len();
        let _ = serde_json::to_writer(&mut *out, s);
        hasher.update(&out[start..]);
        return;
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push(b'"');
    hasher.update(b"\"");
    let bytes = s.as_bytes();
    let mut clean_start = 0usize;
    let mut idx = 0usize;
    while idx < bytes.len() {
        let b = bytes[idx];
        if (0x20..=0x7f).contains(&b) && b != b'"' && b != b'\\' {
            idx += 1;
            continue;
        }
        if clean_start < idx {
            let chunk = &bytes[clean_start..idx];
            out.extend_from_slice(chunk);
            hasher.update(chunk);
        }
        if b < 0x80 {
            let esc: &[u8] = match b {
                b'"' => b"\\\"",
                b'\\' => b"\\\\",
                0x08 => b"\\b",
                0x0c => b"\\f",
                b'\n' => b"\\n",
                b'\r' => b"\\r",
                b'\t' => b"\\t",
                ctrl => {
                    let buf = [
                        b'\\',
                        b'u',
                        b'0',
                        b'0',
                        HEX[(ctrl >> 4) as usize],
                        HEX[(ctrl & 0x0f) as usize],
                    ];
                    out.extend_from_slice(&buf);
                    hasher.update(buf);
                    idx += 1;
                    clean_start = idx;
                    continue;
                }
            };
            out.extend_from_slice(esc);
            hasher.update(esc);
            idx += 1;
            clean_start = idx;
        } else {
            let ch = s[idx..].chars().next().expect("valid utf-8 boundary");
            let utf8_len = ch.len_utf8();
            out.extend_from_slice(&bytes[idx..idx + utf8_len]);
            let cp = ch as u32;
            if cp <= 0xffff {
                let esc = [
                    b'\\',
                    b'u',
                    HEX[((cp >> 12) & 0x0f) as usize],
                    HEX[((cp >> 8) & 0x0f) as usize],
                    HEX[((cp >> 4) & 0x0f) as usize],
                    HEX[(cp & 0x0f) as usize],
                ];
                hasher.update(esc);
            } else {
                let adj = cp - 0x1_0000;
                let hi = 0xd800 + (adj >> 10);
                let lo = 0xdc00 + (adj & 0x3ff);
                let esc = [
                    b'\\',
                    b'u',
                    HEX[((hi >> 12) & 0x0f) as usize],
                    HEX[((hi >> 8) & 0x0f) as usize],
                    HEX[((hi >> 4) & 0x0f) as usize],
                    HEX[(hi & 0x0f) as usize],
                    b'\\',
                    b'u',
                    HEX[((lo >> 12) & 0x0f) as usize],
                    HEX[((lo >> 8) & 0x0f) as usize],
                    HEX[((lo >> 4) & 0x0f) as usize],
                    HEX[(lo & 0x0f) as usize],
                ];
                hasher.update(esc);
            }
            idx += utf8_len;
            clean_start = idx;
        }
    }
    if clean_start < bytes.len() {
        let chunk = &bytes[clean_start..];
        out.extend_from_slice(chunk);
        hasher.update(chunk);
    }
    out.push(b'"');
    hasher.update(b"\"");
}

/// Single-pass sorted UTF-8 JSON serializer + pre-envelope ASCII SHA-256 hasher.
/// Sorts every JSON object once (reusing `scratch`) and writes `out` while
/// hashing the exact pre-envelope ASCII payload (with optional root `"ok":true`).
fn write_sorted_json_utf8_and_hash_ascii<'a>(
    value: &'a Value,
    out: &mut Vec<u8>,
    hasher: &mut Sha256,
    inject_root_ok: bool,
    scratch: &mut Vec<(&'a str, &'a Value)>,
) {
    match value {
        Value::Null => {
            out.extend_from_slice(b"null");
            hasher.update(b"null");
        }
        Value::Bool(true) => {
            out.extend_from_slice(b"true");
            hasher.update(b"true");
        }
        Value::Bool(false) => {
            out.extend_from_slice(b"false");
            hasher.update(b"false");
        }
        Value::Number(num) => {
            let start = out.len();
            let _ = serde_json::to_writer(&mut *out, num);
            hasher.update(&out[start..]);
        }
        Value::String(s) => write_utf8_and_hash_ascii_str(s, out, hasher),
        Value::Array(items) => {
            out.push(b'[');
            hasher.update(b"[");
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                    hasher.update(b",");
                }
                write_sorted_json_utf8_and_hash_ascii(item, out, hasher, false, scratch);
            }
            out.push(b']');
            hasher.update(b"]");
        }
        Value::Object(map) => {
            let start = scratch.len();
            scratch.extend(map.iter().map(|(k, v)| (k.as_str(), v)));
            let need_ok = inject_root_ok && !map.contains_key("ok");
            scratch[start..].sort_unstable_by(|a, b| a.0.cmp(b.0));
            let end = scratch.len();
            out.push(b'{');
            hasher.update(b"{");
            let mut out_emitted = false;
            let mut hash_emitted = false;
            let mut ok_emitted = !need_ok;
            for idx in start..end {
                let (k, v) = scratch[idx];
                if !ok_emitted && k > "ok" {
                    if hash_emitted {
                        hasher.update(b",");
                    }
                    hasher.update(b"\"ok\":true");
                    hash_emitted = true;
                    ok_emitted = true;
                }
                if out_emitted {
                    out.push(b',');
                }
                if hash_emitted {
                    hasher.update(b",");
                }
                write_utf8_and_hash_ascii_str(k, out, hasher);
                out.push(b':');
                hasher.update(b":");
                write_sorted_json_utf8_and_hash_ascii(v, out, hasher, false, scratch);
                out_emitted = true;
                hash_emitted = true;
            }
            if !ok_emitted {
                if hash_emitted {
                    hasher.update(b",");
                }
                hasher.update(b"\"ok\":true");
            }
            out.push(b'}');
            hasher.update(b"}");
            scratch.truncate(start);
        }
    }
}

fn encode_v4_envelope_and_etag_ascii(
    data: &Value,
    request_id: &str,
    server_time_ms: i64,
) -> (Vec<u8>, String) {
    let rid = if request_id.is_empty() {
        "unassigned"
    } else {
        request_id
    };
    let mut out = Vec::with_capacity(256);
    let mut hasher = Sha256::new();
    let mut scratch = Vec::with_capacity(32);
    out.extend_from_slice(b"{\"data\":");
    write_sorted_json_utf8_and_hash_ascii(data, &mut out, &mut hasher, true, &mut scratch);
    hasher.update(b"\n");
    out.extend_from_slice(b",\"meta\":{\"requestId\":");
    let _ = serde_json::to_writer(&mut out, rid);
    out.extend_from_slice(b",\"serverTimeMs\":");
    let _ = write!(&mut out, "{server_time_ms}");
    out.extend_from_slice(b"}}");
    let digest = hex::encode(hasher.finalize());
    (out, digest)
}

/// Stream a JSON-escaped ASCII string (matching `serde_json` + Python
/// `ensure_ascii=True`) directly into a SHA-256 hasher with zero heap copies.
fn hash_json_str_ascii(hasher: &mut Sha256, s: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    hasher.update(b"\"");
    let bytes = s.as_bytes();
    let mut clean_start = 0usize;
    let mut idx = 0usize;
    while idx < bytes.len() {
        let b = bytes[idx];
        if (0x20..=0x7f).contains(&b) && b != b'"' && b != b'\\' {
            idx += 1;
            continue;
        }
        if clean_start < idx {
            hasher.update(&bytes[clean_start..idx]);
        }
        if b < 0x80 {
            match b {
                b'"' => hasher.update(b"\\\""),
                b'\\' => hasher.update(b"\\\\"),
                0x08 => hasher.update(b"\\b"),
                0x0c => hasher.update(b"\\f"),
                b'\n' => hasher.update(b"\\n"),
                b'\r' => hasher.update(b"\\r"),
                b'\t' => hasher.update(b"\\t"),
                ctrl => {
                    let esc = [
                        b'\\',
                        b'u',
                        b'0',
                        b'0',
                        HEX[(ctrl >> 4) as usize],
                        HEX[(ctrl & 0x0f) as usize],
                    ];
                    hasher.update(esc);
                }
            }
            idx += 1;
            clean_start = idx;
        } else {
            let ch = s[idx..].chars().next().expect("valid utf-8 boundary");
            let cp = ch as u32;
            if cp <= 0xffff {
                let esc = [
                    b'\\',
                    b'u',
                    HEX[((cp >> 12) & 0x0f) as usize],
                    HEX[((cp >> 8) & 0x0f) as usize],
                    HEX[((cp >> 4) & 0x0f) as usize],
                    HEX[(cp & 0x0f) as usize],
                ];
                hasher.update(esc);
            } else {
                let adj = cp - 0x1_0000;
                let hi = 0xd800 + (adj >> 10);
                let lo = 0xdc00 + (adj & 0x3ff);
                let esc = [
                    b'\\',
                    b'u',
                    HEX[((hi >> 12) & 0x0f) as usize],
                    HEX[((hi >> 8) & 0x0f) as usize],
                    HEX[((hi >> 4) & 0x0f) as usize],
                    HEX[(hi & 0x0f) as usize],
                    b'\\',
                    b'u',
                    HEX[((lo >> 12) & 0x0f) as usize],
                    HEX[((lo >> 8) & 0x0f) as usize],
                    HEX[((lo >> 4) & 0x0f) as usize],
                    HEX[(lo & 0x0f) as usize],
                ];
                hasher.update(esc);
            }
            idx += ch.len_utf8();
            clean_start = idx;
        }
    }
    if clean_start < bytes.len() {
        hasher.update(&bytes[clean_start..]);
    }
    hasher.update(b"\"");
}

struct Sha256IoWriter<'a>(&'a mut Sha256);

impl Write for Sha256IoWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn hash_sorted_json_ascii(value: &Value, hasher: &mut Sha256, inject_root_ok: bool) {
    match value {
        Value::Null => hasher.update(b"null"),
        Value::Bool(true) => hasher.update(b"true"),
        Value::Bool(false) => hasher.update(b"false"),
        Value::Number(num) => {
            let _ = serde_json::to_writer(Sha256IoWriter(hasher), num);
        }
        Value::String(s) => hash_json_str_ascii(hasher, s),
        Value::Array(items) => {
            hasher.update(b"[");
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    hasher.update(b",");
                }
                hash_sorted_json_ascii(item, hasher, false);
            }
            hasher.update(b"]");
        }
        Value::Object(map) => {
            let mut entries: Vec<(&str, &Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            let need_ok = inject_root_ok && !map.contains_key("ok");
            entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
            hasher.update(b"{");
            let mut emitted = false;
            let mut ok_emitted = !need_ok;
            for (k, v) in entries {
                if !ok_emitted && k > "ok" {
                    if emitted {
                        hasher.update(b",");
                    }
                    hasher.update(b"\"ok\":true");
                    emitted = true;
                    ok_emitted = true;
                }
                if emitted {
                    hasher.update(b",");
                }
                hash_json_str_ascii(hasher, k);
                hasher.update(b":");
                hash_sorted_json_ascii(v, hasher, false);
                emitted = true;
            }
            if !ok_emitted {
                if emitted {
                    hasher.update(b",");
                }
                hasher.update(b"\"ok\":true");
            }
            hasher.update(b"}");
        }
    }
}

/// Build `{"data":<sorted_json>,"meta":{"requestId":...,"serverTimeMs":...}}`
/// directly into a byte buffer without cloning `data`.
fn build_v4_envelope_bytes(data: &Value, request_id: &str, server_time_ms: i64) -> Vec<u8> {
    let rid = if request_id.is_empty() {
        "unassigned"
    } else {
        request_id
    };
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(b"{\"data\":");
    write_sorted_json_utf8(data, &mut out);
    out.extend_from_slice(b",\"meta\":{\"requestId\":");
    let _ = serde_json::to_writer(&mut out, rid);
    out.extend_from_slice(b",\"serverTimeMs\":");
    let _ = write!(&mut out, "{server_time_ms}");
    out.extend_from_slice(b"}}");
    out
}

/// Stream compact recursively key-sorted UTF-8 JSON directly into a SHA-256
/// hasher with zero `Value` clones or intermediate string allocation.
fn hash_sorted_json_utf8(value: &Value, hasher: &mut Sha256) {
    match value {
        Value::Null => hasher.update(b"null"),
        Value::Bool(true) => hasher.update(b"true"),
        Value::Bool(false) => hasher.update(b"false"),
        Value::Number(num) => {
            let _ = serde_json::to_writer(Sha256IoWriter(hasher), num);
        }
        Value::String(s) => {
            let _ = serde_json::to_writer(Sha256IoWriter(hasher), s);
        }
        Value::Array(items) => {
            hasher.update(b"[");
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    hasher.update(b",");
                }
                hash_sorted_json_utf8(item, hasher);
            }
            hasher.update(b"]");
        }
        Value::Object(map) => {
            let mut entries: Vec<(&str, &Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
            hasher.update(b"{");
            for (idx, (k, v)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    hasher.update(b",");
                }
                let _ = serde_json::to_writer(Sha256IoWriter(hasher), k);
                hasher.update(b":");
                hash_sorted_json_utf8(v, hasher);
            }
            hasher.update(b"}");
        }
    }
}

/// Compute the hex SHA-256 of `data` serialized with sorted object keys,
/// streaming directly into the hasher without cloning `data`.
pub(crate) fn sorted_json_sha256_hex(data: &Value) -> String {
    let mut hasher = Sha256::new();
    hash_sorted_json_utf8(data, &mut hasher);
    hex::encode(hasher.finalize())
}

/// Stream a complete projected API v4 envelope directly into one `Vec<u8>`
/// without cloning `data` or allocating an intermediate JSON string.
pub(crate) fn encode_v4_envelope_bytes(
    data: &Value,
    request_id: &str,
    server_time_ms: i64,
) -> Vec<u8> {
    build_v4_envelope_bytes(data, request_id, server_time_ms)
}

/// Single-pass sorted UTF-8 envelope encoding + SHA-256 of the sorted UTF-8
/// `data` slice (byte-identical to [`sorted_json_sha256_hex`] +
/// [`encode_v4_envelope_bytes`], in one traversal and one contiguous hash).
pub(crate) fn encode_v4_envelope_and_utf8_sha256(
    data: &Value,
    request_id: &str,
    server_time_ms: i64,
) -> (Vec<u8>, String) {
    let rid = if request_id.is_empty() {
        "unassigned"
    } else {
        request_id
    };
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(b"{\"data\":");
    let data_start = out.len();
    write_sorted_json_utf8(data, &mut out);
    let data_end = out.len();
    let etag = hex::encode(Sha256::digest(&out[data_start..data_end]));
    out.extend_from_slice(b",\"meta\":{\"requestId\":");
    let _ = serde_json::to_writer(&mut out, rid);
    out.extend_from_slice(b",\"serverTimeMs\":");
    let _ = write!(&mut out, "{server_time_ms}");
    out.extend_from_slice(b"}}");
    (out, etag)
}

/// Build a projected API v4 non-conditional response (mutations `POST`/`PUT`/
/// `PATCH`/`DELETE` and `201 Created`) matching `packages/tofu-front-rs/host/src/routes/envelopes.rs`:
/// wraps recursively sorted `data` in `{"data":...,"meta":{"requestId":...,"serverTimeMs":...}}`
/// without setting `ETag`, and defaults `Cache-Control` to `no-store` (matching
/// `raw_json_response` and `v4_problem`). Callers needing a different header
/// call `v4_json_response_with_headers` or `v4_conditional_read_response`.
pub(crate) fn v4_json_response(
    method: &Method,
    status: StatusCode,
    data: &Value,
    request_id: &str,
) -> Response<BoxBody> {
    v4_json_response_with_headers(method, status, data, request_id, Some("no-store"), &[])
}

pub(crate) fn v4_json_response_with_headers(
    method: &Method,
    status: StatusCode,
    data: &Value,
    request_id: &str,
    cache_control: Option<&str>,
    extra_headers: &[(HeaderName, HeaderValue)],
) -> Response<BoxBody> {
    let body = build_v4_envelope_bytes(data, request_id, now_millis());
    json_bytes_response(method, status, body, cache_control, extra_headers)
}

/// Escape every non-ASCII code point in a JSON string using lowercase `\uXXXX`
/// (and UTF-16 surrogate pairs for code points above `U+FFFF`), matching
/// Python's `json.dumps(..., ensure_ascii=True)` used by Quart's
/// `DefaultJSONProvider` when hashing the pre-envelope `api_ok(...)` payload
/// for weak ETag derivation.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn escape_json_ascii(json: &str) -> String {
    if json.is_ascii() {
        return json.to_owned();
    }
    let mut out = String::with_capacity(json.len() + 32);
    for ch in json.chars() {
        let cp = ch as u32;
        if cp <= 0x7f {
            out.push(ch);
        } else if cp <= 0xffff {
            use std::fmt::Write;
            let _ = write!(out, "\\u{cp:04x}");
        } else {
            use std::fmt::Write;
            let adjusted = cp - 0x1_0000;
            let hi = 0xd800 + (adjusted >> 10);
            let lo = 0xdc00 + (adjusted & 0x3ff);
            let _ = write!(out, "\\u{hi:04x}\\u{lo:04x}");
        }
    }
    out
}

/// Build a projected API v4 conditional GET/HEAD response matching
/// `packages/tofu-front-rs/host/src/routes/envelopes.rs`:
/// - derives weak ETag `W/"<sha256[:32]>"` by streaming recursively sorted-key
///   ASCII JSON directly into SHA-256 (zero `Value` clones, zero JSON encoding
///   on `304 Not Modified`);
/// - sets `Cache-Control: private, no-cache`;
/// - wraps `data` in `{"data":...,"meta":{"requestId":...,"serverTimeMs":...}}`
///   and negotiates gzip content-coding when `Accept-Encoding: gzip` is sent
///   and compression strictly reduces wire length.
pub(crate) fn v4_conditional_read_response(
    method: &Method,
    headers: &HeaderMap,
    data: &Value,
    request_id: &str,
) -> Response<BoxBody> {
    let (raw_body, digest) = if headers.contains_key(IF_NONE_MATCH) {
        // Hash-only fast path so 304 Not Modified avoids envelope allocation.
        let mut hasher = Sha256::new();
        hash_sorted_json_ascii(data, &mut hasher, true);
        hasher.update(b"\n");
        let digest = hex::encode(hasher.finalize());
        let tag = &digest[..32];
        let weak_etag = format!("W/\"{tag}\"");
        if if_none_match_matches(headers, tag, true) {
            let mut response = Response::new(full_body(Bytes::new()));
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            if let Ok(value) = HeaderValue::from_str(&weak_etag) {
                response.headers_mut().insert(ETAG, value);
            }
            response
                .headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
            response
                .headers_mut()
                .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
            return response;
        }
        (
            build_v4_envelope_bytes(data, request_id, now_millis()),
            digest,
        )
    } else {
        // Single-pass sorted UTF-8 body + ASCII pre-envelope ETag digest.
        encode_v4_envelope_and_etag_ascii(data, request_id, now_millis())
    };
    let tag = &digest[..32];
    let weak_etag = format!("W/\"{tag}\"");
    let mut extra = Vec::with_capacity(3);
    if let Ok(value) = HeaderValue::from_str(&weak_etag) {
        extra.push((ETAG, value));
    }
    extra.push((VARY, HeaderValue::from_static("Accept-Encoding")));
    let body: Bytes = if accepts_gzip(headers) {
        if let Some(gz) = gzip_if_smaller(&raw_body) {
            extra.push((CONTENT_ENCODING, HeaderValue::from_static("gzip")));
            gz
        } else {
            Bytes::from(raw_body)
        }
    } else {
        Bytes::from(raw_body)
    };
    json_bytes_response(
        method,
        StatusCode::OK,
        body,
        Some("private, no-cache"),
        &extra,
    )
}

/// Emit an RFC 7807 `application/problem+json` response matching
/// `packages/tofu-front-rs/host/src/routes/envelopes.rs`.
pub(crate) fn v4_problem(
    method: &Method,
    status: StatusCode,
    code: &str,
    title: &str,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let mut response =
        crate::v4_problem_response(status, code, title, detail, instance, request_id);
    if method == Method::HEAD {
        *response.body_mut() = full_body(Bytes::new());
    }
    response
}

pub(crate) fn v4_status_title(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "Bad request",
        StatusCode::UNAUTHORIZED => "Authentication required",
        StatusCode::FORBIDDEN => "Permission denied",
        StatusCode::NOT_FOUND => "Resource not found",
        StatusCode::METHOD_NOT_ALLOWED => "Method not allowed",
        StatusCode::CONFLICT => "Conflict",
        StatusCode::PAYLOAD_TOO_LARGE => "Payload too large",
        StatusCode::UPGRADE_REQUIRED => "API client upgrade required",
        StatusCode::TOO_MANY_REQUESTS => "Rate limit exceeded",
        StatusCode::INTERNAL_SERVER_ERROR => "Internal server error",
        StatusCode::SERVICE_UNAVAILABLE => "Service unavailable",
        _ => "HTTP error",
    }
}

/// Build a raw (non-v4-enveloped) JSON response.
///
/// Restricted to non-v4 wire protocols (health/liveness, OpenAI/Anthropic
/// compat, browser extension poll) and explicitly documented domain envelopes.
/// Generic `/api/v4/*` routes must use `v4_json_response`,
/// `v4_conditional_read_response`, or `v4_problem*` instead.
pub(crate) fn raw_json_response(
    method: &Method,
    status: StatusCode,
    value: &Value,
) -> Response<BoxBody> {
    raw_json_response_with_headers(method, status, value, Some("no-store"), &[])
}

/// Build a raw JSON response with explicit `Cache-Control` and extra headers
/// (e.g. `x-request-id` for the browser extension wire protocol).
pub(crate) fn raw_json_response_with_headers(
    method: &Method,
    status: StatusCode,
    value: &Value,
    cache_control: Option<&str>,
    extra_headers: &[(HeaderName, HeaderValue)],
) -> Response<BoxBody> {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    json_bytes_response(method, status, bytes, cache_control, extra_headers)
}

/// Build a raw JSON response with deterministically sorted object keys and a
/// trailing newline (used by documented orchestration mutation envelopes).
pub(crate) fn raw_json_response_sorted_nl(
    method: &Method,
    status: StatusCode,
    value: &Value,
) -> Response<BoxBody> {
    let sorted = sort_json_value(value);
    let mut bytes = serde_json::to_vec(&sorted).unwrap_or_else(|_| b"{}".to_vec());
    bytes.push(b'\n');
    json_bytes_response(method, status, bytes, Some("no-store"), &[])
}

/// Emit an RFC 7807 `application/problem+json` response carrying domain-specific
/// extension members alongside the standard problem fields.
#[allow(clippy::too_many_arguments)]
pub(crate) fn v4_problem_with_extensions(
    method: &Method,
    status: StatusCode,
    code: &str,
    title: &str,
    detail: &str,
    instance: &str,
    request_id: &str,
    extensions: &Map<String, Value>,
) -> Response<BoxBody> {
    let mut obj = Map::with_capacity(7 + extensions.len());
    obj.insert(
        "type".to_owned(),
        Value::String(format!("urn:tofu:problem:{code}")),
    );
    obj.insert("title".to_owned(), Value::String(title.to_owned()));
    obj.insert("status".to_owned(), Value::from(status.as_u16()));
    obj.insert("detail".to_owned(), Value::String(detail.to_owned()));
    obj.insert("instance".to_owned(), Value::String(instance.to_owned()));
    obj.insert("code".to_owned(), Value::String(code.to_owned()));
    obj.insert("requestId".to_owned(), Value::String(request_id.to_owned()));
    for (k, v) in extensions {
        obj.insert(k.clone(), v.clone());
    }
    let bytes = serde_json::to_vec(&Value::Object(obj)).unwrap_or_else(|_| b"{}".to_vec());
    let len = bytes.len();
    let body = if method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from(bytes))
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/problem+json"),
    );
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(val) = HeaderValue::from_str(request_id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static("x-request-id"), val);
    }
    response.extensions_mut().insert(crate::ResponseErrorMeta {
        code: code.to_owned(),
        kind: "http".to_owned(),
        message: detail.to_owned(),
    });
    response
}

pub(crate) fn v4_status_problem(
    method: &Method,
    status: StatusCode,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let code = match status {
        StatusCode::BAD_GATEWAY => "bad_gateway",
        StatusCode::GATEWAY_TIMEOUT => "gateway_timeout",
        StatusCode::SERVICE_UNAVAILABLE => "service_unavailable",
        StatusCode::BAD_REQUEST => "bad_request",
        _ => "http_error",
    };
    v4_problem(
        method,
        status,
        code,
        v4_status_title(status),
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_bad_request(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::BAD_REQUEST,
        "bad_request",
        "Bad request",
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_forbidden(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::FORBIDDEN,
        "permission_denied",
        "Permission denied",
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_not_found(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::NOT_FOUND,
        "not_found",
        "Resource not found",
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_unauthorized(
    method: &Method,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "Authentication required",
        "Authentication required",
        instance,
        request_id,
    )
}

pub(crate) fn v4_problem_with_code(
    method: &Method,
    status: StatusCode,
    code: &str,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        status,
        code,
        v4_status_title(status),
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_conflict(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::CONFLICT,
        "conflict",
        "Conflict",
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_internal_error(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        "Internal server error",
        detail,
        instance,
        request_id,
    )
}

/// Attach the real server-side cause to an error response without changing the
/// public body. The log record keeps the cause; the wire body stays redacted.
pub(crate) fn attach_error_cause(
    mut response: Response<BoxBody>,
    code: Option<&str>,
    kind: &str,
    message: impl Into<String>,
) -> Response<BoxBody> {
    let mut meta = response
        .extensions_mut()
        .remove::<crate::ResponseErrorMeta>()
        .unwrap_or_default();
    if let Some(code) = code {
        meta.code = code.to_owned();
    }
    meta.kind = kind.to_owned();
    meta.message = message.into();
    response.extensions_mut().insert(meta);
    response
}

pub(crate) fn v4_service_unavailable(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::SERVICE_UNAVAILABLE,
        "service_unavailable",
        "Service unavailable",
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_native_runtime_unavailable(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::SERVICE_UNAVAILABLE,
        "native_runtime_unavailable",
        "Service unavailable",
        detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_payload_too_large(
    method: &Method,
    max_bytes: usize,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let detail = format!(
        "Payload too large (max {:.1} MB)",
        max_bytes as f64 / (1024.0 * 1024.0)
    );
    v4_problem(
        method,
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        "Payload too large",
        &detail,
        instance,
        request_id,
    )
}

pub(crate) fn v4_problem_with_headers(
    method: &Method,
    status: StatusCode,
    code: &str,
    title: &str,
    detail: &str,
    instance: &str,
    request_id: &str,
    extra_headers: &[(HeaderName, HeaderValue)],
) -> Response<BoxBody> {
    let mut response = v4_problem(method, status, code, title, detail, instance, request_id);
    for (name, value) in extra_headers {
        response.headers_mut().insert(name.clone(), value.clone());
    }
    response
}

/// Map a [`RouteStorageError`] to an RFC 7807 response on projected v4 routes
/// (mirroring `packages/tofu-front-rs/host/src/routes/mod.rs` + `packages/tofu-front-rs/host/src/routes/envelopes.rs`
/// + `packages/tofu-core-utils/src`).
pub(crate) fn v4_storage_problem(
    method: &Method,
    error: &RouteStorageError,
    instance: &str,
    request_id: &str,
    db_safe: bool,
) -> Response<BoxBody> {
    let cause = if error.message.trim().is_empty() {
        error.code.clone()
    } else {
        format!("{}: {}", error.code, error.message)
    };
    let status = error.http_status();
    if status == StatusCode::CONFLICT {
        let detail = if db_safe {
            error.code.as_str()
        } else {
            "The resource changed concurrently; retry the request."
        };
        let response = v4_problem(
            method, status, "conflict", "Conflict", detail, instance, request_id,
        );
        return attach_error_cause(response, None, "storage", cause);
    }
    if status == StatusCode::SERVICE_UNAVAILABLE {
        if db_safe {
            let response = v4_problem(
                method,
                status,
                "service_unavailable",
                "Service unavailable",
                &error.code,
                instance,
                request_id,
            );
            return attach_error_cause(response, None, "storage", cause);
        }
        if matches!(error.code.as_str(), "database_timeout" | "database_busy") {
            let response = v4_problem(
                method,
                status,
                "service_unavailable",
                "Service unavailable",
                "The storage authority did not complete this request in time.",
                instance,
                request_id,
            );
            return attach_error_cause(response, None, "storage", cause);
        }
    }
    let response = v4_problem(
        method,
        status,
        "storage_unavailable",
        "Storage request failed",
        "The storage authority could not complete this request.",
        instance,
        request_id,
    );
    attach_error_cause(response, None, "storage", cause)
}

// ── Request JSON body parsing (mirrors `packages/tofu-front-rs/host/src/routes/mod.rs`) ───────

fn request_is_json(headers: &HeaderMap) -> bool {
    let Some(ct) = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let mime = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    mime == "application/json" || (mime.starts_with("application/") && mime.ends_with("+json"))
}

/// Build a `303 See Other` no-store, no-referrer redirect response without
/// panicking if `target` contains invalid HTTP header bytes.
pub(crate) fn redirect_see_other(
    method: &Method,
    request_id: &str,
    target: &str,
) -> Response<BoxBody> {
    let Ok(location) = HeaderValue::from_str(target) else {
        return v4_internal_error(method, "Invalid redirect target", target, request_id);
    };
    v4_json_response_with_headers(
        method,
        StatusCode::SEE_OTHER,
        &serde_json::json!({}),
        request_id,
        Some("no-store"),
        &[
            (http::header::LOCATION, location),
            (
                http::header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            ),
        ],
    )
}

/// Parse an upstream/external HTTP JSON body into `Value`, logging a warning
/// when a non-empty payload is not valid JSON instead of silently swallowing
/// the parse failure as `Value::Null`.
pub(crate) fn parse_upstream_json_lossy(body: &[u8], context: &str) -> Value {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Value::Null;
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(value) => value,
        Err(err) => {
            eprintln!(
                "[{context}] upstream response was not valid JSON ({} bytes): {err}",
                body.len()
            );
            Value::Null
        }
    }
}

/// Parse a request JSON body into an object map, mirroring
/// `packages/tofu-front-rs/host/src/routes/mod.rs`.
pub(crate) fn parse_json_body(
    body: &[u8],
    headers: &HeaderMap,
    force: bool,
    strict: bool,
    exact: Option<&[&str]>,
) -> Result<Map<String, Value>, String> {
    let trimmed = body
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|start| &body[start..])
        .unwrap_or(&[]);
    if trimmed.is_empty() {
        return Ok(Map::new());
    }
    if !force && !request_is_json(headers) {
        let missing_content_type = !headers.contains_key(CONTENT_TYPE);
        let looks_like_json = matches!(trimmed.first(), Some(b'{' | b'['));
        if !(missing_content_type && looks_like_json) {
            if strict {
                return Err("Request body contains malformed JSON".to_owned());
            }
            return Ok(Map::new());
        }
    }
    let parsed: Value = match serde_json::from_slice(trimmed) {
        Ok(value) => value,
        Err(_) if !strict => return Ok(Map::new()),
        Err(_) => return Err("Request body contains malformed JSON".to_owned()),
    };
    let map = match parsed {
        Value::Null => Map::new(),
        Value::Object(map) => map,
        _ => return Err("Request body must be a JSON object".to_owned()),
    };
    if let Some(allowed) = exact {
        let allowed_set: BTreeSet<&str> = allowed.iter().copied().collect();
        let unknown: Vec<&str> = map
            .keys()
            .map(String::as_str)
            .filter(|key| !allowed_set.contains(key))
            .collect();
        if !unknown.is_empty() {
            let mut sorted = unknown;
            sorted.sort_unstable();
            return Err(format!("Unexpected field(s): {}", sorted.join(", ")));
        }
    }
    Ok(map)
}

pub(crate) fn require_str(
    body: &Map<String, Value>,
    field: &str,
    max_len: Option<usize>,
) -> Result<String, String> {
    let Some(val) = body.get(field) else {
        return Err(format!("{field} is required"));
    };
    if val.is_null() {
        return Err(format!("{field} is required"));
    }
    let Some(text) = val.as_str() else {
        return Err(format!("{field} must be a string"));
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} is required"));
    }
    if let Some(limit) = max_len {
        if trimmed.chars().count() > limit {
            return Err(format!("{field} too long (max {limit} chars)"));
        }
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn optional_str(
    body: &Map<String, Value>,
    field: &str,
    default: &str,
    max_len: Option<usize>,
) -> Result<String, String> {
    let Some(val) = body.get(field) else {
        return Ok(default.to_owned());
    };
    if val.is_null() {
        return Ok(default.to_owned());
    }
    let Some(text) = val.as_str() else {
        return Err(format!("{field} must be a string"));
    };
    let trimmed = text.trim();
    if let Some(limit) = max_len {
        if trimmed.chars().count() > limit {
            return Err(format!("{field} too long (max {limit} chars)"));
        }
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn coerce_int(val: &Value, field: &str) -> Result<i64, String> {
    match val {
        Value::Bool(_) => Err(format!("{field} must be an integer")),
        Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                Ok(i)
            } else if let Some(f) = num.as_f64() {
                if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64
                {
                    Ok(f as i64)
                } else {
                    Err(format!("{field} must be an integer"))
                }
            } else {
                Err(format!("{field} must be an integer"))
            }
        }
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("{field} must be an integer")),
        _ => Err(format!("{field} must be an integer")),
    }
}

pub(crate) fn optional_int(
    body: &Map<String, Value>,
    field: &str,
    default: Option<i64>,
    min: Option<i64>,
    max: Option<i64>,
) -> Result<Option<i64>, String> {
    let Some(val) = body.get(field) else {
        return Ok(default);
    };
    if val.is_null() {
        return Ok(default);
    }
    let n = coerce_int(val, field)?;
    if let Some(lo) = min {
        if n < lo {
            return Err(format!("{field} must be >= {lo}"));
        }
    }
    if let Some(hi) = max {
        if n > hi {
            return Err(format!("{field} must be <= {hi}"));
        }
    }
    Ok(Some(n))
}

pub(crate) fn optional_bool(
    body: &Map<String, Value>,
    field: &str,
    default: bool,
) -> Result<bool, String> {
    let Some(val) = body.get(field) else {
        return Ok(default);
    };
    if val.is_null() {
        return Ok(default);
    }
    match val {
        Value::Bool(b) => Ok(*b),
        Value::Number(n) => Ok(n.as_f64().is_some_and(|v| v != 0.0)),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" | "" => Ok(false),
            _ => Err(format!("{field} must be a boolean")),
        },
        _ => Err(format!("{field} must be a boolean")),
    }
}

pub(crate) fn optional_list_str(
    body: &Map<String, Value>,
    field: &str,
) -> Result<Vec<String>, String> {
    let Some(val) = body.get(field) else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let Some(arr) = val.as_array() else {
        return Err(format!("{field} must be a list"));
    };
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let Some(text) = item.as_str() else {
            return Err(format!("{field}[{idx}] must be a str"));
        };
        out.push(text.to_owned());
    }
    Ok(out)
}

/// Extract a JSON object map without panicking when an internal builder
/// unexpectedly yields a non-object value.
pub(crate) fn json_object_map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Lossy percent-decoding (`%XX` -> byte, invalid escapes kept literal, UTF-8
/// decoded with replacement).
pub(crate) fn percent_unquote(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                tofu_bytes_util::hex_val(bytes[i + 1]),
                tofu_bytes_util::hex_val(bytes[i + 2]),
            ) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Derive a safe OAuth callback redirect URI from incoming request headers,
/// honoring `Origin` / `X-Forwarded-*` / `Host` (including bracketed IPv6
/// loopback) and defaulting to `http://127.0.0.1:15000{callback_path}`.
pub(crate) fn suggested_redirect_uri_for(headers: &HeaderMap, callback_path: &str) -> String {
    let valid_origin = |raw: &str| -> Option<String> {
        let parsed = url::Url::parse(raw.trim()).ok()?;
        let host = parsed.host_str()?;
        let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
        if parsed.scheme() == "https" || (loopback && parsed.scheme() == "http") {
            Some(parsed.origin().ascii_serialization())
        } else {
            None
        }
    };
    if let Some(origin) = headers
        .get(http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .and_then(valid_origin)
    {
        return format!("{origin}{callback_path}");
    }
    let forwarded_proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|s| matches!(*s, "http" | "https"));
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(http::header::HOST))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('@'));
    if let Some(host) = host {
        let host_name = if let Some(rest) = host.strip_prefix('[') {
            match rest.find(']') {
                Some(end) => &host[..=end + 1],
                None => host,
            }
        } else {
            host.split(':').next().unwrap_or(host)
        };
        let loopback = matches!(host_name, "localhost" | "127.0.0.1" | "[::1]");
        let scheme = forwarded_proto.unwrap_or(if loopback { "http" } else { "https" });
        if let Some(origin) = valid_origin(&format!("{scheme}://{host}")) {
            return format!("{origin}{callback_path}");
        }
    }
    format!("http://localhost:15000{callback_path}")
}

// ── Native conversation-sync/v3 error helpers ─────────────────────────

/// Native `tofu.conversation-sync/v3` error JSON matching
/// `packages/tofu-front-rs/host/src/routes/envelopes.rs` on `NativeContractBlueprint` (sorted keys + trailing `\n`).
pub(crate) fn native_error_response(
    method: &Method,
    status: StatusCode,
    error: &str,
    field: Option<&str>,
    request_id: &str,
) -> Response<BoxBody> {
    let mut body = Map::new();
    body.insert("error".to_owned(), Value::String(error.to_owned()));
    if let Some(field) = field {
        body.insert("field".to_owned(), Value::String(field.to_owned()));
    }
    body.insert("ok".to_owned(), Value::Bool(false));
    if !request_id.is_empty() {
        body.insert(
            "request_id".to_owned(),
            Value::String(request_id.to_owned()),
        );
    }
    let mut bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
    bytes.push(b'\n');
    let mut response = json_bytes_response(method, status, bytes, None, &[]);
    response.extensions_mut().insert(crate::ResponseErrorMeta {
        code: error.to_owned(),
        kind: "http".to_owned(),
        message: error.to_owned(),
    });
    response
}

/// Native `tofu.conversation-sync/v3` storage failure mapping matching
/// `packages/tofu-front-rs/host/src/routes`.
pub(crate) fn native_storage_error_response(
    method: &Method,
    error: &RouteStorageError,
    operation: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let status = error.http_status();
    let retry_after_ms = error.retry_after_ms.unwrap_or(0);
    let mut body = Map::new();
    body.insert("ok".to_owned(), Value::Bool(false));
    body.insert(
        "operationId".to_owned(),
        error
            .operation_id
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    if !request_id.is_empty() {
        body.insert(
            "request_id".to_owned(),
            Value::String(request_id.to_owned()),
        );
    }
    body.insert("retryAfterMs".to_owned(), Value::from(retry_after_ms));
    body.insert("storageCode".to_owned(), Value::String(error.code.clone()));

    let mut extra_headers = Vec::new();
    match status {
        StatusCode::SERVICE_UNAVAILABLE => {
            let retry_after_s = std::cmp::max(1, retry_after_ms.saturating_add(999) / 1000);
            body.insert("retryAfter".to_owned(), Value::from(retry_after_s));
            body.insert(
                "error".to_owned(),
                serde_json::json!({
                    "context": operation,
                    "detail": format!(
                        "数据库暂时无法完成请求，请稍后重试。 / Storage temporarily unavailable; retry shortly.\n{}",
                        error.message
                    ),
                    "extensions": {
                        "operationId": error.operation_id,
                        "storageCode": error.code,
                    },
                    "kind": "storage_unavailable",
                    "retryable": error.retryable,
                    "source": "storage",
                }),
            );
            if let Ok(value) = HeaderValue::from_str(&retry_after_s.to_string()) {
                extra_headers.push((RETRY_AFTER, value));
            }
        }
        StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND | StatusCode::CONFLICT => {
            body.insert("error".to_owned(), Value::String(error.message.clone()));
        }
        StatusCode::PAYLOAD_TOO_LARGE => {
            body.insert(
                "error".to_owned(),
                Value::String(
                    "This turn is too large to save. Remove a large inline attachment and retry."
                        .to_owned(),
                ),
            );
        }
        _ => {
            body.insert(
                "error".to_owned(),
                serde_json::json!({
                    "context": operation,
                    "detail": error.message,
                    "extensions": {
                        "operationId": error.operation_id,
                        "storageCode": error.code,
                    },
                    "kind": "internal",
                    "retryable": false,
                    "source": "storage",
                }),
            );
        }
    }
    let mut bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
    bytes.push(b'\n');
    let cause = if error.message.trim().is_empty() {
        error.code.clone()
    } else {
        format!("{}: {}", error.code, error.message)
    };
    attach_error_cause(
        json_bytes_response(method, status, bytes, None, &extra_headers),
        None,
        "storage",
        cause,
    )
}

/// Evaluate `If-None-Match` against `bare_tag` (the unquoted token).
/// When `weak` is `true`, weak comparison (`W/"tag"` == `"tag"`) is used;
/// when `weak` is `false`, strong comparison (`"tag"` only, matching Werkzeug
/// `etag in request.if_none_match`) is used.
pub(crate) fn if_none_match_matches(headers: &HeaderMap, bare_tag: &str, weak: bool) -> bool {
    for value in headers.get_all(IF_NONE_MATCH) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for raw_candidate in text.split(',') {
            let candidate = raw_candidate.trim();
            if candidate == "*" {
                return true;
            }
            let (is_weak, quoted) = if let Some(rest) = candidate.strip_prefix("W/") {
                (true, rest.trim())
            } else {
                (false, candidate)
            };
            if !weak && is_weak {
                continue;
            }
            if let Some(inner) = quoted
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
            {
                if inner == bare_tag {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn if_none_match_handles_weak_strong_and_star() {
        let mut headers = HeaderMap::new();
        headers.insert(IF_NONE_MATCH, HeaderValue::from_static("W/\"abc123\""));
        assert!(if_none_match_matches(&headers, "abc123", true));
        assert!(!if_none_match_matches(&headers, "abc123", false));

        headers.insert(
            IF_NONE_MATCH,
            HeaderValue::from_static("\"xyz\", \"abc123\""),
        );
        assert!(if_none_match_matches(&headers, "abc123", true));
        assert!(if_none_match_matches(&headers, "abc123", false));

        headers.insert(IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(if_none_match_matches(&headers, "anything", false));
    }

    #[test]
    fn parse_json_body_enforces_exact_and_type_checks() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let ok = parse_json_body(br#"{"name":"a"}"#, &headers, false, false, Some(&["name"]));
        assert!(ok.is_ok());

        let unknown = parse_json_body(
            br#"{"name":"a","extra":1,"bad":2}"#,
            &headers,
            false,
            false,
            Some(&["name"]),
        );
        assert_eq!(unknown.unwrap_err(), "Unexpected field(s): bad, extra");

        let array = parse_json_body(b"[1,2]", &headers, false, false, None);
        assert_eq!(array.unwrap_err(), "Request body must be a JSON object");

        let empty = parse_json_body(b"", &headers, false, false, Some(&["name"]));
        assert_eq!(empty.unwrap(), Map::new());
    }

    #[test]
    fn require_principal_fails_closed_with_401() {
        let missing =
            require_principal(None, &Method::GET, "/api/v4/router/projects", "req-1").unwrap_err();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

        let make_auth = |owner_user_id: Option<i64>| AuthContext {
            key_id: "k1".to_owned(),
            name: "test".to_owned(),
            scopes: BTreeSet::new(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id,
            account_user_id: String::new(),
            tenant_id: None,
        };

        let zero_owner = make_auth(Some(0));
        let invalid = require_principal(
            Some(&zero_owner),
            &Method::POST,
            "/api/v4/project/coordination/assignments",
            "req-2",
        )
        .unwrap_err();
        assert_eq!(invalid.status(), StatusCode::UNAUTHORIZED);

        let valid = make_auth(Some(7));
        let ok = require_principal(
            Some(&valid),
            &Method::GET,
            "/api/v4/router/projects",
            "req-3",
        )
        .expect("positive owner principal");
        assert_eq!(ok.owner_user_id, Some(7));
    }

    #[tokio::test]
    async fn v4_storage_problem_maps_conflict_without_tripping_storage_unavailable() {
        use http_body_util::BodyExt as _;

        let conflict = RouteStorageError::new(
            "database_conflict",
            "Conversation changed while reading deliverables",
            true,
            None,
            Some("turn.sync.page".to_owned()),
        );
        let resp = v4_storage_problem(
            &Method::GET,
            &conflict,
            "/api/v4/project/coordination/deliverables",
            "req-conflict",
            false,
        );
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "conflict");
        assert_ne!(body["code"], "storage_unavailable");

        let db_safe_resp = v4_storage_problem(
            &Method::GET,
            &conflict,
            "/api/v4/conversations/c1",
            "req-conflict-safe",
            true,
        );
        assert_eq!(db_safe_resp.status(), StatusCode::CONFLICT);
        let bytes = db_safe_resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "conflict");
        assert_eq!(body["detail"], "database_conflict");

        let outage = RouteStorageError::new(
            "database_unavailable",
            "storage host disconnected",
            true,
            None,
            Some("turn.sync.page".to_owned()),
        );
        let outage_resp = v4_storage_problem(
            &Method::GET,
            &outage,
            "/api/v4/project/coordination/deliverables",
            "req-outage",
            false,
        );
        assert_eq!(outage_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = outage_resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "storage_unavailable");
    }

    #[tokio::test]
    async fn v4_storage_problem_keeps_request_timeouts_out_of_the_outage_shape() {
        use http_body_util::BodyExt as _;

        for code in ["database_timeout", "database_busy"] {
            let error =
                RouteStorageError::new(code, "request deadline elapsed", true, Some(25), None);
            for db_safe in [false, true] {
                let resp = v4_storage_problem(
                    &Method::GET,
                    &error,
                    "/api/v4/project/coordination/conversations",
                    "req-timeout",
                    db_safe,
                );
                assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
                let bytes = resp.into_body().collect().await.unwrap().to_bytes();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["code"], "service_unavailable");
                assert_ne!(body["code"], "storage_unavailable");
                if db_safe {
                    assert_eq!(body["detail"], code);
                }
            }
        }
    }

    #[tokio::test]
    async fn streaming_sorted_json_and_etag_match_legacy_reference_and_negotiate_gzip() {
        use flate2::read::GzDecoder;
        use http::header::ACCEPT_ENCODING;
        use http_body_util::BodyExt as _;
        use serde_json::json;
        use std::io::Read as _;

        let samples = vec![
            json!({
                "zeta": "中文测试\n\t\"quote\"\\slash\u{0007}\u{0008}\u{000c}\u{001f}🚀",
                "alpha": [1, -42, 3.25, true, false, null, {"b": 2, "a": 1}],
                "nested": {"中文key": "值😀", "m": {"z": 0, "a": 9}}
            }),
            json!({"ok": false, "b": "keep explicit ok", "a": 1}),
            json!({}),
            json!({"z": 1, "a": 2}),
            json!([1, "中文", {"k": "v"}]),
        ];

        for sample in samples {
            // 1. Streaming UTF-8 sorted JSON matches `serde_json::to_string(&sort_json_value(&sample))` byte-for-byte.
            let mut streamed = Vec::new();
            write_sorted_json_utf8(&sample, &mut streamed);
            let legacy = serde_json::to_string(&sort_json_value(&sample)).unwrap();
            assert_eq!(String::from_utf8(streamed).unwrap(), legacy);

            // 2. Streaming ASCII-escaped SHA-256 matches legacy `sort_json_value` + `escape_json_ascii` byte-for-byte.
            let mut fast_hasher = Sha256::new();
            hash_sorted_json_ascii(&sample, &mut fast_hasher, true);
            fast_hasher.update(b"\n");
            let fast_hex = hex::encode(fast_hasher.finalize());

            let sorted = sort_json_value(&sample);
            let pre_envelope = match &sorted {
                Value::Object(map) => {
                    let mut with_ok = map.clone();
                    with_ok.entry("ok".to_owned()).or_insert(Value::Bool(true));
                    sort_json_value(&Value::Object(with_ok))
                }
                other => other.clone(),
            };
            let legacy_ascii = escape_json_ascii(&serde_json::to_string(&pre_envelope).unwrap());
            let mut legacy_hasher = Sha256::new();
            legacy_hasher.update(legacy_ascii.as_bytes());
            legacy_hasher.update(b"\n");
            let legacy_hex = hex::encode(legacy_hasher.finalize());
            assert_eq!(fast_hex, legacy_hex);

            // 2b. Single-pass envelope + ASCII ETag matches two-pass byte-for-byte.
            let (sp_env, sp_ascii_hex) =
                encode_v4_envelope_and_etag_ascii(&sample, "req-sp", 12345);
            assert_eq!(sp_ascii_hex, legacy_hex);
            assert_eq!(sp_env, build_v4_envelope_bytes(&sample, "req-sp", 12345));

            // 2c. Single-pass envelope + UTF-8 SHA-256 matches two-pass byte-for-byte.
            let (sp_utf8_env, sp_utf8_hex) =
                encode_v4_envelope_and_utf8_sha256(&sample, "req-sp", 12345);
            assert_eq!(sp_utf8_hex, sorted_json_sha256_hex(&sample));
            assert_eq!(sp_utf8_env, sp_env);
        }

        // 3. Large conditional read negotiates gzip and preserves identical weak ETag for instant 304.
        let large = json!({
            "items": (0..64).map(|i| json!({
                "id": format!("conv_{i}"),
                "title": "数据不出本地，交付逐项可溯源的私有 AI 团队工作台",
                "summary": "Zero-hallucination paper, bilingual PDF, Morph PPTX and motion deliverables"
            })).collect::<Vec<_>>()
        });
        let plain = v4_conditional_read_response(&Method::GET, &HeaderMap::new(), &large, "req-p");
        assert_eq!(plain.status(), StatusCode::OK);
        assert!(plain.headers().get(CONTENT_ENCODING).is_none());
        let etag = plain
            .headers()
            .get(ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let plain_bytes = plain.into_body().collect().await.unwrap().to_bytes();

        let mut gz_headers = HeaderMap::new();
        gz_headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip, deflate"));
        let gz_resp = v4_conditional_read_response(&Method::GET, &gz_headers, &large, "req-g");
        assert_eq!(gz_resp.status(), StatusCode::OK);
        assert_eq!(gz_resp.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
        assert_eq!(gz_resp.headers().get(VARY).unwrap(), "Accept-Encoding");
        assert_eq!(gz_resp.headers().get(ETAG).unwrap().to_str().unwrap(), etag);
        let gz_bytes = gz_resp.into_body().collect().await.unwrap().to_bytes();
        assert!(
            gz_bytes.len() * 3 < plain_bytes.len(),
            "expected >3x gzip ratio"
        );

        let mut decoded = String::new();
        GzDecoder::new(&gz_bytes[..])
            .read_to_string(&mut decoded)
            .unwrap();
        let decoded_json: Value = serde_json::from_str(&decoded).unwrap();
        assert_eq!(decoded_json["data"]["items"].as_array().unwrap().len(), 64);

        // Conditional 304 matches immediately on the same weak ETag
        gz_headers.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
        let not_mod = v4_conditional_read_response(&Method::GET, &gz_headers, &large, "req-304");
        assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
    }

    #[test]
    fn v4_json_response_defaults_to_no_store_while_conditional_read_keeps_private_no_cache() {
        let mut_resp = v4_json_response(
            &Method::POST,
            StatusCode::CREATED,
            &serde_json::json!({ "token": "secret" }),
            "req-cc",
        );
        assert_eq!(
            mut_resp
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert!(mut_resp.headers().get(ETAG).is_none());

        let cond_resp = v4_conditional_read_response(
            &Method::GET,
            &HeaderMap::new(),
            &serde_json::json!({ "ok": 1 }),
            "req-cond",
        );
        assert_eq!(
            cond_resp
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-cache")
        );

        let explicit_none = v4_json_response_with_headers(
            &Method::GET,
            StatusCode::OK,
            &serde_json::json!({ "ok": 1 }),
            "req-exp",
            None,
            &[],
        );
        assert!(explicit_none.headers().get(CACHE_CONTROL).is_none());
    }

    #[test]
    fn json_bytes_response_defaults_errors_to_private_no_store_and_sorted_nl_to_no_store() {
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::CONFLICT,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            let resp = json_bytes_response(
                &Method::GET,
                status,
                Bytes::from_static(b"{\"ok\":false}\n"),
                None,
                &[],
            );
            assert_eq!(
                resp.headers()
                    .get(CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("private, no-store"),
                "status={status}"
            );
        }

        let explicit_extra = json_bytes_response(
            &Method::GET,
            StatusCode::BAD_REQUEST,
            Bytes::from_static(b"{}"),
            None,
            &[(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        );
        assert_eq!(
            explicit_extra
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let sorted_nl_ok = raw_json_response_sorted_nl(
            &Method::POST,
            StatusCode::OK,
            &serde_json::json!({ "b": 1, "a": 2 }),
        );
        assert_eq!(
            sorted_nl_ok
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let native_err =
            native_error_response(&Method::GET, StatusCode::BAD_REQUEST, "bad", None, "req-1");
        assert_eq!(
            native_err
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );

        let storage_err = native_storage_error_response(
            &Method::GET,
            &RouteStorageError::new("database_unavailable", "busy", true, Some(500), None),
            "op",
            "req-2",
        );
        assert_eq!(
            storage_err
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );

        let ok_none = v4_json_response_with_headers(
            &Method::GET,
            StatusCode::OK,
            &serde_json::json!({ "ok": 1 }),
            "req-ok-none",
            None,
            &[],
        );
        assert!(ok_none.headers().get(CACHE_CONTROL).is_none());
    }

    #[test]
    fn redirect_see_other_sets_headers_and_rejects_crlf_without_panicking() {
        let ok = redirect_see_other(&Method::GET, "req-redir", "/settings?ok=1");
        assert_eq!(ok.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            ok.headers()
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/settings?ok=1")
        );
        assert_eq!(
            ok.headers()
                .get(http::header::REFERRER_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        assert_eq!(
            ok.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let bad = redirect_see_other(&Method::GET, "req-redir-bad", "/bad\r\nX-Injected: 1");
        assert_eq!(bad.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn parse_upstream_json_lossy_handles_empty_valid_and_malformed_payloads() {
        assert_eq!(parse_upstream_json_lossy(b"", "test"), Value::Null);
        assert_eq!(parse_upstream_json_lossy(b"  \n\t ", "test"), Value::Null);
        assert_eq!(
            parse_upstream_json_lossy(br#"{"ok":true,"code":0}"#, "test"),
            serde_json::json!({"ok": true, "code": 0})
        );
        assert_eq!(
            parse_upstream_json_lossy(b"<html>502 Bad Gateway</html>", "test"),
            Value::Null
        );
    }
}
