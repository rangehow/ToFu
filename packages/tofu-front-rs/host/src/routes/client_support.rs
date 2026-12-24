//! Native Rust handlers for typed browser crash & Reporting API intake
//! (mirrors `packages/tofu-front-rs/host/src/routes:{client_crash_report_post_v1,client_browser_reports_post_v1}`
//! + `packages/tofu-front-rs/host/src/routes/logs` + `contracts/client_crash_v1.schema.json`):
//! - `POST` `/api/v4/client/crash-report`
//! - `POST` `/api/v4/client/browser-reports`
//!
//! Dynamic fallthrough invariant:
//! - When a signalled crash (`renderer_crash` or `renderer_crash_suspected`)
//!   carries a non-empty `pageInstanceId` AND the owner has an active Router
//!   Watchdog binding in `project.coordination.binding.v1`, returns `None` so
//!   Python records the Watchdog signal and wakes the Watchdog turn.
//! - Otherwise validates strictly against `contracts/client_crash_v1.schema.json`,
//!   stamps owner & arrival metadata, and appends directly to `client-reports.jsonl`.

use crate::auth::AuthContext;
use crate::routes::mobile::{append_report_line, report_store_dir};
use crate::routes::{
    is_strict_int, normalize_project_path, now_millis, parse_json_body, require_owner_id,
    sha256_hex, v4_bad_request, v4_internal_error, v4_json_response, v4_payload_too_large,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::header::{HOST, ORIGIN};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

const RECORD_SCHEMA: &str = "tofu.client-crash/v1";
const MAX_BODY_BYTES: usize = 1_048_576;
const BINDING_NAMESPACE: &str = "project.coordination.binding.v1";

const CRASH_CONTEXT_KEYS: &[(&str, usize)] = &[
    ("pageInstanceId", 64),
    ("view", 64),
    ("conversationId", 64),
    ("streamActive", 1),
    ("freezeMs", 16),
    ("usedJSHeapSize", 16),
    ("jsHeapSizeLimit", 16),
    ("domElements", 16),
];

fn is_valid_crash_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn is_non_neg_int(v: &Value) -> bool {
    is_strict_int(v).is_some_and(|n| n >= 0)
}

fn validate_environment(val: &Value) -> Result<(), String> {
    if val.is_null() {
        return Ok(());
    }
    let Some(obj) = val.as_object() else {
        return Err("Invalid clientCrashReport (environment): expected object or null".to_owned());
    };
    const ALLOWED: &[&str] = &[
        "userAgent",
        "brands",
        "platform",
        "mobile",
        "deviceMemoryGiB",
        "hardwareConcurrency",
        "extensions",
    ];
    for key in obj.keys() {
        if !ALLOWED.contains(&key.as_str()) {
            return Err(format!(
                "Invalid clientCrashReport (environment): Additional properties are not allowed ('{key}')"
            ));
        }
    }
    if !obj.get("userAgent").is_some_and(Value::is_string) {
        return Err(
            "Invalid clientCrashReport (environment.userAgent): required string".to_owned(),
        );
    }
    let Some(exts) = obj.get("extensions").and_then(Value::as_array) else {
        return Err(
            "Invalid clientCrashReport (environment.extensions): required array".to_owned(),
        );
    };
    let mut seen = HashSet::new();
    for item in exts {
        let Some(s) = item.as_str() else {
            return Err(
                "Invalid clientCrashReport (environment.extensions): invalid item".to_owned(),
            );
        };
        if !matches!(s, "grammarly" | "immersive-translate") || !seen.insert(s) {
            return Err("Invalid clientCrashReport (environment.extensions): invalid or duplicate extension".to_owned());
        }
    }
    if let Some(brands) = obj.get("brands") {
        let Some(arr) = brands.as_array() else {
            return Err(
                "Invalid clientCrashReport (environment.brands): expected array".to_owned(),
            );
        };
        if !arr.iter().all(Value::is_string) {
            return Err(
                "Invalid clientCrashReport (environment.brands): expected strings".to_owned(),
            );
        }
    }
    if let Some(p) = obj.get("platform") {
        if !p.is_string() {
            return Err(
                "Invalid clientCrashReport (environment.platform): expected string".to_owned(),
            );
        }
    }
    if let Some(m) = obj.get("mobile") {
        if !m.is_boolean() {
            return Err(
                "Invalid clientCrashReport (environment.mobile): expected boolean".to_owned(),
            );
        }
    }
    if let Some(mem) = obj.get("deviceMemoryGiB") {
        if mem.is_boolean() || !mem.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0) {
            return Err(
                "Invalid clientCrashReport (environment.deviceMemoryGiB): expected number >= 0"
                    .to_owned(),
            );
        }
    }
    if let Some(hc) = obj.get("hardwareConcurrency") {
        if !is_non_neg_int(hc) {
            return Err("Invalid clientCrashReport (environment.hardwareConcurrency): expected integer >= 0".to_owned());
        }
    }
    Ok(())
}

fn validate_context(val: &Value) -> Result<(), String> {
    if val.is_null() {
        return Ok(());
    }
    let Some(obj) = val.as_object() else {
        return Err("Invalid clientCrashReport (context): expected object or null".to_owned());
    };
    const ALLOWED: &[&str] = &["at", "view", "conversationId", "streamActive"];
    for key in obj.keys() {
        if !ALLOWED.contains(&key.as_str()) {
            return Err(format!(
                "Invalid clientCrashReport (context): Additional properties are not allowed ('{key}')"
            ));
        }
    }
    if !obj.get("at").is_some_and(is_non_neg_int) {
        return Err("Invalid clientCrashReport (context.at): required epochMs".to_owned());
    }
    for field in ["view", "conversationId"] {
        if !obj
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|s| s.chars().count() <= 64)
        {
            return Err(format!(
                "Invalid clientCrashReport (context.{field}): required string <= 64 chars"
            ));
        }
    }
    if !obj.get("streamActive").is_some_and(Value::is_boolean) {
        return Err(
            "Invalid clientCrashReport (context.streamActive): required boolean".to_owned(),
        );
    }
    Ok(())
}

fn validate_freeze(val: &Value) -> Result<(), String> {
    if val.is_null() {
        return Ok(());
    }
    let Some(obj) = val.as_object() else {
        return Err("Invalid clientCrashReport (freeze): expected object or null".to_owned());
    };
    for key in obj.keys() {
        if !matches!(key.as_str(), "at" | "evidence") {
            return Err(format!(
                "Invalid clientCrashReport (freeze): Additional properties are not allowed ('{key}')"
            ));
        }
    }
    if !obj.get("at").is_some_and(is_non_neg_int) {
        return Err("Invalid clientCrashReport (freeze.at): required epochMs".to_owned());
    }
    if !obj.get("evidence").is_some_and(Value::is_object) {
        return Err("Invalid clientCrashReport (freeze.evidence): required object".to_owned());
    }
    Ok(())
}

fn validate_errors(val: &Value) -> Result<(), String> {
    let Some(arr) = val.as_array() else {
        return Err("Invalid clientCrashReport (errors): required array".to_owned());
    };
    const ALLOWED: &[&str] = &[
        "at", "lastAt", "kind", "message", "source", "stack", "count",
    ];
    for (idx, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(format!(
                "Invalid clientCrashReport (errors.{idx}): expected object"
            ));
        };
        for key in obj.keys() {
            if !ALLOWED.contains(&key.as_str()) {
                return Err(format!(
                    "Invalid clientCrashReport (errors.{idx}): Additional properties are not allowed ('{key}')"
                ));
            }
        }
        if !obj.get("at").is_some_and(is_non_neg_int) {
            return Err(format!(
                "Invalid clientCrashReport (errors.{idx}.at): required epochMs"
            ));
        }
        if let Some(la) = obj.get("lastAt") {
            if !is_non_neg_int(la) {
                return Err(format!(
                    "Invalid clientCrashReport (errors.{idx}.lastAt): invalid epochMs"
                ));
            }
        }
        if !obj
            .get("kind")
            .and_then(Value::as_str)
            .is_some_and(|k| matches!(k, "error" | "unhandledrejection" | "console"))
        {
            return Err(format!(
                "Invalid clientCrashReport (errors.{idx}.kind): invalid kind"
            ));
        }
        if !obj
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|s| s.chars().count() <= 4000)
        {
            return Err(format!(
                "Invalid clientCrashReport (errors.{idx}.message): invalid message"
            ));
        }
        if let Some(src) = obj.get("source") {
            if !src.as_str().is_some_and(|s| s.chars().count() <= 2000) {
                return Err(format!(
                    "Invalid clientCrashReport (errors.{idx}.source): invalid source"
                ));
            }
        }
        if let Some(stk) = obj.get("stack") {
            if !stk.as_str().is_some_and(|s| s.chars().count() <= 1000) {
                return Err(format!(
                    "Invalid clientCrashReport (errors.{idx}.stack): invalid stack"
                ));
            }
        }
        if let Some(cnt) = obj.get("count") {
            if !is_strict_int(cnt).is_some_and(|n| n >= 1) {
                return Err(format!(
                    "Invalid clientCrashReport (errors.{idx}.count): expected >= 1"
                ));
            }
        }
    }
    Ok(())
}

fn validate_client_crash_report(body: &Map<String, Value>) -> Result<(), String> {
    const REQUIRED: &[&str] = &[
        "schema",
        "pageInstanceId",
        "classification",
        "startedAt",
        "lastSeenAt",
        "detectedAt",
        "navigationType",
        "environment",
        "context",
        "freeze",
        "errors",
        "droppedErrors",
    ];
    for key in body.keys() {
        if !REQUIRED.contains(&key.as_str()) {
            return Err(format!(
                "Invalid clientCrashReport ({key}): Additional properties are not allowed"
            ));
        }
    }
    for &req in REQUIRED {
        if !body.contains_key(req) {
            return Err(format!(
                "Invalid clientCrashReport ({req}): '{req}' is a required property"
            ));
        }
    }
    if body.get("schema").and_then(Value::as_str) != Some(RECORD_SCHEMA) {
        return Err("Invalid clientCrashReport (schema): expected tofu.client-crash/v1".to_owned());
    }
    if !body
        .get("pageInstanceId")
        .and_then(Value::as_str)
        .is_some_and(is_valid_crash_id)
    {
        return Err("Invalid clientCrashReport (pageInstanceId): invalid id".to_owned());
    }
    if !body
        .get("classification")
        .and_then(Value::as_str)
        .is_some_and(|c| {
            matches!(
                c,
                "renderer_crash_suspected" | "tab_discarded" | "session_restored"
            )
        })
    {
        return Err(
            "Invalid clientCrashReport (classification): invalid classification".to_owned(),
        );
    }
    for ts in ["startedAt", "lastSeenAt", "detectedAt"] {
        if !body.get(ts).is_some_and(is_non_neg_int) {
            return Err(format!(
                "Invalid clientCrashReport ({ts}): expected epochMs"
            ));
        }
    }
    if !body
        .get("navigationType")
        .and_then(Value::as_str)
        .is_some_and(|n| matches!(n, "navigate" | "reload" | "back_forward" | "prerender" | ""))
    {
        return Err(
            "Invalid clientCrashReport (navigationType): invalid navigationType".to_owned(),
        );
    }
    validate_environment(&body["environment"])?;
    validate_context(&body["context"])?;
    validate_freeze(&body["freeze"])?;
    validate_errors(&body["errors"])?;
    if !is_non_neg_int(&body["droppedErrors"]) {
        return Err("Invalid clientCrashReport (droppedErrors): expected integer >= 0".to_owned());
    }
    Ok(())
}

fn validate_browser_report_upload(upload: &Value) -> Result<&Vec<Value>, String> {
    let Some(arr) = upload.as_array() else {
        return Err("Invalid browserReportUpload (browserReportUpload): expected array".to_owned());
    };
    if arr.is_empty() {
        return Err(
            "Invalid browserReportUpload (browserReportUpload): should be non-empty".to_owned(),
        );
    }
    for (idx, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(format!(
                "Invalid browserReportUpload ({idx}): expected object"
            ));
        };
        if !obj.get("type").is_some_and(Value::is_string) {
            return Err(format!(
                "Invalid browserReportUpload ({idx}.type): required string"
            ));
        }
        if !obj.get("url").is_some_and(Value::is_string) {
            return Err(format!(
                "Invalid browserReportUpload ({idx}.url): required string"
            ));
        }
        if !obj
            .get("body")
            .is_some_and(|b| b.is_object() || b.is_null())
        {
            return Err(format!(
                "Invalid browserReportUpload ({idx}.body): required object or null"
            ));
        }
        if let Some(age) = obj.get("age") {
            if !is_non_neg_int(age) {
                return Err(format!(
                    "Invalid browserReportUpload ({idx}.age): expected integer >= 0"
                ));
            }
        }
        if let Some(ua) = obj.get("user_agent") {
            if !ua.is_string() {
                return Err(format!(
                    "Invalid browserReportUpload ({idx}.user_agent): expected string"
                ));
            }
        }
    }
    Ok(arr)
}

fn validate_browser_crash_body(body: &Map<String, Value>) -> Result<(), String> {
    if let Some(r) = body.get("reason") {
        if !r
            .as_str()
            .is_some_and(|s| matches!(s, "oom" | "unresponsive"))
        {
            return Err(
                "Invalid browserCrashBody (reason): expected oom or unresponsive".to_owned(),
            );
        }
    }
    if let Some(s) = body.get("stack") {
        if !s.is_string() {
            return Err("Invalid browserCrashBody (stack): expected string".to_owned());
        }
    }
    if let Some(t) = body.get("is_top_level") {
        if !t.is_boolean() {
            return Err("Invalid browserCrashBody (is_top_level): expected boolean".to_owned());
        }
    }
    if let Some(v) = body.get("visibility_state") {
        if !v
            .as_str()
            .is_some_and(|s| matches!(s, "visible" | "hidden"))
        {
            return Err(
                "Invalid browserCrashBody (visibility_state): expected visible or hidden"
                    .to_owned(),
            );
        }
    }
    if let Some(api) = body.get("crash_report_api") {
        let Some(map) = api.as_object() else {
            return Err("Invalid browserCrashBody (crash_report_api): expected object".to_owned());
        };
        if !map.values().all(Value::is_string) {
            return Err(
                "Invalid browserCrashBody (crash_report_api): values must be strings".to_owned(),
            );
        }
    }
    Ok(())
}

fn url_netloc(parsed: &url::Url) -> String {
    let host = parsed.host_str().unwrap_or("");
    match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    }
}

fn same_origin(report_url: &str, origin_header: &str, host: &str) -> bool {
    let Ok(page) = url::Url::parse(report_url) else {
        return false;
    };
    if !matches!(page.scheme(), "http" | "https") {
        return false;
    }
    let page_netloc = url_netloc(&page).to_ascii_lowercase();
    if page_netloc.is_empty() {
        return false;
    }
    if !origin_header.is_empty() {
        let Ok(orig) = url::Url::parse(origin_header) else {
            return false;
        };
        return orig.scheme() == page.scheme()
            && url_netloc(&orig).to_ascii_lowercase() == page_netloc;
    }
    page_netloc == host.trim().to_ascii_lowercase()
}

fn page_url_origin_path(report_url: &str) -> String {
    match url::Url::parse(report_url) {
        Ok(parsed) => format!(
            "{}://{}{}",
            parsed.scheme(),
            url_netloc(&parsed),
            parsed.path()
        ),
        Err(_) => String::new(),
    }
}

async fn owner_has_active_watchdog(routes: &NativeRoutes, owner_user_id: i64) -> Option<bool> {
    let watchdog_path = routes
        .data_dir()
        .join("router")
        .join(owner_user_id.to_string())
        .join(".tofu-watchdog");
    let norm = normalize_project_path(&watchdog_path.to_string_lossy());
    let key = format!("{owner_user_id}:{}", sha256_hex(norm.as_bytes()));
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(BINDING_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key));
    payload.insert("user_id".to_owned(), Value::from(owner_user_id));
    let row = routes.query("record.get", payload).await.ok()?;
    let conv_id = row
        .as_object()
        .and_then(|o| o.get("value"))
        .and_then(Value::as_object)
        .and_then(|v| v.get("conversationId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    Some(conv_id.is_some())
}

pub fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && matches!(
            path,
            "/api/v4/client/crash-report" | "/api/v4/client/browser-reports"
        )
}

#[inline(never)]
pub fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if *method != Method::POST {
        return None;
    }

    match path {
        "/api/v4/client/crash-report" => {
            let Some(owner) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            if body.len() > MAX_BODY_BYTES {
                return Some(v4_payload_too_large(
                    method,
                    MAX_BODY_BYTES,
                    path,
                    request_id,
                ));
            }
            let parsed = match parse_json_body(body, headers, false, true, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if let Err(msg) = validate_client_crash_report(&parsed) {
                return Some(v4_bad_request(method, &msg, path, request_id));
            }
            let classification = parsed["classification"].as_str().unwrap_or("");
            let page_instance_id = parsed["pageInstanceId"].as_str().unwrap_or("");
            let signalled = matches!(
                classification,
                "renderer_crash" | "renderer_crash_suspected"
            ) && !page_instance_id.is_empty();
            if signalled {
                // No resident watchdog runtime is composed; the crash report
                // is still recorded by this owner.
                let _ = owner_has_active_watchdog(routes, owner).await;
            }
            let record = json!({
                "schema": RECORD_SCHEMA,
                "kind": "client_crash",
                "owner": owner,
                "channel": "unclean_exit",
                "pageInstanceId": page_instance_id,
                "classification": classification,
                "reason": Value::Null,
                "receivedAt": now_millis(),
                "startedAt": parsed["startedAt"],
                "lastSeenAt": parsed["lastSeenAt"],
                "detectedAt": parsed["detectedAt"],
                "navigationType": parsed["navigationType"],
                "environment": parsed["environment"],
                "context": parsed["context"],
                "freeze": parsed["freeze"],
                "errors": parsed["errors"],
                "droppedErrors": parsed["droppedErrors"],
            });
            let mut line = serde_json::to_string(&record).unwrap_or_else(|_| "{}".to_owned());
            line.push('\n');
            let dir = report_store_dir(routes);
            if !matches!(
                crate::spawn_blocking(move || append_report_line(&dir, &line)).await,
                Ok(Ok(_))
            ) {
                return Some(v4_internal_error(
                    method,
                    "Failed to store crash report",
                    path,
                    request_id,
                ));
            }
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "pageInstanceId": page_instance_id,
                    "classification": classification,
                }),
                request_id,
            ))
        }
        "/api/v4/client/browser-reports" => {
            let Some(owner) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            if body.len() > MAX_BODY_BYTES {
                return Some(v4_payload_too_large(
                    method,
                    MAX_BODY_BYTES,
                    path,
                    request_id,
                ));
            }
            let upload: Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(_) => {
                    return Some(v4_bad_request(
                        method,
                        "Request body contains malformed JSON",
                        path,
                        request_id,
                    ));
                }
            };
            let reports = match validate_browser_report_upload(&upload) {
                Ok(arr) => arr,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let origin_header = headers
                .get(ORIGIN)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let host = headers
                .get(HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");

            let now = now_millis();
            let mut records = Vec::new();
            let mut ignored = 0usize;
            let mut needs_watchdog_check = false;

            for report in reports {
                let Some(r_obj) = report.as_object() else {
                    return Some(v4_bad_request(
                        method,
                        "Invalid browserReportUpload: expected object",
                        path,
                        request_id,
                    ));
                };
                let r_type = r_obj.get("type").and_then(Value::as_str).unwrap_or("");
                let r_url = r_obj.get("url").and_then(Value::as_str).unwrap_or("");
                if r_type != "crash" || !same_origin(r_url, origin_header, host) {
                    ignored += 1;
                    continue;
                }
                let empty_map = Map::new();
                let body_map = r_obj
                    .get("body")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_map);
                if let Err(msg) = validate_browser_crash_body(body_map) {
                    return Some(v4_bad_request(method, &msg, path, request_id));
                }
                let mut ctx = Map::new();
                if let Some(api) = body_map.get("crash_report_api").and_then(Value::as_object) {
                    for &(key, max_len) in CRASH_CONTEXT_KEYS {
                        if let Some(s) = api.get(key).and_then(Value::as_str) {
                            let clipped: String = s.chars().take(max_len).collect();
                            ctx.insert(key.to_owned(), Value::String(clipped));
                        }
                    }
                }
                let page_id = ctx
                    .get("pageInstanceId")
                    .and_then(Value::as_str)
                    .filter(|s| is_valid_crash_id(s))
                    .map(str::to_owned);
                if page_id.is_some() {
                    needs_watchdog_check = true;
                }
                let age = r_obj.get("age").and_then(Value::as_i64).unwrap_or(0);
                records.push(json!({
                    "schema": RECORD_SCHEMA,
                    "kind": "client_crash",
                    "owner": owner,
                    "channel": "reporting_api",
                    "pageInstanceId": page_id,
                    "classification": "renderer_crash",
                    "reason": body_map.get("reason").cloned().unwrap_or(Value::Null),
                    "receivedAt": now,
                    "crashedAt": now - age,
                    "url": page_url_origin_path(r_url),
                    "userAgent": r_obj.get("user_agent").and_then(Value::as_str).unwrap_or(""),
                    "isTopLevel": body_map.get("is_top_level").cloned().unwrap_or(Value::Null),
                    "visibilityState": body_map.get("visibility_state").cloned().unwrap_or(Value::Null),
                    "stack": body_map.get("stack").cloned().unwrap_or(Value::Null),
                    "crashContext": Value::Object(ctx),
                }));
            }

            if needs_watchdog_check {
                // No resident watchdog runtime is composed; the crash report
                // is still recorded by this owner.
                let _ = owner_has_active_watchdog(routes, owner).await;
            }

            let recorded = records.len();
            if !records.is_empty() {
                let mut lines = String::new();
                for rec in &records {
                    if let Ok(line) = serde_json::to_string(rec) {
                        lines.push_str(&line);
                        lines.push('\n');
                    }
                }
                let dir = report_store_dir(routes);
                if !matches!(
                    crate::spawn_blocking(move || append_report_line(&dir, &lines)).await,
                    Ok(Ok(_))
                ) {
                    return Some(v4_internal_error(
                        method,
                        "Failed to store browser reports",
                        path,
                        request_id,
                    ));
                }
            }
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "recorded": recorded, "ignored": ignored }),
                request_id,
            ))
        }
        _ => None,
    }
}
