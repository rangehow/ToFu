//! Pure-Rust port of `packages/tofu-core-utils/src/turn_timeline.rs`.

#![forbid(unsafe_code)]

use std::cell::Cell;
use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{CoreError, CoreResult};
use crate::pycompat::{
    bound_text, chars_prefix, execution_identity, identity_int, is_unavailable_tool_rejection,
    nonnegative_int, py_isspace, py_json_dumps, py_round_i64, py_str, py_strip, py_truthy,
    strict_int, tool_rejection_descriptor, COUNT_MAX, JS_MAX_SAFE_INT,
};

pub const ACTIVITY_TIMELINE_VERSION: i64 = 1;
pub const ACTIVITY_TIMELINE_MAX_ENTRIES: usize = 128;
pub const ACTIVITY_TIMELINE_MAX_JSON_BYTES: usize = 96 * 1024;

thread_local! {
    static MAX_ENTRIES_OVERRIDE: Cell<usize> = const { Cell::new(ACTIVITY_TIMELINE_MAX_ENTRIES) };
}

pub fn with_max_entries<R>(limit: Option<usize>, f: impl FnOnce() -> R) -> R {
    let Some(val) = limit else {
        return f();
    };
    struct Guard(usize);
    impl Drop for Guard {
        fn drop(&mut self) {
            MAX_ENTRIES_OVERRIDE.with(|c| c.set(self.0));
        }
    }
    let prev = MAX_ENTRIES_OVERRIDE.with(|c| {
        let old = c.get();
        c.set(val);
        old
    });
    let _guard = Guard(prev);
    f()
}

fn current_max_entries() -> usize {
    MAX_ENTRIES_OVERRIDE.with(|c| c.get())
}

const SUMMARY_MAX_CHARS: usize = 180;
const DETAIL_MAX_CHARS: usize = 400;
const IDENTIFIER_MAX_CHARS: usize = 160;
const ARG_STRING_MAX_CHARS: usize = 160;
const ARG_MAX_ITEMS: usize = 12;

const KINDS: &[&str] = &["model", "tool", "status", "error", "system"];
const STATUSES: &[&str] = &[
    "started",
    "running",
    "waiting",
    "succeeded",
    "failed",
    "skipped",
    "switched",
    "aborted",
    "superseded",
];
const SEVERITIES: &[&str] = &["info", "warning", "error"];

const ENVELOPE_KINDS: &[&str] = &[
    "abnormal_stop",
    "aborted",
    "bad_request",
    "budget_exceeded",
    "content_filter",
    "content_refused",
    "context_compaction",
    "dispatch_authority_lost",
    "dispatch_exhausted",
    "dispatch_grant_revoked",
    "endpoint_unreachable",
    "event_delivery_failed",
    "execution_token_usage_unknown",
    "generic",
    "internal",
    "invalid_image",
    "model_limit",
    "network",
    "no_slot",
    "not_found",
    "oauth_reauth",
    "permission",
    "premature_close",
    "prompt_too_long",
    "quota",
    "ratelimit",
    "server_busy",
    "server_offline",
    "storage_fence",
    "storage_unavailable",
    "stream_only",
    "task_start_failed",
    "timeout",
    "tool_call_rejected",
    "tool_loop",
    "tool_not_available",
    "tool_rounds_exhausted",
    "tool_timeout",
    "upstream_error",
    "worker_lost",
];

const STRING_LIMITS: &[(&str, usize)] = &[
    ("id", IDENTIFIER_MAX_CHARS),
    ("spanId", IDENTIFIER_MAX_CHARS),
    ("parentSpanId", IDENTIFIER_MAX_CHARS),
    ("kind", 24),
    ("status", 24),
    ("severity", 16),
    ("summary", SUMMARY_MAX_CHARS),
    ("summaryKey", IDENTIFIER_MAX_CHARS),
    ("detail", DETAIL_MAX_CHARS),
    ("detailKey", IDENTIFIER_MAX_CHARS),
    ("model", IDENTIFIER_MAX_CHARS),
    ("providerId", IDENTIFIER_MAX_CHARS),
    ("keyHint", 64),
    ("toolName", IDENTIFIER_MAX_CHARS),
    ("toolCallId", IDENTIFIER_MAX_CHARS),
    ("reasonCode", IDENTIFIER_MAX_CHARS),
    ("action", 48),
    ("fromModel", IDENTIFIER_MAX_CHARS),
    ("toModel", IDENTIFIER_MAX_CHARS),
    ("requestTag", 80),
    ("phase", 80),
    ("archiveId", IDENTIFIER_MAX_CHARS),
    ("trigger", 80),
    ("tokenCountKind", 24),
    ("timingMode", 24),
    ("routeId", IDENTIFIER_MAX_CHARS),
    ("routeMode", 24),
    ("routeDecision", 80),
    ("failureStage", 80),
    ("envelopeKind", IDENTIFIER_MAX_CHARS),
    ("taskId", 256),
    ("attemptId", 256),
    ("anchorBlockId", 320),
    ("anchorPosition", 24),
    ("taskModel", 160),
    ("summaryModel", 160),
    ("summarySelectedModel", 160),
    ("summaryProviderId", 160),
    ("requestLevel", 24),
    ("attemptScope", 24),
];

const INTEGER_FIELDS: &[&str] = &[
    "seq",
    "occurredAt",
    "startedAt",
    "endedAt",
    "roundNum",
    "llmRound",
    "anchorToolRoundNum",
    "count",
    "durationMs",
    "statusCode",
    "tokensBefore",
    "tokensAfter",
    "messagesBefore",
    "messagesAfter",
    "reductionPercent",
    "attempt",
];

const TOOL_TERMINAL_ERROR_STATUSES: &[&str] =
    &["error", "failed", "timeout", "timed_out", "cancelled"];
const TOOL_TERMINAL_SKIP_STATUSES: &[&str] = &["rejected", "skipped", "not_run", "not-run"];
const TOOL_TERMINAL_ABORT_STATUSES: &[&str] = &["abort", "aborted", "interrupted"];
const PROTOCOL_ONLY_TOOL_NAMES: &[&str] = &["execute_tools"];

const SUMMARY_FAILURE_CODES: &[&str] = &[
    "summary_credentials_unavailable",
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
const SUMMARY_AUTH_ISSUES: &[&str] = &[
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
const SUMMARY_CREDENTIAL_SOURCES: &[&str] = &["local", "desktop", "tofu_oauth"];

fn string_limit(key: &str) -> Option<usize> {
    STRING_LIMITS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| *v)
}

fn summary_failure_message(code: &str) -> Option<(&'static str, &'static str)> {
    match code {
        "summary_rate_limited" => Some((
            "activity.compaction.failure.summary_rate_limited",
            "The summary service is rate limited. Wait, then retry.",
        )),
        "summary_provider_unavailable" => Some((
            "activity.compaction.failure.summary_provider_unavailable",
            "The summary service is temporarily unavailable. Try again later.",
        )),
        "summary_permission_denied" => Some((
            "activity.compaction.failure.summary_permission_denied",
            "The summary request was not authorized. Check the connection permissions.",
        )),
        "summary_route_unavailable" => Some((
            "activity.compaction.failure.summary_route_unavailable",
            "No authorized summary route is available. Check the summary model and Connections settings.",
        )),
        "summary_route_revalidation_failed" => Some((
            "activity.compaction.failure.summary_route_revalidation_failed",
            "The summary route or settings changed. Check the summary model and Connections settings, then retry.",
        )),
        "summary_incomplete" => Some((
            "activity.compaction.failure.summary_incomplete",
            "The summary response was incomplete and was not used. Retry or choose another summary model.",
        )),
        "summary_empty" => Some((
            "activity.compaction.failure.summary_empty",
            "The summary response was empty and was not used. Retry or choose another summary model.",
        )),
        "summary_cancelled" => Some((
            "activity.compaction.failure.summary_cancelled",
            "Summary generation was cancelled. Retry when you are ready.",
        )),
        "summary_dispatch_failed" => Some((
            "activity.compaction.failure.summary_dispatch_failed",
            "The summary request failed. Check the diagnostics before retrying.",
        )),
        "summary_credentials_unavailable" => Some((
            "activity.compaction.failure.summary_credentials_unavailable",
            "Summary credentials are unavailable. Check the selected connection and its login or credential source, then retry.",
        )),
        _ => None,
    }
}

fn summary_failure_legacy_code(code: &str) -> &str {
    match code {
        "summary_failed" | "summary_pipeline_exception" => "summary_dispatch_failed",
        other => other,
    }
}

fn resume_reason(code: &str) -> Option<(&'static str, &'static str)> {
    match code {
        "no_witness" => Some((
            "activity.compaction.resumeReason.noWitness",
            "no reusable checkpoint was recorded",
        )),
        "settings_changed" => Some((
            "activity.compaction.resumeReason.settingsChanged",
            "the model or conversation settings changed",
        )),
        "history_changed" => Some((
            "activity.compaction.resumeReason.historyChanged",
            "the conversation history changed",
        )),
        "progress_changed" => Some((
            "activity.compaction.resumeReason.progressChanged",
            "the recorded tool progress changed",
        )),
        "media_unavailable" => Some((
            "activity.compaction.resumeReason.mediaUnavailable",
            "an image it contains is no longer available",
        )),
        "unavailable" => Some((
            "activity.compaction.resumeReason.unavailable",
            "its saved snapshot could not be read",
        )),
        "ineligible" => Some((
            "activity.compaction.resumeReason.ineligible",
            "this resume could not use saved context",
        )),
        "earlier_restored" => Some((
            "activity.compaction.resumeReason.earlierRestored",
            "an earlier compaction was reused instead",
        )),
        _ => None,
    }
}

fn compaction_secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?ix)(?:authorization(?:\\?["'])?\s*:|bearer\s+|(?:api[_-]?(?:key|secret)|(?:access|refresh)[_-]?token|token|password|secret)(?:\\?["'])?\s*[:=]|https?://[^/\s:@]+:[^/\s@]+@)"#,
        )
        .unwrap()
    })
}

fn json_obj_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"^\{\s*""#).unwrap())
}

fn is_failure_archive_bridge(value: &str) -> bool {
    value.starts_with("summary-failed:")
        || value.starts_with("summary-declined:")
        || value.starts_with("summary-aborted:")
        || value.starts_with("summary-cancelled:")
        || value.starts_with("summary-rejected:")
        || value.starts_with("failed:")
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = true;
    for ch in s.chars() {
        if py_isspace(ch) {
            in_ws = true;
        } else {
            if in_ws && !out.is_empty() {
                out.push(' ');
            }
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

fn text(value: Option<&Value>, limit: usize) -> String {
    let Some(v) = value else {
        return String::new();
    };
    if v.is_null() {
        return String::new();
    }
    let rendered = match v {
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            let mut found = None;
            for key in ["message", "detail", "content", "error", "reason"] {
                if let Some(Value::String(cand)) = map.get(key) {
                    if !py_strip(cand).is_empty() {
                        found = Some(cand.clone());
                        break;
                    }
                }
            }
            found.unwrap_or_else(|| py_json_dumps(v, false, false, true))
        }
        Value::Array(_) => py_json_dumps(v, false, false, true),
        other => py_str(other),
    };
    chars_prefix(&collapse_ws(&rendered), limit)
}

fn safe_arg(value: &Value) -> Value {
    match value {
        Value::Null | Value::Bool(_) => value.clone(),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() || n.as_f64().is_some_and(f64::is_finite) {
                value.clone()
            } else {
                Value::String(py_str(value))
            }
        }
        Value::String(s) => Value::String(chars_prefix(
            &bound_text(s, ARG_STRING_MAX_CHARS),
            ARG_STRING_MAX_CHARS,
        )),
        Value::Array(arr) => Value::Array(
            arr.iter()
                .take(8)
                .filter(|item| {
                    matches!(
                        item,
                        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
                    )
                })
                .map(safe_arg)
                .collect(),
        ),
        other => {
            let t = text(Some(other), ARG_STRING_MAX_CHARS);
            Value::String(chars_prefix(
                &bound_text(&t, ARG_STRING_MAX_CHARS),
                ARG_STRING_MAX_CHARS,
            ))
        }
    }
}

fn safe_args(value: Option<&Value>) -> Map<String, Value> {
    let Some(Value::Object(map)) = value else {
        return Map::new();
    };
    let mut out = Map::new();
    for (k, v) in map.iter().take(ARG_MAX_ITEMS) {
        out.insert(chars_prefix(k, 80), safe_arg(v));
    }
    out
}

fn diagnostic_text(value: Option<&Value>, limit: usize) -> String {
    let Some(v) = value else {
        return String::new();
    };
    if v.is_null() {
        return String::new();
    }
    let bounded = bound_text(&py_str(v), limit);
    text(Some(&Value::String(bounded)), limit)
}

fn compaction_fact_text(value: Option<&Value>, limit: usize) -> String {
    let Some(Value::String(s)) = value else {
        return String::new();
    };
    if compaction_secret_re().is_match(s) {
        return "<redacted>".to_owned();
    }
    text(Some(&Value::String(s.clone())), limit)
}

fn valid_route_id(v: Option<&Value>) -> bool {
    let Some(s) = v.and_then(Value::as_str) else {
        return false;
    };
    let len = s.chars().count();
    len > 0 && len <= 200 && s.chars().all(|c| (c as u32) >= 32 && (c as u32) != 127)
}

fn validate_summary_failure(value: Option<&Value>) -> Option<Map<String, Value>> {
    let obj = value?.as_object()?;
    let code = obj.get("code")?.as_str()?;
    if !SUMMARY_FAILURE_CODES.contains(&code) {
        return None;
    }
    if code == "summary_credentials_unavailable" {
        const REQ: &[&str] = &["code", "authIssue", "credentialSource", "providerReached"];
        if obj.len() != REQ.len() || !REQ.iter().all(|k| obj.contains_key(*k)) {
            return None;
        }
        let issue_ok = obj
            .get("authIssue")
            .and_then(Value::as_str)
            .is_some_and(|s| SUMMARY_AUTH_ISSUES.contains(&s));
        let src_ok = obj
            .get("credentialSource")
            .and_then(Value::as_str)
            .is_some_and(|s| SUMMARY_CREDENTIAL_SOURCES.contains(&s));
        if !issue_ok || !src_ok || obj.get("providerReached") != Some(&Value::Bool(false)) {
            return None;
        }
        let mut out = Map::new();
        for k in REQ {
            out.insert((*k).into(), obj[*k].clone());
        }
        return Some(out);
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
        if let Some(v) = obj.get(key) {
            let n = strict_int(v)?;
            let min_val = if key == "limit" { 1 } else { 0 };
            if !(min_val..=JS_MAX_SAFE_INT).contains(&n) {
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
            out.insert((*key).into(), v.clone());
        }
    }
    Some(out)
}

fn validate_summary_attempts(value: Option<&Value>) -> Vec<Map<String, Value>> {
    let Some(Value::Array(arr)) = value else {
        return Vec::new();
    };
    if arr.is_empty() || arr.len() > 3 {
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
        let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
        if obj.len() < REQUIRED.len()
            || obj.len() > ALL.len()
            || !REQUIRED.iter().all(|k| obj.contains_key(*k))
            || !obj.keys().all(|k| ALL.contains(&k.as_str()))
            || !valid_route_id(obj.get("modelId"))
            || !valid_route_id(obj.get("providerId"))
            || !matches!(status, "failed" | "succeeded")
        {
            return Vec::new();
        }
        if let Some(pr) = obj.get("providerReached") {
            if !pr.is_boolean() {
                return Vec::new();
            }
        }
        if status == "succeeded" && obj.get("providerReached") != Some(&Value::Bool(true)) {
            return Vec::new();
        }
        if obj.contains_key("authIssue") || obj.contains_key("credentialSource") {
            let issue_ok = obj
                .get("authIssue")
                .and_then(Value::as_str)
                .is_some_and(|s| SUMMARY_AUTH_ISSUES.contains(&s));
            let src_ok = obj
                .get("credentialSource")
                .and_then(Value::as_str)
                .is_some_and(|s| SUMMARY_CREDENTIAL_SOURCES.contains(&s));
            if !issue_ok
                || !src_ok
                || status != "failed"
                || obj.get("providerReached") != Some(&Value::Bool(false))
            {
                return Vec::new();
            }
        }
        result.push(obj.clone());
    }
    result
}

fn summary_failure_detail(
    receipt: &Map<String, Value>,
    reason: Option<&Value>,
) -> Map<String, Value> {
    let empty = Map::new();
    let summary = receipt
        .get("summary")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let failure = validate_summary_failure(summary.get("failure")).unwrap_or_default();
    let mut code = failure
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if summary_failure_message(&code).is_none() {
        code.clear();
        for cand in [reason, receipt.get("outcomeReason")] {
            if let Some(Value::String(s)) = cand {
                let mapped = summary_failure_legacy_code(s);
                if summary_failure_message(mapped).is_some() {
                    code = mapped.to_owned();
                    break;
                }
            }
        }
    }
    if code.is_empty() {
        return Map::new();
    }
    let Some((detail_key, message)) = summary_failure_message(&code) else {
        return Map::new();
    };
    let mut args = Map::new();
    args.insert("code".into(), Value::String(code));
    for key in ["attempts", "limit"] {
        if let Some(n) = failure.get(key).and_then(strict_int) {
            if (0..=JS_MAX_SAFE_INT).contains(&n) {
                args.insert(key.into(), Value::from(n));
            }
        }
    }
    for key in ["authIssue", "credentialSource"] {
        if let Some(v) = failure.get(key) {
            args.insert(key.into(), v.clone());
        }
    }
    let attempts = validate_summary_attempts(summary.get("attempts"));
    if !attempts.is_empty() {
        args.insert(
            "selectedModels".into(),
            Value::Array(
                attempts
                    .iter()
                    .map(|r| Value::String(compaction_fact_text(r.get("modelId"), 160)))
                    .collect(),
            ),
        );
        args.insert(
            "selectedProviders".into(),
            Value::Array(
                attempts
                    .iter()
                    .map(|r| Value::String(compaction_fact_text(r.get("providerId"), 160)))
                    .collect(),
            ),
        );
        args.insert(
            "routeStatuses".into(),
            Value::Array(attempts.iter().map(|r| r["status"].clone()).collect()),
        );
        args.insert(
            "providerIngress".into(),
            Value::Array(
                attempts
                    .iter()
                    .map(|r| {
                        let s = match r.get("providerReached") {
                            Some(Value::Bool(true)) => "reached",
                            Some(Value::Bool(false)) => "not_reached",
                            _ => "unknown",
                        };
                        Value::String(s.into())
                    })
                    .collect(),
            ),
        );
    }
    let mut result = Map::new();
    result.insert("detail".into(), Value::String(message.into()));
    result.insert("detailKey".into(), Value::String(detail_key.into()));
    result.insert("detailArgs".into(), Value::Object(args));
    if let Some(sc) = failure.get("statusCode").and_then(strict_int) {
        if (100..=599).contains(&sc) {
            result.insert("statusCode".into(), Value::from(sc));
        }
    }
    result
}

fn summary_calls(value: Option<&Value>) -> Vec<Value> {
    let Some(Value::Array(arr)) = value else {
        return Vec::new();
    };
    const ALLOWED: &[&str] = &[
        "model",
        "providerId",
        "status",
        "costUsd",
        "known",
        "reason",
        "costBasis",
        "pricingSource",
        "pricingSnapshot",
        "source",
        "currency",
        "provider",
        "selectedPromptTokens",
        "tierId",
        "maxPromptTokens",
        "usdToCny",
        "rates",
        "input",
        "output",
        "cacheReadMul",
        "cacheWriteMul",
        "cacheWrite1hMul",
        "cacheWrite1hTokens",
    ];
    fn clean(row: &Map<String, Value>, depth: usize) -> Map<String, Value> {
        let mut out = Map::new();
        for (k, v) in row {
            if !ALLOWED.contains(&k.as_str()) {
                continue;
            }
            if matches!(k.as_str(), "model" | "providerId" | "provider") && !v.is_string() {
                continue;
            }
            if let Value::Object(sub) = v {
                if matches!(k.as_str(), "pricingSnapshot" | "rates") && depth < 2 {
                    out.insert(k.clone(), Value::Object(clean(sub, depth + 1)));
                }
            } else if v.is_string() {
                out.insert(k.clone(), Value::String(compaction_fact_text(Some(v), 160)));
            } else if v.is_null() || v.is_boolean() {
                out.insert(k.clone(), v.clone());
            } else if let Value::Number(n) = v {
                if let Some(f) = n.as_f64() {
                    if f.is_finite() && f.abs() <= JS_MAX_SAFE_INT as f64 {
                        out.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        out
    }
    arr.iter()
        .take(16)
        .filter_map(Value::as_object)
        .map(|row| Value::Object(clean(row, 0)))
        .collect()
}

pub fn compaction_attribution_from_receipt(
    receipt: &Value,
    observed_calls: Option<&Value>,
) -> Map<String, Value> {
    let Some(receipt_map) = receipt.as_object() else {
        return Map::new();
    };
    let Some(summary) = receipt_map.get("summary").and_then(Value::as_object) else {
        return Map::new();
    };
    let empty = Map::new();
    let route = summary
        .get("route")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut result = Map::new();
    let selected = compaction_fact_text(route.get("modelId"), 160);
    if !selected.is_empty() {
        result.insert("summarySelectedModel".into(), Value::String(selected));
    }
    let cost = summary
        .get("cost")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let recorded_raw = cost.get("calls");
    let call_count = cost.get("callCount").and_then(strict_int);
    let complete_ledger = call_count.is_some_and(|c| c > 0 && c <= 16)
        && recorded_raw.and_then(Value::as_array).is_some_and(|a| {
            a.len() == call_count.unwrap() as usize && a.iter().all(Value::is_object)
        })
        && observed_calls.and_then(Value::as_array).is_some_and(|a| {
            a.len() == call_count.unwrap() as usize && a.iter().all(Value::is_object)
        });
    let recorded = summary_calls(recorded_raw);
    let observed = if complete_ledger {
        summary_calls(observed_calls)
    } else {
        Vec::new()
    };
    let len = recorded.len().max(observed.len());
    let mut calls: Vec<Value> = Vec::with_capacity(len);
    for idx in 0..len {
        let mut row = recorded
            .get(idx)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        row.shift_remove("model");
        row.shift_remove("providerId");
        if let Some(obs_row) = observed.get(idx).and_then(Value::as_object) {
            for k in ["model", "providerId"] {
                if let Some(v) = obs_row.get(k) {
                    row.insert(k.into(), v.clone());
                }
            }
        }
        calls.push(Value::Object(row));
    }
    if !calls.is_empty() {
        if complete_ledger {
            for (src, dst) in [
                ("model", "summaryModel"),
                ("providerId", "summaryProviderId"),
            ] {
                let mut distinct: Vec<String> = Vec::new();
                let mut all_valid = true;
                for row in &calls {
                    match row
                        .as_object()
                        .and_then(|m| m.get(src))
                        .and_then(Value::as_str)
                    {
                        Some(s) if !s.is_empty() => {
                            if !distinct.iter().any(|x| x == s) {
                                distinct.push(s.to_owned());
                            }
                        }
                        _ => {
                            all_valid = false;
                            break;
                        }
                    }
                }
                if all_valid && distinct.len() == 1 {
                    result.insert(dst.into(), Value::String(distinct.remove(0)));
                }
            }
        }
        result.insert("summaryCalls".into(), Value::Array(calls));
    }
    result
}

pub fn normalize_entry(raw: &Value) -> Option<Map<String, Value>> {
    let map = raw.as_object()?;
    for key in ["taskId", "attemptId", "anchorBlockId"] {
        if let Some(v) = map.get(key) {
            if !v.is_null() {
                let s = v.as_str()?;
                let limit = string_limit(key).unwrap_or(256);
                if py_strip(s).is_empty() || s.chars().count() > limit {
                    return None;
                }
            }
        }
    }
    if let Some(v) = map.get("anchorToolRoundNum") {
        if !v.is_null() && identity_int(v).is_none() {
            return None;
        }
    }
    if let Some(pos) = map.get("anchorPosition") {
        if !pos.is_null() {
            let s = pos.as_str()?;
            if !matches!(s, "before" | "after" | "producer-start") {
                return None;
            }
        }
    }

    let mut entry = Map::new();
    for (key, value) in map {
        if value.is_null() {
            continue;
        }
        if let Some(limit) = string_limit(key) {
            if key == "archiveId" && is_failure_archive_bridge(&text(Some(value), limit)) {
                continue;
            }
            let rendered = if matches!(key.as_str(), "taskId" | "attemptId" | "anchorBlockId") {
                value.as_str().unwrap_or("").to_owned()
            } else if matches!(
                key.as_str(),
                "taskModel" | "summaryModel" | "summarySelectedModel" | "summaryProviderId"
            ) {
                compaction_fact_text(Some(value), limit)
            } else {
                text(Some(value), limit)
            };
            if !rendered.is_empty() {
                entry.insert(key.clone(), Value::String(rendered));
            }
        } else if INTEGER_FIELDS.contains(&key.as_str()) {
            let parsed = if matches!(key.as_str(), "llmRound" | "anchorToolRoundNum") {
                identity_int(value)
            } else {
                let max_val = if key == "reductionPercent" {
                    100
                } else {
                    JS_MAX_SAFE_INT
                };
                nonnegative_int(value, max_val)
            };
            if let Some(n) = parsed {
                entry.insert(key.clone(), Value::from(n));
            }
        } else if key == "summaryCalls" {
            let calls = summary_calls(Some(value));
            if !calls.is_empty() {
                entry.insert(key.clone(), Value::Array(calls));
            }
        } else if matches!(key.as_str(), "summaryArgs" | "detailArgs") {
            let args = safe_args(Some(value));
            if !args.is_empty() {
                entry.insert(key.clone(), Value::Object(args));
            }
        }
    }

    if !entry.get("id").is_some_and(py_truthy) || !entry.get("spanId").is_some_and(py_truthy) {
        return None;
    }
    if !entry
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|s| KINDS.contains(&s))
    {
        return None;
    }
    if !entry
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| STATUSES.contains(&s))
    {
        return None;
    }
    if !entry
        .get("severity")
        .and_then(Value::as_str)
        .is_some_and(|s| SEVERITIES.contains(&s))
    {
        return None;
    }
    if !entry.contains_key("occurredAt") {
        return None;
    }
    let count = entry
        .get("count")
        .and_then(Value::as_i64)
        .unwrap_or(1)
        .clamp(1, COUNT_MAX);
    entry.insert("count".into(), Value::from(count));
    Some(entry)
}

fn eviction_rank(entry: &Map<String, Value>) -> u8 {
    let reason = entry
        .get("reasonCode")
        .and_then(Value::as_str)
        .unwrap_or("");
    if matches!(reason, "context_compaction" | "compacting") {
        return 4;
    }
    let severity = entry.get("severity").and_then(Value::as_str).unwrap_or("");
    let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
    if severity == "error" || matches!(status, "failed" | "switched") {
        return 3;
    }
    if severity != "info" {
        return 2;
    }
    let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
    if matches!(kind, "status" | "model") {
        0
    } else {
        1
    }
}

pub fn eviction_index(entries: &[Map<String, Value>]) -> usize {
    let mut best_idx = 0usize;
    let mut best_rank: Option<u8> = None;
    for (idx, entry) in entries.iter().enumerate() {
        let rank = eviction_rank(entry);
        if rank == 0 {
            return idx;
        }
        if best_rank.is_none() || rank < best_rank.unwrap() {
            best_idx = idx;
            best_rank = Some(rank);
        }
    }
    best_idx
}

fn trim_entries(entries: &mut Vec<Map<String, Value>>, mut dropped_count: i64) -> i64 {
    let max_entries = current_max_entries();
    while entries.len() > max_entries {
        let idx = eviction_index(entries);
        entries.remove(idx);
        dropped_count = (dropped_count + 1).min(COUNT_MAX);
    }
    if entries.is_empty() {
        return dropped_count;
    }
    let mut doc = Map::new();
    doc.insert("blockId".into(), Value::String("activity-timeline".into()));
    doc.insert("version".into(), Value::from(ACTIVITY_TIMELINE_VERSION));
    doc.insert(
        "entries".into(),
        Value::Array(entries.iter().cloned().map(Value::Object).collect()),
    );
    if dropped_count > 0 {
        doc.insert("droppedCount".into(), Value::from(dropped_count));
    }
    let mut size = py_json_dumps(&Value::Object(doc), false, false, true).len();
    while !entries.is_empty() && size > ACTIVITY_TIMELINE_MAX_JSON_BYTES {
        let removable = eviction_index(entries);
        let row_bytes = py_json_dumps(
            &Value::Object(entries[removable].clone()),
            false,
            false,
            true,
        )
        .len();
        entries.remove(removable);
        let previous_dropped = dropped_count;
        dropped_count = (dropped_count + 1).min(COUNT_MAX);
        size = size.saturating_sub(row_bytes + 1);
        if previous_dropped > 0 {
            let delta = dropped_count.to_string().len() as isize
                - previous_dropped.to_string().len() as isize;
            if delta > 0 {
                size += delta as usize;
            }
        } else if dropped_count > 0 {
            size += ",\"droppedCount\":".len() + dropped_count.to_string().len();
        }
    }
    dropped_count
}

pub fn normalize_activity_timeline(raw: &Value) -> Option<Value> {
    let map = raw.as_object()?;
    let mut entries: Vec<Map<String, Value>> = match map.get("entries") {
        Some(Value::Array(arr)) => arr.iter().filter_map(normalize_entry).collect(),
        _ => Vec::new(),
    };
    if entries.is_empty() {
        return None;
    }
    let mut dropped_count = map
        .get("droppedCount")
        .and_then(|v| nonnegative_int(v, COUNT_MAX))
        .unwrap_or(0);
    dropped_count = trim_entries(&mut entries, dropped_count);
    let mut out = Map::new();
    out.insert("blockId".into(), Value::String("activity-timeline".into()));
    out.insert("version".into(), Value::from(ACTIVITY_TIMELINE_VERSION));
    out.insert(
        "entries".into(),
        Value::Array(entries.into_iter().map(Value::Object).collect()),
    );
    if dropped_count > 0 {
        out.insert("droppedCount".into(), Value::from(dropped_count));
    }
    Some(Value::Object(out))
}

fn event_time(raw_event: &Map<String, Value>, fallback_ms: i64) -> i64 {
    for key in ["emittedAt", "tEnd", "tStart"] {
        if let Some(v) = raw_event.get(key) {
            let parsed_f = match v {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => py_strip(s).parse::<f64>().ok(),
                Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
                _ => None,
            };
            if let Some(f) = parsed_f {
                if f.is_finite() {
                    let i = f.trunc() as i64;
                    if i >= 0 {
                        return i;
                    }
                }
            }
        }
    }
    fallback_ms
}

fn stable_span(prefix: &str, parts: &[Option<&Value>]) -> String {
    let rendered: Vec<Value> = parts.iter().map(|p| Value::String(text(*p, 300))).collect();
    let source = py_json_dumps(&Value::Array(rendered), false, false, false);
    let digest = hex::encode(Sha256::digest(source.as_bytes()));
    format!("{prefix}:{}", &digest[..18])
}

fn producer_identity(raw_event: &Value, task: &Value) -> Map<String, Value> {
    let (mut attempt_id, mut task_id) = execution_identity(raw_event);
    let (owner_attempt, _) = execution_identity(task);
    let owner_task = text(task.as_object().and_then(|m| m.get("id")), 256);
    if (task_id.is_empty() || task_id == owner_task)
        && (attempt_id.is_empty() || attempt_id == owner_attempt)
    {
        if task_id.is_empty() {
            task_id = owner_task;
        }
        if attempt_id.is_empty() {
            attempt_id = owner_attempt;
        }
    }
    let mut out = Map::new();
    if !task_id.is_empty() {
        out.insert("taskId".into(), Value::String(task_id));
    }
    if !attempt_id.is_empty() {
        out.insert("attemptId".into(), Value::String(attempt_id));
    }
    out
}

fn same_producer(left: &Map<String, Value>, right: &Map<String, Value>) -> bool {
    for key in ["taskId", "attemptId"] {
        let lv = left.get(key).filter(|v| py_truthy(v));
        let rv = right.get(key).filter(|v| py_truthy(v));
        if let (Some(l), Some(r)) = (lv, rv) {
            if l != r {
                return false;
            }
        }
    }
    true
}

fn entry_id(task: &Value, seq: i64, suffix: &str, raw_event: &Value) -> String {
    let ident = producer_identity(raw_event, task);
    let seq_val = Value::from(seq);
    let base = stable_span(
        "activity",
        &[ident.get("taskId"), ident.get("attemptId"), Some(&seq_val)],
    );
    format!("{base}{suffix}")
}

fn find_span(
    entries: &[Map<String, Value>],
    span_id: &str,
    identity: &Map<String, Value>,
) -> Option<usize> {
    let matches: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            e.get("spanId").and_then(Value::as_str) == Some(span_id) && same_producer(e, identity)
        })
        .map(|(i, _)| i)
        .collect();
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

fn append_or_update(
    entries: &mut Vec<Map<String, Value>>,
    entry: Map<String, Value>,
    coalesce: bool,
) {
    let span_id = entry
        .get("spanId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let idx = find_span(entries, &span_id, &entry);
    let Some(index) = idx else {
        if let Some(norm) = normalize_entry(&Value::Object(entry)) {
            entries.push(norm);
        }
        return;
    };
    let mut previous = entries[index].clone();
    let occurrence_timing = entry.get("timingMode").and_then(Value::as_str) == Some("occurrences")
        || previous.get("timingMode").and_then(Value::as_str) == Some("occurrences");
    let previous_duration = previous
        .get("durationMs")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let incoming_duration = entry.get("durationMs").and_then(Value::as_i64).unwrap_or(0);
    for (k, v) in &entry {
        if !v.is_null() && v.as_str() != Some("") {
            previous.insert(k.clone(), v.clone());
        }
    }
    previous.insert("id".into(), entries[index]["id"].clone());
    previous.insert("occurredAt".into(), entries[index]["occurredAt"].clone());
    if let Some(started) = entries[index].get("startedAt") {
        if !started.is_null() {
            previous.insert("startedAt".into(), started.clone());
        }
    }
    if occurrence_timing {
        previous.insert("timingMode".into(), Value::String("occurrences".into()));
        previous.insert(
            "durationMs".into(),
            Value::from((previous_duration + incoming_duration).min(JS_MAX_SAFE_INT)),
        );
    } else if previous.get("startedAt").is_some_and(|v| !v.is_null())
        && previous.get("endedAt").is_some_and(|v| !v.is_null())
        && (matches!(
            entry.get("status").and_then(Value::as_str),
            Some("started" | "running" | "waiting")
        ) || entry.get("durationMs").is_none_or(Value::is_null))
    {
        let s = previous["startedAt"].as_i64().unwrap_or(0);
        let e = previous["endedAt"].as_i64().unwrap_or(0);
        previous.insert("durationMs".into(), Value::from((e - s).max(0)));
    }
    if coalesce {
        let prev_count = entries[index]
            .get("count")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        previous.insert("count".into(), Value::from((prev_count + 1).min(COUNT_MAX)));
    }
    if let Some(norm) = normalize_entry(&Value::Object(previous)) {
        entries[index] = norm;
    }
}

fn round_number(raw_event: &Map<String, Value>) -> Option<i64> {
    for key in ["roundNum", "round"] {
        if let Some(v) = raw_event.get(key) {
            if let Some(parsed) = identity_int(v) {
                return Some(parsed);
            }
        }
    }
    None
}

fn llm_round_anchor(
    raw_event: &Value,
    task: &Value,
    last_llm_round_override: Option<i64>,
) -> Option<i64> {
    let ev = raw_event.as_object()?;
    if let Some(v) = ev.get("llmRound") {
        if let Some(explicit) = identity_int(v) {
            return Some(explicit);
        }
    }
    let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
    if matches!(
        ev_type,
        "model_request_start" | "model_request_complete" | "tool_schema_rejected"
    ) {
        if let Some(r) = round_number(ev) {
            return Some((r - 1).max(0));
        }
    }
    if matches!(ev_type, "compaction" | "compaction_done") {
        return round_number(ev);
    }
    if matches!(
        ev_type,
        "tool_start" | "tool_progress" | "tool_result" | "tool_complete"
    ) {
        return None;
    }
    if producer_identity(raw_event, task) == producer_identity(&json!({}), task) {
        if last_llm_round_override.is_some() {
            return last_llm_round_override;
        }
        return task
            .as_object()
            .and_then(|t| t.get("_activityLastLlmRound"))
            .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT));
    }
    None
}

pub fn capture_compaction_boundary(raw_event: &Value, task: &Value) -> Map<String, Value> {
    let mut scope = producer_identity(raw_event, task);
    if let Some(ev) = raw_event.as_object() {
        if ev.get("anchorPosition").is_some_and(py_truthy) {
            for k in ["anchorPosition", "anchorBlockId"] {
                if let Some(v) = ev.get(k) {
                    scope.insert(k.into(), v.clone());
                }
            }
            return scope;
        }
    }
    if let Some(Value::Array(segments)) = task.as_object().and_then(|t| t.get("segments")) {
        for seg in segments.iter().rev() {
            let Some(seg_map) = seg.as_object() else {
                continue;
            };
            if seg_map.get("terminal").is_some_and(py_truthy) {
                continue;
            }
            let stype = seg_map.get("type").and_then(Value::as_str).unwrap_or("");
            if !matches!(stype, "text" | "thinking" | "tool_use" | "program") {
                continue;
            }
            if !same_producer(seg_map, &scope) {
                continue;
            }
            let shares_scope = ["taskId", "attemptId"]
                .iter()
                .any(|k| scope.get(*k).is_some_and(py_truthy) && seg_map.get(*k) == scope.get(*k));
            if !shares_scope {
                continue;
            }
            if let Some(Value::String(bid)) = seg_map.get("blockId") {
                if !bid.is_empty() && !bid.ends_with(":terminal") && !bid.starts_with("terminal:") {
                    scope.insert("anchorBlockId".into(), Value::String(bid.clone()));
                    scope.insert("anchorPosition".into(), Value::String("after".into()));
                    return scope;
                }
            }
        }
    }
    scope.insert(
        "anchorPosition".into(),
        Value::String("producer-start".into()),
    );
    scope
}

fn parent_request(raw_event: &Value, task: &Value) -> String {
    let explicit = text(
        raw_event.as_object().and_then(|e| e.get("parentSpanId")),
        160,
    );
    if !explicit.is_empty() {
        return explicit;
    }
    if same_producer(
        &producer_identity(raw_event, task),
        &producer_identity(&json!({}), task),
    ) {
        return text(
            task.as_object()
                .and_then(|t| t.get("_activeModelRequestSpan")),
            160,
        );
    }
    String::new()
}

fn activity_anchors(
    raw_event: &Value,
    task: &Value,
    last_llm_round_override: Option<i64>,
) -> Map<String, Value> {
    let mut anchors = producer_identity(raw_event, task);
    let llm_round = llm_round_anchor(raw_event, task, last_llm_round_override);
    if let Some(r) = llm_round {
        anchors.insert("llmRound".into(), Value::from(r));
    }
    let ev_map = raw_event.as_object();
    let ev_type = ev_map
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_occurrence = matches!(
        ev_type,
        "tool_start" | "tool_progress" | "tool_result" | "tool_complete"
    );
    let mut anchor_tool_round = ev_map
        .and_then(|e| e.get("anchorToolRoundNum"))
        .and_then(identity_int);
    if tool_occurrence && anchor_tool_round.is_none() {
        anchor_tool_round = ev_map.and_then(round_number);
    }
    if let Some(r) = anchor_tool_round {
        anchors.insert("anchorToolRoundNum".into(), Value::from(r));
    }
    let mut block_id = ev_map.and_then(|e| e.get("anchorBlockId")).cloned();
    if let Some(target_round) = llm_round {
        if !block_id.as_ref().is_some_and(py_truthy) && !tool_occurrence {
            if let Some(Value::Array(segments)) = task.as_object().and_then(|t| t.get("segments")) {
                for seg in segments.iter().rev() {
                    let Some(seg_map) = seg.as_object() else {
                        continue;
                    };
                    if seg_map.get("terminal").is_some_and(py_truthy) {
                        continue;
                    }
                    let stype = seg_map.get("type").and_then(Value::as_str).unwrap_or("");
                    if !matches!(stype, "text" | "thinking") {
                        continue;
                    }
                    if seg_map.get("llmRound").and_then(strict_int) != Some(target_round) {
                        continue;
                    }
                    if !same_producer(seg_map, &anchors) {
                        continue;
                    }
                    let matches_id = ["taskId", "attemptId"].iter().any(|k| {
                        anchors.get(*k).is_some_and(py_truthy) && seg_map.get(*k) == anchors.get(*k)
                    });
                    if !matches_id {
                        continue;
                    }
                    if let Some(bid) = seg_map.get("blockId") {
                        if py_truthy(bid) {
                            block_id = Some(bid.clone());
                            break;
                        }
                    }
                }
            }
        }
    }
    if let Some(bid) = block_id {
        if !bid.is_null() {
            let keep = match bid.as_str() {
                Some(s) => !s.ends_with(":terminal") && !s.starts_with("terminal:"),
                None => true,
            };
            if keep {
                anchors.insert("anchorBlockId".into(), bid);
            }
        }
    }
    anchors
}

fn error_parts(value: Option<&Value>) -> (String, String) {
    let mut reason_code = String::new();
    if let Some(Value::Object(map)) = value {
        for key in ["kind", "code", "errorType", "type"] {
            if let Some(v) = map.get(key) {
                if py_truthy(v) {
                    reason_code = text(Some(v), IDENTIFIER_MAX_CHARS);
                    break;
                }
            }
        }
    }
    (reason_code, diagnostic_text(value, DETAIL_MAX_CHARS))
}

fn json_mapping(value: &Value) -> Option<Map<String, Value>> {
    match value {
        Value::Object(map) => Some(map.clone()),
        Value::String(s) => {
            if py_strip(s).is_empty() {
                return None;
            }
            serde_json::from_str::<Value>(s)
                .ok()
                .and_then(|v| v.as_object().cloned())
        }
        _ => None,
    }
}

struct ParsedToolError {
    code: String,
    next_action: String,
    message: String,
}

fn tool_result_error(value: &Value) -> Option<ParsedToolError> {
    let owned: Value;
    let target = if let Some(s) = value.as_str() {
        owned = serde_json::from_str::<Value>(s).ok()?;
        &owned
    } else {
        value
    };
    let obj = target.as_object()?;
    if obj.get("status").and_then(Value::as_str) != Some("error") {
        return None;
    }
    let error_obj =
        if obj.get("contractVersion").and_then(Value::as_str) == Some("tofu.tool-result/v2") {
            obj.get("error")?.as_object()?
        } else if obj.contains_key("code")
            && (obj.contains_key("nextAction") || obj.contains_key("next_action"))
        {
            obj
        } else {
            return None;
        };
    let _retryable = error_obj.get("retryable")?.as_bool()?;
    let code = py_strip(error_obj.get("code")?.as_str()?);
    if code.is_empty() {
        return None;
    }
    let next_action = error_obj
        .get("next_action")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| error_obj.get("nextAction").and_then(Value::as_str))
        .unwrap_or("");
    let message = error_obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("");
    Some(ParsedToolError {
        code: chars_prefix(code, 96),
        next_action: chars_prefix(next_action, 300),
        message: chars_prefix(message, 500),
    })
}

fn tool_failure_diagnostic(value: Option<&Value>) -> (String, String) {
    let Some(val) = value else {
        return (String::new(), String::new());
    };
    if let Some(typed) = tool_result_error(val) {
        let mut msg = if typed.message.is_empty() {
            typed.code.clone()
        } else {
            typed.message
        };
        if !typed.next_action.is_empty() && !msg.contains(&typed.next_action) {
            msg = format!("{msg} Next: {}", typed.next_action);
        }
        return (
            typed.code,
            diagnostic_text(Some(&Value::String(msg)), DETAIL_MAX_CHARS),
        );
    }
    let mut current = val.clone();
    for _ in 0..5 {
        if let Value::String(s) = &current {
            if let Some(rest) = s.strip_prefix("MCP Error: ") {
                current = Value::String(rest.to_owned());
            }
        }
        if let Value::String(s) = &current {
            if s.chars().count() > DETAIL_MAX_CHARS * 8 {
                break;
            }
        }
        let Some(decoded) = json_mapping(&current) else {
            break;
        };
        let decoded_val = Value::Object(decoded.clone());
        if let Some(typed) = tool_result_error(&decoded_val) {
            let mut msg = if typed.message.is_empty() {
                typed.code.clone()
            } else {
                typed.message
            };
            if !typed.next_action.is_empty() && !msg.contains(&typed.next_action) {
                msg = format!("{msg} Next: {}", typed.next_action);
            }
            return (
                typed.code,
                diagnostic_text(Some(&Value::String(msg)), DETAIL_MAX_CHARS),
            );
        }
        if decoded.get("ok") == Some(&Value::Bool(false)) {
            if let Some(Value::String(ec)) = decoded.get("error_code") {
                let err_src = decoded
                    .get("error")
                    .filter(|v| py_truthy(v))
                    .unwrap_or_else(|| &decoded["error_code"]);
                return (
                    text(Some(&Value::String(ec.clone())), IDENTIFIER_MAX_CHARS),
                    diagnostic_text(Some(err_src), DETAIL_MAX_CHARS),
                );
            }
        }
        if decoded.get("status").and_then(Value::as_str) == Some("error") {
            if let Some(Value::String(summary)) = decoded.get("summary") {
                current = Value::String(summary.clone());
                continue;
            }
        }
        let (reason_code, mut detail) = error_parts(Some(&decoded_val));
        if let Some(Value::String(msg)) = decoded.get("message") {
            if !py_strip(msg).is_empty() {
                detail = diagnostic_text(Some(&Value::String(msg.clone())), DETAIL_MAX_CHARS);
            }
        }
        let next_src = decoded
            .get("retry_hint")
            .filter(|v| py_truthy(v))
            .or_else(|| decoded.get("next_action"));
        let next_action = text(next_src, DETAIL_MAX_CHARS);
        if !next_action.is_empty() && !detail.contains(&next_action) {
            let combined = format!("{detail} Next: {next_action}");
            detail = diagnostic_text(Some(&Value::String(combined)), DETAIL_MAX_CHARS);
        }
        return (reason_code, detail);
    }
    (String::new(), diagnostic_text(Some(val), DETAIL_MAX_CHARS))
}

fn gateway_failure_diagnostics(value: Option<&Value>) -> Vec<Map<String, Value>> {
    let Some(val) = value else {
        return Vec::new();
    };
    let Some(mut payload) = json_mapping(val) else {
        return Vec::new();
    };
    for _ in 0..4 {
        let status_ok = matches!(
            payload.get("status").and_then(Value::as_str),
            Some("ok" | "error" | "partial")
        );
        let next_inner = if status_ok {
            payload
                .get("items")
                .and_then(Value::as_array)
                .and_then(|items| {
                    if items.len() == 1 {
                        items[0].as_object().cloned()
                    } else {
                        None
                    }
                })
        } else {
            None
        };
        if let Some(inner) = next_inner {
            payload = inner;
        } else {
            break;
        }
    }

    let mut diagnostics: Vec<Map<String, Value>> = Vec::new();
    if let Some(Value::Array(errors)) = payload.get("errors") {
        for err in errors.iter().take(8) {
            let Some(err_map) = err.as_object() else {
                continue;
            };
            let (reason_code, detail) = tool_failure_diagnostic(Some(err));
            let name_src = err_map
                .get("name")
                .filter(|v| py_truthy(v))
                .or_else(|| err_map.get("attempted").filter(|v| py_truthy(v)));
            let tool_name = match name_src {
                Some(v) => text(Some(v), IDENTIFIER_MAX_CHARS),
                None => "tool request".to_owned(),
            };
            let mut d = Map::new();
            d.insert("toolName".into(), Value::String(tool_name.clone()));
            d.insert("toolCallId".into(), Value::String(String::new()));
            d.insert("status".into(), Value::String("skipped".into()));
            d.insert("severity".into(), Value::String("warning".into()));
            d.insert("reasonCode".into(), Value::String(reason_code));
            d.insert("detail".into(), Value::String(detail));
            d.insert(
                "summary".into(),
                Value::String(format!("{tool_name} not run: argument validation failed")),
            );
            d.insert(
                "summaryKey".into(),
                Value::String("activity.tool.validationRejected".into()),
            );
            diagnostics.push(d);
        }
    }

    if let Some(Value::Array(results)) = payload.get("results") {
        for res in results.iter().take(8) {
            let Some(res_map) = res.as_object() else {
                continue;
            };
            let raw_status = res_map
                .get("status")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default()
                .to_lowercase();
            let is_err = TOOL_TERMINAL_ERROR_STATUSES.contains(&raw_status.as_str());
            let is_skip = TOOL_TERMINAL_SKIP_STATUSES.contains(&raw_status.as_str());
            let is_abort = TOOL_TERMINAL_ABORT_STATUSES.contains(&raw_status.as_str());
            if !is_err && !is_skip && !is_abort {
                continue;
            }
            let src = res_map
                .get("error")
                .filter(|v| py_truthy(v))
                .or_else(|| res_map.get("output").filter(|v| py_truthy(v)))
                .unwrap_or(res);
            let (reason_code, detail) = tool_failure_diagnostic(Some(src));
            let (status, severity) = if is_skip {
                ("skipped", "warning")
            } else if is_abort {
                ("aborted", "warning")
            } else {
                ("failed", "error")
            };
            let tool_name = match res_map.get("name").filter(|v| py_truthy(v)) {
                Some(v) => text(Some(v), IDENTIFIER_MAX_CHARS),
                None => "tool request".to_owned(),
            };
            let call_id_src = res_map
                .get("call_id")
                .filter(|v| py_truthy(v))
                .or_else(|| res_map.get("callId"));
            let mut d = Map::new();
            d.insert("toolName".into(), Value::String(tool_name));
            d.insert(
                "toolCallId".into(),
                Value::String(text(call_id_src, IDENTIFIER_MAX_CHARS)),
            );
            d.insert("status".into(), Value::String(status.into()));
            d.insert("severity".into(), Value::String(severity.into()));
            d.insert(
                "reasonCode".into(),
                Value::String(if reason_code.is_empty() {
                    raw_status
                } else {
                    reason_code
                }),
            );
            d.insert("detail".into(), Value::String(detail));
            diagnostics.push(d);
        }
    }

    if diagnostics.is_empty() {
        if let Some(prog_val @ Value::Object(prog)) = payload.get("program") {
            let p_status = prog
                .get("status")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default()
                .to_lowercase();
            if p_status == "error" {
                let src = prog
                    .get("error")
                    .filter(|v| py_truthy(v))
                    .unwrap_or(prog_val);
                let (reason_code, detail) = tool_failure_diagnostic(Some(src));
                let mut d = Map::new();
                d.insert("toolName".into(), Value::String("execute_tools".into()));
                d.insert("toolCallId".into(), Value::String(String::new()));
                d.insert("status".into(), Value::String("failed".into()));
                d.insert("severity".into(), Value::String("error".into()));
                d.insert(
                    "reasonCode".into(),
                    Value::String(if reason_code.is_empty() {
                        "program_error".into()
                    } else {
                        reason_code
                    }),
                );
                d.insert("detail".into(), Value::String(detail));
                diagnostics.push(d);
            }
        }
    }

    if diagnostics.is_empty() {
        let p_status = payload
            .get("status")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default()
            .to_lowercase();
        if p_status == "error" {
            let p_val = Value::Object(payload);
            let (reason_code, detail) = tool_failure_diagnostic(Some(&p_val));
            let mut d = Map::new();
            d.insert("toolName".into(), Value::String("tool request".into()));
            d.insert("toolCallId".into(), Value::String(String::new()));
            d.insert("status".into(), Value::String("failed".into()));
            d.insert("severity".into(), Value::String("error".into()));
            d.insert(
                "reasonCode".into(),
                Value::String(if reason_code.is_empty() {
                    "gateway_error".into()
                } else {
                    reason_code
                }),
            );
            d.insert("detail".into(), Value::String(detail));
            diagnostics.push(d);
        }
    }

    diagnostics.truncate(8);
    diagnostics
}

fn retire_superseded_compaction_starts(
    entries: &mut Vec<Map<String, Value>>,
    producer: &Map<String, Value>,
    new_start: bool,
) {
    let mut row_indices: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            same_producer(e, producer)
                && e.get("phase").and_then(Value::as_str) == Some("compacting")
                && matches!(
                    e.get("reasonCode").and_then(Value::as_str),
                    Some("context_compaction" | "compacting")
                )
        })
        .map(|(i, _)| i)
        .collect();
    row_indices.sort_by_key(|&idx| {
        let e = &entries[idx];
        let t = e
            .get("startedAt")
            .and_then(Value::as_i64)
            .or_else(|| e.get("occurredAt").and_then(Value::as_i64))
            .unwrap_or(0);
        let s = e.get("seq").and_then(Value::as_i64).unwrap_or(0);
        (t, s)
    });
    let mut retired: HashSet<usize> = HashSet::new();
    let mut repaired: Vec<(usize, Map<String, Value>)> = Vec::new();
    for pos in 0..row_indices.len() {
        let start_idx = row_indices[pos];
        let start = &entries[start_idx];
        if start.get("reasonCode").and_then(Value::as_str) != Some("compacting")
            || !matches!(
                start.get("status").and_then(Value::as_str),
                Some("started" | "running" | "waiting")
            )
        {
            continue;
        }
        let following_idx = row_indices.get(pos + 1).copied();
        if following_idx.is_none() && !new_start {
            continue;
        }
        retired.insert(start_idx);
        let Some(f_idx) = following_idx else {
            continue;
        };
        let following = &entries[f_idx];
        if following.get("reasonCode").and_then(Value::as_str) != Some("context_compaction")
            || !matches!(
                following.get("status").and_then(Value::as_str),
                Some("succeeded" | "failed")
            )
            || following.get("anchorPosition").and_then(Value::as_str) != Some("producer-start")
            || following.get("anchorBlockId").is_some_and(py_truthy)
        {
            continue;
        }
        let mut receipt = following.clone();
        for k in ["anchorBlockId", "anchorPosition"] {
            if let Some(v) = start.get(k) {
                receipt.insert(k.into(), v.clone());
            }
        }
        let started_at = start
            .get("startedAt")
            .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT));
        let ended_at = following
            .get("endedAt")
            .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT));
        if let (Some(sa), Some(ea)) = (started_at, ended_at) {
            receipt.insert("startedAt".into(), Value::from(sa));
            let prev_dur = following
                .get("durationMs")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            receipt.insert("durationMs".into(), Value::from(prev_dur.max(ea - sa)));
        }
        repaired.push((f_idx, receipt));
    }
    if !retired.is_empty() {
        for (idx, rec) in repaired {
            entries[idx] = rec;
        }
        let mut new_entries = Vec::with_capacity(entries.len());
        for (idx, entry) in entries.drain(..).enumerate() {
            if !retired.contains(&idx) {
                new_entries.push(entry);
            }
        }
        *entries = new_entries;
    }
}

fn close_open_entries(
    entries: &mut Vec<Map<String, Value>>,
    status: &str,
    severity: Option<&str>,
    ended_at: i64,
    identity: &Map<String, Value>,
) {
    retire_superseded_compaction_starts(entries, identity, false);
    for entry in entries.iter_mut() {
        if !same_producer(entry, identity) {
            continue;
        }
        if !matches!(
            entry.get("status").and_then(Value::as_str),
            Some("started" | "running" | "waiting")
        ) {
            continue;
        }
        let mut updated = entry.clone();
        updated.insert("status".into(), Value::String(status.into()));
        if let Some(sev) = severity {
            updated.insert("severity".into(), Value::String(sev.into()));
        }
        updated.insert("endedAt".into(), Value::from(ended_at));
        if updated.get("startedAt").is_some_and(|v| !v.is_null())
            && updated.get("timingMode").and_then(Value::as_str) != Some("occurrences")
        {
            let sa = updated
                .get("startedAt")
                .and_then(Value::as_i64)
                .unwrap_or(ended_at);
            updated.insert("durationMs".into(), Value::from((ended_at - sa).max(0)));
        }
        if updated.get("kind").and_then(Value::as_str) == Some("tool")
            && updated.get("summaryKey").and_then(Value::as_str) == Some("activity.tool.started")
            && matches!(status, "aborted" | "failed" | "succeeded")
        {
            updated.insert(
                "summaryKey".into(),
                Value::String(format!("activity.tool.{status}")),
            );
            updated.shift_remove("detail");
        }
        if let Some(norm) = normalize_entry(&Value::Object(updated)) {
            *entry = norm;
        }
    }
}

fn close_request_status_entries(
    entries: &mut [Map<String, Value>],
    parent_span_id: &str,
    status: &str,
    severity: Option<&str>,
    ended_at: i64,
    identity: &Map<String, Value>,
) {
    for entry in entries.iter_mut() {
        if !same_producer(entry, identity) {
            continue;
        }
        if entry.get("kind").and_then(Value::as_str) != Some("status")
            || entry.get("parentSpanId").and_then(Value::as_str) != Some(parent_span_id)
            || !matches!(
                entry.get("status").and_then(Value::as_str),
                Some("started" | "running" | "waiting")
            )
        {
            continue;
        }
        let mut updated = entry.clone();
        updated.insert("status".into(), Value::String(status.into()));
        if let Some(sev) = severity {
            updated.insert("severity".into(), Value::String(sev.into()));
        }
        updated.insert("endedAt".into(), Value::from(ended_at));
        if updated.get("startedAt").is_some_and(|v| !v.is_null())
            && updated.get("timingMode").and_then(Value::as_str) != Some("occurrences")
        {
            let sa = updated
                .get("startedAt")
                .and_then(Value::as_i64)
                .unwrap_or(ended_at);
            updated.insert("durationMs".into(), Value::from((ended_at - sa).max(0)));
        }
        if let Some(norm) = normalize_entry(&Value::Object(updated)) {
            *entry = norm;
        }
    }
}

fn track_llm_round(raw_event: &Value, task: &Value) -> Option<i64> {
    let ev = raw_event.as_object()?;
    let rn = round_number(ev)?;
    if task.is_object() && producer_identity(raw_event, task) == producer_identity(&json!({}), task)
    {
        return Some((rn - 1).max(0));
    }
    None
}

fn tool_occurrence_span(
    raw_event: &Map<String, Value>,
    identity: &Map<String, Value>,
    round_num: Option<i64>,
) -> String {
    let explicit = text(raw_event.get("spanId"), 160);
    if !explicit.is_empty() {
        return explicit;
    }
    let anchor_block = raw_event
        .get("anchorBlockId")
        .filter(|v| py_truthy(v))
        .cloned()
        .unwrap_or_else(|| Value::String("round".into()));
    let rn_val = round_num.map(Value::from).unwrap_or(Value::Null);
    stable_span(
        "tool",
        &[
            identity.get("taskId"),
            identity.get("attemptId"),
            Some(&anchor_block),
            Some(&rn_val),
        ],
    )
}

fn is_valid_unified_execute_batch(args: &Map<String, Value>) -> bool {
    let mut working = Value::Object(args.clone());
    if args.contains_key("input") {
        let valid_input = args.len() == 1
            && args
                .get("input")
                .and_then(Value::as_str)
                .is_some_and(|s| !py_strip(s).is_empty());
        if !valid_input {
            // Raises ValueError in normalize_unified_execute_payload
            let text_is_json = args
                .get("input")
                .and_then(Value::as_str)
                .is_some_and(|s| json_obj_prefix_re().is_match(s.trim_start()));
            return args.contains_key("calls") || text_is_json;
        }
        let s = args["input"].as_str().unwrap();
        let stripped = s.trim_start();
        if stripped.starts_with('{') {
            match serde_json::from_str::<Value>(s) {
                Err(_) => {
                    return args.contains_key("calls") || json_obj_prefix_re().is_match(stripped);
                }
                Ok(parsed) => {
                    if parsed
                        .as_object()
                        .is_some_and(|m| m.contains_key("calls") || m.contains_key("execution"))
                    {
                        working = parsed;
                    } else {
                        return false; // program
                    }
                }
            }
        } else {
            return false; // program
        }
    }
    let Some(obj) = working.as_object() else {
        return false;
    };
    let has_unknown = obj.keys().any(|k| k != "calls" && k != "execution");
    if has_unknown || !obj.contains_key("calls") {
        // Raises ValueError -> fallback check
        let text_is_json = args
            .get("input")
            .and_then(Value::as_str)
            .is_some_and(|s| json_obj_prefix_re().is_match(s.trim_start()));
        return args.contains_key("calls") || text_is_json;
    }
    // Check calls validity; if invalid it raises ValueError -> fallback check
    let calls_ok = obj
        .get("calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| {
            !calls.is_empty()
                && calls.len() <= 16
                && calls.iter().all(|c| {
                    c.as_object().is_some_and(|cm| {
                        !cm.keys()
                            .any(|k| !matches!(k.as_str(), "name" | "arguments" | "call_id"))
                            && cm
                                .get("name")
                                .and_then(Value::as_str)
                                .is_some_and(|s| !py_strip(s).is_empty())
                            && cm.get("arguments").is_some_and(Value::is_object)
                            && cm.get("call_id").is_none_or(Value::is_string)
                    })
                })
        });
    let exec_ok = obj
        .get("execution")
        .is_none_or(|e| matches!(e.as_str(), Some("auto" | "parallel" | "sequential")));
    if calls_ok && exec_ok {
        return true;
    }
    let text_is_json = args
        .get("input")
        .and_then(Value::as_str)
        .is_some_and(|s| json_obj_prefix_re().is_match(s.trim_start()));
    args.contains_key("calls") || text_is_json
}

fn is_protocol_only_gateway(
    tool_name: &str,
    event: &Map<String, Value>,
    task: &Value,
    identity: &Map<String, Value>,
) -> bool {
    if PROTOCOL_ONLY_TOOL_NAMES.contains(&tool_name) {
        return true;
    }
    if tool_name != "execute" {
        return false;
    }
    let mut args = event.get("toolArgs").cloned();
    if args.as_ref().is_none_or(Value::is_null) {
        let Some(call_id) = event.get("toolCallId").and_then(Value::as_str) else {
            return false;
        };
        if call_id.is_empty() {
            return false;
        }
        let rn = round_number(event);
        let rounds = task
            .as_object()
            .and_then(|t| t.get("toolRounds"))
            .and_then(Value::as_array);
        let matches: Vec<&Map<String, Value>> = match rounds {
            Some(arr) => arr
                .iter()
                .filter_map(Value::as_object)
                .filter(|row| {
                    row.get("toolCallId").and_then(Value::as_str) == Some(call_id)
                        && row.get("toolName").and_then(Value::as_str) == Some("execute")
                        && (rn.is_none() || round_number(row).is_none() || round_number(row) == rn)
                        && ["taskId", "attemptId"].iter().all(|k| {
                            !row.get(*k).is_some_and(py_truthy) || row.get(*k) == identity.get(*k)
                        })
                })
                .collect(),
            None => Vec::new(),
        };
        if matches.len() != 1 {
            return false;
        }
        args = matches[0].get("toolArgs").cloned();
    }
    let Some(args_val) = args else {
        return false;
    };
    let args_obj = match args_val {
        Value::String(s) => match serde_json::from_str::<Value>(&s) {
            Ok(Value::Object(m)) => m,
            _ => return false,
        },
        Value::Object(m) => m,
        _ => return false,
    };
    is_valid_unified_execute_batch(&args_obj)
}

fn gateway_parent_span(
    raw_event: &Map<String, Value>,
    task: &Value,
    identity: &Map<String, Value>,
    occurrence: Option<i64>,
) -> String {
    let Some(parent_call_id) = raw_event.get("parentToolCallId").and_then(Value::as_str) else {
        return String::new();
    };
    let Some(occ) = occurrence else {
        return String::new();
    };
    if parent_call_id.is_empty()
        || !identity.get("taskId").is_some_and(py_truthy)
        || !identity.get("attemptId").is_some_and(py_truthy)
    {
        return String::new();
    }
    let Some(rounds) = task
        .as_object()
        .and_then(|t| t.get("toolRounds"))
        .and_then(Value::as_array)
    else {
        return String::new();
    };
    let matches: Vec<&Map<String, Value>> = rounds
        .iter()
        .filter_map(Value::as_object)
        .filter(|row| {
            row.get("toolCallId").and_then(Value::as_str) == Some(parent_call_id)
                && same_producer(row, identity)
        })
        .collect();
    if matches.len() != 1 {
        return String::new();
    }
    let parent = matches[0];
    let parent_ordinal = round_number(parent);
    let parent_tool = parent.get("toolName").and_then(Value::as_str).unwrap_or("");
    if !is_protocol_only_gateway(parent_tool, parent, task, identity)
        || ["taskId", "attemptId"]
            .iter()
            .any(|k| parent.get(*k) != identity.get(*k))
        || parent_ordinal.is_none_or(|p| p >= occ)
    {
        return String::new();
    }
    tool_occurrence_span(parent, identity, parent_ordinal)
}

fn compaction_percent(value: Option<&Value>) -> Option<i64> {
    let v = value?;
    if v.is_boolean() || v.is_null() {
        return None;
    }
    let numeric = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => py_strip(s).parse::<f64>().ok()?,
        _ => return None,
    };
    if !numeric.is_finite() || numeric < 0.0 {
        return None;
    }
    Some(py_round_i64(numeric).min(100))
}

#[allow(clippy::too_many_arguments)]
fn fold_model_complete(
    entries: &mut Vec<Map<String, Value>>,
    raw_event: &Value,
    task: &Value,
    seq: i64,
    now: i64,
    last_llm_round_override: &mut Option<i64>,
) {
    let ev = raw_event.as_object().unwrap();
    let raw_status = ev
        .get("status")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default()
        .to_lowercase();
    let failed = raw_status == "failed";
    let aborted = raw_status == "aborted";
    let envelope_kind = text(ev.get("envelopeKind"), 160);
    let model_src = ev.get("model").filter(|v| py_truthy(v)).or_else(|| {
        task.as_object()
            .and_then(|t| t.get("model"))
            .filter(|v| py_truthy(v))
    });
    let model = match model_src {
        Some(v) => text(Some(v), 160),
        None => "?".to_owned(),
    };
    let explicit_span = text(ev.get("spanId"), 160);
    let model_val = Value::String(model.clone());
    let span_id = if !explicit_span.is_empty() {
        explicit_span
    } else {
        stable_span(
            "model",
            &[
                task.as_object().and_then(|t| t.get("_attemptId")),
                ev.get("requestTag"),
                Some(&model_val),
            ],
        )
    };
    let prod_id = producer_identity(raw_event, task);
    let index = find_span(entries, &span_id, &prod_id);
    if let Some(tracked) = track_llm_round(raw_event, task) {
        *last_llm_round_override = Some(tracked);
    }
    if failed || aborted || index.is_some() {
        let duration_ms = ev
            .get("durationMs")
            .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT));
        let started_at = if let Some(idx) = index {
            entries[idx]
                .get("startedAt")
                .and_then(Value::as_i64)
                .filter(|&v| v != 0)
                .unwrap_or(now)
        } else if let Some(dur) = duration_ms {
            (now - dur).max(0)
        } else {
            now
        };
        let mut entry = activity_anchors(raw_event, task, *last_llm_round_override);
        entry.insert(
            "id".into(),
            Value::String(entry_id(task, seq, "", raw_event)),
        );
        entry.insert("spanId".into(), Value::String(span_id.clone()));
        entry.insert("seq".into(), Value::from(seq));
        entry.insert("occurredAt".into(), Value::from(now));
        entry.insert("startedAt".into(), Value::from(started_at));
        entry.insert("endedAt".into(), Value::from(now));
        entry.insert(
            "durationMs".into(),
            Value::from(duration_ms.unwrap_or_else(|| (now - started_at).max(0))),
        );
        entry.insert("kind".into(), Value::String("model".into()));
        entry.insert(
            "status".into(),
            Value::String(
                if failed {
                    "failed"
                } else if aborted {
                    "aborted"
                } else {
                    "succeeded"
                }
                .into(),
            ),
        );
        entry.insert(
            "severity".into(),
            Value::String(
                if failed {
                    "error"
                } else if aborted {
                    "warning"
                } else {
                    "info"
                }
                .into(),
            ),
        );
        entry.insert(
            "summary".into(),
            Value::String(if failed {
                format!("{model} request failed")
            } else if aborted {
                format!("{model} request stopped")
            } else {
                format!("{model} responded")
            }),
        );
        entry.insert(
            "summaryKey".into(),
            Value::String(
                if failed {
                    "activity.model.requestFailed"
                } else if aborted {
                    "activity.model.requestAborted"
                } else {
                    "activity.model.requestSucceeded"
                }
                .into(),
            ),
        );
        entry.insert("summaryArgs".into(), json!({"model": model}));
        entry.insert("model".into(), Value::String(model));
        entry.insert(
            "providerId".into(),
            Value::String(text(ev.get("providerId"), 160)),
        );
        entry.insert("keyHint".into(), Value::String(text(ev.get("keyHint"), 64)));
        entry.insert(
            "requestTag".into(),
            Value::String(text(ev.get("requestTag"), 80)),
        );
        entry.insert(
            "routeId".into(),
            Value::String(text(ev.get("routeId"), 160)),
        );
        entry.insert(
            "routeMode".into(),
            Value::String(text(ev.get("routeMode"), 24)),
        );
        entry.insert(
            "routeDecision".into(),
            Value::String(text(ev.get("routeDecision"), 80)),
        );
        entry.insert(
            "failureStage".into(),
            Value::String(text(ev.get("failureStage"), 80)),
        );
        entry.insert(
            "requestLevel".into(),
            Value::String(text(ev.get("requestLevel"), 24)),
        );
        entry.insert(
            "attemptScope".into(),
            Value::String(text(ev.get("attemptScope"), 24)),
        );
        if let Some(a) = ev
            .get("attempt")
            .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT))
        {
            entry.insert("attempt".into(), Value::from(a));
        }
        entry.insert(
            "parentSpanId".into(),
            Value::String(text(ev.get("parentSpanId"), 160)),
        );
        entry.insert(
            "reasonCode".into(),
            Value::String(if aborted {
                String::new()
            } else {
                text(ev.get("errorKind"), 160)
            }),
        );
        entry.insert(
            "envelopeKind".into(),
            Value::String(
                if failed && ENVELOPE_KINDS.contains(&envelope_kind.as_str()) {
                    envelope_kind
                } else {
                    String::new()
                },
            ),
        );
        entry.insert(
            "detail".into(),
            Value::String(diagnostic_text(ev.get("errorDetail"), DETAIL_MAX_CHARS)),
        );
        if let Some(sc) = ev
            .get("statusCode")
            .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT))
        {
            entry.insert("statusCode".into(), Value::from(sc));
        }
        if let Some(rn) = round_number(ev) {
            entry.insert("roundNum".into(), Value::from(rn));
        }
        if let Some(lr) = llm_round_anchor(raw_event, task, *last_llm_round_override) {
            entry.insert("llmRound".into(), Value::from(lr));
        }
        if aborted {
            let abort_url = text(ev.get("errorUrl"), 400);
            entry.insert(
                "detailKey".into(),
                Value::String(
                    if abort_url.is_empty() {
                        "activity.model.aborted"
                    } else {
                        "activity.model.abortedWaiting"
                    }
                    .into(),
                ),
            );
            if !abort_url.is_empty() {
                entry.insert("detailArgs".into(), json!({"url": abort_url}));
            }
        }
        append_or_update(entries, entry, false);
    }
    close_request_status_entries(
        entries,
        &span_id,
        if failed {
            "failed"
        } else if aborted {
            "aborted"
        } else {
            "succeeded"
        },
        if failed {
            Some("error")
        } else if aborted {
            Some("warning")
        } else {
            None
        },
        now,
        &prod_id,
    );
}

fn fold_tool_event(
    entries: &mut Vec<Map<String, Value>>,
    raw_event: &Value,
    task: &Value,
    seq: i64,
    now: i64,
    last_llm_round_override: Option<i64>,
) {
    let ev = raw_event.as_object().unwrap();
    let event_type = ev
        .get("type")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let mut tool_call_id = text(ev.get("toolCallId"), 160);
    let mut tool_name = text(ev.get("toolName"), 160);
    if tool_name.is_empty() {
        tool_name = "tool".to_owned();
    }
    let round_num = ev
        .get("anchorToolRoundNum")
        .and_then(identity_int)
        .or_else(|| round_number(ev));
    let identity = producer_identity(raw_event, task);
    let protocol_only = is_protocol_only_gateway(&tool_name, ev, task, &identity);

    let span_id = if !text(ev.get("spanId"), 160).is_empty()
        || ev.get("anchorBlockId").is_some_and(py_truthy)
        || round_num.is_some()
    {
        tool_occurrence_span(ev, &identity, round_num)
    } else {
        let open_matches: Vec<&Map<String, Value>> = entries
            .iter()
            .filter(|e| {
                event_type != "tool_start"
                    && !protocol_only
                    && e.get("kind").and_then(Value::as_str) == Some("tool")
                    && !tool_call_id.is_empty()
                    && text(e.get("toolCallId"), 160) == tool_call_id
                    && same_producer(e, &identity)
            })
            .collect();
        if open_matches.len() == 1 {
            text(open_matches[0].get("spanId"), 160)
        } else {
            let call_token = Value::String(if tool_call_id.is_empty() {
                "anonymous".into()
            } else {
                tool_call_id.clone()
            });
            let seq_val = Value::from(seq);
            stable_span(
                "tool",
                &[
                    identity.get("taskId"),
                    identity.get("attemptId"),
                    Some(&call_token),
                    Some(&seq_val),
                ],
            )
        }
    };

    let index = find_span(entries, &span_id, &identity);
    if let Some(idx) = index {
        if tool_name == "tool" {
            let existing = text(entries[idx].get("toolName"), 160);
            if !existing.is_empty() {
                tool_name = existing;
            }
        }
        if tool_call_id.is_empty() {
            tool_call_id = text(entries[idx].get("toolCallId"), 160);
        }
    }

    let mut parent_span = text(ev.get("parentSpanId"), 160);
    if parent_span.is_empty() {
        parent_span = gateway_parent_span(ev, task, &identity, round_num);
    }
    if parent_span.is_empty() {
        if let Some(idx) = index {
            parent_span = text(entries[idx].get("parentSpanId"), 160);
        }
    }
    if parent_span.is_empty() {
        parent_span = parent_request(raw_event, task);
    }
    if parent_span.is_empty() {
        if let Some(lr) = llm_round_anchor(raw_event, task, last_llm_round_override) {
            let model_matches: Vec<&Map<String, Value>> = entries
                .iter()
                .filter(|e| {
                    e.get("kind").and_then(Value::as_str) == Some("model")
                        && e.get("llmRound").and_then(strict_int) == Some(lr)
                        && same_producer(e, &identity)
                })
                .collect();
            if model_matches.len() == 1 {
                parent_span = text(model_matches[0].get("spanId"), 160);
            }
        }
    }

    if protocol_only {
        if event_type != "tool_complete" {
            return;
        }
        if let Some(idx) = index {
            let existing_name = entries[idx]
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("");
            if PROTOCOL_ONLY_TOOL_NAMES.contains(&existing_name)
                || matches!(existing_name, "execute" | "tool")
            {
                entries.remove(idx);
            }
        }
        let content_src = ev
            .get("toolContent")
            .filter(|v| py_truthy(v))
            .or_else(|| ev.get("content"));
        let diagnostics = gateway_failure_diagnostics(content_src);
        let started_at = ev
            .get("tStart")
            .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT))
            .filter(|&v| v != 0)
            .unwrap_or(now);
        let ended_at = ev
            .get("tEnd")
            .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT))
            .filter(|&v| v != 0)
            .unwrap_or(now);
        for (offset, diagnostic) in diagnostics.iter().enumerate() {
            let diag_call_id = diagnostic
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let child_call_id = if diag_call_id.is_empty() {
                tool_call_id.clone()
            } else {
                diag_call_id.to_owned()
            };
            let matching_children: Vec<&Map<String, Value>> = if !diag_call_id.is_empty() {
                entries
                    .iter()
                    .filter(|e| {
                        e.get("kind").and_then(Value::as_str) == Some("tool")
                            && e.get("toolCallId").and_then(Value::as_str) == Some(diag_call_id)
                            && e.get("parentSpanId").and_then(Value::as_str)
                                == Some(span_id.as_str())
                            && ["taskId", "attemptId"].iter().all(|k| {
                                identity.get(*k).is_some_and(py_truthy)
                                    && e.get(*k) == identity.get(*k)
                            })
                            && !e
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .contains(":gateway-")
                    })
                    .collect()
            } else {
                Vec::new()
            };
            if matching_children.len() == 1
                && matching_children[0].get("toolName") == diagnostic.get("toolName")
                && matching_children[0].get("status") == diagnostic.get("status")
            {
                continue;
            }
            let child_name = diagnostic
                .get("toolName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("tool request");
            let child_status = diagnostic
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("failed");
            let span_v = Value::String(span_id.clone());
            let cid_v = Value::String(child_call_id.clone());
            let off_v = Value::from(offset as i64);
            let child_span = stable_span(
                "gateway-tool",
                &[
                    task.as_object().and_then(|t| t.get("_attemptId")),
                    Some(&span_v),
                    Some(&cid_v),
                    Some(&off_v),
                ],
            );
            let mut row = activity_anchors(raw_event, task, last_llm_round_override);
            row.insert(
                "id".into(),
                Value::String(entry_id(
                    task,
                    seq,
                    &format!(":gateway-{offset}"),
                    raw_event,
                )),
            );
            row.insert("spanId".into(), Value::String(child_span));
            row.insert("parentSpanId".into(), Value::String(parent_span.clone()));
            row.insert("seq".into(), Value::from(seq));
            row.insert("occurredAt".into(), Value::from(now));
            row.insert("startedAt".into(), Value::from(started_at));
            row.insert("endedAt".into(), Value::from(ended_at));
            row.insert(
                "durationMs".into(),
                Value::from((ended_at - started_at).max(0)),
            );
            row.insert("kind".into(), Value::String("tool".into()));
            row.insert("status".into(), Value::String(child_status.into()));
            row.insert(
                "severity".into(),
                Value::String(
                    diagnostic
                        .get("severity")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("error")
                        .into(),
                ),
            );
            row.insert(
                "summary".into(),
                Value::String(
                    diagnostic
                        .get("summary")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{child_name} {child_status}")),
                ),
            );
            row.insert(
                "summaryKey".into(),
                Value::String(
                    diagnostic
                        .get("summaryKey")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("activity.tool.{child_status}")),
                ),
            );
            row.insert("summaryArgs".into(), json!({"tool": child_name}));
            if let Some(det) = diagnostic.get("detail") {
                row.insert("detail".into(), det.clone());
            }
            if let Some(rc) = diagnostic.get("reasonCode") {
                row.insert("reasonCode".into(), rc.clone());
            }
            row.insert("toolName".into(), Value::String(child_name.into()));
            row.insert("toolCallId".into(), Value::String(child_call_id));
            if let Some(rn) = round_num {
                row.insert("roundNum".into(), Value::from(rn));
            }
            append_or_update(entries, row, false);
        }
        return;
    }

    if event_type == "tool_start" {
        let started_at = ev
            .get("tStart")
            .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT))
            .filter(|&v| v != 0)
            .unwrap_or(now);
        let mut row = activity_anchors(raw_event, task, last_llm_round_override);
        row.insert(
            "id".into(),
            Value::String(entry_id(task, seq, "", raw_event)),
        );
        row.insert("spanId".into(), Value::String(span_id));
        row.insert("parentSpanId".into(), Value::String(parent_span));
        row.insert("seq".into(), Value::from(seq));
        row.insert("occurredAt".into(), Value::from(started_at));
        row.insert("startedAt".into(), Value::from(started_at));
        row.insert("kind".into(), Value::String("tool".into()));
        row.insert(
            "status".into(),
            Value::String(
                if ev.get("status").and_then(Value::as_str) == Some("queued") {
                    "waiting"
                } else {
                    "running"
                }
                .into(),
            ),
        );
        row.insert("severity".into(), Value::String("info".into()));
        row.insert("summary".into(), Value::String(tool_name.clone()));
        row.insert(
            "summaryKey".into(),
            Value::String("activity.tool.started".into()),
        );
        row.insert("summaryArgs".into(), json!({"tool": tool_name}));
        row.insert("toolName".into(), Value::String(tool_name));
        row.insert("toolCallId".into(), Value::String(tool_call_id));
        if let Some(rn) = round_num {
            row.insert("roundNum".into(), Value::from(rn));
        }
        append_or_update(entries, row, false);
        return;
    }

    if event_type == "tool_progress" {
        if let Some(idx) = index {
            let mut row = entries[idx].clone();
            row.insert("status".into(), Value::String("running".into()));
            row.insert("endedAt".into(), Value::from(now));
            let progress_detail = diagnostic_text(ev.get("detail"), DETAIL_MAX_CHARS);
            if !progress_detail.is_empty() {
                row.insert("detail".into(), Value::String(progress_detail));
            }
            append_or_update(entries, row, false);
        }
        return;
    }

    if ev.get("_providerAttemptDiscarded") == Some(&Value::Bool(true)) {
        if let Some(idx) = index {
            entries.remove(idx);
        }
        return;
    }

    let raw_status = ev
        .get("status")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default()
        .to_lowercase();
    let rejection = tool_rejection_descriptor(raw_event);
    let is_error = ev.get("isError").is_some_and(py_truthy)
        || TOOL_TERMINAL_ERROR_STATUSES.contains(&raw_status.as_str());
    let (status, severity) = if TOOL_TERMINAL_SKIP_STATUSES.contains(&raw_status.as_str()) {
        ("skipped", "warning")
    } else if TOOL_TERMINAL_ABORT_STATUSES.contains(&raw_status.as_str()) {
        ("aborted", "warning")
    } else if is_error {
        ("failed", "error")
    } else {
        ("succeeded", "info")
    };
    let started_at = if let Some(idx) = index {
        entries[idx]
            .get("startedAt")
            .and_then(Value::as_i64)
            .filter(|&v| v != 0)
            .unwrap_or(now)
    } else {
        ev.get("tStart")
            .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT))
            .filter(|&v| v != 0)
            .unwrap_or(now)
    };
    let ended_at = ev
        .get("tEnd")
        .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT))
        .filter(|&v| v != 0)
        .unwrap_or(now);
    let mut reason_code = if status != "succeeded" {
        rejection
            .as_ref()
            .and_then(|r| r.get("kind"))
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default()
    } else {
        String::new()
    };
    let mut detail = String::new();
    if matches!(status, "failed" | "skipped" | "aborted") {
        let diag_src = ev
            .get("content")
            .filter(|v| py_truthy(v))
            .or_else(|| ev.get("toolContent").filter(|v| py_truthy(v)))
            .or_else(|| ev.get("detail").filter(|v| py_truthy(v)))
            .or_else(|| {
                rejection
                    .as_ref()
                    .and_then(|r| r.get("reason"))
                    .filter(|v| py_truthy(v))
            });
        let (typed_reason, det) = tool_failure_diagnostic(diag_src);
        detail = det;
        if reason_code.is_empty() {
            reason_code = if !typed_reason.is_empty() {
                typed_reason
            } else {
                raw_status
            };
        }
    }
    let (summary_status, summary_key) = if status == "skipped" && rejection.is_some() {
        if is_unavailable_tool_rejection(raw_event) {
            ("unavailable", "activity.tool.unavailable".to_owned())
        } else {
            ("blocked", "activity.tool.blocked".to_owned())
        }
    } else {
        (status, format!("activity.tool.{status}"))
    };
    let mut row = activity_anchors(raw_event, task, last_llm_round_override);
    row.insert(
        "id".into(),
        Value::String(entry_id(task, seq, "", raw_event)),
    );
    row.insert("spanId".into(), Value::String(span_id));
    row.insert("parentSpanId".into(), Value::String(parent_span));
    row.insert("seq".into(), Value::from(seq));
    row.insert("occurredAt".into(), Value::from(now));
    row.insert("startedAt".into(), Value::from(started_at));
    row.insert("endedAt".into(), Value::from(ended_at));
    row.insert(
        "durationMs".into(),
        Value::from((ended_at - started_at).max(0)),
    );
    row.insert("kind".into(), Value::String("tool".into()));
    row.insert("status".into(), Value::String(status.into()));
    row.insert("severity".into(), Value::String(severity.into()));
    row.insert(
        "summary".into(),
        Value::String(format!("{tool_name} {summary_status}")),
    );
    row.insert("summaryKey".into(), Value::String(summary_key));
    row.insert("summaryArgs".into(), json!({"tool": tool_name}));
    row.insert("detail".into(), Value::String(detail));
    row.insert("reasonCode".into(), Value::String(reason_code));
    row.insert("toolName".into(), Value::String(tool_name));
    row.insert("toolCallId".into(), Value::String(tool_call_id));
    if let Some(rn) = round_num {
        row.insert("roundNum".into(), Value::from(rn));
    }
    append_or_update(entries, row, false);
}

fn fold_phase(
    entries: &mut Vec<Map<String, Value>>,
    raw_event: &Value,
    task: &Value,
    seq: i64,
    now: i64,
    last_llm_round_override: Option<i64>,
) {
    let ev = raw_event.as_object().unwrap();
    let phase = text(ev.get("phase"), 80);
    let status_code = ev
        .get("statusCode")
        .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT));
    let has_http_error = status_code.is_some_and(|c| c >= 400);
    if !matches!(phase.as_str(), "retrying" | "compacting") && !has_http_error {
        return;
    }
    let parent_span = parent_request(raw_event, task);
    let phase_val = Value::String(phase.clone());
    let det_src = ev
        .get("detail")
        .filter(|v| py_truthy(v))
        .unwrap_or(&phase_val);
    let detail = diagnostic_text(Some(det_src), DETAIL_MAX_CHARS);
    let detail_key = text(ev.get("detailKey"), 160);
    let detail_args = safe_args(ev.get("detailArgs"));
    let model_src = ev
        .get("model")
        .filter(|v| py_truthy(v))
        .or_else(|| task.as_object().and_then(|t| t.get("model")));
    let model = text(model_src, 160);
    let reason_key = text(detail_args.get("reasonKey"), 160);
    let occurrence_duration_ms = ev.get("backoff_s").filter(|v| !v.is_null()).map(|v| {
        let f = match v {
            Value::Number(n) => n.as_f64().unwrap_or(0.0),
            Value::String(s) => py_strip(s).parse::<f64>().unwrap_or(0.0),
            Value::Bool(b) if *b => 1.0,
            _ => 0.0,
        };
        if f.is_finite() {
            py_round_i64(f * 1000.0).max(0)
        } else {
            0
        }
    });
    let parent_v = Value::String(parent_span.clone());
    let dk_v = Value::String(detail_key.clone());
    let rk_v = Value::String(reason_key.clone());
    let sc_v = status_code.map(Value::from).unwrap_or(Value::Null);
    let lr_v = llm_round_anchor(raw_event, task, last_llm_round_override)
        .map(Value::from)
        .unwrap_or(Value::Null);
    let mut span_id = stable_span(
        "status",
        &[
            task.as_object().and_then(|t| t.get("_attemptId")),
            Some(&parent_v),
            Some(&phase_val),
            Some(&dk_v),
            Some(&rk_v),
            Some(&sc_v),
            Some(&lr_v),
            ev.get("anchorBlockId"),
            ev.get("anchorToolRoundNum"),
        ],
    );
    let warning = phase == "retrying" || has_http_error;
    let anchors = if phase == "compacting" {
        capture_compaction_boundary(raw_event, task)
    } else {
        activity_anchors(raw_event, task, last_llm_round_override)
    };
    if phase == "compacting" {
        let seq_v = Value::from(seq);
        span_id = stable_span(
            "compaction-start",
            &[
                anchors.get("taskId"),
                anchors.get("attemptId"),
                Some(&seq_v),
            ],
        );
        retire_superseded_compaction_starts(entries, &anchors, true);
        let pending_indices: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                same_producer(e, &anchors)
                    && e.get("reasonCode").and_then(Value::as_str) == Some("context_compaction")
                    && e.get("status").and_then(Value::as_str) == Some("running")
                    && e.get("anchorPosition").and_then(Value::as_str) == Some("producer-start")
                    && !e.get("anchorBlockId").is_some_and(py_truthy)
                    && e.get("durationMs").and_then(Value::as_i64) == Some(0)
                    && e.get("startedAt") == e.get("occurredAt")
            })
            .map(|(i, _)| i)
            .collect();
        if pending_indices.len() == 1 {
            let idx = pending_indices[0];
            let mut updated = entries[idx].clone();
            for (k, v) in anchors {
                updated.insert(k, v);
            }
            updated.insert("startedAt".into(), Value::from(now));
            updated.insert("endedAt".into(), Value::from(now));
            updated.insert("durationMs".into(), Value::from(0));
            entries[idx] = updated;
            return;
        }
    }
    let mut row = Map::new();
    row.insert(
        "id".into(),
        Value::String(entry_id(task, seq, "", raw_event)),
    );
    for (k, v) in anchors {
        row.insert(k, v);
    }
    row.insert("spanId".into(), Value::String(span_id));
    row.insert("parentSpanId".into(), Value::String(parent_span));
    row.insert("seq".into(), Value::from(seq));
    row.insert("occurredAt".into(), Value::from(now));
    row.insert("startedAt".into(), Value::from(now));
    row.insert("endedAt".into(), Value::from(now));
    if let Some(dur) = occurrence_duration_ms {
        row.insert("durationMs".into(), Value::from(dur));
        row.insert("timingMode".into(), Value::String("occurrences".into()));
    }
    row.insert("kind".into(), Value::String("status".into()));
    row.insert(
        "status".into(),
        Value::String(
            if phase == "retrying" {
                "waiting"
            } else {
                "running"
            }
            .into(),
        ),
    );
    row.insert(
        "severity".into(),
        Value::String(if warning { "warning" } else { "info" }.into()),
    );
    row.insert("summary".into(), Value::String(detail));
    row.insert("summaryKey".into(), Value::String(detail_key));
    if !detail_args.is_empty() {
        row.insert("summaryArgs".into(), Value::Object(detail_args));
    }
    row.insert("phase".into(), Value::String(phase.clone()));
    row.insert("model".into(), Value::String(model));
    row.insert(
        "reasonCode".into(),
        Value::String(if reason_key.is_empty() {
            phase
        } else {
            reason_key
        }),
    );
    if let Some(sc) = status_code {
        row.insert("statusCode".into(), Value::from(sc));
    }
    if let Some(rn) = round_number(ev) {
        row.insert("roundNum".into(), Value::from(rn));
    }
    if let Some(lr) = llm_round_anchor(raw_event, task, last_llm_round_override) {
        row.insert("llmRound".into(), Value::from(lr));
    }
    append_or_update(entries, row, true);
}

fn fold_compaction_event(
    entries: &mut Vec<Map<String, Value>>,
    raw_event: &Value,
    task: &Value,
    seq: i64,
    now: i64,
    last_llm_round_override: Option<i64>,
) {
    let ev = raw_event.as_object().unwrap();
    let archive_id = text(ev.get("archiveId"), IDENTIFIER_MAX_CHARS);
    let empty_map = Map::new();
    let receipt = ev
        .get("receipt")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let receipt_status = text(receipt.get("status"), 32).to_lowercase();
    let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
    if archive_id.is_empty()
        && !(ev_type == "compaction_done"
            && matches!(
                receipt_status.as_str(),
                "failed" | "aborted" | "rejected" | "cancelled"
            ))
    {
        return;
    }
    let producer = producer_identity(raw_event, task);
    retire_superseded_compaction_starts(entries, &producer, false);
    let arc_token = Value::String(if archive_id.is_empty() {
        format!("failed:{seq}")
    } else {
        archive_id.clone()
    });
    let mut span_id = stable_span(
        "compaction",
        &[
            producer.get("taskId"),
            producer.get("attemptId"),
            Some(&arc_token),
        ],
    );
    let mut prior_index = find_span(entries, &span_id, &producer);
    if prior_index.is_none() && !archive_id.is_empty() {
        let matches: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.get("archiveId").and_then(Value::as_str) == Some(archive_id.as_str())
                    && same_producer(e, &producer)
            })
            .map(|(i, _)| i)
            .collect();
        if matches.len() == 1 {
            prior_index = Some(matches[0]);
            span_id = entries[matches[0]]
                .get("spanId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
        }
    }
    let prior = prior_index.map(|i| entries[i].clone()).unwrap_or_default();
    let phase_indices: Vec<usize> = if prior.is_empty() {
        entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                same_producer(e, &producer)
                    && e.get("phase").and_then(Value::as_str) == Some("compacting")
                    && e.get("reasonCode").and_then(Value::as_str) == Some("compacting")
                    && matches!(
                        e.get("status").and_then(Value::as_str),
                        Some("started" | "running" | "waiting")
                    )
            })
            .map(|(i, _)| i)
            .collect()
    } else {
        Vec::new()
    };
    let phase_row = if phase_indices.len() == 1 {
        entries.remove(phase_indices[0])
    } else {
        Map::new()
    };
    let phase_start = phase_row.get("startedAt").and_then(Value::as_i64);
    if ev_type == "compaction_done"
        && prior.is_empty()
        && receipt.get("status").and_then(Value::as_str) == Some("declined")
    {
        return;
    }

    let boundary_source = if prior.get("anchorPosition").is_some_and(py_truthy) {
        &prior
    } else {
        &phase_row
    };
    let mut anchors = producer_identity(raw_event, task);
    if boundary_source.get("anchorPosition").is_some_and(py_truthy) {
        for k in ["anchorBlockId", "anchorPosition"] {
            if let Some(v) = boundary_source.get(k) {
                anchors.insert(k.into(), v.clone());
            }
        }
    } else if ev.get("anchorPosition").is_some_and(py_truthy) {
        for k in ["anchorBlockId", "anchorPosition"] {
            if let Some(v) = ev.get(k) {
                anchors.insert(k.into(), v.clone());
            }
        }
    } else {
        anchors.insert(
            "anchorPosition".into(),
            Value::String("producer-start".into()),
        );
    }

    let completed = ev_type == "compaction_done";
    let started_at = prior
        .get("startedAt")
        .and_then(Value::as_i64)
        .filter(|&v| v != 0)
        .or_else(|| phase_start.filter(|&v| v != 0))
        .unwrap_or(now);
    let summary_ms = receipt
        .get("summary")
        .and_then(Value::as_object)
        .and_then(|s| s.get("durationMs"))
        .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT))
        .unwrap_or(0);
    let duration_ms = 0i64.max(now - started_at).max(summary_ms);
    let failed = completed
        && matches!(
            receipt_status.as_str(),
            "failed" | "aborted" | "rejected" | "cancelled"
        );
    let archive_failed =
        receipt.get("implementation").and_then(Value::as_str) == Some("archive_commit_failed");
    let tokens_before = ev
        .get("tokensBefore")
        .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT));
    let tokens_after = ev
        .get("tokensAfter")
        .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT));
    let messages_before = ev
        .get("msgsBefore")
        .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT));
    let messages_after = ev
        .get("msgsAfter")
        .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT));
    let reduction_percent = compaction_percent(ev.get("reductionPct"));
    let trigger_src = ev
        .get("trigger")
        .filter(|v| py_truthy(v))
        .or_else(|| receipt.get("trigger"));
    let trigger = text(trigger_src, 80);
    let detail_src = ev
        .get("reason")
        .filter(|v| py_truthy(v))
        .or_else(|| receipt.get("outcomeReason"));
    let mut detail = diagnostic_text(detail_src, DETAIL_MAX_CHARS);
    let failure_detail = if archive_failed {
        Map::new()
    } else {
        summary_failure_detail(receipt, ev.get("reason"))
    };
    if archive_failed {
        detail.clear();
    }

    let mut row = anchors;
    let receipt_val = Value::Object(receipt.clone());
    for (k, v) in compaction_attribution_from_receipt(&receipt_val, ev.get("summaryDispatchCalls"))
    {
        row.insert(k, v);
    }
    row.insert(
        "id".into(),
        Value::String(entry_id(task, seq, "", raw_event)),
    );
    row.insert("spanId".into(), Value::String(span_id));
    row.insert("seq".into(), Value::from(seq));
    row.insert("occurredAt".into(), Value::from(now));
    row.insert("startedAt".into(), Value::from(started_at));
    row.insert("endedAt".into(), Value::from(now));
    row.insert("durationMs".into(), Value::from(duration_ms));
    row.insert("kind".into(), Value::String("status".into()));
    row.insert(
        "status".into(),
        Value::String(
            if failed {
                "failed"
            } else if completed {
                "succeeded"
            } else {
                "running"
            }
            .into(),
        ),
    );
    row.insert(
        "severity".into(),
        Value::String(
            if failed || !failure_detail.is_empty() {
                "warning"
            } else {
                "info"
            }
            .into(),
        ),
    );
    row.insert(
        "summary".into(),
        Value::String(
            if archive_failed {
                "Could not save compacted context; original context retained."
            } else if failed {
                "Context compaction made no reduction"
            } else if completed {
                "Context compacted"
            } else {
                "Compacting context"
            }
            .into(),
        ),
    );
    row.insert(
        "summaryKey".into(),
        Value::String(
            if archive_failed {
                "activity.compaction.archiveFailed"
            } else if failed {
                "activity.compaction.failed"
            } else if completed {
                "activity.compaction.succeeded"
            } else {
                "activity.compaction.running"
            }
            .into(),
        ),
    );
    row.insert("detail".into(), Value::String(detail));
    for (k, v) in failure_detail {
        row.insert(k, v);
    }
    row.insert("phase".into(), Value::String("compacting".into()));
    row.insert(
        "reasonCode".into(),
        Value::String("context_compaction".into()),
    );
    if !archive_id.is_empty() && !is_failure_archive_bridge(&archive_id) {
        row.insert("archiveId".into(), Value::String(archive_id));
    }
    row.insert("trigger".into(), Value::String(trigger));
    let tck_src = ev
        .get("tokenCountKind")
        .filter(|v| py_truthy(v))
        .or_else(|| prior.get("tokenCountKind").filter(|v| py_truthy(v)));
    let tck = match tck_src {
        Some(v) => text(Some(v), 24),
        None => "estimated".to_owned(),
    };
    row.insert("tokenCountKind".into(), Value::String(tck));
    if let Some(v) = tokens_before
        .map(Value::from)
        .or_else(|| prior.get("tokensBefore").cloned())
    {
        row.insert("tokensBefore".into(), v);
    }
    if let Some(v) = if completed {
        tokens_after.map(Value::from)
    } else {
        None
    }
    .or_else(|| prior.get("tokensAfter").cloned())
    {
        row.insert("tokensAfter".into(), v);
    }
    if let Some(v) = messages_before
        .map(Value::from)
        .or_else(|| prior.get("messagesBefore").cloned())
    {
        row.insert("messagesBefore".into(), v);
    }
    if let Some(v) = if completed {
        messages_after.map(Value::from)
    } else {
        None
    }
    .or_else(|| prior.get("messagesAfter").cloned())
    {
        row.insert("messagesAfter".into(), v);
    }
    if let Some(v) = reduction_percent
        .map(Value::from)
        .or_else(|| prior.get("reductionPercent").cloned())
    {
        row.insert("reductionPercent".into(), v);
    }
    let task_model_src = ev
        .get("taskModel")
        .filter(|v| py_truthy(v))
        .or_else(|| ev.get("model").filter(|v| py_truthy(v)))
        .or_else(|| prior.get("taskModel").filter(|v| py_truthy(v)))
        .or_else(|| task.as_object().and_then(|t| t.get("model")));
    row.insert(
        "taskModel".into(),
        Value::String(compaction_fact_text(task_model_src, 160)),
    );
    if let Some(rn) = round_number(ev) {
        row.insert("roundNum".into(), Value::from(rn));
    }
    if let Some(lr) = llm_round_anchor(raw_event, task, last_llm_round_override) {
        row.insert("llmRound".into(), Value::from(lr));
    }
    append_or_update(entries, row, false);
}

fn fold_compaction_resume(
    entries: &mut [Map<String, Value>],
    raw_event: &Map<String, Value>,
) -> bool {
    let lineage: HashSet<String> = raw_event
        .get("sourceAttemptIds")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let rows: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            e.get("reasonCode").and_then(Value::as_str) == Some("context_compaction")
                && matches!(
                    e.get("status").and_then(Value::as_str),
                    Some("succeeded" | "superseded")
                )
                && e.get("attemptId")
                    .and_then(Value::as_str)
                    .is_some_and(|a| lineage.contains(a))
        })
        .map(|(i, _)| i)
        .collect();
    let mut candidates: Vec<usize> = rows
        .iter()
        .copied()
        .filter(|&i| entries[i].get("status").and_then(Value::as_str) == Some("succeeded"))
        .collect();
    let mut reason = text(raw_event.get("reason"), 80);
    if raw_event.get("restored") == Some(&Value::Bool(true)) {
        let archive_id = text(raw_event.get("archiveId"), IDENTIFIER_MAX_CHARS);
        let kept: Vec<usize> = rows
            .iter()
            .copied()
            .filter(|&i| {
                !archive_id.is_empty()
                    && entries[i].get("archiveId").and_then(Value::as_str)
                        == Some(archive_id.as_str())
            })
            .collect();
        if let Some(&last_kept) = kept.last() {
            candidates.retain(|&i| i > last_kept);
        } else {
            candidates.clear();
        }
        reason = "earlier_restored".to_owned();
    }
    if candidates.is_empty() {
        return false;
    }
    let (reason_key, phrase) = match resume_reason(&reason) {
        Some((k, p)) => (k, p.to_owned()),
        None => ("", reason),
    };
    for idx in candidates {
        let mut entry = entries[idx].clone();
        entry.insert("status".into(), Value::String("superseded".into()));
        entry.insert(
            "summary".into(),
            Value::String("Context compaction discarded on resume".into()),
        );
        entry.insert(
            "summaryKey".into(),
            Value::String("activity.compaction.superseded".into()),
        );
        entry.insert(
            "detail".into(),
            Value::String("Not reused after the interruption.".into()),
        );
        entry.shift_remove("detailKey");
        entry.shift_remove("detailArgs");
        if !phrase.is_empty() {
            entry.insert(
                "detail".into(),
                Value::String(format!("Not reused after the interruption: {phrase}.")),
            );
            entry.insert(
                "detailKey".into(),
                Value::String("activity.compaction.supersededDetail".into()),
            );
            let mut args = Map::new();
            args.insert("reason".into(), Value::String(phrase.clone()));
            if !reason_key.is_empty() {
                args.insert("reasonKey".into(), Value::String(reason_key.into()));
            }
            entry.insert("detailArgs".into(), Value::Object(args));
        }
        entries[idx] = entry;
    }
    true
}

fn fold_compaction_request_size(
    entries: &mut [Map<String, Value>],
    raw_event: &Value,
    task: &Value,
) -> bool {
    let ev = raw_event.as_object().unwrap();
    let archive_id = text(ev.get("archiveId"), IDENTIFIER_MAX_CHARS);
    let tokens_before = ev
        .get("tokensBefore")
        .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT));
    let tokens_after = ev
        .get("tokensAfter")
        .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT));
    if archive_id.is_empty() || tokens_before.is_none() || tokens_after.is_none() {
        return false;
    }
    let producer = producer_identity(raw_event, task);
    let matches: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            e.get("reasonCode").and_then(Value::as_str) == Some("context_compaction")
                && e.get("archiveId").and_then(Value::as_str) == Some(archive_id.as_str())
                && same_producer(e, &producer)
        })
        .map(|(i, _)| i)
        .collect();
    if matches.len() != 1 {
        return false;
    }
    let idx = matches[0];
    let mut entry = entries[idx].clone();
    entry.insert("tokensBefore".into(), Value::from(tokens_before.unwrap()));
    entry.insert("tokensAfter".into(), Value::from(tokens_after.unwrap()));
    let tck_src = ev.get("tokenCountKind").filter(|v| py_truthy(v));
    let tck = match tck_src {
        Some(v) => text(Some(v), 24),
        None => "estimated".to_owned(),
    };
    entry.insert("tokenCountKind".into(), Value::String(tck));
    if let Some(rp) = compaction_percent(ev.get("reductionPct")) {
        entry.insert("reductionPercent".into(), Value::from(rp));
    }
    if let Some(ma) = ev
        .get("msgsAfter")
        .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT))
    {
        entry.insert("messagesAfter".into(), Value::from(ma));
    }
    entries[idx] = entry;
    true
}

fn fold_schema_rejection(
    entries: &mut Vec<Map<String, Value>>,
    raw_event: &Value,
    task: &Value,
    seq: i64,
    now: i64,
    last_llm_round_override: Option<i64>,
) {
    let ev = raw_event.as_object().unwrap();
    let mut tool_name = text(ev.get("toolName"), 160);
    if tool_name.is_empty() {
        tool_name = "unknown tool".to_owned();
    }
    let mut reason_code = text(ev.get("reasonCode"), 160);
    if reason_code.is_empty() {
        reason_code = "invalid_schema".to_owned();
    }
    let detail = diagnostic_text(ev.get("detail"), DETAIL_MAX_CHARS);
    let parent_span = parent_request(raw_event, task);
    let tn_v = Value::String(tool_name.clone());
    let rc_v = Value::String(reason_code.clone());
    let det_v = Value::String(detail.clone());
    let span_id = stable_span(
        "schema",
        &[
            task.as_object().and_then(|t| t.get("_attemptId")),
            Some(&tn_v),
            Some(&rc_v),
            Some(&det_v),
        ],
    );
    let model_src = ev
        .get("model")
        .filter(|v| py_truthy(v))
        .or_else(|| task.as_object().and_then(|t| t.get("model")));
    let action_src = ev.get("action").filter(|v| py_truthy(v));
    let action = match action_src {
        Some(v) => text(Some(v), 48),
        None => "omitted".to_owned(),
    };
    let mut row = activity_anchors(raw_event, task, last_llm_round_override);
    row.insert(
        "id".into(),
        Value::String(entry_id(task, seq, "", raw_event)),
    );
    row.insert("spanId".into(), Value::String(span_id));
    row.insert("parentSpanId".into(), Value::String(parent_span));
    row.insert("seq".into(), Value::from(seq));
    row.insert("occurredAt".into(), Value::from(now));
    row.insert("startedAt".into(), Value::from(now));
    row.insert("endedAt".into(), Value::from(now));
    row.insert("kind".into(), Value::String("tool".into()));
    row.insert("status".into(), Value::String("skipped".into()));
    row.insert("severity".into(), Value::String("warning".into()));
    row.insert(
        "summary".into(),
        Value::String(format!("{tool_name} schema rejected; tool isolated")),
    );
    row.insert(
        "summaryKey".into(),
        Value::String("activity.tool.schemaRejected".into()),
    );
    row.insert("summaryArgs".into(), json!({"tool": tool_name}));
    row.insert("detail".into(), Value::String(detail));
    row.insert("model".into(), Value::String(text(model_src, 160)));
    row.insert("toolName".into(), Value::String(tool_name));
    row.insert("reasonCode".into(), Value::String(reason_code));
    row.insert("action".into(), Value::String(action));
    if let Some(rn) = round_number(ev) {
        row.insert("roundNum".into(), Value::from(rn));
    }
    if let Some(lr) = llm_round_anchor(raw_event, task, last_llm_round_override) {
        row.insert("llmRound".into(), Value::from(lr));
    }
    append_or_update(entries, row, true);
}

fn fold_model_fallback(
    entries: &mut Vec<Map<String, Value>>,
    raw_event: &Value,
    task: &Value,
    seq: i64,
    now: i64,
    last_llm_round_override: Option<i64>,
) {
    let ev = raw_event.as_object().unwrap();
    let mut from_model = text(ev.get("fallbackFrom"), 160);
    if from_model.is_empty() {
        from_model = "?".to_owned();
    }
    let mut to_model = text(ev.get("fallbackModel"), 160);
    if to_model.is_empty() {
        to_model = "?".to_owned();
    }
    let seq_v = Value::from(seq);
    let fm_v = Value::String(from_model.clone());
    let tm_v = Value::String(to_model.clone());
    let span_id = stable_span(
        "fallback",
        &[
            task.as_object().and_then(|t| t.get("_attemptId")),
            Some(&seq_v),
            Some(&fm_v),
            Some(&tm_v),
        ],
    );
    let mut row = activity_anchors(raw_event, task, last_llm_round_override);
    row.insert(
        "id".into(),
        Value::String(entry_id(task, seq, "", raw_event)),
    );
    row.insert("spanId".into(), Value::String(span_id));
    row.insert("seq".into(), Value::from(seq));
    row.insert("occurredAt".into(), Value::from(now));
    row.insert("startedAt".into(), Value::from(now));
    row.insert("endedAt".into(), Value::from(now));
    row.insert("kind".into(), Value::String("model".into()));
    row.insert("status".into(), Value::String("switched".into()));
    row.insert("severity".into(), Value::String("warning".into()));
    row.insert(
        "summary".into(),
        Value::String(format!("Model switched: {from_model} \u{2192} {to_model}")),
    );
    row.insert(
        "summaryKey".into(),
        Value::String("activity.model.switched".into()),
    );
    row.insert(
        "summaryArgs".into(),
        json!({"from": from_model, "to": to_model}),
    );
    row.insert(
        "detail".into(),
        Value::String(diagnostic_text(ev.get("fallbackReason"), DETAIL_MAX_CHARS)),
    );
    row.insert(
        "reasonCode".into(),
        Value::String(text(ev.get("fallbackKind"), 160)),
    );
    row.insert("fromModel".into(), Value::String(from_model));
    row.insert("toModel".into(), Value::String(to_model));
    row.insert("action".into(), Value::String("fallback".into()));
    if let Some(lr) = llm_round_anchor(raw_event, task, last_llm_round_override) {
        row.insert("llmRound".into(), Value::from(lr));
    }
    append_or_update(entries, row, false);
}

fn fold_error(
    entries: &mut Vec<Map<String, Value>>,
    raw_event: &Value,
    task: &Value,
    seq: i64,
    now: i64,
    last_llm_round_override: Option<i64>,
) {
    let ev = raw_event.as_object().unwrap();
    let raw_error = ev
        .get("error")
        .filter(|v| py_truthy(v))
        .or_else(|| ev.get("detail").filter(|v| py_truthy(v)))
        .or_else(|| ev.get("content").filter(|v| py_truthy(v)))
        .or_else(|| task.as_object().and_then(|t| t.get("error")));
    let (reason_code, detail) = error_parts(raw_error);
    if detail.is_empty() && reason_code.is_empty() {
        return;
    }
    let parent_span = parent_request(raw_event, task);
    let ps_v = Value::String(parent_span.clone());
    let rc_v = Value::String(reason_code.clone());
    let det_v = Value::String(detail.clone());
    let span_id = stable_span(
        "error",
        &[
            task.as_object().and_then(|t| t.get("_attemptId")),
            Some(&ps_v),
            Some(&rc_v),
            Some(&det_v),
        ],
    );
    let mut row = activity_anchors(raw_event, task, last_llm_round_override);
    row.insert(
        "id".into(),
        Value::String(entry_id(task, seq, "", raw_event)),
    );
    row.insert("spanId".into(), Value::String(span_id));
    row.insert("parentSpanId".into(), Value::String(parent_span));
    row.insert("seq".into(), Value::from(seq));
    row.insert("occurredAt".into(), Value::from(now));
    row.insert("startedAt".into(), Value::from(now));
    row.insert("endedAt".into(), Value::from(now));
    row.insert("kind".into(), Value::String("error".into()));
    row.insert("status".into(), Value::String("failed".into()));
    row.insert("severity".into(), Value::String("error".into()));
    row.insert("summary".into(), Value::String("Turn failed".into()));
    row.insert(
        "summaryKey".into(),
        Value::String("activity.error.failed".into()),
    );
    row.insert("detail".into(), Value::String(detail));
    row.insert(
        "reasonCode".into(),
        Value::String(if reason_code.is_empty() {
            "error".into()
        } else {
            reason_code
        }),
    );
    row.insert(
        "model".into(),
        Value::String(text(task.as_object().and_then(|t| t.get("model")), 160)),
    );
    if let Some(lr) = llm_round_anchor(raw_event, task, last_llm_round_override) {
        row.insert("llmRound".into(), Value::from(lr));
    }
    append_or_update(entries, row, true);
}

pub struct FoldTimelineOutput {
    pub timeline: Option<Value>,
    pub task_last_llm_round: Option<i64>,
}

pub fn fold_activity_timeline(
    previous: &Value,
    raw_event: &Value,
    task: &Value,
    fallback_time_ms: i64,
) -> FoldTimelineOutput {
    let existing = normalize_activity_timeline(previous);
    let mut entries: Vec<Map<String, Value>> = existing
        .as_ref()
        .and_then(|e| e.get("entries"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    let mut dropped_count = existing
        .as_ref()
        .and_then(|e| e.get("droppedCount"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let Some(ev) = raw_event.as_object() else {
        return FoldTimelineOutput {
            timeline: existing,
            task_last_llm_round: None,
        };
    };
    let event_type = ev
        .get("type")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let seq = ev
        .get("seq")
        .and_then(|v| nonnegative_int(v, JS_MAX_SAFE_INT))
        .unwrap_or_else(|| {
            let last_seq = entries
                .last()
                .and_then(|e| e.get("seq"))
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            (last_seq + 1).min(JS_MAX_SAFE_INT)
        });
    let occurred_at = event_time(ev, fallback_time_ms);
    let mut tracked_llm_round: Option<i64> = None;

    match event_type.as_str() {
        "model_request_start" => {
            tracked_llm_round = track_llm_round(raw_event, task);
            return FoldTimelineOutput {
                timeline: existing,
                task_last_llm_round: tracked_llm_round,
            };
        }
        "model_request_complete" => {
            fold_model_complete(
                &mut entries,
                raw_event,
                task,
                seq,
                occurred_at,
                &mut tracked_llm_round,
            );
        }
        "tool_start" | "tool_progress" | "tool_result" | "tool_complete" => {
            fold_tool_event(
                &mut entries,
                raw_event,
                task,
                seq,
                occurred_at,
                tracked_llm_round,
            );
        }
        "tool_schema_rejected" => {
            fold_schema_rejection(
                &mut entries,
                raw_event,
                task,
                seq,
                occurred_at,
                tracked_llm_round,
            );
        }
        "phase" => {
            fold_phase(
                &mut entries,
                raw_event,
                task,
                seq,
                occurred_at,
                tracked_llm_round,
            );
        }
        "compaction" | "compaction_done" => {
            fold_compaction_event(
                &mut entries,
                raw_event,
                task,
                seq,
                occurred_at,
                tracked_llm_round,
            );
        }
        "compaction_resume" => {
            if !fold_compaction_resume(&mut entries, ev) {
                return FoldTimelineOutput {
                    timeline: existing,
                    task_last_llm_round: None,
                };
            }
        }
        "compaction_request_size" => {
            if !fold_compaction_request_size(&mut entries, raw_event, task) {
                return FoldTimelineOutput {
                    timeline: existing,
                    task_last_llm_round: None,
                };
            }
        }
        "model_fallback" => {
            fold_model_fallback(
                &mut entries,
                raw_event,
                task,
                seq,
                occurred_at,
                tracked_llm_round,
            );
        }
        "error" => {
            fold_error(
                &mut entries,
                raw_event,
                task,
                seq,
                occurred_at,
                tracked_llm_round,
            );
            let identity = producer_identity(raw_event, task);
            close_open_entries(
                &mut entries,
                "failed",
                Some("error"),
                occurred_at,
                &identity,
            );
        }
        "done" => {
            let finish_reason = ev
                .get("finishReason")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default()
                .to_lowercase();
            let terminal_error = ev.get("error").is_some_and(py_truthy)
                || task
                    .as_object()
                    .and_then(|t| t.get("error"))
                    .is_some_and(py_truthy)
                || finish_reason == "error";
            if terminal_error {
                fold_error(
                    &mut entries,
                    raw_event,
                    task,
                    seq,
                    occurred_at,
                    tracked_llm_round,
                );
            }
            let terminal_aborted =
                matches!(finish_reason.as_str(), "abort" | "aborted" | "interrupted");
            let identity = producer_identity(raw_event, task);
            close_open_entries(
                &mut entries,
                if terminal_error {
                    "failed"
                } else if terminal_aborted {
                    "aborted"
                } else {
                    "succeeded"
                },
                if terminal_error {
                    Some("error")
                } else if terminal_aborted {
                    Some("warning")
                } else {
                    None
                },
                occurred_at,
                &identity,
            );
        }
        "aborted" => {
            let identity = producer_identity(raw_event, task);
            close_open_entries(
                &mut entries,
                "aborted",
                Some("warning"),
                occurred_at,
                &identity,
            );
        }
        "retry_reset" | "budget_warning" => {
            let ev_type_v = Value::String(event_type.clone());
            let det_src = ev
                .get("detail")
                .filter(|v| py_truthy(v))
                .or_else(|| ev.get("content").filter(|v| py_truthy(v)))
                .unwrap_or(&ev_type_v);
            let detail = diagnostic_text(Some(det_src), DETAIL_MAX_CHARS);
            let span_id = stable_span(
                "system",
                &[
                    task.as_object().and_then(|t| t.get("_attemptId")),
                    Some(&ev_type_v),
                    ev.get("kind"),
                    ev.get("limit"),
                ],
            );
            let rc_src = ev
                .get("kind")
                .filter(|v| py_truthy(v))
                .or_else(|| ev.get("limit").filter(|v| py_truthy(v)))
                .unwrap_or(&ev_type_v);
            let mut row = Map::new();
            row.insert(
                "id".into(),
                Value::String(entry_id(task, seq, "", raw_event)),
            );
            for (k, v) in activity_anchors(raw_event, task, tracked_llm_round) {
                row.insert(k, v);
            }
            row.insert("spanId".into(), Value::String(span_id));
            row.insert("seq".into(), Value::from(seq));
            row.insert("occurredAt".into(), Value::from(occurred_at));
            row.insert("startedAt".into(), Value::from(occurred_at));
            row.insert("endedAt".into(), Value::from(occurred_at));
            row.insert("kind".into(), Value::String("system".into()));
            row.insert(
                "status".into(),
                Value::String(
                    if event_type == "retry_reset" {
                        "waiting"
                    } else {
                        "running"
                    }
                    .into(),
                ),
            );
            row.insert("severity".into(), Value::String("warning".into()));
            row.insert("summary".into(), Value::String(detail));
            row.insert("reasonCode".into(), Value::String(text(Some(rc_src), 160)));
            append_or_update(&mut entries, row, true);
        }
        _ => {
            return FoldTimelineOutput {
                timeline: existing,
                task_last_llm_round: None,
            };
        }
    }

    dropped_count = trim_entries(&mut entries, dropped_count);
    let timeline = normalize_activity_timeline(&json!({
        "entries": entries.into_iter().map(Value::Object).collect::<Vec<_>>(),
        "droppedCount": dropped_count,
    }));
    FoldTimelineOutput {
        timeline,
        task_last_llm_round: tracked_llm_round,
    }
}

pub fn helper_dispatch(name: &str, args: &Value) -> CoreResult<Value> {
    let entries_from = |key: &str| -> Vec<Map<String, Value>> {
        args.get(key)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default()
    };
    let entries_val = |v: Vec<Map<String, Value>>| -> Value {
        Value::Array(v.into_iter().map(Value::Object).collect())
    };
    let raw_event = args.get("raw_event").unwrap_or(&Value::Null);
    let task = args.get("task").unwrap_or(&Value::Null);
    let seq = args.get("seq").and_then(Value::as_i64).unwrap_or(0);
    let now = args.get("now").and_then(Value::as_i64).unwrap_or(0);
    match name {
        "text" => {
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(180) as usize;
            Ok(Value::String(text(args.get("value"), limit)))
        }
        "safe_args" => Ok(Value::Object(safe_args(args.get("value")))),
        "diagnostic_text" => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(DETAIL_MAX_CHARS as u64) as usize;
            Ok(Value::String(diagnostic_text(args.get("value"), limit)))
        }
        "nonnegative_int" => {
            let maximum = args
                .get("maximum")
                .and_then(Value::as_i64)
                .unwrap_or(JS_MAX_SAFE_INT);
            Ok(args
                .get("value")
                .and_then(|v| nonnegative_int(v, maximum))
                .map(Value::from)
                .unwrap_or(Value::Null))
        }
        "event_time" => {
            let empty = Map::new();
            let ev = raw_event.as_object().unwrap_or(&empty);
            let fallback = args.get("fallback_ms").and_then(Value::as_i64).unwrap_or(0);
            Ok(Value::from(event_time(ev, fallback)))
        }
        "stable_span" => {
            let prefix = args.get("prefix").and_then(Value::as_str).unwrap_or("");
            let parts_arr = args
                .get("parts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let refs: Vec<Option<&Value>> = parts_arr.iter().map(Some).collect();
            Ok(Value::String(stable_span(prefix, &refs)))
        }
        "producer_identity" => Ok(Value::Object(producer_identity(raw_event, task))),
        "same_producer" => {
            let empty = Map::new();
            let l = args
                .get("left")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let r = args
                .get("right")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::Bool(same_producer(l, r)))
        }
        "entry_id" => {
            let suffix = args.get("suffix").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(entry_id(task, seq, suffix, raw_event)))
        }
        "append_or_update" => {
            let mut entries = entries_from("entries");
            let entry = args
                .get("entry")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let coalesce = args
                .get("coalesce")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            append_or_update(&mut entries, entry, coalesce);
            Ok(entries_val(entries))
        }
        "round_number" => {
            let empty = Map::new();
            let ev = raw_event.as_object().unwrap_or(&empty);
            Ok(round_number(ev).map(Value::from).unwrap_or(Value::Null))
        }
        "llm_round_anchor" => Ok(llm_round_anchor(raw_event, task, None)
            .map(Value::from)
            .unwrap_or(Value::Null)),
        "parent_request" => Ok(Value::String(parent_request(raw_event, task))),
        "activity_anchors" => Ok(Value::Object(activity_anchors(raw_event, task, None))),
        "track_llm_round" => Ok(track_llm_round(raw_event, task)
            .map(Value::from)
            .unwrap_or(Value::Null)),
        "close_open_entries" => {
            let mut entries = entries_from("entries");
            let status = args.get("status").and_then(Value::as_str).unwrap_or("");
            let severity = args.get("severity").and_then(Value::as_str);
            let ended_at = args.get("ended_at").and_then(Value::as_i64).unwrap_or(0);
            let empty = Map::new();
            let identity = args
                .get("identity")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            close_open_entries(&mut entries, status, severity, ended_at, identity);
            Ok(entries_val(entries))
        }
        "fold_model_complete" => {
            let mut entries = entries_from("entries");
            let mut ov = None;
            if raw_event.is_object() {
                fold_model_complete(&mut entries, raw_event, task, seq, now, &mut ov);
            }
            Ok(json!({"entries": entries_val(entries), "taskLastLlmRound": ov}))
        }
        "fold_tool_event" => {
            let mut entries = entries_from("entries");
            if raw_event.is_object() {
                fold_tool_event(&mut entries, raw_event, task, seq, now, None);
            }
            Ok(entries_val(entries))
        }
        "fold_compaction_event" => {
            let mut entries = entries_from("entries");
            if raw_event.is_object() {
                fold_compaction_event(&mut entries, raw_event, task, seq, now, None);
            }
            Ok(entries_val(entries))
        }
        "fold_schema_rejection" => {
            let mut entries = entries_from("entries");
            if raw_event.is_object() {
                fold_schema_rejection(&mut entries, raw_event, task, seq, now, None);
            }
            Ok(entries_val(entries))
        }
        "fold_model_fallback" => {
            let mut entries = entries_from("entries");
            if raw_event.is_object() {
                fold_model_fallback(&mut entries, raw_event, task, seq, now, None);
            }
            Ok(entries_val(entries))
        }
        "fold_error" => {
            let mut entries = entries_from("entries");
            if raw_event.is_object() {
                fold_error(&mut entries, raw_event, task, seq, now, None);
            }
            Ok(entries_val(entries))
        }
        other => Err(CoreError::value(format!(
            "unknown timeline helper: {other}"
        ))),
    }
}
