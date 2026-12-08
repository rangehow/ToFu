//! HTTP JSON envelope, RFC 7807 `application/problem+json`, ETag /
//! `If-None-Match` conditional read, request JSON parser, and principal
//! fail-closed guard helpers for native routes.

use crate::auth::AuthContext;
use crate::routes::{now_millis, RouteStorageError};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, ETAG, IF_NONE_MATCH,
    RETRY_AFTER,
};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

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
pub(crate) fn json_bytes_response(
    method: &Method,
    status: StatusCode,
    bytes: Vec<u8>,
    cache_control: Option<&str>,
    extra_headers: &[(HeaderName, HeaderValue)],
) -> Response<BoxBody> {
    let len = bytes.len();
    let body = if method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from(bytes))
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
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = Map::with_capacity(map.len());
            for key in keys {
                sorted.insert(key.clone(), sort_json_value(&map[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_value).collect()),
        other => other.clone(),
    }
}

/// Build a projected API v4 non-conditional response (mutations `POST`/`PUT`/
/// `PATCH`/`DELETE` and `201 Created`) matching `lib/api_v4.py:translate_v4_envelope`:
/// wraps recursively sorted `data` in `{"data":...,"meta":{"requestId":...,"serverTimeMs":...}}`
/// without setting `ETag` or `Cache-Control`.
pub(crate) fn v4_json_response(
    method: &Method,
    status: StatusCode,
    data: &Value,
    request_id: &str,
) -> Response<BoxBody> {
    v4_json_response_with_headers(method, status, data, request_id, None, &[])
}

pub(crate) fn v4_json_response_with_headers(
    method: &Method,
    status: StatusCode,
    data: &Value,
    request_id: &str,
    cache_control: Option<&str>,
    extra_headers: &[(HeaderName, HeaderValue)],
) -> Response<BoxBody> {
    let sorted_data = sort_json_value(data);
    let data_json = serde_json::to_string(&sorted_data).unwrap_or_else(|_| "{}".to_owned());
    let body = v4_envelope_json(&data_json, request_id, now_millis()).into_bytes();
    json_bytes_response(method, status, body, cache_control, extra_headers)
}

/// Escape every non-ASCII code point in a JSON string using lowercase `\uXXXX`
/// (and UTF-16 surrogate pairs for code points above `U+FFFF`), matching
/// Python's `json.dumps(..., ensure_ascii=True)` used by Quart's
/// `DefaultJSONProvider` when hashing the pre-envelope `api_ok(...)` payload
/// for weak ETag derivation.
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
/// `lib/api_v4.py:translate_v4_envelope`:
/// - derives weak ETag `W/"<sha256[:32]>"` from the pre-envelope `api_ok(data)`
///   JSON representation (`{"ok":true,...}\n` in recursively sorted-key compact
///   ASCII wire order, matching Quart `jsonify` before `success_envelope` strips `ok`);
/// - sets `Cache-Control: private, no-cache`;
/// - wraps `data` in `{"data":...,"meta":{"requestId":...,"serverTimeMs":...}}`.
pub(crate) fn v4_conditional_read_response(
    method: &Method,
    headers: &HeaderMap,
    data: &Value,
    request_id: &str,
) -> Response<BoxBody> {
    let sorted_data = sort_json_value(data);
    let data_json = serde_json::to_string(&sorted_data).unwrap_or_else(|_| "{}".to_owned());
    let pre_envelope = match &sorted_data {
        Value::Object(map) => {
            let mut with_ok = map.clone();
            with_ok.entry("ok".to_owned()).or_insert(Value::Bool(true));
            sort_json_value(&Value::Object(with_ok))
        }
        other => other.clone(),
    };
    let pre_envelope_json =
        serde_json::to_string(&pre_envelope).unwrap_or_else(|_| data_json.clone());
    let pre_envelope_ascii = escape_json_ascii(&pre_envelope_json);
    let mut hasher = Sha256::new();
    hasher.update(pre_envelope_ascii.as_bytes());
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
        return response;
    }
    let body = v4_envelope_json(&data_json, request_id, now_millis()).into_bytes();
    let mut extra = Vec::with_capacity(1);
    if let Ok(value) = HeaderValue::from_str(&weak_etag) {
        extra.push((ETAG, value));
    }
    json_bytes_response(
        method,
        StatusCode::OK,
        body,
        Some("private, no-cache"),
        &extra,
    )
}

/// Emit an RFC 7807 `application/problem+json` response matching
/// `lib/api_v4.py:problem_response`.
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

pub(crate) fn raw_json_response(
    method: &Method,
    status: StatusCode,
    value: &Value,
) -> Response<BoxBody> {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    json_bytes_response(method, status, bytes, Some("no-store"), &[])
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

pub(crate) fn v4_native_route_unavailable(
    method: &Method,
    detail: &str,
    instance: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem(
        method,
        StatusCode::NOT_IMPLEMENTED,
        "native_route_unavailable",
        "Not implemented",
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

#[allow(clippy::too_many_arguments)]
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
/// (mirroring `routes/common.py:_db_safe` + `lib/api_response.py:_v4_error_response`
/// + `lib/http_transport/error_handlers.py:handle_uncaught`).
pub(crate) fn v4_storage_problem(
    method: &Method,
    error: &RouteStorageError,
    instance: &str,
    request_id: &str,
    db_safe: bool,
) -> Response<BoxBody> {
    let status = error.http_status();
    if status == StatusCode::CONFLICT {
        let detail = if db_safe {
            error.code.as_str()
        } else {
            "The resource changed concurrently; retry the request."
        };
        return v4_problem(
            method,
            status,
            "conflict",
            "Conflict",
            detail,
            instance,
            request_id,
        );
    }
    if db_safe && status == StatusCode::SERVICE_UNAVAILABLE {
        return v4_problem(
            method,
            status,
            "service_unavailable",
            "Service unavailable",
            &error.code,
            instance,
            request_id,
        );
    }
    v4_problem(
        method,
        status,
        "storage_unavailable",
        "Storage request failed",
        "The storage authority could not complete this request.",
        instance,
        request_id,
    )
}

// ── Request JSON body parsing (mirrors `lib/request_parser.py`) ───────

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

/// Parse a request JSON body into an object map, mirroring
/// `lib/request_parser.py:parse_body`.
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
        if strict {
            return Err("Request body contains malformed JSON".to_owned());
        }
        return Ok(Map::new());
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

// ── Native conversation-sync/v3 error helpers ─────────────────────────

/// Native `tofu.conversation-sync/v3` error JSON matching
/// `lib/api_response.py` on `NativeContractBlueprint` (sorted keys + trailing `\n`).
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
    json_bytes_response(method, status, bytes, None, &[])
}

/// Native `tofu.conversation-sync/v3` storage failure mapping matching
/// `routes/conversation_turn_errors.py:storage_failure_response`.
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
    json_bytes_response(method, status, bytes, None, &extra_headers)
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
        let missing = require_principal(None, &Method::GET, "/api/v4/router/projects", "req-1")
            .unwrap_err();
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
}
