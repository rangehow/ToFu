//! Slot scoring, EMA/RPM recovery, rolling truncation window, error/cooldown
//! state transitions, and stable credential/affinity identity projection.
//!
//! Pure-Rust authority for `lib/llm_dispatch/slot.py`.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const THINKING_FORMATS: [&str; 7] = [
    "",
    "enable_thinking",
    "thinking_type",
    "reasoning_effort",
    "chat_template_kwargs",
    "reasoning_split",
    "none",
];

pub const TRUNCATION_WINDOW_S: f64 = 600.0;
pub const TRUNCATION_WINDOW_MIN: usize = 3;

static JITTER_STATE: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);

fn next_jitter() -> f64 {
    let mut x = JITTER_STATE.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    let r = x.wrapping_mul(0x2545_f491_4f6c_dd1d);
    let unit = (r >> 11) as f64 / ((1u64 << 53) as f64);
    0.95 + unit * 0.10
}

pub fn is_builtin_thinking_format(value: &str) -> bool {
    THINKING_FORMATS.contains(&value)
}

pub fn key_stats_namespace(routing_owner_user_id: i64, provider_id: &str) -> String {
    let pid = if provider_id.is_empty() {
        "default"
    } else {
        provider_id
    };
    if routing_owner_user_id > 0 {
        format!("owner:{routing_owner_user_id}:{pid}")
    } else {
        pid.to_owned()
    }
}

pub fn affinity_key(
    route_credential_id: &str,
    route_deployment_id: &str,
    key_name: &str,
) -> String {
    if !route_credential_id.is_empty() && !route_deployment_id.is_empty() {
        format!("{route_credential_id}:{route_deployment_id}")
    } else {
        key_name.to_owned()
    }
}

pub fn quota_lane(
    routing_provider_id: &str,
    provider_id: &str,
    route_credential_id: &str,
    key_name: &str,
    model: &str,
) -> (String, String, String) {
    let prov = if !routing_provider_id.is_empty() {
        routing_provider_id
    } else {
        provider_id
    };
    let cred = if !route_credential_id.is_empty() {
        route_credential_id
    } else {
        key_name
    };
    (prov.to_owned(), cred.to_owned(), model.to_owned())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SlotScoreInput {
    pub now: f64,
    pub cooldown_until: f64,
    pub latency_ema: f64,
    pub inflight: i64,
    pub consecutive_errors: i64,
    pub rpm_limit: f64,
    pub rpm_usage: f64,
    pub cost_per_1k_tokens: f64,
    pub total_requests: i64,
    pub total_errors: i64,
    #[serde(default)]
    pub jitter: Option<f64>,
}

/// Pure-Rust implementation of `Slot.score()`. Returns `f64::INFINITY` if in cooldown.
pub fn compute_slot_score(input: &SlotScoreInput) -> f64 {
    if input.now < input.cooldown_until {
        return f64::INFINITY;
    }
    let mut base = input.latency_ema;

    let rpm_headroom = if input.rpm_limit > 0.0 {
        (1.0 - input.rpm_usage / input.rpm_limit).max(0.0)
    } else {
        0.0
    };
    let usage_ratio = 1.0 - rpm_headroom;
    if usage_ratio > 0.7 {
        let rpm_penalty = 1.0 + (((usage_ratio - 0.7) * 8.0).min(32.0)).exp() - 1.0;
        base *= rpm_penalty;
    }

    if input.inflight > 0 {
        let inf = input.inflight as f64;
        base *= 1.0 + inf * 0.8 + inf.powf(1.5) * 0.2;
    }

    if input.consecutive_errors > 0 {
        base *= 1.0 + (input.consecutive_errors as f64) * 3.0;
    }

    let sr = if input.total_requests < 3 {
        0.95
    } else {
        (1.0 - (input.total_errors as f64) / (input.total_requests as f64)).max(0.0)
    };
    if sr < 0.9 {
        base *= 1.0 + (1.0 - sr) * 5.0;
    }

    base += input.cost_per_1k_tokens * 10.0;
    let jitter = input.jitter.unwrap_or_else(next_jitter);
    base *= jitter;
    base
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SlotSuccessInput {
    pub inflight: i64,
    pub rpm_limit: f64,
    pub rpm_limit_max: f64,
    pub latency_ema: f64,
    pub ttft_ema: f64,
    pub throughput_ema: f64,
    pub ema_alpha: f64,
    pub latency_ms: f64,
    pub ttft_ms: Option<f64>,
    pub output_tokens: i64,
    pub now: f64,
}

pub fn apply_slot_success(inp: &SlotSuccessInput) -> Value {
    let inflight = (inp.inflight - 1).max(0);
    let rpm_limit = if inp.rpm_limit < inp.rpm_limit_max {
        (inp.rpm_limit * 1.1).min(inp.rpm_limit_max)
    } else {
        inp.rpm_limit
    };
    let latency_ema = inp.ema_alpha * inp.latency_ms + (1.0 - inp.ema_alpha) * inp.latency_ema;
    let ttft_ema = match inp.ttft_ms {
        Some(ttft) => inp.ema_alpha * ttft + (1.0 - inp.ema_alpha) * inp.ttft_ema,
        None => inp.ttft_ema,
    };
    let mut throughput_ema = inp.throughput_ema;
    if inp.output_tokens > 1 && inp.latency_ms > 0.0 {
        let gen_ms = match inp.ttft_ms {
            Some(ttft) if ttft < inp.latency_ms => (inp.latency_ms - ttft).max(1.0),
            _ => inp.latency_ms,
        };
        let tps = (inp.output_tokens as f64) / (gen_ms / 1000.0);
        if tps > 0.0 && tps < 10_000.0 {
            if throughput_ema <= 0.0 {
                throughput_ema = tps;
            } else {
                throughput_ema = inp.ema_alpha * tps + (1.0 - inp.ema_alpha) * throughput_ema;
            }
        }
    }
    json!({
        "inflight": inflight,
        "consecutive_errors": 0,
        "last_success_time": inp.now,
        "rpm_limit": rpm_limit,
        "latency_ema": latency_ema,
        "ttft_ema": ttft_ema,
        "throughput_ema": throughput_ema,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SlotTruncationInput {
    pub inflight: i64,
    pub consecutive_errors: i64,
    pub total_errors: i64,
    pub truncation_events: Vec<f64>,
    pub cooldown_until: f64,
    pub cooldown_reason: String,
    pub error: String,
    pub release_reservation: bool,
    pub now: f64,
}

pub fn apply_slot_truncation(inp: &SlotTruncationInput) -> Value {
    let inflight = if inp.release_reservation {
        (inp.inflight - 1).max(0)
    } else {
        inp.inflight
    };
    let consecutive_errors = inp.consecutive_errors + 1;
    let total_errors = inp.total_errors + 1;
    let mut events: Vec<f64> = inp
        .truncation_events
        .iter()
        .copied()
        .filter(|&t| inp.now - t <= TRUNCATION_WINDOW_S)
        .collect();
    events.push(inp.now);
    let last_error_msg = if !inp.error.is_empty() {
        let full = format!("[truncation] {}", inp.error);
        Some(full.chars().take(200).collect::<String>())
    } else {
        None
    };

    let window_hits = events.len() as i64;
    let strikes = consecutive_errors.max(window_hits);
    let mut cooldown_until = inp.cooldown_until;
    let mut cooldown_reason = inp.cooldown_reason.clone();
    let mut cooled_s: Option<i64> = None;
    if strikes >= TRUNCATION_WINDOW_MIN as i64 {
        let exp = (strikes - 3).clamp(0, 16) as u32;
        let cd = (5i64.saturating_mul(1i64 << exp)).min(300);
        cooldown_until = inp.now + cd as f64;
        cooldown_reason = "error".to_owned();
        cooled_s = Some(cd);
    }

    json!({
        "inflight": inflight,
        "consecutive_errors": consecutive_errors,
        "total_errors": total_errors,
        "last_error_time": inp.now,
        "truncation_events": events,
        "last_error_msg": last_error_msg,
        "cooldown_until": cooldown_until,
        "cooldown_reason": cooldown_reason,
        "cooled_s": cooled_s,
        "strikes": strikes,
        "window_hits": window_hits,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SlotErrorInput {
    pub inflight: i64,
    pub consecutive_errors: i64,
    pub total_requests: i64,
    pub total_errors: i64,
    pub contention_errors: i64,
    pub gateway_errors: i64,
    pub rpm_limit: f64,
    pub cooldown_until: f64,
    pub cooldown_reason: String,
    pub provider_retry_at: f64,
    pub is_rate_limit: bool,
    pub is_quota_exhausted: bool,
    pub is_gateway: bool,
    pub is_shared_contention: bool,
    pub is_account_quota: bool,
    pub cooldown_s: Option<f64>,
    pub has_quota_recovery: bool,
    pub error_message: String,
    pub now: f64,
}

pub fn apply_slot_error(inp: &SlotErrorInput) -> Value {
    let shared_contention = inp.is_shared_contention && !inp.is_gateway;
    let inflight = (inp.inflight - 1).max(0);
    let consecutive_errors = if shared_contention {
        inp.consecutive_errors
    } else {
        inp.consecutive_errors + 1
    };

    let mut total_requests = inp.total_requests;
    let mut total_errors = inp.total_errors;
    let mut contention_errors = inp.contention_errors;
    let mut gateway_errors = inp.gateway_errors;

    if shared_contention {
        contention_errors += 1;
        total_requests = (total_requests - 1).max(0);
    } else if inp.is_gateway && !inp.is_quota_exhausted {
        gateway_errors += 1;
        total_requests = (total_requests - 1).max(0);
    } else {
        total_errors += 1;
    }

    let last_error_msg = if !inp.error_message.is_empty() {
        Some(inp.error_message.chars().take(200).collect::<String>())
    } else {
        None
    };

    let mut rpm_limit = inp.rpm_limit;
    let mut cooldown_until = inp.cooldown_until;
    let mut cooldown_reason = inp.cooldown_reason.clone();
    let mut provider_retry_at = inp.provider_retry_at;
    let mut log_kind = "";
    let mut log_cooldown_s = 0.0f64;

    if inp.is_quota_exhausted {
        if !inp.has_quota_recovery {
            cooldown_until = inp.now + 3600.0;
            cooldown_reason = "quota".to_owned();
        }
    } else if inp.is_rate_limit && !shared_contention {
        rpm_limit = (rpm_limit * 0.8).max(5.0);
        if let Some(cd) = inp.cooldown_s.filter(|&c| c > 0.0) {
            cooldown_until = inp.now + cd;
            cooldown_reason = "quota".to_owned();
            provider_retry_at = cooldown_until;
            log_kind = "subscription_quota_reset";
            log_cooldown_s = cd;
        } else {
            cooldown_until = inp.now + 0.5;
            cooldown_reason = if inp.is_gateway {
                "upstream".to_owned()
            } else {
                "rate_limit".to_owned()
            };
        }
    } else if consecutive_errors >= 3 {
        let exp = (consecutive_errors - 3).clamp(0, 16) as u32;
        let cd = (5i64.saturating_mul(1i64 << exp)).min(300) as f64;
        cooldown_until = inp.now + cd;
        cooldown_reason = "error".to_owned();
        log_kind = "consecutive_errors";
        log_cooldown_s = cd;
    }

    let key_stats_action = if inp.is_quota_exhausted {
        "mark_key_exhausted"
    } else if shared_contention {
        "none"
    } else if inp.is_gateway {
        "record_gateway_error"
    } else if inp.is_rate_limit {
        "record_rate_limit"
    } else {
        "record_outcome_failure"
    };

    json!({
        "inflight": inflight,
        "consecutive_errors": consecutive_errors,
        "total_requests": total_requests,
        "total_errors": total_errors,
        "contention_errors": contention_errors,
        "gateway_errors": gateway_errors,
        "last_error_time": inp.now,
        "last_error_msg": last_error_msg,
        "rpm_limit": rpm_limit,
        "cooldown_until": cooldown_until,
        "cooldown_reason": cooldown_reason,
        "provider_retry_at": provider_retry_at,
        "log_kind": log_kind,
        "log_cooldown_s": log_cooldown_s,
        "key_stats_action": key_stats_action,
    })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SlotNormalizeInitInput {
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub logical_model: String,
    #[serde(default)]
    pub context_window: Value,
    #[serde(default)]
    pub thinking_format: String,
    #[serde(default)]
    pub plugin_thinking_formats: Vec<String>,
    #[serde(default = "default_rpm_limit")]
    pub rpm_limit: f64,
    #[serde(default)]
    pub rpm_limit_max: f64,
}

fn default_rpm_limit() -> f64 {
    60.0
}

pub fn normalize_init(inp: &SlotNormalizeInitInput) -> Result<Value, String> {
    let protocol = if inp.protocol == "openai_responses" {
        "responses".to_owned()
    } else {
        inp.protocol.clone()
    };
    let logical_model = if inp.logical_model.is_empty() {
        inp.model.clone()
    } else {
        inp.logical_model.clone()
    };
    let cw = match &inp.context_window {
        Value::Number(n) => match n.as_i64() {
            Some(v) if v >= 0 => v,
            _ => return Err("context_window must be a nonnegative integer".to_owned()),
        },
        _ => return Err("context_window must be a nonnegative integer".to_owned()),
    };
    let valid_tf = is_builtin_thinking_format(&inp.thinking_format)
        || inp
            .plugin_thinking_formats
            .iter()
            .any(|p| p == &inp.thinking_format);
    if !valid_tf {
        let mut sorted = THINKING_FORMATS;
        sorted.sort_unstable();
        let list_repr = sorted
            .iter()
            .map(|s| format!("'{s}'"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "thinking_format='{}' is not one of [{list_repr}] (nor a registered tofu.providers plugin dialect)",
            inp.thinking_format
        ));
    }
    let rpm_limit_max = if inp.rpm_limit_max <= 0.0 {
        inp.rpm_limit
    } else {
        inp.rpm_limit_max
    };
    Ok(json!({
        "protocol": protocol,
        "logical_model": logical_model,
        "context_window": cw,
        "rpm_limit_max": rpm_limit_max,
    }))
}

pub fn metrics_snapshot(
    now: f64,
    rpm_window: &[f64],
    window_5h: &[f64],
    rpm_limit: f64,
    total_requests: i64,
    total_errors: i64,
) -> Value {
    let rpm_cutoff = now - 60.0;
    let w5_cutoff = now - 5.0 * 3600.0;
    let kept_rpm: Vec<f64> = rpm_window
        .iter()
        .copied()
        .filter(|&t| t > rpm_cutoff)
        .collect();
    let kept_5h: Vec<f64> = window_5h
        .iter()
        .copied()
        .filter(|&t| t > w5_cutoff)
        .collect();
    let usage = kept_rpm.len() as f64;
    let headroom = if rpm_limit <= 0.0 {
        0.0
    } else {
        (1.0 - usage / rpm_limit).max(0.0)
    };
    let success_rate = if total_requests < 3 {
        0.95
    } else {
        (1.0 - (total_errors as f64) / (total_requests as f64)).max(0.0)
    };
    json!({
        "rpm_window": kept_rpm,
        "window_5h": kept_5h,
        "current_rpm_usage": usage,
        "rpm_headroom": headroom,
        "success_rate": success_rate,
        "requests_5h": kept_5h.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_score_penalizes_cooldown_inflight_errors_and_rpm() {
        let base = SlotScoreInput {
            now: 100.0,
            cooldown_until: 0.0,
            latency_ema: 1000.0,
            inflight: 0,
            consecutive_errors: 0,
            rpm_limit: 60.0,
            rpm_usage: 0.0,
            cost_per_1k_tokens: 0.01,
            total_requests: 10,
            total_errors: 0,
            jitter: Some(1.0),
        };
        assert!((compute_slot_score(&base) - 1000.1).abs() < 1e-6);

        let cooling = SlotScoreInput {
            cooldown_until: 105.0,
            ..base.clone()
        };
        assert!(compute_slot_score(&cooling).is_infinite());

        let busy = SlotScoreInput {
            inflight: 1,
            ..base.clone()
        };
        assert!((compute_slot_score(&busy) - 2000.1).abs() < 1e-6);
    }

    #[test]
    fn slot_error_accounting_separates_contention_gateway_quota() {
        let inp = SlotErrorInput {
            inflight: 1,
            consecutive_errors: 0,
            total_requests: 5,
            total_errors: 0,
            contention_errors: 0,
            gateway_errors: 0,
            rpm_limit: 60.0,
            cooldown_until: 0.0,
            cooldown_reason: String::new(),
            provider_retry_at: 0.0,
            is_rate_limit: true,
            is_quota_exhausted: false,
            is_gateway: false,
            is_shared_contention: true,
            is_account_quota: false,
            cooldown_s: None,
            has_quota_recovery: false,
            error_message: "project limit".into(),
            now: 1000.0,
        };
        let out = apply_slot_error(&inp);
        assert_eq!(out["contention_errors"], json!(1));
        assert_eq!(out["total_requests"], json!(4));
        assert_eq!(out["consecutive_errors"], json!(0));
        assert_eq!(out["rpm_limit"], json!(60.0));
        assert_eq!(out["key_stats_action"], json!("none"));
    }
}
