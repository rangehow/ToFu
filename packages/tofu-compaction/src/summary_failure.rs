//! Summary failure validation & classification (`_summary_failure.py`).

use serde_json::{json, Map, Value};

use crate::common::{char_len, strict_int, JS_MAX_SAFE_INT};

pub const SUMMARY_FAILURE_CODE: &str = "summary_credentials_unavailable";
pub const MAX_SUMMARY_DIAGNOSTIC_COUNT: i64 = JS_MAX_SAFE_INT;
pub const MAX_SUMMARY_ATTEMPTS: usize = 3;
pub const MAX_SUMMARY_ROUTE_ID_LENGTH: usize = 200;

pub const SUMMARY_FAILURE_CODES: &[&str] = &[
    SUMMARY_FAILURE_CODE,
    "summary_rate_limited",
    "summary_provider_unavailable",
    "summary_permission_denied",
    "summary_route_unavailable",
    "summary_incomplete",
    "summary_empty",
    "summary_cancelled",
    "summary_dispatch_failed",
    "summary_route_revalidation_failed",
];

pub const SUMMARY_AUTH_ISSUES: &[&str] = &[
    "codex_command_timeout",
    "codex_command_unavailable",
    "codex_home_storage_full",
    "codex_home_unavailable",
    "desktop_login_stale",
    "desktop_login_unavailable",
    "desktop_disconnected",
    "credential_source_unavailable",
    "codex_credentials_unreadable",
    "credential_store_unsupported",
    "invalid_codex_home",
    "credential_unavailable",
];

pub const SUMMARY_CREDENTIAL_SOURCES: &[&str] = &["local", "desktop", "tofu_oauth"];

pub const TRANSIENT_AUTH_ISSUES: &[&str] = &[
    "codex_command_timeout",
    "codex_command_unavailable",
    "codex_home_storage_full",
    "codex_home_unavailable",
    "desktop_login_stale",
    "desktop_login_unavailable",
    "desktop_disconnected",
    "credential_source_unavailable",
];

fn allowlisted(v: Option<&Value>, allowed: &[&str]) -> bool {
    v.and_then(Value::as_str)
        .is_some_and(|s| allowed.contains(&s))
}

fn valid_route_id(v: Option<&Value>) -> bool {
    let Some(s) = v.and_then(Value::as_str) else {
        return false;
    };
    let len = char_len(s);
    if len == 0 || len > MAX_SUMMARY_ROUTE_ID_LENGTH {
        return false;
    }
    s.chars().all(|c| {
        let cp = c as u32;
        cp >= 32 && cp != 127
    })
}

pub fn validate_summary_failure(value: &Value) -> Option<Value> {
    let obj = value.as_object()?;
    if !allowlisted(obj.get("code"), SUMMARY_FAILURE_CODES) {
        return None;
    }
    let code = obj.get("code")?.as_str()?;
    if code == SUMMARY_FAILURE_CODE {
        const REQ: &[&str] = &["code", "authIssue", "credentialSource", "providerReached"];
        if obj.len() != REQ.len() || !REQ.iter().all(|k| obj.contains_key(*k)) {
            return None;
        }
        if !allowlisted(obj.get("authIssue"), SUMMARY_AUTH_ISSUES)
            || !allowlisted(obj.get("credentialSource"), SUMMARY_CREDENTIAL_SOURCES)
            || obj.get("providerReached") != Some(&Value::Bool(false))
        {
            return None;
        }
        let mut out = Map::new();
        for k in REQ {
            out.insert((*k).to_owned(), obj.get(*k).cloned().unwrap_or(Value::Null));
        }
        return Some(Value::Object(out));
    }

    const ALLOWED: &[&str] = &["code", "statusCode", "attempts", "limit"];
    if !obj.keys().all(|k| ALLOWED.contains(&k.as_str())) {
        return None;
    }
    if let Some(sc) = obj.get("statusCode") {
        let n = strict_int(sc)?;
        if !(100..=599).contains(&n) {
            return None;
        }
    }
    for key in ["attempts", "limit"] {
        if let Some(val) = obj.get(key) {
            let n = strict_int(val)?;
            let min_val = if key == "limit" { 1 } else { 0 };
            if !(min_val..=MAX_SUMMARY_DIAGNOSTIC_COUNT).contains(&n) {
                return None;
            }
        }
    }
    if let Some(lim) = obj.get("limit").and_then(strict_int) {
        let att = obj.get("attempts").and_then(strict_int)?;
        if att > lim {
            return None;
        }
    }
    let mut out = Map::new();
    for key in ALLOWED {
        if let Some(v) = obj.get(*key) {
            out.insert((*key).to_owned(), v.clone());
        }
    }
    Some(Value::Object(out))
}

pub fn validate_summary_attempts(value: &Value) -> Vec<Value> {
    let Some(arr) = value.as_array() else {
        return Vec::new();
    };
    if arr.is_empty() || arr.len() > MAX_SUMMARY_ATTEMPTS {
        return Vec::new();
    }
    const REQUIRED: &[&str] = &["modelId", "providerId", "status"];
    const ALL: &[&str] = &[
        "modelId",
        "providerId",
        "status",
        "providerReached",
        "authIssue",
        "credentialSource",
    ];
    let mut result = Vec::with_capacity(arr.len());
    for row in arr {
        let Some(obj) = row.as_object() else {
            return Vec::new();
        };
        if obj.len() < REQUIRED.len()
            || obj.len() > ALL.len()
            || !REQUIRED.iter().all(|k| obj.contains_key(*k))
            || !obj.keys().all(|k| ALL.contains(&k.as_str()))
            || !valid_route_id(obj.get("modelId"))
            || !valid_route_id(obj.get("providerId"))
            || !allowlisted(obj.get("status"), &["failed", "succeeded"])
        {
            return Vec::new();
        }
        if let Some(pr) = obj.get("providerReached") {
            if !pr.is_boolean() {
                return Vec::new();
            }
        }
        let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "succeeded" && obj.get("providerReached") != Some(&Value::Bool(true)) {
            return Vec::new();
        }
        if (obj.contains_key("authIssue") || obj.contains_key("credentialSource"))
            && (!allowlisted(obj.get("authIssue"), SUMMARY_AUTH_ISSUES)
                || !allowlisted(obj.get("credentialSource"), SUMMARY_CREDENTIAL_SOURCES)
                || status != "failed"
                || obj.get("providerReached") != Some(&Value::Bool(false)))
        {
            return Vec::new();
        }
        result.push(Value::Object(obj.clone()));
    }
    result
}

pub fn failure_matches_attempts(failure: &Value, attempts: &[Value]) -> bool {
    let Some(fobj) = failure.as_object() else {
        return false;
    };
    if fobj.get("code").and_then(Value::as_str) != Some(SUMMARY_FAILURE_CODE) {
        return true;
    }
    let all_unsent = attempts.iter().all(|row| {
        row.as_object().is_some_and(|o| {
            o.get("status").and_then(Value::as_str) == Some("failed")
                && o.get("providerReached") == Some(&Value::Bool(false))
        })
    });
    if !all_unsent {
        return false;
    }
    if let Some(last) = attempts.last().and_then(Value::as_object) {
        last.get("authIssue") == fobj.get("authIssue")
            && last.get("credentialSource") == fobj.get("credentialSource")
    } else {
        true
    }
}

/// Classify typed summary error facts extracted from Python exception instances.
#[allow(clippy::too_many_arguments)]
pub fn classify_summary_failure_facts(
    kind: &str,
    provider_completed: bool,
    routing_kind: Option<&str>,
    status_code: Option<i64>,
    is_gateway: bool,
    is_quota: bool,
    is_rate_limit_budget_exceeded: bool,
    attempts: Option<i64>,
    limit: Option<i64>,
) -> Value {
    let mut result = Map::new();
    result.insert(
        "code".into(),
        Value::String("summary_dispatch_failed".into()),
    );
    if matches!(kind, "incomplete" | "unverified_stream") {
        return json!({"code": "summary_incomplete"});
    }
    if provider_completed {
        return Value::Object(result);
    }
    if kind == "no_capable_slot" {
        return json!({"code": "summary_route_unavailable", "attempts": 0});
    }
    if kind == "model_routing" {
        return json!({
            "code": if routing_kind == Some("model_route_changed") {
                "summary_route_revalidation_failed"
            } else {
                "summary_route_unavailable"
            }
        });
    }
    if matches!(kind, "permission" | "rate_limit" | "retryable_api") {
        if let Some(st) = status_code {
            if (100..=599).contains(&st) {
                result.insert("statusCode".into(), Value::from(st));
            }
        }
        if kind == "permission" {
            if matches!(status_code, Some(0) | Some(401) | Some(403)) {
                result.insert(
                    "code".into(),
                    Value::String("summary_permission_denied".into()),
                );
            }
        } else if kind == "retryable_api" {
            if matches!(status_code, Some(0))
                || status_code.is_some_and(|s| (500..=599).contains(&s))
            {
                result.insert(
                    "code".into(),
                    Value::String("summary_provider_unavailable".into()),
                );
            }
        } else if is_gateway || status_code.is_some_and(|s| (500..=599).contains(&s)) {
            result.insert(
                "code".into(),
                Value::String("summary_provider_unavailable".into()),
            );
        } else if !is_quota && matches!(status_code, Some(0) | Some(429)) {
            result.insert("code".into(), Value::String("summary_rate_limited".into()));
        }
    }
    if is_rate_limit_budget_exceeded {
        let mut counted = result.clone();
        if let Some(a) = attempts {
            counted.insert("attempts".into(), Value::from(a));
        }
        if let Some(l) = limit {
            counted.insert("limit".into(), Value::from(l));
        }
        let candidate = Value::Object(counted);
        if validate_summary_failure(&candidate).is_some() {
            return candidate;
        }
    }
    Value::Object(result)
}
