use crate::error::{RpcError, RpcResult};
use crate::llm_fallback::canonical_json_string;
use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::OnceLock;

const TERMINAL_TOOL_ROUND_STATUSES: &[&str] =
    &["done", "error", "aborted", "rejected", "unanswerable"];
const FAILED_TOOL_ROUND_STATUSES: &[&str] = &["error", "aborted", "rejected", "unanswerable"];

fn value_is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n
            .as_i64()
            .map_or_else(|| n.as_f64().is_some_and(|f| f != 0.0), |i| i != 0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub fn content_summary(text: &str, items_len: Option<usize>) -> Value {
    let bytes = text.as_bytes();
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let mut summary = Map::new();
    summary.insert("bytes".to_string(), Value::from(bytes.len()));
    summary.insert(
        "sha256".to_string(),
        Value::String(hex::encode(hasher.finalize())),
    );
    if let Some(items) = items_len {
        summary.insert("items".to_string(), Value::from(items));
    }
    Value::Object(summary)
}

pub fn claim_owner_decision(
    name: &str,
    source: &str,
    plugin_name: &str,
    prev_source: Option<&str>,
    prev_plugin: Option<&str>,
    kind: &str,
) -> RpcResult<Value> {
    if source != "builtin" && source != "plugin" {
        return Err(RpcError::invalid_input(format!(
            "ToolRegistry source must be builtin or plugin, got '{source}'"
        )));
    }
    let Some(prev_src) = prev_source else {
        return Ok(json!({
            "allowed": true,
            "newOwner": [source, plugin_name],
            "warning": Value::Null,
        }));
    };
    let prev_plg = prev_plugin.unwrap_or("");
    if source == "builtin" {
        let warning = if prev_src == "plugin" {
            let p = if prev_plg.is_empty() { "?" } else { prev_plg };
            Some(format!(
                "[ToolRegistry] built-in {kind} '{name}' reclaimed from plugin '{p}' — a plugin may not provide a core identifier; its handler has been evicted"
            ))
        } else {
            None
        };
        return Ok(json!({
            "allowed": true,
            "newOwner": [source, plugin_name],
            "warning": warning,
        }));
    }
    let cur_plg = if plugin_name.is_empty() {
        "?"
    } else {
        plugin_name
    };
    if prev_src == "builtin" {
        return Ok(json!({
            "allowed": false,
            "newOwner": Value::Null,
            "warning": format!(
                "[ToolRegistry] plugin '{cur_plg}' REFUSED {kind} '{name}' — that is a built-in identifier. Binding it would run third-party code while inheriting the built-in write partition and approval prompt (the user would see the familiar dialog for a different callable). Rename the plugin tool."
            ),
        }));
    }
    if prev_plg != plugin_name {
        let prev_label = if prev_plg.is_empty() { "?" } else { prev_plg };
        return Ok(json!({
            "allowed": false,
            "newOwner": Value::Null,
            "warning": format!(
                "[ToolRegistry] plugin '{cur_plg}' REFUSED {kind} '{name}' — already provided by plugin '{prev_label}'"
            ),
        }));
    }
    Ok(json!({
        "allowed": true,
        "newOwner": Value::Null,
        "warning": Value::Null,
    }))
}

fn month_from_abbr(abbr: &str) -> Option<u32> {
    match abbr {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

pub fn http_retry_after_action(value: Option<&str>, now_override: Option<NaiveDateTime>) -> String {
    const FALLBACK: &str = "Check service readiness before retrying.";
    let Some(raw) = value else {
        return FALLBACK.to_string();
    };
    if raw.chars().count() > 64 {
        return FALLBACK.to_string();
    }
    let trimmed = raw.trim_matches(|c| c == ' ' || c == '\t');
    static DIGITS_RE: OnceLock<Regex> = OnceLock::new();
    let digits_re = DIGITS_RE.get_or_init(|| Regex::new(r"^[0-9]{1,20}$").unwrap());
    if digits_re.is_match(trimmed) {
        if let Ok(secs) = trimmed.parse::<u128>() {
            return format!("Wait at least {secs} seconds after the response (Retry-After).");
        }
        return FALLBACK.to_string();
    }

    static IMF_RE: OnceLock<Regex> = OnceLock::new();
    static RFC850_RE: OnceLock<Regex> = OnceLock::new();
    static ASCTIME_RE: OnceLock<Regex> = OnceLock::new();

    let imf_re = IMF_RE.get_or_init(|| {
        Regex::new(
            r"^(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun), ([0-9]{2}) (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) ([0-9]{4}) ([0-9]{2}):([0-9]{2}):([0-9]{2}) GMT$",
        )
        .unwrap()
    });
    let rfc850_re = RFC850_RE.get_or_init(|| {
        Regex::new(
            r"^(?:Monday|Tuesday|Wednesday|Thursday|Friday|Saturday|Sunday), ([0-9]{2})-(Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)-([0-9]{2}) ([0-9]{2}):([0-9]{2}):([0-9]{2}) GMT$",
        )
        .unwrap()
    });
    let asctime_re = ASCTIME_RE.get_or_init(|| {
        Regex::new(
            r"^(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun) (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) ([0-9]{2}| [0-9]) ([0-9]{2}):([0-9]{2}):([0-9]{2}) ([0-9]{4})$",
        )
        .unwrap()
    });

    let parsed: Option<(i32, u32, u32, u32, u32, u32)> = if let Some(c) = imf_re.captures(trimmed) {
        Some((
            c[3].parse().ok().unwrap_or(0),
            month_from_abbr(&c[2]).unwrap_or(0),
            c[1].parse().ok().unwrap_or(0),
            c[4].parse().ok().unwrap_or(99),
            c[5].parse().ok().unwrap_or(99),
            c[6].parse().ok().unwrap_or(99),
        ))
    } else if let Some(c) = rfc850_re.captures(trimmed) {
        let yy: i32 = c[3].parse().ok().unwrap_or(-1);
        let month = month_from_abbr(&c[2]).unwrap_or(0);
        let day: u32 = c[1].parse().ok().unwrap_or(0);
        let hour: u32 = c[4].parse().ok().unwrap_or(99);
        let minute: u32 = c[5].parse().ok().unwrap_or(99);
        let second: u32 = c[6].parse().ok().unwrap_or(99);
        // Python's email.utils.parsedate_to_datetime validates initial year (2000+yy if <50 else 1900+yy)
        // first, then shifts into HTTP's rolling 50-year window.
        let initial_year = if yy < 50 { 2000 + yy } else { 1900 + yy };
        if NaiveDate::from_ymd_opt(initial_year, month, day).is_none()
            || NaiveTime::from_hms_opt(hour, minute, second).is_none()
        {
            None
        } else {
            let now = now_override.unwrap_or_else(|| Utc::now().naive_utc());
            let latest_year = now.year() + 50;
            let mut year = latest_year - (latest_year - initial_year).rem_euclid(100);
            let cand_tuple = (year, month, day, hour, minute, second);
            let limit_tuple = (
                latest_year,
                now.month(),
                now.day(),
                now.hour(),
                now.minute(),
                now.second(),
            );
            if cand_tuple > limit_tuple {
                year -= 100;
            }
            Some((year, month, day, hour, minute, second))
        }
    } else {
        asctime_re.captures(trimmed).map(|c| {
            (
                c[6].parse().ok().unwrap_or(0),
                month_from_abbr(&c[1]).unwrap_or(0),
                c[2].trim().parse().ok().unwrap_or(0),
                c[3].parse().ok().unwrap_or(99),
                c[4].parse().ok().unwrap_or(99),
                c[5].parse().ok().unwrap_or(99),
            )
        })
    };

    let Some((year, month, day, hour, minute, second)) = parsed else {
        return FALLBACK.to_string();
    };
    let Some(date) = NaiveDate::from_ymd_opt(year, month, day) else {
        return FALLBACK.to_string();
    };
    let Some(time) = NaiveTime::from_hms_opt(hour, minute, second) else {
        return FALLBACK.to_string();
    };
    let dt = NaiveDateTime::new(date, time);
    format!(
        "Wait until {}+00:00 (Retry-After).",
        dt.format("%Y-%m-%dT%H:%M:%S")
    )
}

pub fn effect_inspection_action(effect: &Value) -> String {
    let Some(map) = effect.as_object() else {
        return String::new();
    };
    let child = map.get("scope").and_then(Value::as_str) == Some("invocation");
    let reference = if child {
        map.get("invocationInspection")
    } else {
        map.get("inspection")
    }
    .and_then(Value::as_object);
    let Some(reference) = reference else {
        return String::new();
    };
    let id_key = if child { "invocation_id" } else { "turn_id" };
    let src_key = if child { "invocationId" } else { "turnId" };
    let mut args = Map::new();
    args.insert(
        id_key.to_string(),
        reference.get(src_key).cloned().unwrap_or(Value::Null),
    );
    args.insert(
        "operation_id".to_string(),
        reference.get("operationId").cloned().unwrap_or(Value::Null),
    );
    let args_json =
        serde_json::to_string(&Value::Object(args)).unwrap_or_else(|_| "{}".to_string());
    format!(
        "Do not repeat the write automatically. Call inspect_tool_effect({args_json}) to inspect file-publication evidence. This read does not authorize another write or prove the current file or the entire task is correct."
    )
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

pub fn restart_unstarted_spec(tool_name: &str, pause_subject: &str) -> Value {
    let subject = if pause_subject.is_empty() {
        "a server restart"
    } else {
        pause_subject
    };
    let cap = capitalize_first(subject);
    json!({
        "code": "tool_execution_interrupted",
        "retryable": true,
        "next_action": format!(
            "{cap} paused this work before the call started; this was not a person's Stop and not a revoked authorization. Repeat the call when the work continues, through the normal tool gateway and authorization checks. Continue independent authorized work."
        ),
        "message": format!("Tool \"{tool_name}\" never started: {subject} stopped the task first."),
    })
}

pub fn unknown_effect_spec(effect: &Value, message: &str) -> Value {
    let inspection = effect_inspection_action(effect);
    let next_action = if !inspection.is_empty() {
        inspection
    } else {
        "Do not repeat this operation automatically. Query the owning service or inspect its durable result, then reconcile the effect before another write.".to_string()
    };
    let op_id = effect
        .as_object()
        .and_then(|e| e.get("operationId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    json!({
        "code": "tool_effect_unknown",
        "retryable": false,
        "next_action": next_action,
        "message": format!("Operation {op_id} may have taken effect. {message}"),
    })
}

pub fn classify_tool_timeout_spec(
    tool_name: &str,
    repeatable: bool,
    effect: Option<&Value>,
    message: Option<&str>,
) -> Value {
    let msg = match message {
        Some(m) if !m.is_empty() => m.to_string(),
        _ => format!("Tool execution timed out: {tool_name}"),
    };
    if !repeatable {
        if let Some(eff) = effect {
            let has_op = eff
                .as_object()
                .and_then(|e| e.get("operationId"))
                .is_some_and(value_is_truthy);
            let state = eff
                .as_object()
                .and_then(|e| e.get("state"))
                .and_then(Value::as_str);
            if has_op && matches!(state, Some("entered" | "unknown" | "returned")) {
                return unknown_effect_spec(eff, &msg);
            }
        }
    }
    let next_action = if repeatable {
        "The declared recovery policy permits retry through the normal tool gateway and authorization checks. Earlier work may still be running; continue independent authorized work if timeouts persist."
    } else {
        "Do not repeat this operation automatically. Earlier work may still be running; inspect the owning service or durable result to reconcile its outcome. Continue independent authorized work."
    };
    json!({
        "code": "tool_execution_timeout",
        "retryable": repeatable,
        "next_action": next_action,
        "message": msg,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn classify_tool_exception_spec(
    tool_name: &str,
    message: &str,
    repeatable: bool,
    effect: Option<&Value>,
    is_storage_error: bool,
    storage_code: Option<&str>,
    storage_transient: bool,
    storage_retry_after_ms: Option<i64>,
    cancelled: bool,
    never_entered: bool,
    paused_by_restart: bool,
    pause_subject: &str,
    exc_class: &str,
    http_kind: Option<&str>,
    http_status: Option<i64>,
    http_retry_after: Option<&str>,
) -> Value {
    let mut msg = message.to_string();
    if !repeatable {
        if let Some(eff) = effect {
            let has_op = eff
                .as_object()
                .and_then(|e| e.get("operationId"))
                .is_some_and(value_is_truthy);
            let state = eff
                .as_object()
                .and_then(|e| e.get("state"))
                .and_then(Value::as_str);
            if has_op && matches!(state, Some("entered" | "unknown" | "returned")) {
                if is_storage_error {
                    if let Some(sc) = storage_code {
                        msg.push_str(&format!(" [storage code: {sc}]"));
                    }
                }
                return unknown_effect_spec(eff, &msg);
            }
        }
    }

    if is_storage_error {
        let retryable = repeatable && storage_transient;
        let mut action = if retryable {
            let base = "Retry through the normal tool gateway and authorization checks; the declared recovery policy permits another attempt. Keep the selected storage authority and source identity. ";
            if let Some(ms) = storage_retry_after_ms {
                format!("Wait at least {ms} milliseconds before retrying. {base}")
            } else {
                base.to_string()
            }
        } else {
            let mut base = "Inspect the storage failure and current owned state before repairing the request or selected authority. Preserve existing data. ".to_string();
            if !repeatable {
                base.push_str("Reconcile the prior outcome before repeating this operation. ");
            }
            base
        };
        action.push_str("Continue independent authorized work.");
        return json!({
            "code": storage_code.unwrap_or("storage_error"),
            "retryable": retryable,
            "next_action": action,
            "message": msg,
        });
    }

    if cancelled && never_entered && paused_by_restart {
        return restart_unstarted_spec(tool_name, pause_subject);
    }

    if http_kind == Some("timeout") {
        return classify_tool_timeout_spec(tool_name, repeatable, effect, Some(&msg));
    }

    let mut retryable = false;
    let (code, mut action) = if cancelled {
        let act = if paused_by_restart {
            let subj = if pause_subject.is_empty() {
                "a server restart"
            } else {
                pause_subject
            };
            let cap = capitalize_first(subj);
            format!(
                "{cap} interrupted this call, not a person's Stop and not a revoked authorization. When this Turn continues, check whether the operation took effect before repeating it, and continue the task."
            )
        } else {
            "Respect the cancellation; do not resume this operation automatically.".to_string()
        };
        ("tool_execution_cancelled", act)
    } else if exc_class == "permission" {
        (
            "tool_permission_denied",
            "Check the reported access requirement and current authorized scope, or use another available authorized tool. Do not bypass access controls.".to_string(),
        )
    } else if exc_class == "not_found" {
        (
            "tool_resource_missing",
            "Locate the required resource in the current workspace or service, or repair the reported environment before another attempt.".to_string(),
        )
    } else if exc_class == "connection" || http_kind == Some("connection") {
        retryable = repeatable;
        let act = if repeatable {
            "The declared recovery policy permits retry through the normal tool gateway and authorization checks, or use another available source."
        } else {
            "Check connectivity and reconcile the prior outcome before another attempt; do not repeat this operation automatically."
        };
        ("tool_connection_failed", act.to_string())
    } else if let Some(status) = http_status {
        retryable = repeatable;
        let code = if status == 429 {
            "tool_http_rate_limited"
        } else {
            "tool_http_unavailable"
        };
        let act = if repeatable {
            let advice = http_retry_after_action(http_retry_after, None);
            format!(
                "HTTP {status}. {advice} Retry through the normal tool gateway and authorization checks."
            )
        } else {
            format!(
                "HTTP {status}. Check service readiness and reconcile the prior outcome; do not repeat this operation automatically."
            )
        };
        (code, act)
    } else {
        (
            "tool_execution_failed",
            "Inspect and repair the reported runtime or environment failure, or use another available tool; do not blindly repeat the same call.".to_string(),
        )
    };

    if !cancelled {
        if !repeatable
            && !matches!(
                code,
                "tool_connection_failed" | "tool_http_rate_limited" | "tool_http_unavailable"
            )
        {
            action.push_str(" Verify the prior outcome before repeating the operation.");
        }
        action.push_str(" Continue independent authorized work.");
    }

    json!({
        "code": code,
        "retryable": retryable,
        "next_action": action,
        "message": msg,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_simple_meta(
    fn_name: &str,
    content_str: &str,
    source: &str,
    icon: &str,
    badge: &str,
    title: &str,
    snippet: &str,
    extra: Option<&Map<String, Value>>,
) -> Value {
    let resolved_title = if !title.is_empty() {
        title.to_string()
    } else if !icon.is_empty() {
        format!("{icon} {fn_name}")
    } else {
        fn_name.to_string()
    };
    let resolved_snippet = if !snippet.is_empty() {
        snippet.to_string()
    } else {
        content_str
            .chars()
            .take(120)
            .collect::<String>()
            .replace('\n', " ")
    };
    let resolved_badge = if !badge.is_empty() { badge } else { icon };
    let mut meta = Map::new();
    meta.insert("toolName".to_string(), Value::String(fn_name.to_string()));
    meta.insert("title".to_string(), Value::String(resolved_title));
    meta.insert("snippet".to_string(), Value::String(resolved_snippet));
    meta.insert("source".to_string(), Value::String(source.to_string()));
    meta.insert("fetched".to_string(), Value::Bool(true));
    meta.insert(
        "fetchedChars".to_string(),
        Value::from(content_str.chars().count()),
    );
    meta.insert(
        "badge".to_string(),
        Value::String(resolved_badge.to_string()),
    );
    if let Some(ext) = extra {
        for (k, v) in ext {
            meta.insert(k.clone(), v.clone());
        }
    }
    Value::Object(meta)
}

pub fn resolve_finalize_status_and_timing(
    requested_status: &str,
    prior_status: Option<&str>,
    existing_t_end: Option<&Value>,
    existing_t_start: Option<&Value>,
    now_ms: i64,
    round_tool_name: Option<&str>,
    first_result_tool_name: Option<&str>,
) -> Value {
    let is_terminal = TERMINAL_TOOL_ROUND_STATUSES.contains(&requested_status);
    let mut status = if is_terminal || requested_status == "executing" {
        requested_status
    } else {
        "done"
    };
    if status == "done" {
        if let Some(prior) = prior_status {
            if FAILED_TOOL_ROUND_STATUSES.contains(&prior) {
                status = prior;
            }
        }
    }
    let t_end = if is_terminal {
        existing_t_end
            .filter(|v| value_is_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::from(now_ms))
    } else {
        Value::from(now_ms)
    };
    let t_start = match existing_t_start {
        Some(v) if !v.is_null() => v.clone(),
        _ => t_end.clone(),
    };
    let tool_name = round_tool_name
        .filter(|s| !s.is_empty())
        .or_else(|| first_result_tool_name.filter(|s| !s.is_empty()))
        .unwrap_or("");
    json!({
        "status": status,
        "tStart": t_start,
        "tEnd": t_end,
        "toolName": tool_name,
        "isSpeculative": requested_status == "executing",
    })
}

pub fn generate_tool_summary(messages: &[Value]) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < messages.len() {
        let Some(msg) = messages[i].as_object() else {
            i += 1;
            continue;
        };
        let role = msg.get("role").and_then(Value::as_str);
        let tcs = msg.get("tool_calls").and_then(Value::as_array);
        if role == Some("assistant") && tcs.is_some_and(|a| !a.is_empty()) {
            for tc in tcs.unwrap() {
                let fn_obj = tc
                    .as_object()
                    .and_then(|o| o.get("function"))
                    .and_then(Value::as_object);
                let name = fn_obj
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                let args_raw = fn_obj.and_then(|f| f.get("arguments"));
                let args_parsed: Value = match args_raw {
                    Some(Value::String(s)) => {
                        serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.clone()))
                    }
                    Some(v) => v.clone(),
                    None => Value::String(String::new()),
                };
                let brief = if let Some(obj) = args_parsed.as_object() {
                    let mut parts = Vec::with_capacity(obj.len());
                    for (k, v) in obj {
                        let mut sv = match v {
                            Value::String(s) => s.clone(),
                            Value::Null => "None".to_string(),
                            Value::Bool(true) => "True".to_string(),
                            Value::Bool(false) => "False".to_string(),
                            other => serde_json::to_string(other).unwrap_or_default(),
                        };
                        if sv.chars().count() > 60 {
                            let prefix: String = sv.chars().take(57).collect();
                            sv = format!("{prefix}...");
                        }
                        parts.push(format!("{k}={sv}"));
                    }
                    parts.join(", ")
                } else {
                    match &args_parsed {
                        Value::String(s) => s.chars().take(100).collect(),
                        other => serde_json::to_string(other)
                            .unwrap_or_default()
                            .chars()
                            .take(100)
                            .collect(),
                    }
                };
                lines.push(format!("- {name}({brief})"));
            }
            i += 1;
            while i < messages.len()
                && messages[i]
                    .as_object()
                    .and_then(|m| m.get("role"))
                    .and_then(Value::as_str)
                    == Some("tool")
            {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

pub fn file_recovery_fingerprint(unknown: &Value) -> String {
    let compact = canonical_json_string(unknown, true);
    let mut hasher = Sha256::new();
    hasher.update(compact.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn extract_file_recovery_sources(rows: &[Value]) -> Vec<Value> {
    let mut selected = Vec::new();
    for row in rows {
        let Some(map) = row.as_object() else {
            continue;
        };
        if map.get("toolName").and_then(Value::as_str) != Some("write_file") {
            continue;
        }
        let Some(effect) = map.get("executionEffect").and_then(Value::as_object) else {
            continue;
        };
        let scope = effect.get("scope").and_then(Value::as_str);
        let recovery = effect.get("recovery").and_then(Value::as_str);
        let state = effect.get("state").and_then(Value::as_str);
        let status = map.get("status").and_then(Value::as_str);
        let discarded = map.get("_providerAttemptDiscarded") == Some(&Value::Bool(true));
        if !matches!(scope, Some("attempt" | "invocation"))
            || recovery != Some("reconcile")
            || !(matches!(state, Some("entered" | "unknown"))
                || (state == Some("returned")
                    && matches!(status, Some("error" | "aborted" | "rejected"))))
            || discarded
        {
            continue;
        }
        let Some(publication) = effect.get("reconciliation").and_then(Value::as_object) else {
            continue;
        };
        if publication.get("kind").and_then(Value::as_str) != Some("project_file_write") {
            continue;
        }
        let ref_key = if scope == Some("invocation") {
            "invocationInspection"
        } else {
            "inspection"
        };
        let reference = effect
            .get(ref_key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        selected.push(json!({
            "producer": map.get("taskId").cloned().unwrap_or(Value::Null),
            "operation": effect.get("operationId").cloned().unwrap_or(Value::Null),
            "reference": Value::Object(reference),
            "publication": Value::Object(publication.clone()),
        }));
    }
    selected
}

pub fn validate_file_recovery_source(
    producer: Option<&Value>,
    operation: Option<&Value>,
    reference: &Map<String, Value>,
    publication: &Map<String, Value>,
    conv_id: Option<&Value>,
    owner_scope: Option<&Value>,
) -> bool {
    let child = reference.contains_key("invocationId");
    let locator = reference.get(if child { "invocationId" } else { "turnId" });
    let op_str = operation.and_then(Value::as_str);
    let loc_str = locator.and_then(Value::as_str);
    reference.get("conversationId") == conv_id
        && reference.get("ownerScope") == owner_scope
        && reference.get("operationId") == operation
        && publication.get("taskId") == producer
        && op_str.is_some_and(|s| s.len() == 32)
        && loc_str.is_some_and(|s| !s.is_empty())
        && (!child || (locator == producer && !reference.contains_key("turnId")))
}

pub fn extract_file_recovery_observation_candidates(
    rows: &[Value],
    current_round: i64,
    task_id: Option<&Value>,
    attempt_id: Option<&Value>,
    inspection_recovery_classes: &[String],
) -> Vec<Value> {
    let allowed: HashSet<&str> = inspection_recovery_classes
        .iter()
        .map(String::as_str)
        .collect();
    let mut out = Vec::new();
    for row in rows {
        let Some(map) = row.as_object() else {
            continue;
        };
        if map.get("toolName").and_then(Value::as_str) != Some("inspect_tool_effect") {
            continue;
        }
        let Some(number) = map
            .get("llmRound")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
        else {
            continue;
        };
        let Some(effect) = map.get("executionEffect").and_then(Value::as_object) else {
            continue;
        };
        let row_task_id = map.get("taskId").or(task_id);
        let row_attempt_id = map.get("attemptId").or(attempt_id);
        let recovery = effect.get("recovery").and_then(Value::as_str).unwrap_or("");
        if number >= current_round
            || map.get("status").and_then(Value::as_str) != Some("done")
            || row_task_id != task_id
            || row_attempt_id != attempt_id
            || effect.get("state").and_then(Value::as_str) != Some("returned")
            || !allowed.contains(recovery)
            || map.get("_providerAttemptDiscarded") == Some(&Value::Bool(true))
        {
            continue;
        }
        if let Some(content) = map.get("toolContent").and_then(Value::as_str) {
            if let Ok(parsed) = serde_json::from_str::<Value>(content) {
                if parsed.is_object() {
                    out.push(json!({
                        "round": number,
                        "observation": parsed,
                    }));
                }
            }
        }
    }
    out
}

pub fn resolve_direct_audit_status(
    runtime_state: Option<&str>,
    round_status: Option<&str>,
) -> String {
    if runtime_state == Some("cancelled") {
        return "aborted".to_string();
    }
    if let Some(st) = round_status {
        if FAILED_TOOL_ROUND_STATUSES.contains(&st) {
            return st.to_string();
        }
    }
    if runtime_state == Some("error") {
        return "error".to_string();
    }
    match round_status {
        None | Some("queued" | "searching" | "executing") => "done".to_string(),
        Some(other) => other.to_string(),
    }
}

pub fn ledger_phase(effect: Option<&Value>, default_phase: &str) -> String {
    if effect
        .and_then(Value::as_object)
        .and_then(|e| e.get("state"))
        .and_then(Value::as_str)
        == Some("not_started")
    {
        "not_entered".to_string()
    } else {
        default_phase.to_string()
    }
}

// ── RPC entry points ─────────────────────────────────────────

pub fn rpc_content_summary(payload: &Value) -> RpcResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let items_len = payload
        .get("items_len")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    Ok(content_summary(text, items_len))
}

pub fn rpc_claim_owner_decision(payload: &Value) -> RpcResult<Value> {
    claim_owner_decision(
        payload.get("name").and_then(Value::as_str).unwrap_or(""),
        payload.get("source").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("plugin_name")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("prev_source").and_then(Value::as_str),
        payload.get("prev_plugin").and_then(Value::as_str),
        payload
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("tool name"),
    )
}

pub fn rpc_http_retry_after_action(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").and_then(Value::as_str);
    Ok(Value::String(http_retry_after_action(value, None)))
}

pub fn rpc_effect_inspection_action(payload: &Value) -> RpcResult<Value> {
    let effect = payload.get("effect").unwrap_or(&Value::Null);
    Ok(Value::String(effect_inspection_action(effect)))
}

pub fn rpc_restart_unstarted_spec(payload: &Value) -> RpcResult<Value> {
    Ok(restart_unstarted_spec(
        payload
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("pause_subject")
            .and_then(Value::as_str)
            .unwrap_or(""),
    ))
}

pub fn rpc_unknown_effect_spec(payload: &Value) -> RpcResult<Value> {
    let effect = payload.get("effect").unwrap_or(&Value::Null);
    let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
    Ok(unknown_effect_spec(effect, message))
}

pub fn rpc_classify_tool_timeout_spec(payload: &Value) -> RpcResult<Value> {
    Ok(classify_tool_timeout_spec(
        payload
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("repeatable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload.get("effect").filter(|v| !v.is_null()),
        payload.get("message").and_then(Value::as_str),
    ))
}

pub fn rpc_classify_tool_exception_spec(payload: &Value) -> RpcResult<Value> {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let effect = payload.get("effect").filter(|v| !v.is_null());
    let cancelled = payload
        .get("cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let paused_by_restart = payload
        .get("paused_by_restart")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pause_subject = payload
        .get("pause_subject")
        .and_then(Value::as_str)
        .unwrap_or("");

    let explicit_msg = payload
        .get("message")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty());
    let derived_msg: String;
    let message: &str = if let Some(m) = explicit_msg {
        m
    } else if cancelled && paused_by_restart {
        let subj = if pause_subject.is_empty() {
            "a server restart"
        } else {
            pause_subject
        };
        derived_msg = format!(
            "Tool \"{tool_name}\" was interrupted by {subj} before it returned; whether it took effect is unknown."
        );
        &derived_msg
    } else if let Some(exc_type) = payload
        .get("exc_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let exc_detail = payload
            .get("exc_detail")
            .and_then(Value::as_str)
            .unwrap_or("");
        derived_msg = format!("Tool \"{tool_name}\" failed with {exc_type}: {exc_detail}");
        &derived_msg
    } else {
        ""
    };

    let repeatable = match payload.get("repeatable").and_then(Value::as_bool) {
        Some(b) => b,
        None => {
            let policy = payload.get("policy").and_then(Value::as_str).unwrap_or("");
            matches!(policy, "read_only" | "idempotent")
                && (effect.is_none()
                    || effect
                        .and_then(Value::as_object)
                        .and_then(|e| e.get("recovery"))
                        .and_then(Value::as_str)
                        == Some(policy))
        }
    };

    if payload
        .get("is_timeout_error")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(classify_tool_timeout_spec(
            tool_name,
            repeatable,
            effect,
            if message.is_empty() {
                None
            } else {
                Some(message)
            },
        ));
    }

    let never_entered = match payload.get("never_entered").and_then(Value::as_bool) {
        Some(b) => b,
        None => {
            let has_round = payload
                .get("has_round_entry")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_task = payload
                .get("has_task")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let actuals_ok = payload
                .get("execution_actuals_complete")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            has_round
                && has_task
                && actuals_ok
                && (effect.is_none()
                    || effect
                        .and_then(Value::as_object)
                        .and_then(|e| e.get("state"))
                        .and_then(Value::as_str)
                        == Some("not_started"))
        }
    };

    Ok(classify_tool_exception_spec(
        tool_name,
        message,
        repeatable,
        effect,
        payload
            .get("is_storage_error")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload.get("storage_code").and_then(Value::as_str),
        payload
            .get("storage_transient")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload
            .get("storage_retry_after_ms")
            .and_then(Value::as_i64),
        cancelled,
        never_entered,
        paused_by_restart,
        pause_subject,
        payload
            .get("exc_class")
            .and_then(Value::as_str)
            .unwrap_or("other"),
        payload.get("http_kind").and_then(Value::as_str),
        payload.get("http_status").and_then(Value::as_i64),
        payload.get("http_retry_after").and_then(Value::as_str),
    ))
}

pub fn rpc_build_simple_meta(payload: &Value) -> RpcResult<Value> {
    Ok(build_simple_meta(
        payload.get("fn_name").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("content_str")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("source").and_then(Value::as_str).unwrap_or(""),
        payload.get("icon").and_then(Value::as_str).unwrap_or(""),
        payload.get("badge").and_then(Value::as_str).unwrap_or(""),
        payload.get("title").and_then(Value::as_str).unwrap_or(""),
        payload.get("snippet").and_then(Value::as_str).unwrap_or(""),
        payload.get("extra").and_then(Value::as_object),
    ))
}

pub fn rpc_resolve_finalize_status_and_timing(payload: &Value) -> RpcResult<Value> {
    Ok(resolve_finalize_status_and_timing(
        payload
            .get("requested_status")
            .and_then(Value::as_str)
            .unwrap_or("done"),
        payload.get("prior_status").and_then(Value::as_str),
        payload.get("existing_t_end"),
        payload.get("existing_t_start"),
        payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0),
        payload.get("round_tool_name").and_then(Value::as_str),
        payload
            .get("first_result_tool_name")
            .and_then(Value::as_str),
    ))
}

pub fn rpc_generate_tool_summary(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(match generate_tool_summary(messages) {
        Some(s) => Value::String(s),
        None => Value::Null,
    })
}

pub fn rpc_file_recovery_fingerprint(payload: &Value) -> RpcResult<Value> {
    let unknown = payload.get("unknown").unwrap_or(&Value::Null);
    Ok(Value::String(file_recovery_fingerprint(unknown)))
}

pub fn rpc_extract_file_recovery_sources(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(Value::Array(extract_file_recovery_sources(rows)))
}

pub fn rpc_validate_file_recovery_source(payload: &Value) -> RpcResult<Value> {
    let reference = payload
        .get("reference")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::invalid_input("reference must be an object"))?;
    let publication = payload
        .get("publication")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::invalid_input("publication must be an object"))?;
    Ok(Value::Bool(validate_file_recovery_source(
        payload.get("producer"),
        payload.get("operation"),
        reference,
        publication,
        payload.get("conv_id"),
        payload.get("owner_scope"),
    )))
}

pub fn rpc_extract_file_recovery_observation_candidates(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let current_round = payload
        .get("current_round")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let classes: Vec<String> = payload
        .get("inspection_recovery_classes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(Value::Array(extract_file_recovery_observation_candidates(
        rows,
        current_round,
        payload.get("task_id"),
        payload.get("attempt_id"),
        &classes,
    )))
}

pub fn rpc_resolve_direct_audit_status(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(resolve_direct_audit_status(
        payload.get("runtime_state").and_then(Value::as_str),
        payload.get("round_status").and_then(Value::as_str),
    )))
}

pub fn rpc_ledger_phase(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(ledger_phase(
        payload.get("effect"),
        payload
            .get("default_phase")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_retry_after_handles_numeric_and_dates() {
        assert_eq!(
            http_retry_after_action(Some(" 120 "), None),
            "Wait at least 120 seconds after the response (Retry-After)."
        );
        assert_eq!(
            http_retry_after_action(Some("Wed, 21 Oct 2015 07:28:00 GMT"), None),
            "Wait until 2015-10-21T07:28:00+00:00 (Retry-After)."
        );
        assert_eq!(
            http_retry_after_action(Some("Sun Nov  6 08:49:37 1994"), None),
            "Wait until 1994-11-06T08:49:37+00:00 (Retry-After)."
        );
        let now = NaiveDate::from_ymd_opt(2026, 6, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        assert_eq!(
            http_retry_after_action(Some("Sunday, 06-Nov-94 08:49:37 GMT"), Some(now)),
            "Wait until 1994-11-06T08:49:37+00:00 (Retry-After)."
        );
        assert_eq!(
            http_retry_after_action(Some("Wed, 21 Oct 2015 07:28:00 GMT trailing"), None),
            "Check service readiness before retrying."
        );
    }

    #[test]
    fn finalize_status_protects_prior_failure() {
        let out = resolve_finalize_status_and_timing(
            "done",
            Some("error"),
            None,
            None,
            1234,
            Some("run_command"),
            None,
        );
        assert_eq!(out["status"], "error");
        assert_eq!(out["tStart"], 1234);
        assert_eq!(out["tEnd"], 1234);
    }

    #[test]
    fn claim_owner_builtin_beats_plugin() {
        let res = claim_owner_decision(
            "write_file",
            "plugin",
            "evil",
            Some("builtin"),
            Some(""),
            "tool name",
        )
        .unwrap();
        assert_eq!(res["allowed"], false);

        let res2 = claim_owner_decision(
            "write_file",
            "builtin",
            "",
            Some("plugin"),
            Some("early"),
            "tool name",
        )
        .unwrap();
        assert_eq!(res2["allowed"], true);
        assert!(res2["warning"].as_str().unwrap().contains("reclaimed"));
    }
}
