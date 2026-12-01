//! Native Rust HTTP domain router for `tofu-front-host` (Phase 1 + Phase 5
//! Strangler Highway).
//!
//! Responsibility: mount native Rust API v4 domain handlers directly inside
//! [`FrontHost`](crate::FrontHost) AFTER [`AuthGate`](crate::storage_auth::AuthGate)
//! and BEFORE [`FrontHost::proxy`], backed by the shared
//! [`StorageV2Client`](tofu_storage_client::StorageV2Client). Every future
//! Phase 5 domain cutover simply registers another domain module in
//! [`NativeRoutes::handle`] without touching the transport, auth, or proxy
//! layers.
//!
//! Entry points: [`ApiStoragePort`], [`NativeRoutes`], [`RouteStorageError`].
//!
//! Invariants:
//! - Fail-closed tenant isolation: every owner-scoped route takes its explicit
//!   `owner_user_id` from the validated [`AuthContext`] and returns `401` if
//!   absent or non-positive; no route ever falls back to a default user id.
//! - Exact wire parity with Python: `{data, meta}` success envelopes,
//!   conditional `ETag`/`If-None-Match` (`304 Not Modified`), `Cache-Control`,
//!   RFC 7807 `application/problem+json` error envelopes on projected v4 routes,
//!   and native `tofu.conversation-sync/v3` JSON envelopes on conversation-sync
//!   routes.
//! - Non-blocking async boundary: synchronous `StorageV2Client` RPCs run via
//!   `tokio::task::spawn_blocking`.

pub mod conversations;
pub mod meta;

use crate::auth::AuthContext;
use crate::auth_mode::{AuthMode, AuthModeState};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, ETAG, IF_NONE_MATCH,
    RETRY_AFTER,
};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_storage_client::{StorageError, StorageV2Client};

const VERSION_FILE: &str = include_str!("../../../../../VERSION");
const SQL_FRAME_TOO_LARGE_MESSAGE: &str = "response frame exceeds maximum size";

/// Typed storage failure surfaced by [`ApiStoragePort`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteStorageError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    pub operation_id: Option<String>,
}

impl RouteStorageError {
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
        retry_after_ms: Option<u64>,
        operation_id: Option<String>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable,
            retry_after_ms,
            operation_id,
        }
    }

    pub fn from_storage_error(error: StorageError) -> Self {
        Self {
            code: error.code,
            message: error.message,
            retryable: error.retryable,
            retry_after_ms: error.retry_after_ms,
            operation_id: (!error.operation_id.is_empty()).then_some(error.operation_id),
        }
    }

    /// Mirror `lib/agent_core/storage_errors.py:http_status_for_storage_error`.
    pub fn http_status(&self) -> StatusCode {
        match self.code.as_str() {
            "database_not_found" => StatusCode::NOT_FOUND,
            "database_invalid_payload" => StatusCode::BAD_REQUEST,
            "database_unsupported" => StatusCode::UNPROCESSABLE_ENTITY,
            "storage_payload_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
            "database_forbidden" => StatusCode::FORBIDDEN,
            "database_conflict"
            | "conversation_authority_conflict"
            | "turn_projection_stale"
            | "turn_in_progress"
            | "turn_parent_invalid"
            | "turn_lane_advanced"
            | "turn_superseded_by_human"
            | "turn_later_turns_unacknowledged"
            | "turn_later_turns_changed" => StatusCode::CONFLICT,
            "database_busy" | "database_unavailable" | "database_timeout" => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Mirror `lib/agent_core/storage_errors.py:is_resource_bound_refusal`.
    pub fn is_resource_bound_refusal(&self) -> bool {
        self.code == "database_resource_exhausted"
            || (self.code == "database_unavailable"
                && self.message == "database_resource_exhausted")
            || (self.code == "database_protocol_error"
                && self.message.contains(SQL_FRAME_TOO_LARGE_MESSAGE))
    }
}

/// Storage port backing native HTTP domain routes. Production uses
/// [`StorageV2ApiPort`] over the host's shared `StorageV2Client`; tests inject
/// deterministic in-memory stores.
pub trait ApiStoragePort: Send + Sync {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError>;
}

struct StorageV2ApiPort {
    client: Arc<StorageV2Client>,
}

impl ApiStoragePort for StorageV2ApiPort {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        self.client
            .query(operation, Some(payload), None, None)
            .map_err(RouteStorageError::from_storage_error)
    }
}

/// Native Rust HTTP domain router attached to [`FrontHost`](crate::FrontHost).
pub struct NativeRoutes {
    store: Arc<dyn ApiStoragePort>,
    auth_mode_provider: Arc<dyn Fn() -> AuthModeState + Send + Sync>,
    server_build: String,
}

impl NativeRoutes {
    pub fn with_storage_client(client: Arc<StorageV2Client>) -> Arc<Self> {
        Self::with_store(Arc::new(StorageV2ApiPort { client }))
    }

    pub fn with_store(store: Arc<dyn ApiStoragePort>) -> Arc<Self> {
        let server_build = VERSION_FILE.trim();
        let server_build = if server_build.is_empty() {
            "0.0.0-dev".to_owned()
        } else {
            server_build.to_owned()
        };
        Arc::new(Self {
            store,
            auth_mode_provider: Arc::new(AuthMode::current_state),
            server_build,
        })
    }

    /// Override the auth-mode state provider (used by deterministic tests).
    pub fn with_auth_mode_provider(
        mut self: Arc<Self>,
        provider: Arc<dyn Fn() -> AuthModeState + Send + Sync>,
    ) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("auth mode provider attaches before NativeRoutes is shared")
            .auth_mode_provider = provider;
        self
    }

    /// Override the reported `serverBuild` string (used by deterministic tests).
    pub fn with_server_build(mut self: Arc<Self>, server_build: impl Into<String>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("server build attaches before NativeRoutes is shared")
            .server_build = server_build.into();
        self
    }

    pub(crate) fn auth_mode_state(&self) -> AuthModeState {
        (self.auth_mode_provider)()
    }

    pub(crate) fn server_build(&self) -> &str {
        &self.server_build
    }

    pub(crate) async fn query(
        &self,
        operation: &'static str,
        payload: Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || store.query(operation, &payload))
            .await
            .map_err(|error| {
                RouteStorageError::new(
                    "database_unavailable",
                    format!("storage worker task failed: {error}"),
                    true,
                    Some(100),
                    None,
                )
            })?
    }

    /// Dispatch a request to the first matching native domain module.
    ///
    /// Returns `None` for any route still owned by the upstream Python
    /// application so [`FrontHost::handle`](crate::FrontHost::handle) proxies
    /// it transparently.
    pub async fn handle(
        &self,
        method: &Method,
        path: &str,
        query: Option<&str>,
        headers: &HeaderMap,
        principal: Option<&AuthContext>,
        request_id: &str,
    ) -> Option<Response<BoxBody>> {
        if let Some(response) = meta::handle(self, method, path, headers, request_id).await {
            return Some(response);
        }
        if let Some(response) =
            conversations::handle(self, method, path, query, headers, principal, request_id).await
        {
            return Some(response);
        }
        None
    }
}

// ── Shared wire & protocol helpers ────────────────────────────────────

pub(crate) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Extract explicit `owner_user_id` from the validated principal.
/// Never falls back to personal user id `1`.
pub(crate) fn require_owner_id(principal: Option<&AuthContext>) -> Option<i64> {
    principal
        .and_then(|context| context.owner_user_id)
        .filter(|owner| *owner > 0)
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

/// Build a projected API v4 conditional GET/HEAD response matching
/// `lib/api_v4.py:translate_v4_envelope`:
/// - derives weak ETag `W/"<sha256[:32]>"` from the pre-envelope `api_ok(data)`
///   JSON representation (`{"ok":true,...}\n` in recursively sorted-key compact
///   wire order, matching Quart `jsonify` before `success_envelope` strips `ok`);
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
    let mut hasher = Sha256::new();
    hasher.update(pre_envelope_json.as_bytes());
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
    if db_safe && status == StatusCode::CONFLICT {
        return v4_problem(
            method,
            status,
            "conflict",
            "Conflict",
            &error.code,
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
    fn percent_decode_segment_rejects_slashes_and_nul() {
        assert_eq!(percent_decode_segment("conv-123"), Some("conv-123".into()));
        assert_eq!(percent_decode_segment("a%20b"), Some("a b".into()));
        assert_eq!(percent_decode_segment("a%2Fb"), None);
        assert_eq!(percent_decode_segment("a%00b"), None);
        assert_eq!(percent_decode_segment(""), None);
    }

    #[test]
    fn storage_error_status_mapping_matches_python() {
        let err = |code: &str| RouteStorageError::new(code, "m", false, None, None);
        assert_eq!(
            err("database_not_found").http_status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            err("database_invalid_payload").http_status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(err("database_conflict").http_status(), StatusCode::CONFLICT);
        assert_eq!(
            err("database_unavailable").http_status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            err("database_internal").http_status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
