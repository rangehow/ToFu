#![forbid(unsafe_code)]
//! Browser crash contract validation, origin checking, and Watchdog payload
//! synthesis (`lib/logging_pkg/client_crash.py`, `contracts/client_crash_v1.schema.json`).

use crate::error::{RpcError, RpcResult};
use crate::logging_pkg::common::truncate_chars;
use chrono::{TimeZone, Utc};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

pub const RECORD_SCHEMA: &str = "tofu.client-crash/v1";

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

struct SchemaErr {
    path: Vec<String>,
    message: String,
}

impl SchemaErr {
    fn at(path: &[String], message: impl Into<String>) -> Self {
        Self {
            path: path.to_vec(),
            message: message.into(),
        }
    }

    fn location(&self, root_name: &str) -> String {
        if self.path.is_empty() {
            root_name.to_string()
        } else {
            self.path.join(".")
        }
    }
}

fn is_valid_id_str(s: &str) -> bool {
    let char_len = s.chars().count();
    (1..=64).contains(&char_len)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn as_json_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

fn as_json_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn validate_epoch_ms(v: &Value, path: &[String]) -> Result<(), SchemaErr> {
    match as_json_int(v) {
        Some(n) if n >= 0 => Ok(()),
        Some(_) => Err(SchemaErr::at(path, "must be >= 0")),
        None => Err(SchemaErr::at(path, "must be an integer")),
    }
}

fn validate_label(v: &Value, path: &[String]) -> Result<(), SchemaErr> {
    let Some(s) = v.as_str() else {
        return Err(SchemaErr::at(path, "must be a string"));
    };
    if s.chars().count() > 64 {
        return Err(SchemaErr::at(path, "exceeds maxLength 64"));
    }
    Ok(())
}

fn validate_id(v: &Value, path: &[String]) -> Result<(), SchemaErr> {
    let Some(s) = v.as_str() else {
        return Err(SchemaErr::at(path, "must be a string"));
    };
    if !is_valid_id_str(s) {
        return Err(SchemaErr::at(path, "does not match id constraints"));
    }
    Ok(())
}

fn check_no_extra_keys(
    obj: &Map<String, Value>,
    allowed: &[&str],
    path: &[String],
) -> Result<(), SchemaErr> {
    for k in obj.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(SchemaErr::at(
                path,
                format!("Additional properties are not allowed ('{k}' was unexpected)"),
            ));
        }
    }
    Ok(())
}

fn check_required_keys(
    obj: &Map<String, Value>,
    required: &[&str],
    path: &[String],
) -> Result<(), SchemaErr> {
    for &req in required {
        if !obj.contains_key(req) {
            return Err(SchemaErr::at(
                path,
                format!("'{req}' is a required property"),
            ));
        }
    }
    Ok(())
}

fn push_path(base: &[String], seg: impl Into<String>) -> Vec<String> {
    let mut p = base.to_vec();
    p.push(seg.into());
    p
}

fn validate_environment(v: &Value, path: &[String]) -> Result<(), SchemaErr> {
    let Some(obj) = v.as_object() else {
        return Err(SchemaErr::at(path, "must be an object"));
    };
    check_required_keys(obj, &["userAgent", "extensions"], path)?;
    check_no_extra_keys(
        obj,
        &[
            "userAgent",
            "brands",
            "platform",
            "mobile",
            "deviceMemoryGiB",
            "hardwareConcurrency",
            "extensions",
        ],
        path,
    )?;
    if !obj["userAgent"].is_string() {
        return Err(SchemaErr::at(
            &push_path(path, "userAgent"),
            "must be a string",
        ));
    }
    if let Some(brands) = obj.get("brands") {
        let bp = push_path(path, "brands");
        let Some(arr) = brands.as_array() else {
            return Err(SchemaErr::at(&bp, "must be an array"));
        };
        for (i, item) in arr.iter().enumerate() {
            if !item.is_string() {
                return Err(SchemaErr::at(
                    &push_path(&bp, i.to_string()),
                    "must be a string",
                ));
            }
        }
    }
    if let Some(platform) = obj.get("platform") {
        if !platform.is_string() {
            return Err(SchemaErr::at(
                &push_path(path, "platform"),
                "must be a string",
            ));
        }
    }
    if let Some(mobile) = obj.get("mobile") {
        if !mobile.is_boolean() {
            return Err(SchemaErr::at(
                &push_path(path, "mobile"),
                "must be a boolean",
            ));
        }
    }
    if let Some(mem) = obj.get("deviceMemoryGiB") {
        let mp = push_path(path, "deviceMemoryGiB");
        match as_json_number(mem) {
            Some(f) if f >= 0.0 => {}
            _ => return Err(SchemaErr::at(&mp, "must be a non-negative number")),
        }
    }
    if let Some(hw) = obj.get("hardwareConcurrency") {
        let hp = push_path(path, "hardwareConcurrency");
        match as_json_int(hw) {
            Some(n) if n >= 0 => {}
            _ => return Err(SchemaErr::at(&hp, "must be a non-negative integer")),
        }
    }
    let ep = push_path(path, "extensions");
    let Some(exts) = obj["extensions"].as_array() else {
        return Err(SchemaErr::at(&ep, "must be an array"));
    };
    let mut seen = HashSet::new();
    for (i, item) in exts.iter().enumerate() {
        let ip = push_path(&ep, i.to_string());
        let Some(s) = item.as_str() else {
            return Err(SchemaErr::at(&ip, "must be a string"));
        };
        if !matches!(s, "grammarly" | "immersive-translate") {
            return Err(SchemaErr::at(
                &ip,
                format!("'{s}' is not one of ['grammarly', 'immersive-translate']"),
            ));
        }
        if !seen.insert(s) {
            return Err(SchemaErr::at(&ep, "array items must be unique"));
        }
    }
    Ok(())
}

fn validate_context(v: &Value, path: &[String]) -> Result<(), SchemaErr> {
    let Some(obj) = v.as_object() else {
        return Err(SchemaErr::at(path, "must be an object"));
    };
    check_required_keys(obj, &["at", "view", "conversationId", "streamActive"], path)?;
    check_no_extra_keys(obj, &["at", "view", "conversationId", "streamActive"], path)?;
    validate_epoch_ms(&obj["at"], &push_path(path, "at"))?;
    validate_label(&obj["view"], &push_path(path, "view"))?;
    validate_label(&obj["conversationId"], &push_path(path, "conversationId"))?;
    if !obj["streamActive"].is_boolean() {
        return Err(SchemaErr::at(
            &push_path(path, "streamActive"),
            "must be a boolean",
        ));
    }
    Ok(())
}

fn validate_freeze(v: &Value, path: &[String]) -> Result<(), SchemaErr> {
    let Some(obj) = v.as_object() else {
        return Err(SchemaErr::at(path, "must be an object"));
    };
    check_required_keys(obj, &["at", "evidence"], path)?;
    check_no_extra_keys(obj, &["at", "evidence"], path)?;
    validate_epoch_ms(&obj["at"], &push_path(path, "at"))?;
    if !obj["evidence"].is_object() {
        return Err(SchemaErr::at(
            &push_path(path, "evidence"),
            "must be an object",
        ));
    }
    Ok(())
}

fn validate_error_breadcrumb(v: &Value, path: &[String]) -> Result<(), SchemaErr> {
    let Some(obj) = v.as_object() else {
        return Err(SchemaErr::at(path, "must be an object"));
    };
    check_required_keys(obj, &["at", "kind", "message"], path)?;
    check_no_extra_keys(
        obj,
        &[
            "at", "lastAt", "kind", "message", "source", "stack", "count",
        ],
        path,
    )?;
    validate_epoch_ms(&obj["at"], &push_path(path, "at"))?;
    if let Some(last_at) = obj.get("lastAt") {
        validate_epoch_ms(last_at, &push_path(path, "lastAt"))?;
    }
    let kp = push_path(path, "kind");
    if !obj["kind"]
        .as_str()
        .is_some_and(|s| matches!(s, "error" | "unhandledrejection" | "console"))
    {
        return Err(SchemaErr::at(&kp, "invalid errorBreadcrumb kind"));
    }
    let mp = push_path(path, "message");
    if !obj["message"]
        .as_str()
        .is_some_and(|s| s.chars().count() <= 4000)
    {
        return Err(SchemaErr::at(&mp, "must be a string of maxLength 4000"));
    }
    if let Some(src) = obj.get("source") {
        if !src.as_str().is_some_and(|s| s.chars().count() <= 2000) {
            return Err(SchemaErr::at(
                &push_path(path, "source"),
                "must be a string of maxLength 2000",
            ));
        }
    }
    if let Some(stack) = obj.get("stack") {
        if !stack.as_str().is_some_and(|s| s.chars().count() <= 1000) {
            return Err(SchemaErr::at(
                &push_path(path, "stack"),
                "must be a string of maxLength 1000",
            ));
        }
    }
    if let Some(count) = obj.get("count") {
        if !as_json_int(count).is_some_and(|n| n >= 1) {
            return Err(SchemaErr::at(
                &push_path(path, "count"),
                "must be an integer >= 1",
            ));
        }
    }
    Ok(())
}

fn validate_client_crash_report(v: &Value) -> Result<(), SchemaErr> {
    let root: Vec<String> = Vec::new();
    let Some(obj) = v.as_object() else {
        return Err(SchemaErr::at(&root, "must be an object"));
    };
    let required = [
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
    check_required_keys(obj, &required, &root)?;
    check_no_extra_keys(obj, &required, &root)?;
    if obj["schema"].as_str() != Some(RECORD_SCHEMA) {
        return Err(SchemaErr::at(
            &push_path(&root, "schema"),
            format!("'{RECORD_SCHEMA}' was expected"),
        ));
    }
    validate_id(&obj["pageInstanceId"], &push_path(&root, "pageInstanceId"))?;
    if !obj["classification"].as_str().is_some_and(|s| {
        matches!(
            s,
            "renderer_crash_suspected" | "tab_discarded" | "session_restored"
        )
    }) {
        return Err(SchemaErr::at(
            &push_path(&root, "classification"),
            "invalid classification",
        ));
    }
    validate_epoch_ms(&obj["startedAt"], &push_path(&root, "startedAt"))?;
    validate_epoch_ms(&obj["lastSeenAt"], &push_path(&root, "lastSeenAt"))?;
    validate_epoch_ms(&obj["detectedAt"], &push_path(&root, "detectedAt"))?;
    if !obj["navigationType"]
        .as_str()
        .is_some_and(|s| matches!(s, "navigate" | "reload" | "back_forward" | "prerender" | ""))
    {
        return Err(SchemaErr::at(
            &push_path(&root, "navigationType"),
            "invalid navigationType",
        ));
    }
    if !obj["environment"].is_null() {
        validate_environment(&obj["environment"], &push_path(&root, "environment"))?;
    }
    if !obj["context"].is_null() {
        validate_context(&obj["context"], &push_path(&root, "context"))?;
    }
    if !obj["freeze"].is_null() {
        validate_freeze(&obj["freeze"], &push_path(&root, "freeze"))?;
    }
    let ep = push_path(&root, "errors");
    let Some(errors) = obj["errors"].as_array() else {
        return Err(SchemaErr::at(&ep, "must be an array"));
    };
    for (i, item) in errors.iter().enumerate() {
        validate_error_breadcrumb(item, &push_path(&ep, i.to_string()))?;
    }
    if !as_json_int(&obj["droppedErrors"]).is_some_and(|n| n >= 0) {
        return Err(SchemaErr::at(
            &push_path(&root, "droppedErrors"),
            "must be a non-negative integer",
        ));
    }
    Ok(())
}

fn validate_browser_report_upload(v: &Value) -> Result<(), SchemaErr> {
    let root: Vec<String> = Vec::new();
    let Some(arr) = v.as_array() else {
        return Err(SchemaErr::at(&root, "must be an array"));
    };
    if arr.is_empty() {
        return Err(SchemaErr::at(&root, "should be non-empty"));
    }
    for (i, item) in arr.iter().enumerate() {
        let ip = push_path(&root, i.to_string());
        let Some(obj) = item.as_object() else {
            return Err(SchemaErr::at(&ip, "must be an object"));
        };
        check_required_keys(obj, &["type", "url", "body"], &ip)?;
        if !obj["type"].is_string() {
            return Err(SchemaErr::at(&push_path(&ip, "type"), "must be a string"));
        }
        if !obj["url"].is_string() {
            return Err(SchemaErr::at(&push_path(&ip, "url"), "must be a string"));
        }
        if !obj["body"].is_object() && !obj["body"].is_null() {
            return Err(SchemaErr::at(
                &push_path(&ip, "body"),
                "must be an object or null",
            ));
        }
        if let Some(age) = obj.get("age") {
            if !as_json_int(age).is_some_and(|n| n >= 0) {
                return Err(SchemaErr::at(
                    &push_path(&ip, "age"),
                    "must be a non-negative integer",
                ));
            }
        }
        if let Some(ua) = obj.get("user_agent") {
            if !ua.is_string() {
                return Err(SchemaErr::at(
                    &push_path(&ip, "user_agent"),
                    "must be a string",
                ));
            }
        }
    }
    Ok(())
}

fn validate_browser_crash_body(v: &Value) -> Result<(), SchemaErr> {
    let root: Vec<String> = Vec::new();
    let Some(obj) = v.as_object() else {
        return Err(SchemaErr::at(&root, "must be an object"));
    };
    if let Some(reason) = obj.get("reason") {
        if !reason
            .as_str()
            .is_some_and(|s| matches!(s, "oom" | "unresponsive"))
        {
            return Err(SchemaErr::at(
                &push_path(&root, "reason"),
                "reason must be 'oom' or 'unresponsive'",
            ));
        }
    }
    if let Some(stack) = obj.get("stack") {
        if !stack.is_string() {
            return Err(SchemaErr::at(
                &push_path(&root, "stack"),
                "must be a string",
            ));
        }
    }
    if let Some(top) = obj.get("is_top_level") {
        if !top.is_boolean() {
            return Err(SchemaErr::at(
                &push_path(&root, "is_top_level"),
                "must be a boolean",
            ));
        }
    }
    if let Some(vis) = obj.get("visibility_state") {
        if !vis
            .as_str()
            .is_some_and(|s| matches!(s, "visible" | "hidden"))
        {
            return Err(SchemaErr::at(
                &push_path(&root, "visibility_state"),
                "must be 'visible' or 'hidden'",
            ));
        }
    }
    if let Some(api) = obj.get("crash_report_api") {
        let ap = push_path(&root, "crash_report_api");
        let Some(api_obj) = api.as_object() else {
            return Err(SchemaErr::at(&ap, "must be an object"));
        };
        for (k, val) in api_obj {
            if !val.is_string() {
                return Err(SchemaErr::at(
                    &push_path(&ap, k.clone()),
                    "must be a string",
                ));
            }
        }
    }
    Ok(())
}

fn split_url_parts(raw: &str) -> (String, String, String) {
    let Some(sep) = raw.find("://") else {
        return (String::new(), String::new(), raw.to_string());
    };
    let scheme = raw[..sep].to_ascii_lowercase();
    let rest = &raw[sep + 3..];
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let auth_and_path = &rest[..end];
    match auth_and_path.find('/') {
        Some(slash) => (
            scheme,
            auth_and_path[..slash].to_string(),
            auth_and_path[slash..].to_string(),
        ),
        None => (scheme, auth_and_path.to_string(), String::new()),
    }
}

pub fn same_origin(report_url: &str, origin_header: &str, host: &str) -> bool {
    let (scheme, netloc, _) = split_url_parts(report_url);
    if !matches!(scheme.as_str(), "http" | "https") || netloc.is_empty() {
        return false;
    }
    if !origin_header.is_empty() {
        let (o_scheme, o_netloc, _) = split_url_parts(origin_header);
        return o_scheme == scheme && o_netloc.eq_ignore_ascii_case(&netloc);
    }
    netloc.eq_ignore_ascii_case(host.trim())
}

fn page_url(url: &str) -> String {
    let (scheme, netloc, path) = split_url_parts(url);
    format!("{scheme}://{netloc}{path}")
}

fn iso_z(ms: Option<&Value>) -> String {
    let Some(v) = ms.and_then(as_json_int) else {
        return "?".to_string();
    };
    if v <= 0 {
        return "?".to_string();
    }
    let secs = v.div_euclid(1000);
    Utc.timestamp_opt(secs, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| "?".to_string())
}

fn signal_kind(reason: Option<&str>) -> &'static str {
    match reason {
        Some("oom") => "browser_renderer_oom",
        Some("unresponsive") => "browser_renderer_unresponsive",
        _ => "browser_renderer_crash",
    }
}

fn build_detail(record: &Map<String, Value>) -> String {
    let channel = record.get("channel").and_then(Value::as_str).unwrap_or("");
    let classification = record
        .get("classification")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut parts = Vec::new();
    if channel == "reporting_api" {
        let reason_str = record
            .get("reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|r| format!(" ({r})"))
            .unwrap_or_default();
        let vis = record
            .get("visibilityState")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("visibility unknown");
        parts.push(format!(
            "{classification}: Chrome reported a renderer crash{reason_str} at about {}, page {vis}",
            iso_z(record.get("crashedAt"))
        ));
    } else {
        let nav = record
            .get("navigationType")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("load");
        parts.push(format!(
            "{classification}: page instance ended without a clean pagehide; noticed on {nav} at {}, last alive {}",
            iso_z(record.get("detectedAt")),
            iso_z(record.get("lastSeenAt"))
        ));
    }

    let empty = Map::new();
    let env = record
        .get("environment")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let brands_joined = env
        .get("brands")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let browser = if !brands_joined.is_empty() {
        brands_joined
    } else {
        env.get("userAgent")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                record
                    .get("userAgent")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("")
            .to_string()
    };
    if !browser.is_empty() {
        let platform = env
            .get("platform")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|p| format!(" on {p}"))
            .unwrap_or_default();
        parts.push(format!("browser {browser}{platform}"));
    }

    let context = record
        .get("context")
        .and_then(Value::as_object)
        .or_else(|| record.get("crashContext").and_then(Value::as_object))
        .unwrap_or(&empty);
    let conv_id = context
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let view = context.get("view").and_then(Value::as_str).unwrap_or("");
    if !conv_id.is_empty() || !view.is_empty() {
        let active = match context.get("streamActive") {
            Some(Value::Bool(true)) => true,
            Some(Value::String(s)) if s == "1" => true,
            _ => false,
        };
        parts.push(format!(
            "view {}, conversation {}, {}",
            if view.is_empty() { "?" } else { view },
            if conv_id.is_empty() { "-" } else { conv_id },
            if active {
                "stream active"
            } else {
                "no active stream"
            }
        ));
    }

    if let Some(evidence) = record
        .get("freeze")
        .and_then(Value::as_object)
        .and_then(|f| f.get("evidence"))
        .and_then(Value::as_object)
        .filter(|e| !e.is_empty())
    {
        let dur = match evidence.get("durationMs") {
            Some(Value::Null) | None => "?".to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        };
        let mut freeze = format!("last freeze {dur} ms");
        if let (Some(used), Some(limit)) = (
            evidence.get("usedJSHeapSize").and_then(as_json_number),
            evidence
                .get("jsHeapSizeLimit")
                .and_then(as_json_number)
                .filter(|&v| v != 0.0),
        ) {
            let mib = (1u64 << 20) as f64;
            let u_mib = (used / mib).round_ties_even() as i64;
            let l_mib = (limit / mib).round_ties_even() as i64;
            freeze.push_str(&format!(", JS heap {u_mib}/{l_mib} MiB"));
        }
        if let Some(dom) = evidence.get("domElements").filter(|v| !v.is_null()) {
            let dom_s = dom
                .as_str()
                .map(ToString::to_string)
                .unwrap_or_else(|| dom.to_string());
            freeze.push_str(&format!(", {dom_s} DOM elements"));
        }
        parts.push(freeze);
    }

    if let Some(exts) = env
        .get("extensions")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let joined = exts
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        if !joined.is_empty() {
            parts.push(format!("extensions {joined}"));
        }
    }

    if let Some(errors) = record
        .get("errors")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let dropped = record
            .get("droppedErrors")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let dropped_str = if dropped != 0 {
            format!(" ({dropped} older dropped)")
        } else {
            String::new()
        };
        let newest_kind = errors
            .last()
            .and_then(Value::as_object)
            .and_then(|e| e.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("");
        parts.push(format!(
            "{} recent error(s){dropped_str}, newest kind {newest_kind}",
            errors.len()
        ));
    }

    parts.join("; ")
}

fn build_hint(page_instance_id: &str) -> String {
    format!(
        "Evidence: client-report records with pageInstanceId {page_instance_id} (GET /api/v4/mobile/client-report, schema {RECORD_SCHEMA}). A browser crash report for the same page may follow and carry Chrome's reason (oom, unresponsive)."
    )
}

fn build_envelope(record_map: Map<String, Value>) -> Value {
    let classification = record_map
        .get("classification")
        .and_then(Value::as_str)
        .unwrap_or("");
    let signalled = matches!(
        classification,
        "renderer_crash" | "renderer_crash_suspected"
    );
    let page_id = record_map
        .get("pageInstanceId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let watchdog = if signalled {
        page_id.map(|pid| {
            let reason = record_map.get("reason").and_then(Value::as_str);
            json!({
                "page_instance_id": pid,
                "kind": signal_kind(reason),
                "detail": build_detail(&record_map),
                "hint": build_hint(pid),
            })
        })
    } else {
        None
    };
    let empty = Map::new();
    let context = record_map
        .get("context")
        .and_then(Value::as_object)
        .or_else(|| record_map.get("crashContext").and_then(Value::as_object))
        .unwrap_or(&empty);
    let log_meta = json!({
        "level": if signalled { "warning" } else { "info" },
        "classification": classification,
        "channel": record_map.get("channel").and_then(Value::as_str).unwrap_or("-"),
        "page": page_id.unwrap_or("-"),
        "reason": record_map.get("reason").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("-"),
        "view": context.get("view").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("-"),
        "conversation": context.get("conversationId").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("-"),
    });
    json!({
        "record": Value::Object(record_map),
        "log": log_meta,
        "watchdog": watchdog,
    })
}

fn prepare_client_report(payload: &Value) -> RpcResult<Value> {
    let owner = payload
        .get("owner")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("missing owner"))?;
    let body = payload.get("body").unwrap_or(&Value::Null);
    if let Err(err) = validate_client_crash_report(body) {
        let loc = err.location("clientCrashReport");
        return Ok(json!({
            "ok": false,
            "field": loc,
            "message": format!("Invalid clientCrashReport ({loc}): {}", err.message),
        }));
    }
    let received_at = payload
        .get("received_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let b = body.as_object().expect("validated object");
    let mut rec = Map::new();
    rec.insert("schema".to_string(), json!(RECORD_SCHEMA));
    rec.insert("kind".to_string(), json!("client_crash"));
    rec.insert("owner".to_string(), json!(owner));
    rec.insert("channel".to_string(), json!("unclean_exit"));
    rec.insert("pageInstanceId".to_string(), b["pageInstanceId"].clone());
    rec.insert("classification".to_string(), b["classification"].clone());
    rec.insert("reason".to_string(), Value::Null);
    rec.insert("receivedAt".to_string(), json!(received_at));
    for field in [
        "startedAt",
        "lastSeenAt",
        "detectedAt",
        "navigationType",
        "environment",
        "context",
        "freeze",
        "errors",
        "droppedErrors",
    ] {
        rec.insert(field.to_string(), b[field].clone());
    }
    Ok(json!({
        "ok": true,
        "entry": build_envelope(rec),
    }))
}

fn prepare_browser_reports(payload: &Value) -> RpcResult<Value> {
    let owner = payload
        .get("owner")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("missing owner"))?;
    let upload = payload.get("upload").unwrap_or(&Value::Null);
    if let Err(err) = validate_browser_report_upload(upload) {
        let loc = err.location("browserReportUpload");
        return Ok(json!({
            "ok": false,
            "field": loc,
            "message": format!("Invalid browserReportUpload ({loc}): {}", err.message),
        }));
    }
    let origin_header = payload
        .get("origin_header")
        .and_then(Value::as_str)
        .unwrap_or("");
    let host = payload.get("host").and_then(Value::as_str).unwrap_or("");
    let now = payload
        .get("received_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut entries = Vec::new();
    let mut ignored: i64 = 0;

    for report in upload.as_array().expect("validated array") {
        let robj = report.as_object().expect("validated object");
        let rtype = robj["type"].as_str().unwrap_or("");
        let rurl = robj["url"].as_str().unwrap_or("");
        if rtype != "crash" || !same_origin(rurl, origin_header, host) {
            ignored += 1;
            continue;
        }
        let empty_val = Value::Object(Map::new());
        let body_val = match robj.get("body") {
            Some(v) if !v.is_null() => v,
            _ => &empty_val,
        };
        if let Err(err) = validate_browser_crash_body(body_val) {
            let loc = err.location("browserCrashBody");
            return Ok(json!({
                "ok": false,
                "field": loc,
                "message": format!("Invalid browserCrashBody ({loc}): {}", err.message),
            }));
        }
        let bobj = body_val.as_object().expect("validated object");
        let empty_api = Map::new();
        let api = bobj
            .get("crash_report_api")
            .and_then(Value::as_object)
            .unwrap_or(&empty_api);
        let mut context = Map::new();
        for &(key, max_len) in CRASH_CONTEXT_KEYS {
            if let Some(s) = api.get(key).and_then(Value::as_str) {
                context.insert(key.to_string(), Value::String(truncate_chars(s, max_len)));
            }
        }
        let page_id = context
            .get("pageInstanceId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_id_str(s))
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null);
        let age = robj.get("age").and_then(Value::as_i64).unwrap_or(0);
        let mut rec = Map::new();
        rec.insert("schema".to_string(), json!(RECORD_SCHEMA));
        rec.insert("kind".to_string(), json!("client_crash"));
        rec.insert("owner".to_string(), json!(owner));
        rec.insert("channel".to_string(), json!("reporting_api"));
        rec.insert("pageInstanceId".to_string(), page_id);
        rec.insert("classification".to_string(), json!("renderer_crash"));
        rec.insert(
            "reason".to_string(),
            bobj.get("reason").cloned().unwrap_or(Value::Null),
        );
        rec.insert("receivedAt".to_string(), json!(now));
        rec.insert("crashedAt".to_string(), json!(now - age));
        rec.insert("url".to_string(), json!(page_url(rurl)));
        rec.insert(
            "userAgent".to_string(),
            json!(robj.get("user_agent").and_then(Value::as_str).unwrap_or("")),
        );
        rec.insert(
            "isTopLevel".to_string(),
            bobj.get("is_top_level").cloned().unwrap_or(Value::Null),
        );
        rec.insert(
            "visibilityState".to_string(),
            bobj.get("visibility_state").cloned().unwrap_or(Value::Null),
        );
        rec.insert(
            "stack".to_string(),
            bobj.get("stack").cloned().unwrap_or(Value::Null),
        );
        rec.insert("crashContext".to_string(), Value::Object(context));
        entries.push(build_envelope(rec));
    }

    Ok(json!({
        "ok": true,
        "entries": entries,
        "ignored": ignored,
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "logging_pkg.client_crash_same_origin" => {
            let report_url = payload
                .get("report_url")
                .and_then(Value::as_str)
                .unwrap_or("");
            let origin_header = payload
                .get("origin_header")
                .and_then(Value::as_str)
                .unwrap_or("");
            let host = payload.get("host").and_then(Value::as_str).unwrap_or("");
            Ok(json!(same_origin(report_url, origin_header, host)))
        }
        "logging_pkg.client_crash_prepare_client_report" => prepare_client_report(payload),
        "logging_pkg.client_crash_prepare_browser_reports" => prepare_browser_reports(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown client_crash op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_origin_matches_header_or_host() {
        assert!(same_origin(
            "http://localhost/app?token=x",
            "http://localhost",
            "other"
        ));
        assert!(!same_origin(
            "http://localhost/app",
            "https://evil.example",
            "localhost"
        ));
        assert!(same_origin("http://localhost:8080/x", "", "LOCALHOST:8080"));
        assert!(!same_origin("javascript:alert(1)", "", "localhost"));
    }

    #[test]
    fn page_url_strips_query_and_fragment() {
        assert_eq!(
            page_url("http://localhost/?token=secret#frag"),
            "http://localhost/"
        );
    }
}
