//! Dispatch stream/chat settlement metadata, network-error classification,
//! capability grouping, warm-key hold decisions, quota recovery scheduling,
//! and attempt-timing sanitization.
//!
//! Pure-Rust authority for shared dispatch policies across:
//!   - `lib/llm_dispatch/_api_stream.py`
//!   - `lib/llm_dispatch/_api_stream_state.py`
//!   - `lib/llm_dispatch/_api_chat.py`
//!   - `lib/llm_dispatch/_api_multi.py`
//!   - `lib/llm_dispatch/_attempt_timing.py`
//!   - `lib/llm_dispatch/_quota_recovery.py`
//!   - `lib/llm_dispatch/ephemeral.py`

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::config::default_slot_configs_map;
use crate::outage::{backoff_delay, is_unusable_stream_state};

/// True only for provider-signalled `finish_reason='network_error'` with zero actionable output.
pub fn provider_reported_network_failure(msg: &Value, finish: &str) -> bool {
    if finish != "network_error" {
        return false;
    }
    let Some(obj) = msg.as_object() else {
        return false;
    };
    if let Some(tc) = obj.get("tool_calls") {
        let non_empty = match tc {
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
            Value::String(s) => !s.is_empty(),
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
            Value::Null => false,
        };
        if non_empty {
            return false;
        }
    }
    if let Some(content) = obj.get("content") {
        match content {
            Value::String(s) if !s.trim().is_empty() => return false,
            Value::Array(arr)
                if arr.iter().any(|part| match part {
                    Value::Null => false,
                    Value::String(s) => !s.trim().is_empty(),
                    other => !other.to_string().trim().is_empty(),
                }) =>
            {
                return false;
            }
            _ => {}
        }
    }
    true
}

/// Group `slots_info` rows by capability (`_api_multi.py::_group_by_capability`).
pub fn group_by_capability(slots_info: &[Value]) -> Value {
    let mut caps: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for s in slots_info {
        let Some(obj) = s.as_object() else {
            continue;
        };
        let key = obj.get("key").and_then(Value::as_str).unwrap_or("");
        let model = obj.get("model").and_then(Value::as_str).unwrap_or("");
        let slot_label = format!("{key}:{model}");
        let score = obj.get("score").cloned().unwrap_or(Value::Null);
        let available = obj.get("available").cloned().unwrap_or(Value::Bool(false));
        let headroom = obj.get("rpm_headroom_pct").cloned().unwrap_or(json!(0.0));
        if let Some(cap_list) = obj.get("capabilities").and_then(Value::as_array) {
            for c in cap_list.iter().filter_map(Value::as_str) {
                caps.entry(c.to_owned()).or_default().push(json!({
                    "slot": slot_label,
                    "score": score,
                    "available": available,
                    "rpm_headroom_pct": headroom,
                }));
            }
        }
    }
    let mut out = Map::new();
    for (k, v) in caps {
        out.insert(k, Value::Array(v));
    }
    Value::Object(out)
}

/// Sanitize an attempt-timing identifier label (`_attempt_timing.py::_label`).
pub fn sanitize_attempt_label(value: &str, limit: usize) -> String {
    let lower = value.to_ascii_lowercase();
    for tok in ["://", "?", "@", "bearer ", "sk-"] {
        if lower.contains(tok) {
            return String::new();
        }
    }
    value.chars().take(limit).collect()
}

/// Build the attempt-start telemetry fields (`_attempt_timing.py::AttemptObserver._start`).
pub fn policy_attempt_start(
    ordinal: i64,
    span_id: &str,
    model: &str,
    provider_id: &str,
    routing_provider_id: &str,
    key_hint: &str,
) -> Value {
    let next_ordinal = ordinal + 1;
    let eff_provider = if !routing_provider_id.is_empty() {
        routing_provider_id
    } else {
        provider_id
    };
    let kh: String = key_hint.chars().take(64).collect();
    json!({
        "ordinal": next_ordinal,
        "fields": {
            "spanId": span_id,
            "requestLevel": "provider_attempt",
            "attempt": next_ordinal,
            "attemptScope": "dispatcher",
            "model": sanitize_attempt_label(model, 160),
            "providerId": sanitize_attempt_label(eff_provider, 160),
            "keyHint": kh,
        },
    })
}

/// Finalize attempt-complete telemetry fields (`_attempt_timing.py::AttemptObserver._complete`).
#[allow(clippy::too_many_arguments)]
pub fn policy_attempt_complete(
    fields: &Map<String, Value>,
    duration_ms: i64,
    has_error: bool,
    error_type_name: &str,
    envelope_kind: &str,
    status_code: Option<i64>,
    is_verified_complete: bool,
    finish_reason: &str,
    stream_state: &str,
) -> Value {
    let mut out = fields.clone();
    out.insert("durationMs".into(), json!(duration_ms.max(0)));
    if has_error {
        let aborted = matches!(
            error_type_name,
            "AbortedError" | "CancelledError" | "GeneratorExit"
        );
        out.insert(
            "status".into(),
            json!(if aborted { "aborted" } else { "failed" }),
        );
        let ek: String = error_type_name.chars().take(160).collect();
        out.insert("errorKind".into(), json!(ek));
        if !aborted && !envelope_kind.is_empty() {
            out.insert("envelopeKind".into(), json!(envelope_kind));
        }
        if let Some(code) = status_code {
            if code > 0 && code <= 599 {
                out.insert("statusCode".into(), json!(code));
            }
        }
    } else {
        out.insert(
            "status".into(),
            json!(if is_verified_complete {
                "succeeded"
            } else {
                "failed"
            }),
        );
        out.insert(
            "finishReason".into(),
            json!(sanitize_attempt_label(finish_reason, 80)),
        );
        out.insert("streamState".into(), json!(stream_state));
    }
    Value::Object(out)
}

/// Seed `(capabilities, rpm, latency_ms, cost_per_1k)` for an ephemeral slot.
pub fn seed_ephemeral_defaults(
    model_id: &str,
    extra_configs: Option<&Map<String, Value>>,
) -> Value {
    let base = default_slot_configs_map();
    let cfg = extra_configs
        .and_then(|m| m.get(model_id))
        .or_else(|| base.get(model_id));
    let caps: Vec<String> = cfg
        .and_then(|c| c.get("caps"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_else(|| vec!["text".to_owned()]);
    let rpm = cfg
        .and_then(|c| c.get("rpm"))
        .and_then(Value::as_f64)
        .filter(|&v| v != 0.0)
        .unwrap_or(30.0);
    let latency = cfg
        .and_then(|c| c.get("latency"))
        .and_then(Value::as_f64)
        .filter(|&v| v != 0.0)
        .unwrap_or(3000.0);
    let cost = cfg
        .and_then(|c| c.get("cost"))
        .and_then(Value::as_f64)
        .filter(|&v| v != 0.0)
        .unwrap_or(0.01);
    json!({
        "capabilities": caps,
        "rpm": rpm,
        "latency": latency,
        "cost": cost,
    })
}

/// Decide whether to hold for a conversation's warm sticky key before picking.
pub fn check_warm_sticky_hold(remaining_s: f64, budget_ms: f64, max_ms: f64) -> Value {
    let budget_s = budget_ms / 1000.0;
    let ceiling_s = max_ms / 1000.0;
    if remaining_s > 0.0 && remaining_s <= ceiling_s {
        let wait_s = (remaining_s + 0.05).min(ceiling_s);
        let kind = if remaining_s <= budget_s {
            "short 429 cooldown"
        } else {
            "contention on sole warm key (escalated hold)"
        };
        json!({
            "hold": true,
            "wait_s": wait_s,
            "kind": kind,
            "ceiling_s": ceiling_s,
        })
    } else {
        json!({
            "hold": false,
            "wait_s": 0.0,
            "kind": "",
            "ceiling_s": ceiling_s,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StreamSettlementInput {
    pub raw_stream_state: String,
    pub missing_done: bool,
    pub latency_ms: f64,
    pub ttft_ms: Option<f64>,
    pub completed_at_unix_ns: i64,
    pub attempt_started_ns: Option<i64>,
    pub hard_attempts: i64,
    pub count_429: i64,
    pub queue_wait_ms: f64,
    pub route_selection_ms: f64,
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Compute stream settlement health verdict and timing fields for `usage['_dispatch']`.
pub fn compute_stream_settlement(inp: &StreamSettlementInput) -> Value {
    let verified_complete =
        inp.raw_stream_state.is_empty() || inp.raw_stream_state == "provider_finished";
    let client_aborted = inp.raw_stream_state == "client_aborted";
    let health_action = if verified_complete {
        "record_success"
    } else if client_aborted {
        "release"
    } else {
        "premature_close"
    };
    let unusable_label = if health_action == "premature_close" {
        is_unusable_stream_state(&inp.raw_stream_state, inp.missing_done)
    } else {
        None
    };

    let latency_ms = inp.latency_ms.max(0.0);
    let mut ttft_ms = inp.ttft_ms.filter(|t| t.is_finite() && *t >= 0.0);
    let mut ttft_measurement = if ttft_ms.is_some() {
        "dispatcher_attempt_to_first_output_callback"
    } else {
        "unobserved_stream"
    };
    if ttft_ms.is_none() && !verified_complete {
        ttft_ms = Some(latency_ms);
        ttft_measurement = "unobserved_stream_upper_bound";
    }

    let stream_started_at_unix_ns =
        inp.completed_at_unix_ns - (latency_ms * 1_000_000.0).round() as i64;
    let first_content_at_unix_ns =
        ttft_ms.map(|t| inp.completed_at_unix_ns - ((latency_ms - t) * 1_000_000.0).round() as i64);

    json!({
        "verified_complete": verified_complete,
        "client_aborted": client_aborted,
        "health_action": health_action,
        "unusable_label": unusable_label,
        "latency_ms_rounded": latency_ms.round() as i64,
        "ttft_ms_rounded": ttft_ms.map(round3),
        "ttft_measurement": ttft_measurement,
        "stream_started_at_unix_ns": stream_started_at_unix_ns,
        "first_content_at_unix_ns": first_content_at_unix_ns,
        "stream_completed_at_unix_ns": inp.completed_at_unix_ns,
        "attempt": inp.hard_attempts + 1,
        "429_retries": inp.count_429,
        "queue_wait_ms": round3(inp.queue_wait_ms),
        "route_selection_ms": round3(inp.route_selection_ms),
    })
}

/// Compute quota recovery rejection hold parameters (`_quota_recovery.py::QuotaRecovery.reject`).
pub fn compute_quota_recovery_reject(
    now: f64,
    seconds: f64,
    billing: bool,
    subscription: bool,
    previous_retry_at: Option<f64>,
    previous_step: Option<usize>,
    previous_provider_named: bool,
) -> Value {
    let mut provider_named = seconds.is_finite() && seconds > 0.0;
    let step = match (previous_retry_at, previous_step) {
        (Some(prev_ra), Some(prev_step)) if prev_ra > now => prev_step,
        (_, Some(prev_step)) => prev_step + 1,
        _ => 0,
    };
    let mut retry_at = now
        + if provider_named {
            seconds
        } else {
            backoff_delay(step)
        };
    if let Some(prev_ra) = previous_retry_at {
        if prev_ra > now && (!provider_named || (previous_provider_named && prev_ra > retry_at)) {
            retry_at = prev_ra;
            provider_named = previous_provider_named;
        }
    }
    let action = if billing || subscription {
        "recharge"
    } else {
        ""
    };
    let reason = if billing || subscription {
        "quota"
    } else {
        "rate_limit"
    };
    json!({
        "retry_at": retry_at,
        "step": step,
        "provider_named": provider_named,
        "action": action,
        "reason": reason,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuotaWaitingSlotInput {
    pub index: usize,
    pub model: String,
    pub provider: String,
    pub cooldown_until: f64,
    pub holds: Vec<QuotaHoldView>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuotaHoldView {
    pub retry_at: f64,
    pub step: usize,
    pub provider_named: bool,
    pub action: String,
    pub reason: String,
}

/// Choose the earliest recoverable hold across candidate slots (`QuotaRecovery.waiting`).
pub fn compute_quota_recovery_waiting(slots: &[QuotaWaitingSlotInput], now: f64) -> Value {
    let mut best: Option<(f64, Value)> = None;
    for slot in slots {
        if slot.holds.is_empty() {
            continue;
        }
        let hold = slot
            .holds
            .iter()
            .max_by(|a, b| {
                a.retry_at
                    .total_cmp(&b.retry_at)
                    .then_with(|| a.provider_named.cmp(&b.provider_named))
            })
            .unwrap();
        let mut retry_at = hold.retry_at.max(slot.cooldown_until);
        if retry_at <= now {
            retry_at = now + backoff_delay(hold.step);
        }
        let named = hold.provider_named && retry_at == hold.retry_at;
        let seconds = retry_at - now;
        let decision = json!({
            "slot_index": slot.index,
            "seconds": seconds,
            "provider_named": named,
            "model": slot.model,
            "provider": slot.provider,
            "action": hold.action,
            "reason": hold.reason,
            "reset_at": if named { Value::from(hold.retry_at) } else { Value::Null },
        });
        if best.as_ref().is_none_or(|(s, _)| seconds < *s) {
            best = Some((seconds, decision));
        }
    }
    best.map(|(_, v)| v).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_reported_network_failure_checks_empty_content_and_tools() {
        assert!(provider_reported_network_failure(
            &json!({"content": ""}),
            "network_error"
        ));
        assert!(!provider_reported_network_failure(
            &json!({"content": "hi"}),
            "network_error"
        ));
        assert!(!provider_reported_network_failure(
            &json!({"tool_calls": [1]}),
            "network_error"
        ));
        assert!(!provider_reported_network_failure(
            &json!({"content": ""}),
            "stop"
        ));
    }

    #[test]
    fn sanitize_attempt_label_rejects_urls_and_secrets() {
        assert_eq!(
            sanitize_attempt_label("claude-opus-5", 160),
            "claude-opus-5"
        );
        assert_eq!(sanitize_attempt_label("https://secret.host", 160), "");
        assert_eq!(sanitize_attempt_label("sk-12345", 160), "");
    }

    #[test]
    fn stream_settlement_computes_upper_bound_on_premature_close() {
        let out = compute_stream_settlement(&StreamSettlementInput {
            raw_stream_state: "premature_close".into(),
            missing_done: true,
            latency_ms: 420.5,
            ttft_ms: None,
            completed_at_unix_ns: 1_000_000_000_000,
            attempt_started_ns: None,
            hard_attempts: 0,
            count_429: 2,
            queue_wait_ms: 12.3456,
            route_selection_ms: 1.2345,
        });
        assert_eq!(out["health_action"], json!("premature_close"));
        assert_eq!(out["unusable_label"], json!("premature_close"));
        assert_eq!(out["ttft_ms_rounded"], json!(420.5));
        assert_eq!(
            out["ttft_measurement"],
            json!("unobserved_stream_upper_bound")
        );
    }
}
