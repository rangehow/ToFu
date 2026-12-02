#![forbid(unsafe_code)]
//! Pure-Rust HTTP middleware policy engines for `lib/http_transport/`:
//! - `request_lifecycle` (size formatting, Content-Length parsing, fences, log classification)
//! - `error_handlers` (unified 404/405/413/500/Exception wire-contract planner)
//! - `compression` (quality tier + response compression negotiation)
//! - `body_policy` (bounded timeout parsing, route cap merge, per-request admission)
//! - `compat_middleware` (static asset MIME & Cache-Control policy)
//! - `frontend_vendor` (SHA-256 vendor asset verification)

use crate::error::{RpcError, RpcResult};
use crate::http_transport::proxy_control::py_repr_str;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

const LEVEL_DEBUG: i64 = 10;
const LEVEL_INFO: i64 = 20;
const LEVEL_WARNING: i64 = 30;
const LEVEL_ERROR: i64 = 40;

const SLOW_THRESHOLD_S: f64 = 2.0;
const HEAVY_RESPONSE_BYTES: i64 = 1_048_576;

const QUIET_PREFIXES: &[&str] = &["/api/browser/", "/api/desktop/", "/static/", "/api/task/"];
const EXPECTED_UNAVAILABLE_PATHS: &[&str] = &["/api/ready", "/health/ready", "/health/startup"];
const READ_ONLY_METHODS: &[&str] = &["GET", "HEAD", "OPTIONS"];

const STORAGE_WRITE_FENCE_EXEMPT_PATHS: &[&str] = &[
    "/api/v1/project/browse",
    "/api/v4/boot/retry",
    "/api/v1/update/restart",
    "/api/v4/update/restart",
    "/api/v1/update/shutdown",
    "/api/v4/update/shutdown",
    "/api/client-error",
    "/api/v1/logs/client",
    "/api/v4/logs/client",
];

const STORAGE_WRITE_FENCE_EXEMPT_DECIDE_PREFIXES: &[&str] = &[
    "/api/v1/update/lifecycle-approvals/",
    "/api/v4/update/lifecycle-approvals/",
];

const BOOT_GATE_OPEN_PATHS: &[&str] = &[
    "/api/health",
    "/api/ready",
    "/api/v4/boot",
    "/api/v4/boot/retry",
    "/api/client-error",
    "/health/live",
    "/health/ready",
    "/health/startup",
];

const BOOT_GATED_READ_PATHS: &[&str] = &[
    "/api/v1/oauth/status",
    "/api/v4/oauth/status",
    "/api/v1/oauth/device-login",
    "/api/v4/oauth/device-login",
    "/api/v1/adapter/oauth/status",
    "/api/v4/adapter/oauth/status",
    "/api/v1/adapter/status",
    "/api/v4/adapter/status",
    "/api/v1/model-routing",
    "/api/v4/model-routing",
    "/api/oauth/login",
    "/api/oauth/callback",
    "/api/oauth/logout",
];

const COMPRESS_MIMETYPES: &[&str] = &[
    "text/html",
    "text/css",
    "text/javascript",
    "application/javascript",
    "application/json",
];
const COMPRESS_MIN_SIZE: i64 = 256;
const COMPRESS_CACHE_MAX_BYTES: i64 = 8 * 1024 * 1024;
const BR_QUALITY_CACHED: i64 = 9;
const BR_QUALITY_LIVE: i64 = 4;
const BR_QUALITY_PERSONAL_LARGE: i64 = 2;
const GZIP_LEVEL_CACHED: i64 = 6;
const GZIP_LEVEL_LIVE: i64 = 6;
const GZIP_LEVEL_PERSONAL_LARGE: i64 = 1;
const LARGE_DYNAMIC_RESPONSE_BYTES: i64 = 1024 * 1024;

// ── Helpers ───────────────────────────────────────────────────────────

fn is_storage_write_exempt(path: &str) -> bool {
    STORAGE_WRITE_FENCE_EXEMPT_PATHS.contains(&path)
        || (path.ends_with("/decide")
            && STORAGE_WRITE_FENCE_EXEMPT_DECIDE_PREFIXES
                .iter()
                .any(|prefix| path.starts_with(prefix)))
}

fn is_quiet_path(path: &str) -> bool {
    QUIET_PREFIXES.iter().any(|prefix| path.starts_with(prefix))
}

fn is_api_v4_path(path: &str) -> bool {
    path == "/api/v4" || path.starts_with("/api/v4/")
}

fn routine_level(request_log_env: &str) -> i64 {
    match request_log_env.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => LEVEL_INFO,
        _ => LEVEL_DEBUG,
    }
}

fn parse_content_length_value(raw: Option<&Value>) -> (Option<i64>, Option<String>) {
    match raw {
        None | Some(Value::Null) => (None, None),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                ((i >= 0).then_some(i), None)
            } else {
                (
                    None,
                    Some(format!(
                        "[HTTP] invalid response Content-Length {n}: not an integer"
                    )),
                )
            }
        }
        Some(Value::String(s)) => match s.trim().parse::<i64>() {
            Ok(i) => ((i >= 0).then_some(i), None),
            Err(err) => (
                None,
                Some(format!(
                    "[HTTP] invalid response Content-Length {}: {err}",
                    py_repr_str(s)
                )),
            ),
        },
        Some(other) => (
            None,
            Some(format!(
                "[HTTP] invalid response Content-Length {other}: invalid type"
            )),
        ),
    }
}

fn format_byte_size(size: Option<i64>) -> String {
    let Some(n) = size else {
        return String::new();
    };
    if n < 0 {
        return String::new();
    }
    if n < 1024 {
        return format!("{n}B");
    }
    if n < 1024 * 1024 {
        return format!("{:.1}KB", n as f64 / 1024.0);
    }
    format!("{:.1}MB", n as f64 / (1024.0 * 1024.0))
}

fn format_size_value(val: Option<&Value>) -> String {
    match val {
        Some(Value::Number(n)) => format_byte_size(n.as_i64()),
        _ => String::new(),
    }
}

// ── Request lifecycle ops ─────────────────────────────────────────────

fn evaluate_storage_write_fence(payload: &Value) -> Value {
    let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    if READ_ONLY_METHODS.contains(&method) || is_storage_write_exempt(path) {
        return json!({ "action": "allow" });
    }
    let has_lifecycle = payload
        .get("has_lifecycle")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !has_lifecycle {
        return json!({ "action": "allow" });
    }
    let storage_status = payload.get("storage_status").filter(|v| v.is_object());
    let Some(status) = storage_status else {
        return json!({ "action": "check_storage" });
    };
    let lifecycle_status = payload
        .get("lifecycle_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    let storage_ready = status
        .get("ready")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if lifecycle_status == "ready" && storage_ready {
        return json!({ "action": "allow" });
    }
    let storage_state = status
        .get("state")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unavailable");
    json!({
        "action": "deny",
        "error": "database_unavailable",
        "status": 503,
        "message": "Storage writes are temporarily fenced",
        "retryAfter": 1,
        "storageState": storage_state,
    })
}

fn evaluate_boot_gate(payload: &Value) -> Value {
    let has_runner = payload
        .get("has_runner")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !has_runner {
        return json!({ "action": "allow" });
    }
    let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    if !path.starts_with("/api/") || BOOT_GATE_OPEN_PATHS.contains(&path) {
        return json!({ "action": "allow" });
    }
    let runner_status = payload
        .get("runner_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if runner_status == "ready"
        && ((READ_ONLY_METHODS.contains(&method) && !BOOT_GATED_READ_PATHS.contains(&path))
            || is_storage_write_exempt(path))
    {
        return json!({ "action": "allow" });
    }
    let Some(snapshot) = payload.get("snapshot").filter(|v| v.is_object()) else {
        return json!({ "action": "check_snapshot" });
    };
    let status = snapshot.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "ready" {
        return json!({ "action": "allow" });
    }
    if status == "failed" {
        let failed_phase = snapshot.get("failedPhase").cloned().unwrap_or(Value::Null);
        let execution_unavailable = failed_phase
            .as_object()
            .and_then(|m| m.get("key"))
            .and_then(Value::as_str)
            == Some("execution_service");
        let error_val = snapshot.get("error").cloned().unwrap_or(Value::Null);
        let message = if execution_unavailable {
            error_val.clone()
        } else {
            Value::String(
                "Server boot failed; POST /api/v4/boot/retry re-runs from the failed phase"
                    .to_string(),
            )
        };
        return json!({
            "action": "deny",
            "error": "server_boot_failed",
            "status": 503,
            "message": message,
            "retryAfter": 5,
            "boot": {
                "status": "failed",
                "failedPhase": failed_phase,
                "error": error_val,
                "retryCount": snapshot.get("retryCount").cloned().unwrap_or(Value::Null),
            },
        });
    }
    let retry_after = payload
        .get("boot_retry_after_seconds")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    json!({
        "action": "deny",
        "error": "server_booting",
        "status": 503,
        "message": "Server is still starting",
        "retryAfter": retry_after,
        "boot": {
            "status": status,
            "currentPhase": snapshot.get("currentPhase").cloned().unwrap_or(Value::Null),
            "phaseTotal": snapshot.get("phaseTotal").cloned().unwrap_or(Value::Null),
        },
    })
}

fn evaluate_distributed_preview_fence(payload: &Value) -> Value {
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !enabled {
        return json!({ "action": "allow" });
    }
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("http");
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    if kind == "http" {
        let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
        if READ_ONLY_METHODS.contains(&method) {
            return json!({ "action": "allow" });
        }
        return json!({
            "action": "deny",
            "status": 503,
            "code": "distributed_preview_read_only",
            "title": "Distributed preview is read-only",
            "detail": "This build validates external storage and routing only; writes remain disabled until durable distributed execution is released.",
            "instance": path,
            "headers": { "Retry-After": "3600" },
        });
    }
    json!({
        "action": "deny",
        "status": 503,
        "code": "distributed_preview_read_only",
        "title": "Distributed preview is read-only",
        "detail": "WebSocket sessions are disabled during the read-only preview.",
        "instance": path,
        "headers": { "Retry-After": "3600" },
    })
}

fn classify_request_log(payload: &Value) -> Value {
    let rid = payload.get("rid").and_then(Value::as_str).unwrap_or("");
    let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let env_val = payload
        .get("request_log_env")
        .and_then(Value::as_str)
        .unwrap_or("0");
    let level = if is_quiet_path(path) {
        LEVEL_DEBUG
    } else {
        routine_level(env_val)
    };
    json!({
        "level": level,
        "message": format!("[{rid}] \u{2192} {method} {path}"),
    })
}

fn classify_response_log(payload: &Value) -> Value {
    let rid = payload.get("rid").and_then(Value::as_str).unwrap_or("");
    let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let full_path = payload
        .get("full_path")
        .and_then(Value::as_str)
        .unwrap_or(path)
        .trim_end_matches('?');
    let status = payload.get("status").and_then(Value::as_i64).unwrap_or(0);
    let env_val = payload
        .get("request_log_env")
        .and_then(Value::as_str)
        .unwrap_or("0");

    let (size, size_error) = parse_content_length_value(payload.get("content_length"));
    let size_text = format_byte_size(size);
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .map(|v| v.max(0.0));
    let timing = match elapsed {
        None => {
            if size_text.is_empty() {
                "(elapsed n/a)".to_string()
            } else {
                format!("({size_text})")
            }
        }
        Some(e) => {
            if size_text.is_empty() {
                format!("({e:.3}s)")
            } else {
                format!("({e:.3}s, {size_text})")
            }
        }
    };

    let quiet = is_quiet_path(path);
    let (level, message) = if status == 503 && EXPECTED_UNAVAILABLE_PATHS.contains(&path) {
        (
            LEVEL_DEBUG,
            format!(
                "[{rid}] \u{2190} {method} {full_path} {status} {timing} (expected: not ready)"
            ),
        )
    } else if status >= 500 {
        (
            LEVEL_ERROR,
            format!("[{rid}] \u{2190} {method} {full_path} {status} {timing}"),
        )
    } else if status >= 400 {
        let semantically_reported =
            method == "POST" && path == "/api/browser/poll" && status == 426;
        let level = if semantically_reported || (status == 404 && path.starts_with("/.well-known/"))
        {
            LEVEL_DEBUG
        } else {
            LEVEL_WARNING
        };
        (
            level,
            format!("[{rid}] \u{2190} {method} {full_path} {status} {timing}"),
        )
    } else if elapsed.is_some_and(|e| e >= SLOW_THRESHOLD_S) && !quiet {
        (
            LEVEL_WARNING,
            format!("[{rid}] \u{2190} {method} {full_path} {status} SLOW {timing}"),
        )
    } else if size.is_some_and(|s| s >= HEAVY_RESPONSE_BYTES) && !quiet {
        (
            LEVEL_WARNING,
            format!("[{rid}] \u{2190} {method} {full_path} {status} HEAVY {timing}"),
        )
    } else if !quiet {
        (
            routine_level(env_val),
            format!("[{rid}] \u{2190} {method} {full_path} {status} {timing}"),
        )
    } else {
        (
            LEVEL_DEBUG,
            format!("[{rid}] \u{2190} {method} {full_path} {status} {timing}"),
        )
    };

    json!({
        "level": level,
        "message": message,
        "size_error": size_error,
    })
}

// ── Error handler planner ─────────────────────────────────────────────

fn plan_http_error_response(payload: &Value) -> RpcResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let method = payload.get("method").and_then(Value::as_str).unwrap_or("?");
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("?");
    let rid_raw = payload
        .get("request_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rid = if rid_raw.is_empty() { "-" } else { rid_raw };
    let v4 = is_api_v4_path(path);
    let is_api = path.starts_with("/api/");

    let (log, response) = match kind {
        "not_found" => {
            let log = if path.starts_with("/.well-known/") {
                json!({ "level": LEVEL_DEBUG, "message": format!("404 (well-known probe): {path}"), "exc_info": false })
            } else {
                json!({ "level": LEVEL_WARNING, "message": format!("404 Not Found: {method} {path}"), "exc_info": false })
            };
            let resp = if v4 {
                json!({
                    "kind": "v4_problem", "status": 404, "code": "not_found",
                    "title": "Resource not found",
                    "detail": "The requested API v4 resource does not exist.",
                    "instance": path,
                })
            } else if is_api {
                json!({ "kind": "api_not_found", "message": format!("Not Found: {path}") })
            } else {
                json!({
                    "kind": "html", "status": 404,
                    "body": "<h2>404 \u{2014} Not Found</h2><p>The requested URL was not found.</p>",
                })
            };
            (log, resp)
        }
        "payload_too_large" => {
            let resp = if v4 {
                json!({
                    "kind": "v4_problem", "status": 413, "code": "payload_too_large",
                    "title": "Payload too large",
                    "detail": "The request body exceeds the configured maximum size.",
                    "instance": path,
                })
            } else if is_api {
                json!({ "kind": "api_payload_too_large" })
            } else {
                json!({ "kind": "html", "status": 413, "body": "<h2>413 \u{2014} Payload Too Large</h2>" })
            };
            (Value::Null, resp)
        }
        "method_not_allowed" => {
            let resp = if v4 {
                json!({
                    "kind": "v4_problem", "status": 405, "code": "method_not_allowed",
                    "title": "Method not allowed",
                    "detail": "This API v4 resource does not support the requested method.",
                    "instance": path,
                })
            } else if is_api {
                json!({ "kind": "api_method_not_allowed" })
            } else {
                json!({ "kind": "html", "status": 405, "body": "<h2>405 \u{2014} Method Not Allowed</h2>" })
            };
            (Value::Null, resp)
        }
        "internal_error" => {
            let log = json!({
                "level": LEVEL_ERROR,
                "message": format!("500 ISE: [{rid}] {method} {path}"),
                "exc_info": true,
            });
            let resp = if v4 {
                json!({
                    "kind": "v4_problem", "status": 500, "code": "internal_error",
                    "title": "Internal server error",
                    "detail": "The server could not complete this API v4 request.",
                    "instance": path,
                })
            } else if is_api {
                json!({ "kind": "api_internal_error" })
            } else {
                json!({
                    "kind": "html", "status": 500,
                    "body": format!("<h2>500</h2><p>Request ID: <code>{rid}</code></p>"),
                })
            };
            (log, resp)
        }
        "http_exception" => {
            let status = payload.get("status").and_then(Value::as_i64).unwrap_or(500);
            let resp = if status >= 400 && v4 {
                let title = payload
                    .get("http_name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("HTTP error");
                let detail = payload
                    .get("http_description")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("The API v4 request failed.");
                json!({
                    "kind": "v4_problem", "status": status, "code": "http_error",
                    "title": title, "detail": detail, "instance": path,
                })
            } else {
                json!({ "kind": "passthrough" })
            };
            (Value::Null, resp)
        }
        "storage_error" => {
            let status = payload.get("status").and_then(Value::as_i64).unwrap_or(503);
            let code = payload
                .get("storage_code")
                .and_then(Value::as_str)
                .unwrap_or("");
            let op_id_raw = payload.get("storage_operation_id").and_then(Value::as_str);
            let op_id_log = op_id_raw.unwrap_or("None");
            let retryable = payload
                .get("storage_retryable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let retry_after_ms = payload
                .get("storage_retry_after_ms")
                .and_then(Value::as_i64);
            let retry_ms_log = retry_after_ms.map_or_else(|| "None".to_string(), |v| v.to_string());
            let message = payload
                .get("storage_message")
                .and_then(Value::as_str)
                .unwrap_or("");
            let level = if status >= 500 {
                LEVEL_ERROR
            } else {
                LEVEL_WARNING
            };
            let log = json!({
                "level": level,
                "message": format!(
                    "[{rid}] {status} storage error code={code} operation_id={op_id_log} retryable={} retry_after_ms={retry_ms_log} message={message}: {method} {path}",
                    if retryable { "True" } else { "False" }
                ),
                "exc_info": false,
            });
            let resp = if v4 {
                json!({
                    "kind": "v4_problem", "status": status, "code": "storage_unavailable",
                    "title": "Storage request failed",
                    "detail": "The storage authority could not complete this request.",
                    "instance": path,
                })
            } else if is_api {
                let retry_after = retry_after_ms.unwrap_or(0).div_euclid(1000).max(1);
                let op_id_wire = op_id_raw.filter(|s| !s.is_empty());
                json!({
                    "kind": "api_storage_error",
                    "code": code,
                    "status": status,
                    "message": message,
                    "retry_after": retry_after,
                    "operation_id": op_id_wire,
                })
            } else {
                json!({
                    "kind": "html", "status": status,
                    "body": format!("<h2>{status}</h2><p>Storage is unavailable. Request ID: <code>{rid}</code></p>"),
                })
            };
            (log, resp)
        }
        "bad_request" => {
            let err_text = payload
                .get("error_text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let field = payload
                .get("bad_request_field")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let log = json!({
                "level": LEVEL_WARNING,
                "message": format!("[{rid}] 400 Bad Request: {method} {path}: {err_text}"),
                "exc_info": false,
            });
            let resp = if is_api {
                json!({ "kind": "api_bad_request", "message": err_text, "field": field })
            } else {
                json!({
                    "kind": "html", "status": 400,
                    "body": format!("<h2>400</h2><p>Request ID: <code>{rid}</code></p>"),
                })
            };
            (log, resp)
        }
        "uncaught" => {
            let err_text = payload
                .get("error_text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let log = json!({
                "level": LEVEL_ERROR,
                "message": format!("[{rid}] Uncaught: {method} {path}: {err_text}"),
                "exc_info": true,
            });
            let resp = if is_api {
                json!({ "kind": "api_internal_error" })
            } else {
                json!({
                    "kind": "html", "status": 500,
                    "body": format!("<h2>500</h2><p>Request ID: <code>{rid}</code></p>"),
                })
            };
            (log, resp)
        }
        other => {
            return Err(RpcError::value_error(format!(
                "unknown http error kind: {other}"
            )));
        }
    };

    Ok(json!({ "log": log, "response": response }))
}

// ── Compression policy ────────────────────────────────────────────────

fn compute_compression_quality(
    encoding: &str,
    data_bytes: i64,
    cached: bool,
    deployment_mode: &str,
) -> RpcResult<i64> {
    if !matches!(encoding, "br" | "gzip") {
        return Err(RpcError::value_error("encoding must be br or gzip"));
    }
    if !matches!(deployment_mode, "personal" | "distributed") {
        return Err(RpcError::value_error(
            "deployment_mode must be personal or distributed",
        ));
    }
    if cached {
        return Ok(if encoding == "br" {
            BR_QUALITY_CACHED
        } else {
            GZIP_LEVEL_CACHED
        });
    }
    if deployment_mode == "personal" && data_bytes >= LARGE_DYNAMIC_RESPONSE_BYTES {
        return Ok(if encoding == "br" {
            BR_QUALITY_PERSONAL_LARGE
        } else {
            GZIP_LEVEL_PERSONAL_LARGE
        });
    }
    Ok(if encoding == "br" {
        BR_QUALITY_LIVE
    } else {
        GZIP_LEVEL_LIVE
    })
}

fn negotiate_compression(payload: &Value) -> RpcResult<Value> {
    let content_type = payload
        .get("content_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if content_type.contains("text/event-stream") {
        return Ok(json!({ "compress": false }));
    }
    let content_encoding = payload
        .get("content_encoding")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !content_encoding.is_empty() {
        return Ok(json!({ "compress": false }));
    }
    let status_code = payload
        .get("status_code")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let has_content_range = payload
        .get("has_content_range")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if status_code != 200 || has_content_range {
        return Ok(json!({ "compress": false }));
    }
    let accept_encoding = payload
        .get("accept_encoding")
        .and_then(Value::as_str)
        .unwrap_or("");
    let brotli_available = payload
        .get("brotli_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let encoding = if brotli_available && accept_encoding.contains("br") {
        "br"
    } else if accept_encoding.contains("gzip") {
        "gzip"
    } else {
        return Ok(json!({ "compress": false }));
    };
    let mimetype = content_type.split(';').next().unwrap_or("").trim();
    if !COMPRESS_MIMETYPES.contains(&mimetype) {
        return Ok(json!({ "compress": false }));
    }

    let Some(data_len) = payload.get("data_len").and_then(Value::as_i64) else {
        return Ok(json!({
            "compress": true,
            "encoding": encoding,
        }));
    };
    if data_len < COMPRESS_MIN_SIZE {
        return Ok(json!({ "compress": false }));
    }
    let etag = payload.get("etag").and_then(Value::as_str).unwrap_or("");
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let cache_key =
        if !etag.is_empty() && data_len <= COMPRESS_CACHE_MAX_BYTES && path.starts_with("/static/")
        {
            Some(json!([etag, encoding]))
        } else {
            None
        };
    let deployment_mode = payload
        .get("deployment_mode")
        .and_then(Value::as_str)
        .unwrap_or("personal");
    let quality =
        compute_compression_quality(encoding, data_len, cache_key.is_some(), deployment_mode)?;
    Ok(json!({
        "compress": true,
        "encoding": encoding,
        "cache_key": cache_key,
        "quality": quality,
    }))
}

// ── Body policy ───────────────────────────────────────────────────────

fn bounded_http_timeout(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let default = payload
        .get("default")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("missing default timeout"))?;
    let minimum = payload.get("minimum").and_then(Value::as_i64).unwrap_or(30);
    let maximum = payload
        .get("maximum")
        .and_then(Value::as_i64)
        .unwrap_or(7200);
    let raw_opt = payload
        .get("raw")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let parsed = match raw_opt {
        None => Ok(default),
        Some(raw) => raw.trim().parse::<i64>().map_err(|err| {
            format!(
                "[BodyTimeout] invalid {name}={}; using {default}s: {err}",
                py_repr_str(raw)
            )
        }),
    };
    match parsed {
        Ok(val) => Ok(json!({
            "value": val.min(maximum).max(minimum),
            "warning": Value::Null,
        })),
        Err(warning) => Ok(json!({
            "value": default,
            "warning": warning,
        })),
    }
}

fn merge_body_policy_caps(payload: &Value) -> Value {
    let browser_poll_mib = payload
        .get("browser_poll_mib")
        .and_then(Value::as_i64)
        .unwrap_or(32);
    let poll_cap = browser_poll_mib.saturating_mul(1024 * 1024);
    let merged: Vec<Value> = payload
        .get("default_route_caps")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|pair| {
                    let arr = pair.as_array()?;
                    let prefix = arr.first()?.as_str()?;
                    let cap = if prefix == "/api/browser/poll" {
                        json!(poll_cap)
                    } else {
                        arr.get(1).cloned().unwrap_or(Value::Null)
                    };
                    Some(json!([prefix, cap]))
                })
                .collect()
        })
        .unwrap_or_default();
    json!({ "route_caps": merged })
}

fn evaluate_body_policy(payload: &Value) -> Value {
    let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let upload_body_timeout = payload
        .get("upload_body_timeout")
        .and_then(Value::as_i64)
        .unwrap_or(1800);
    let is_long_upload = payload
        .get("long_upload_prefixes")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|prefix| path.starts_with(prefix))
        });
    let set_body_timeout = is_long_upload.then_some(upload_body_timeout);

    let default_cap = payload.get("default_cap").and_then(Value::as_i64);
    let mut cap = default_cap;
    if let Some(route_caps) = payload.get("route_caps").and_then(Value::as_array) {
        for pair in route_caps {
            if let Some(arr) = pair.as_array() {
                if let Some(prefix) = arr.first().and_then(Value::as_str) {
                    if path.starts_with(prefix) {
                        cap = arr.get(1).and_then(Value::as_i64);
                        break;
                    }
                }
            }
        }
    }

    let Some(effective_cap) = cap else {
        return json!({
            "set_body_timeout": set_body_timeout,
            "set_body_max_content_length": Value::Null,
            "reject": false,
            "clear_body": false,
            "cap": Value::Null,
            "warning": Value::Null,
        });
    };

    let has_body = payload
        .get("has_body")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let current_body_cap = payload.get("current_body_cap").and_then(Value::as_i64);
    let set_body_max = if has_body && current_body_cap.is_none_or(|cur| effective_cap < cur) {
        Some(effective_cap)
    } else {
        None
    };

    if let Some(buffered_bytes) = payload.get("buffered_bytes").and_then(Value::as_i64) {
        if buffered_bytes > effective_cap {
            return json!({
                "set_body_timeout": set_body_timeout,
                "set_body_max_content_length": set_body_max,
                "reject": true,
                "clear_body": true,
                "cap": effective_cap,
                "warning": format!("[BodyCap] {method} {path} rejected: buffered={buffered_bytes} > cap={effective_cap}"),
            });
        }
    }

    let content_length = payload
        .get("content_length")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if content_length > 0 && content_length > effective_cap {
        return json!({
            "set_body_timeout": set_body_timeout,
            "set_body_max_content_length": set_body_max,
            "reject": true,
            "clear_body": false,
            "cap": effective_cap,
            "warning": format!("[BodyCap] {method} {path} rejected: Content-Length={content_length} > cap={effective_cap}"),
        });
    }

    json!({
        "set_body_timeout": set_body_timeout,
        "set_body_max_content_length": set_body_max,
        "reject": false,
        "clear_body": false,
        "cap": effective_cap,
        "warning": Value::Null,
    })
}

// ── Compat middleware static cache headers ────────────────────────────

fn static_cache_headers_policy(payload: &Value) -> Value {
    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let status = payload
        .get("status_code")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let query_string = payload
        .get("query_string")
        .and_then(Value::as_str)
        .unwrap_or("");

    if !path.starts_with("/static/") || status < 200 {
        return json!({ "content_type": Value::Null, "cache_control": Value::Null });
    }
    if status >= 400 || ((300..400).contains(&status) && status != 304) {
        return json!({ "content_type": Value::Null, "cache_control": "no-store" });
    }

    let content_type = if (200..300).contains(&status) {
        if path.ends_with(".js") || path.ends_with(".mjs") {
            Some("text/javascript; charset=utf-8")
        } else if path.ends_with(".css") {
            Some("text/css; charset=utf-8")
        } else {
            None
        }
    } else {
        None
    };

    let cache_control = if path == "/static/vite/manifest.json" || path.ends_with(".html") {
        "no-store"
    } else if path.starts_with("/static/vite/assets/") || path.contains("/vendor/") {
        "public, max-age=31536000, immutable"
    } else if path.ends_with(".js") || path.ends_with(".mjs") || path.ends_with(".css") {
        if query_string.contains("v=") {
            "public, max-age=604800, immutable"
        } else {
            "public, max-age=300, must-revalidate"
        }
    } else {
        "public, max-age=86400"
    };

    json!({
        "content_type": content_type,
        "cache_control": cache_control,
    })
}

// ── Frontend vendor SHA-256 verification ──────────────────────────────

fn verify_vendor_assets(payload: &Value) -> RpcResult<Value> {
    let root = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing root path"))?;
    let expected = payload
        .get("expected")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("missing expected manifest"))?;
    let root_path = Path::new(root);
    let mut mismatches = Vec::new();
    for (relative, expected_val) in expected {
        let expected_hex = expected_val.as_str().unwrap_or("");
        let full = root_path.join(relative);
        match std::fs::read(&full) {
            Ok(bytes) => {
                let actual = hex::encode(Sha256::digest(&bytes));
                if actual != expected_hex {
                    mismatches.push(format!("{relative}: differs from locked dependency bytes"));
                }
            }
            Err(err) => {
                mismatches.push(format!("{relative}: {err}"));
            }
        }
    }
    Ok(json!({ "mismatches": mismatches }))
}

// ── RPC dispatch ──────────────────────────────────────────────────────

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Option<Value>> {
    match op {
        "http_transport.parse_content_length" => {
            let (size, error) = parse_content_length_value(payload.get("raw"));
            Ok(Some(json!({ "size": size, "error": error })))
        }
        "http_transport.format_size" => Ok(Some(
            json!({ "text": format_size_value(payload.get("size")) }),
        )),
        "http_transport.evaluate_storage_write_fence" => {
            Ok(Some(evaluate_storage_write_fence(payload)))
        }
        "http_transport.evaluate_boot_gate" => Ok(Some(evaluate_boot_gate(payload))),
        "http_transport.evaluate_distributed_preview_fence" => {
            Ok(Some(evaluate_distributed_preview_fence(payload)))
        }
        "http_transport.classify_request_log" => Ok(Some(classify_request_log(payload))),
        "http_transport.classify_response_log" => Ok(Some(classify_response_log(payload))),
        "http_transport.plan_http_error_response" => Ok(Some(plan_http_error_response(payload)?)),
        "http_transport.compression_quality" => {
            let encoding = payload
                .get("encoding")
                .and_then(Value::as_str)
                .unwrap_or("");
            let data_bytes = payload
                .get("data_bytes")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let cached = payload
                .get("cached")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let deployment_mode = payload
                .get("deployment_mode")
                .and_then(Value::as_str)
                .unwrap_or("");
            let quality =
                compute_compression_quality(encoding, data_bytes, cached, deployment_mode)?;
            Ok(Some(json!({ "quality": quality })))
        }
        "http_transport.negotiate_compression" => Ok(Some(negotiate_compression(payload)?)),
        "http_transport.bounded_http_timeout" => Ok(Some(bounded_http_timeout(payload)?)),
        "http_transport.merge_body_policy_caps" => Ok(Some(merge_body_policy_caps(payload))),
        "http_transport.evaluate_body_policy" => Ok(Some(evaluate_body_policy(payload))),
        "http_transport.static_cache_headers_policy" => {
            Ok(Some(static_cache_headers_policy(payload)))
        }
        "http_transport.verify_vendor_assets" => Ok(Some(verify_vendor_assets(payload)?)),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_byte_sizes_identically() {
        assert_eq!(format_size_value(Some(&json!(0))), "0B");
        assert_eq!(format_size_value(Some(&json!(512))), "512B");
        assert_eq!(format_size_value(Some(&json!(1536))), "1.5KB");
        assert_eq!(format_size_value(Some(&json!(2_940_728))), "2.8MB");
        assert_eq!(format_size_value(Some(&json!(-5))), "");
        assert_eq!(format_size_value(Some(&json!("nope"))), "");
        assert_eq!(format_size_value(None), "");
    }

    #[test]
    fn classifies_response_logs_and_expected_503() {
        let ready = classify_response_log(&json!({
            "rid": "r1", "method": "GET", "path": "/api/ready",
            "full_path": "/api/ready?", "status": 503,
            "content_length": "2", "elapsed": 0.01, "request_log_env": "0",
        }));
        assert_eq!(ready["level"], LEVEL_DEBUG);
        assert!(ready["message"]
            .as_str()
            .unwrap()
            .contains("(expected: not ready)"));

        let data_503 = classify_response_log(&json!({
            "rid": "r2", "method": "GET", "path": "/api/v4/conversations/x/sync",
            "full_path": "/api/v4/conversations/x/sync", "status": 503,
            "content_length": null, "elapsed": null, "request_log_env": "0",
        }));
        assert_eq!(data_503["level"], LEVEL_ERROR);
        assert!(data_503["message"]
            .as_str()
            .unwrap()
            .contains("(elapsed n/a)"));

        let heavy = classify_response_log(&json!({
            "rid": "r3", "method": "GET", "path": "/api/v4/conversations/x",
            "full_path": "/api/v4/conversations/x", "status": 200,
            "content_length": "2940728", "elapsed": null, "request_log_env": "0",
        }));
        assert_eq!(heavy["level"], LEVEL_WARNING);
        assert!(heavy["message"].as_str().unwrap().contains("HEAVY (2.8MB)"));
    }

    #[test]
    fn enforces_static_cache_and_compression_policies() {
        let bundle = static_cache_headers_policy(&json!({
            "path": "/static/vite/assets/main-1234abcd.js",
            "status_code": 200,
            "query_string": "",
        }));
        assert_eq!(bundle["content_type"], "text/javascript; charset=utf-8");
        assert_eq!(
            bundle["cache_control"],
            "public, max-age=31536000, immutable"
        );

        let redir = static_cache_headers_policy(&json!({
            "path": "/static/vite/stale.js",
            "status_code": 302,
            "query_string": "",
        }));
        assert_eq!(redir["content_type"], Value::Null);
        assert_eq!(redir["cache_control"], "no-store");

        let not_mod = static_cache_headers_policy(&json!({
            "path": "/static/vite/assets/main-1234abcd.js",
            "status_code": 304,
            "query_string": "",
        }));
        assert_eq!(not_mod["content_type"], Value::Null);
        assert_eq!(
            not_mod["cache_control"],
            "public, max-age=31536000, immutable"
        );

        assert_eq!(
            compute_compression_quality("gzip", LARGE_DYNAMIC_RESPONSE_BYTES, false, "personal")
                .unwrap(),
            GZIP_LEVEL_PERSONAL_LARGE
        );
        assert_eq!(
            compute_compression_quality("br", LARGE_DYNAMIC_RESPONSE_BYTES, true, "personal")
                .unwrap(),
            BR_QUALITY_CACHED
        );
    }

    #[test]
    fn clamps_bounded_timeouts_and_evaluates_body_caps() {
        assert_eq!(
            bounded_http_timeout(&json!({"name": "X", "raw": "bad", "default": 300})).unwrap()
                ["value"],
            300
        );
        assert_eq!(
            bounded_http_timeout(&json!({"name": "X", "raw": "0", "default": 300})).unwrap()
                ["value"],
            30
        );
        assert_eq!(
            bounded_http_timeout(&json!({"name": "X", "raw": "999999", "default": 300})).unwrap()
                ["value"],
            7200
        );
        let rejected = evaluate_body_policy(&json!({
            "method": "POST", "path": "/normal",
            "upload_body_timeout": 80, "long_upload_prefixes": ["/upload"],
            "route_caps": [["/upload", 10]], "default_cap": 5,
            "has_body": true, "current_body_cap": null, "buffered_bytes": 0,
            "content_length": 6,
        }));
        assert_eq!(rejected["reject"], true);
        assert_eq!(rejected["cap"], 5);
    }
}
