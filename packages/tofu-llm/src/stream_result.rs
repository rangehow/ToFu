//! Typed semantic stream result helpers, gateway-limit text detection, and
//! legacy usage/evidence projection (`lib/llm/stream_result.py`).

use serde_json::{json, Map, Value};

use crate::rpc::RpcError;

pub const MAX_EVIDENCE_DIAGNOSTICS: usize = 4;
pub const MAX_EVIDENCE_DIAGNOSTIC_CHARS: usize = 240;

const EVIDENCE_NUMERIC_FIELDS: &[&str] = &[
    "request_elapsed_ms",
    "transport_byte_count",
    "sse_event_count",
    "reasoning_chars",
    "reasoning_chunks",
    "content_chars",
    "content_chunks",
    "tool_call_count",
    "tool_argument_chars",
    "tool_argument_chunks",
    "malformed_frame_count",
    "semantic_idle_timeout_ms",
    "last_semantic_progress_age_ms",
    "last_transport_activity_age_ms",
];

pub const GATEWAY_LIMIT_MAX_CHARS: usize = 120;
pub const GATEWAY_LIMIT_PHRASES: &[&str] = &[
    "当前小时请求过于频繁",
    "请求过于频繁",
    "rate limit exceeded",
    "too many requests",
    "请求频率过高",
    "已达到 rate limit",
    "quota exceeded",
    "超出频率限制",
];

const EVIDENCE_PROJECTED_USAGE_KEYS: &[&str] = &[
    "_semantic_progress_timeout",
    "_no_actionable_timeout",
    "_semantic_idle_timeout_ms",
    "_no_actionable_timeout_s",
    "_semantic_progress_idle_ms",
    "_no_actionable_stall_elapsed_s",
    "_no_actionable_request_elapsed_s",
    "_no_actionable_reasoning_chars",
    "_no_actionable_reasoning_chunks",
    "_malformed_stream",
    "_malformed_frames",
    "_missing_done",
    "_missing_finish_reason",
    "_stream_anomaly",
    "_empty_stop",
    "_tool_calls_void",
    "_gateway_limit_response",
];

pub fn is_gateway_limit_response(
    content: Option<&str>,
    finish_reason: Option<&str>,
    tool_call_count: i64,
) -> bool {
    if finish_reason != Some("stop") || tool_call_count != 0 {
        return false;
    }
    let text = content.unwrap_or("").trim();
    if text.is_empty() || text.chars().count() > GATEWAY_LIMIT_MAX_CHARS {
        return false;
    }
    let lowered = text.to_lowercase();
    GATEWAY_LIMIT_PHRASES
        .iter()
        .any(|p| lowered.contains(p) || text.contains(p))
}

fn nonneg_int(values: &Map<String, Value>, key: &str, fallback: i64) -> i64 {
    match values.get(key) {
        None | Some(Value::Null) => fallback.max(0),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i.max(0)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    (f as i64).max(0)
                } else {
                    fallback.max(0)
                }
            } else {
                fallback.max(0)
            }
        }
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(fallback).max(0),
        _ => fallback.max(0),
    }
}

fn seconds_to_ms(values: &Map<String, Value>, key: &str) -> i64 {
    let secs = match values.get(key) {
        None | Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    if !secs.is_finite() {
        return 0;
    }
    ((secs * 1000.0).round() as i64).max(0)
}

fn truthy(values: &Map<String, Value>, key: &str) -> bool {
    match values.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

pub fn state_from_legacy_usage(finish_reason: Option<&str>, usage: Option<&Value>) -> String {
    let empty = Map::new();
    let values = usage.and_then(Value::as_object).unwrap_or(&empty);
    let raw_state = values
        .get("_stream_state")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .or_else(|| {
            values
                .get("streamState")
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        });
    if let Some(rs) = raw_state {
        let s = match rs {
            Value::String(st) => st.clone(),
            other => other.to_string(),
        };
        return match s.as_str() {
            "provider_finished"
            | "client_aborted"
            | "premature_close"
            | "malformed_stream"
            | "semantic_progress_timeout"
            | "no_actionable_output"
            | "empty_response"
            | "tool_payload_missing"
            | "gateway_limit_response"
            | "unknown" => s,
            _ => "unknown".to_owned(),
        };
    }
    if truthy(values, "_semantic_progress_timeout") {
        return "semantic_progress_timeout".to_owned();
    }
    if truthy(values, "_no_actionable_timeout") {
        return "no_actionable_output".to_owned();
    }
    if truthy(values, "_malformed_stream") || truthy(values, "_malformed_frames") {
        return "malformed_stream".to_owned();
    }
    if truthy(values, "_tool_calls_void") {
        return "tool_payload_missing".to_owned();
    }
    if truthy(values, "_empty_stop") {
        return "empty_response".to_owned();
    }
    if truthy(values, "_missing_finish_reason") || truthy(values, "_stream_anomaly") {
        return "premature_close".to_owned();
    }
    match finish_reason {
        Some("premature_close" | "abnormal_stop") => "premature_close".to_owned(),
        Some("aborted" | "interrupted") => "client_aborted".to_owned(),
        None | Some("" | "error" | "timeout") => "unknown".to_owned(),
        Some(_) => "provider_finished".to_owned(),
    }
}

pub fn legacy_evidence(
    state: &str,
    usage: Option<&Value>,
    saw_done: bool,
    saw_finish_reason: bool,
    malformed_frame_count: i64,
) -> Value {
    let empty = Map::new();
    let values = usage.and_then(Value::as_object).unwrap_or(&empty);
    let elapsed_ms = nonneg_int(values, "stream_elapsed_ms", 0);
    let semantic_timeout = truthy(values, "_semantic_progress_timeout")
        || truthy(values, "_no_actionable_timeout")
        || matches!(state, "semantic_progress_timeout" | "no_actionable_output");
    let stall_age_ms = nonneg_int(
        values,
        "_semantic_progress_idle_ms",
        seconds_to_ms(values, "_no_actionable_stall_elapsed_s"),
    );
    let raw_tool_cause = values.get("_tool_calls_void");
    let tool_cause = match raw_tool_cause.and_then(Value::as_str) {
        Some("gateway_no_payload") => "gateway_no_payload",
        Some("filtered") => "filtered",
        _ if truthy(values, "_tool_calls_void") => "gateway_no_payload",
        _ => "",
    };
    let sse_events = nonneg_int(
        values,
        "_sse_events_received",
        nonneg_int(values, "_chunks_received", 0),
    );
    let reasoning_chars = nonneg_int(
        values,
        "_reasoning_chars",
        nonneg_int(values, "_no_actionable_reasoning_chars", 0),
    );
    let reasoning_chunks = nonneg_int(
        values,
        "_reasoning_chunks",
        nonneg_int(values, "_no_actionable_reasoning_chunks", 0),
    );
    let idle_timeout_ms = nonneg_int(
        values,
        "_semantic_idle_timeout_ms",
        seconds_to_ms(values, "_no_actionable_timeout_s"),
    );
    json!({
        "request_elapsed_ms": elapsed_ms,
        "response_headers_seen": truthy(values, "_response_headers_seen"),
        "transport_byte_count": nonneg_int(values, "_transport_bytes_received", 0),
        "sse_event_count": sse_events,
        "reasoning_chars": reasoning_chars,
        "reasoning_chunks": reasoning_chunks,
        "content_chars": nonneg_int(values, "_content_chars", 0),
        "content_chunks": nonneg_int(values, "_content_chunks", 0),
        "tool_call_count": nonneg_int(values, "_valid_tool_calls", 0),
        "tool_argument_chars": nonneg_int(values, "_tool_argument_chars", 0),
        "tool_argument_chunks": nonneg_int(values, "_tool_argument_chunks", 0),
        "provider_finish_seen": saw_finish_reason,
        "done_seen": saw_done,
        "malformed_frame_count": malformed_frame_count.max(0),
        "semantic_progress_timeout": semantic_timeout,
        "semantic_idle_timeout_ms": idle_timeout_ms,
        "empty_response": truthy(values, "_empty_stop") || state == "empty_response",
        "tool_payload_missing": truthy(values, "_tool_calls_void") || state == "tool_payload_missing",
        "tool_payload_missing_cause": tool_cause,
        "client_aborted": state == "client_aborted",
        "last_semantic_progress_age_ms": stall_age_ms,
        "last_transport_activity_age_ms": nonneg_int(values, "_transport_idle_ms", 0),
        "diagnostics": [],
    })
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

pub fn project_legacy_stream_usage(
    usage: Option<&Value>,
    state: &str,
    evidence: &Map<String, Value>,
) -> Map<String, Value> {
    project_legacy_stream_usage_with_terminal(usage, state, evidence, None, false)
}

pub fn project_legacy_stream_usage_with_terminal(
    usage: Option<&Value>,
    state: &str,
    evidence: &Map<String, Value>,
    provider_finish_reason: Option<&str>,
    include_terminal: bool,
) -> Map<String, Value> {
    let mut values = usage
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for &k in EVIDENCE_PROJECTED_USAGE_KEYS {
        values.remove(k);
    }
    let get_i = |k: &str| evidence.get(k).and_then(Value::as_i64).unwrap_or(0);
    let get_b = |k: &str| evidence.get(k).and_then(Value::as_bool).unwrap_or(false);
    let get_s = |k: &str| evidence.get(k).and_then(Value::as_str).unwrap_or("");

    let done_seen = get_b("done_seen");
    let sse_events = get_i("sse_event_count");
    let chunks_received = (sse_events - if done_seen { 1 } else { 0 }).max(0);

    values.insert("_stream_state".into(), Value::String(state.to_owned()));
    values.insert(
        "stream_elapsed_ms".into(),
        json!(get_i("request_elapsed_ms")),
    );
    values.insert(
        "_response_headers_seen".into(),
        Value::Bool(get_b("response_headers_seen")),
    );
    values.insert(
        "_transport_bytes_received".into(),
        json!(get_i("transport_byte_count")),
    );
    values.insert("_sse_events_received".into(), json!(sse_events));
    values.insert("_chunks_received".into(), json!(chunks_received));
    values.insert("_reasoning_chars".into(), json!(get_i("reasoning_chars")));
    values.insert("_reasoning_chunks".into(), json!(get_i("reasoning_chunks")));
    values.insert("_content_chars".into(), json!(get_i("content_chars")));
    values.insert("_content_chunks".into(), json!(get_i("content_chunks")));
    values.insert("_valid_tool_calls".into(), json!(get_i("tool_call_count")));
    values.insert(
        "_tool_argument_chars".into(),
        json!(get_i("tool_argument_chars")),
    );
    values.insert(
        "_tool_argument_chunks".into(),
        json!(get_i("tool_argument_chunks")),
    );
    values.insert(
        "_transport_idle_ms".into(),
        json!(get_i("last_transport_activity_age_ms")),
    );

    if get_b("semantic_progress_timeout") {
        if state == "semantic_progress_timeout" {
            values.insert("_semantic_progress_timeout".into(), Value::Bool(true));
            values.insert("_no_actionable_timeout".into(), Value::Bool(true));
        }
        let stall_ms = get_i("last_semantic_progress_age_ms");
        let idle_ms = get_i("semantic_idle_timeout_ms");
        let elapsed_ms = get_i("request_elapsed_ms");
        values.insert("_semantic_progress_idle_ms".into(), json!(stall_ms));
        values.insert("_semantic_idle_timeout_ms".into(), json!(idle_ms));
        values.insert(
            "_no_actionable_timeout_s".into(),
            json!(round3(idle_ms as f64 / 1000.0)),
        );
        if state == "no_actionable_output" {
            values.insert("_no_actionable_timeout".into(), Value::Bool(true));
        }
        values.insert(
            "_no_actionable_stall_elapsed_s".into(),
            json!(round3(stall_ms as f64 / 1000.0)),
        );
        values.insert(
            "_no_actionable_request_elapsed_s".into(),
            json!(round3(elapsed_ms as f64 / 1000.0)),
        );
        values.insert(
            "_no_actionable_reasoning_chars".into(),
            json!(get_i("reasoning_chars")),
        );
        values.insert(
            "_no_actionable_reasoning_chunks".into(),
            json!(get_i("reasoning_chunks")),
        );
    }

    let malformed = get_i("malformed_frame_count");
    if malformed > 0 {
        values.insert("_malformed_stream".into(), Value::Bool(true));
        values.insert("_malformed_frames".into(), json!(malformed));
    }
    if state != "client_aborted" {
        if !done_seen {
            values.insert("_missing_done".into(), Value::Bool(true));
        }
        if !get_b("provider_finish_seen") {
            values.insert("_missing_finish_reason".into(), Value::Bool(true));
        }
    }
    if state == "empty_response" {
        values.insert("_empty_stop".into(), Value::Bool(true));
    }
    if state == "tool_payload_missing" {
        let cause = get_s("tool_payload_missing_cause");
        values.insert(
            "_tool_calls_void".into(),
            Value::String(if cause.is_empty() {
                "gateway_no_payload".to_owned()
            } else {
                cause.to_owned()
            }),
        );
    }
    if !matches!(state, "provider_finished" | "client_aborted") {
        values.insert("_stream_anomaly".into(), Value::Bool(true));
    }
    if include_terminal {
        values.insert(
            "_stream_terminal".into(),
            json!({
                "state": state,
                "provider_finish_reason": provider_finish_reason,
                "finish_seen": get_b("provider_finish_seen"),
                "done_seen": done_seen,
                "malformed_frames": malformed,
                "transport_bytes": get_i("transport_byte_count"),
                "sse_events": sse_events,
                "content_chars": get_i("content_chars"),
                "reasoning_chars": get_i("reasoning_chars"),
                "tool_calls": get_i("tool_call_count"),
                "tool_argument_chars": get_i("tool_argument_chars"),
            }),
        );
    }
    values
}

/// Validate `ProviderStreamEvidence` fields with exact `ValueError` messages.
pub fn validate_evidence(evidence: &Map<String, Value>) -> Result<Value, RpcError> {
    for &field_name in EVIDENCE_NUMERIC_FIELDS {
        if let Some(val) = evidence.get(field_name) {
            let neg = match val {
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        i < 0
                    } else if let Some(f) = n.as_f64() {
                        f < 0.0
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if neg {
                return Err(RpcError::new(
                    "ValueError",
                    format!("{field_name} must be non-negative"),
                ));
            }
        }
    }
    if let Some(diags) = evidence.get("diagnostics") {
        let Some(arr) = diags.as_array() else {
            return Err(RpcError::new(
                "ValueError",
                "stream evidence diagnostic is invalid or too long",
            ));
        };
        if arr.len() > MAX_EVIDENCE_DIAGNOSTICS {
            return Err(RpcError::new(
                "ValueError",
                "stream evidence diagnostics exceed bound",
            ));
        }
        for item in arr {
            let Some(s) = item.as_str() else {
                return Err(RpcError::new(
                    "ValueError",
                    "stream evidence diagnostic is invalid or too long",
                ));
            };
            if s.chars().count() > MAX_EVIDENCE_DIAGNOSTIC_CHARS {
                return Err(RpcError::new(
                    "ValueError",
                    "stream evidence diagnostic is invalid or too long",
                ));
            }
        }
    }
    let cause = evidence
        .get("tool_payload_missing_cause")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(cause, "" | "gateway_no_payload" | "filtered") {
        return Err(RpcError::new(
            "ValueError",
            "invalid tool payload missing cause",
        ));
    }
    Ok(json!({"valid": true}))
}

/// Validate `ProviderStreamResult` invariants, synthesizing legacy evidence when absent.
pub fn validate_result(
    state: &str,
    usage: Option<&Value>,
    provider_finish_reason: Option<&str>,
    saw_done: bool,
    saw_finish_reason: bool,
    malformed_frame_count: i64,
    evidence: Option<&Map<String, Value>>,
) -> Result<Value, RpcError> {
    if malformed_frame_count < 0 {
        return Err(RpcError::new(
            "ValueError",
            "malformed_frame_count must be non-negative",
        ));
    }
    let ev_map: Map<String, Value> = match evidence {
        Some(m) => m.clone(),
        None => match legacy_evidence(
            state,
            usage,
            saw_done,
            saw_finish_reason,
            malformed_frame_count,
        ) {
            Value::Object(m) => m,
            _ => Map::new(),
        },
    };
    validate_evidence(&ev_map)?;

    let ev_done = ev_map
        .get("done_seen")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ev_finish = ev_map
        .get("provider_finish_seen")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ev_malformed = ev_map
        .get("malformed_frame_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ev_semantic_timeout = ev_map
        .get("semantic_progress_timeout")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if ev_done != saw_done {
        return Err(RpcError::new(
            "ValueError",
            "evidence.done_seen and saw_done must agree",
        ));
    }
    if ev_finish != saw_finish_reason {
        return Err(RpcError::new(
            "ValueError",
            "evidence.provider_finish_seen and saw_finish_reason must agree",
        ));
    }
    if ev_malformed != malformed_frame_count {
        return Err(RpcError::new(
            "ValueError",
            "evidence malformed count and malformed_frame_count must agree",
        ));
    }
    let has_provider_finish = provider_finish_reason.is_some_and(|s| !s.is_empty());
    if saw_finish_reason != has_provider_finish {
        return Err(RpcError::new(
            "ValueError",
            "saw_finish_reason and provider_finish_reason must agree",
        ));
    }
    if state == "provider_finished" && !saw_finish_reason {
        return Err(RpcError::new(
            "ValueError",
            "provider_finished requires an observed provider finish frame",
        ));
    }
    if state == "malformed_stream" && malformed_frame_count < 1 {
        return Err(RpcError::new(
            "ValueError",
            "malformed_stream requires at least one malformed frame",
        ));
    }
    if state == "premature_close" && saw_finish_reason {
        return Err(RpcError::new(
            "ValueError",
            "premature_close cannot carry an observed provider finish frame",
        ));
    }
    if matches!(state, "empty_response" | "tool_payload_missing") && !saw_finish_reason {
        return Err(RpcError::new(
            "ValueError",
            format!("{state} requires an observed provider finish frame"),
        ));
    }
    if matches!(state, "semantic_progress_timeout" | "no_actionable_output") && !ev_semantic_timeout
    {
        return Err(RpcError::new(
            "ValueError",
            format!("{state} requires matching typed evidence"),
        ));
    }
    Ok(json!({
        "valid": true,
        "evidence": Value::Object(ev_map),
    }))
}

/// Build full `ProviderStreamResult` fields from a legacy `(message, finish_reason, usage)` triple.
pub fn from_legacy(
    message: Option<&Value>,
    finish_reason: Option<&str>,
    usage: Option<&Value>,
) -> Value {
    let state = state_from_legacy_usage(finish_reason, usage);
    let mut values_opt: Option<Map<String, Value>> = usage.and_then(Value::as_object).cloned();
    let missing_finish = values_opt
        .as_ref()
        .is_some_and(|m| truthy(m, "_missing_finish_reason"));
    let fr_non_empty = finish_reason.filter(|s| !s.is_empty());
    let saw_finish = fr_non_empty.is_some()
        && !matches!(
            fr_non_empty,
            Some(
                "premature_close"
                    | "abnormal_stop"
                    | "aborted"
                    | "interrupted"
                    | "error"
                    | "timeout"
            )
        )
        && !matches!(
            state.as_str(),
            "premature_close"
                | "client_aborted"
                | "semantic_progress_timeout"
                | "no_actionable_output"
                | "unknown"
        )
        && !missing_finish;

    let raw_malformed = values_opt.as_ref().and_then(|m| m.get("_malformed_frames"));
    let mut malformed_frame_count: i64 = match raw_malformed {
        None | Some(Value::Null) => 0,
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
            .unwrap_or(0)
            .max(0),
        Some(Value::String(s)) => match s.trim().parse::<i64>() {
            Ok(v) => v.max(0),
            Err(_) => i64::from(!s.is_empty()),
        },
        Some(other) => {
            let is_t = match other {
                Value::Array(a) => !a.is_empty(),
                Value::Object(m) => !m.is_empty(),
                _ => false,
            };
            i64::from(is_t)
        }
    };
    if state == "malformed_stream" {
        malformed_frame_count = malformed_frame_count.max(1);
    }
    if let Some(ref mut vals) = values_opt {
        vals.insert("_stream_state".to_owned(), Value::String(state.clone()));
    }
    let saw_done = values_opt
        .as_ref()
        .is_some_and(|m| !m.is_empty() && !truthy(m, "_missing_done"));
    let usage_val = values_opt.map(Value::Object);
    let evidence = legacy_evidence(
        &state,
        usage_val.as_ref(),
        saw_done,
        saw_finish,
        malformed_frame_count,
    );
    let resolved_msg = match message {
        Some(Value::Object(m)) if !m.is_empty() => Value::Object(m.clone()),
        Some(v) if !v.is_null() && !matches!(v, Value::Object(m) if m.is_empty()) => v.clone(),
        _ => json!({"role": "assistant", "content": ""}),
    };
    let compat_finish = fr_non_empty.unwrap_or("stop").to_owned();
    let provider_finish = if saw_finish {
        fr_non_empty.map(ToOwned::to_owned)
    } else {
        None
    };
    json!({
        "message": resolved_msg,
        "compatibility_finish_reason": compat_finish,
        "usage": usage_val,
        "state": state,
        "provider_finish_reason": provider_finish,
        "saw_done": saw_done,
        "saw_finish_reason": saw_finish,
        "malformed_frame_count": malformed_frame_count,
        "evidence": evidence,
    })
}
