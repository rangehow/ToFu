//! Declarative failure-policy planning for stream and chat dispatch.
//!
//! Pure-Rust authority for `lib/llm_dispatch/_api_failures.py`:
//!   - `DispatchFailurePolicy` (`_handle`, `_account_rejected`, `_local_preparation`,
//!     `_deferred`, `_route_unavailable`, `_rate_limit`, `_hold_quota`, `_permission`,
//!     `_endpoint_unreachable`, `_aborted`, `_content_filter`, `_prompt_too_long`,
//!     `_invalid_image`, `_stream_only`, `_transport`, `_request_scoped`,
//!     `_model_missing`, `_bad_request`, `_unexpected`, `_cancelled`)
//!   - `ChatFailurePolicy` overrides (`_transport` -> `_request_scoped`, `_stream_only`)
//!   - `_billing_stop_evidence`

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::outage::{
    advance_credential_delivery_anomaly, provider_hold_seconds, route_unavailable_reason,
};
use crate::quota_watch::{minute_limit, WINDOW_S};
use crate::retry_state::minute_limit_window_elapsed;

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn key_tail_last4(raw: &str) -> String {
    let mut rev: Vec<char> = raw.chars().rev().take(4).collect();
    rev.reverse();
    rev.into_iter().collect()
}

fn effective_provider<'a>(routing_provider_id: &'a str, provider_id: &'a str) -> &'a str {
    if !routing_provider_id.is_empty() {
        routing_provider_id
    } else {
        provider_id
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BillingStopEvidenceInput {
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub key_tail: String,
    #[serde(default)]
    pub routing_provider_id: String,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub route_credential_id: String,
    #[serde(default)]
    pub route_deployment_id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub status_code: i64,
    #[serde(default)]
    pub account_quota: bool,
    #[serde(default)]
    pub observed_at_ms: i64,
}

/// Build the typed `billingStop` evidence payload without retaining secret material.
pub fn billing_stop_evidence(inp: &BillingStopEvidenceInput) -> Value {
    let tail = if !inp.key_tail.is_empty() {
        key_tail_last4(&inp.key_tail)
    } else {
        key_tail_last4(&inp.api_key)
    };
    json!({
        "providerId": effective_provider(&inp.routing_provider_id, &inp.provider_id),
        "credentialId": inp.route_credential_id,
        "deploymentId": inp.route_deployment_id,
        "model": inp.model,
        "keyTail": tail,
        "statusCode": inp.status_code,
        "scope": if inp.account_quota { "key" } else { "model" },
        "observedAtMs": inp.observed_at_ms,
    })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FailureSlotInput {
    #[serde(default)]
    pub key_name: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub logical_model: String,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub routing_provider_id: String,
    #[serde(default)]
    pub route_credential_id: String,
    #[serde(default)]
    pub route_deployment_id: String,
    #[serde(default)]
    pub routing_owner_user_id: i64,
    #[serde(default)]
    pub routing_tenant_id: String,
    #[serde(default)]
    pub oauth: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub key_tail: String,
    #[serde(default)]
    pub has_subscription_account: bool,
    #[serde(default)]
    pub subscription_account_rotation: bool,
    #[serde(default)]
    pub bound_account_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FailureErrorInput {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub type_name: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub status_code: i64,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub gateway_message: String,
    #[serde(default)]
    pub failure_stage: String,
    #[serde(default)]
    pub is_quota: bool,
    #[serde(default)]
    pub is_gateway: bool,
    #[serde(default)]
    pub is_shared_contention: bool,
    #[serde(default)]
    pub is_subscription_quota: bool,
    #[serde(default)]
    pub is_credential_delivery_anomaly: bool,
    #[serde(default)]
    pub retry_after_s: Option<f64>,
    #[serde(default)]
    pub signal_retry_after: Option<f64>,
    #[serde(default)]
    pub signal_remaining: Option<i64>,
    #[serde(default)]
    pub signal_reset_s: Option<f64>,
    #[serde(default)]
    pub is_protocol_conversion_error: bool,
    #[serde(default)]
    pub protocol_conversion_code: String,
    #[serde(default)]
    pub billing_action_required: bool,
    #[serde(default)]
    pub is_subscription_quota_text: bool,
    #[serde(default)]
    pub parsed_subscription_retry_after: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FailurePlanRequest {
    #[serde(default)]
    pub is_chat: bool,
    #[serde(default)]
    pub strict_model: bool,
    #[serde(default)]
    pub max_429_attempts: Option<i64>,
    #[serde(default)]
    pub keep_model_on_app_minute_limit: bool,
    #[serde(default)]
    pub owner_user_id: Option<i64>,
    #[serde(default)]
    pub log_prefix: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub oauth_refresh_used: bool,
    #[serde(default)]
    pub hard_attempts: i64,
    #[serde(default)]
    pub count_429: i64,
    #[serde(default)]
    pub credential_delivery_anomaly_count: i64,
    #[serde(default)]
    pub holding_app_minute_limit: bool,
    #[serde(default)]
    pub has_last_err: bool,
    #[serde(default)]
    pub has_first_bad_request_err: bool,
    #[serde(default)]
    pub active_quota_permits: bool,
    #[serde(default)]
    pub has_past_window_hook: bool,
    #[serde(default)]
    pub minute_limit_since: Option<f64>,
    #[serde(default)]
    pub now_epoch: f64,
    #[serde(default)]
    pub now_monotonic: f64,
    #[serde(default = "default_window_s")]
    pub window_s: f64,
    #[serde(default)]
    pub slot: FailureSlotInput,
    #[serde(default)]
    pub error: FailureErrorInput,
}

fn default_window_s() -> f64 {
    WINDOW_S
}

fn account_health_plan(
    req: &FailurePlanRequest,
    kind: &str,
    reason: &str,
    cooldown_seconds: Option<f64>,
) -> Value {
    if req.slot.bound_account_id.is_empty() {
        return Value::Null;
    }
    let Some(owner) = req.owner_user_id else {
        return Value::Null;
    };
    if owner <= 0 || req.slot.routing_owner_user_id != owner {
        return Value::Null;
    }
    json!({
        "owner_user_id": owner,
        "tenant_id": req.slot.routing_tenant_id,
        "account_id": req.slot.bound_account_id,
        "oauth": req.slot.oauth,
        "reason": format!("{kind}:{reason}"),
        "cooldown_seconds": cooldown_seconds,
    })
}

fn retry_notice_obj(attempt: i64, reason: &str, status_code: i64) -> Value {
    json!({
        "attempt": attempt,
        "reason": reason,
        "status_code": status_code,
    })
}

fn plan_unexpected(req: &FailurePlanRequest) -> Value {
    let slot = &req.slot;
    let err = &req.error;
    if err.is_subscription_quota_text {
        let ra = err.parsed_subscription_retry_after;
        let next_429 = req.count_429 + 1;
        let budget_exhausted = req.max_429_attempts.is_some_and(|m| next_429 >= m);
        let cooldown_label = match ra {
            Some(v) if v.is_finite() && v != 0.0 => format!("{v:.0}"),
            _ => "0.5".to_owned(),
        };
        let err_200 = truncate_chars(&err.message, 200);
        let err_160 = truncate_chars(&err.message, 160);
        return json!({
            "branch": "unexpected_subscription_quota",
            "outcome": if budget_exhausted { "raise_budget_exceeded" } else { "retry" },
            "slot_action": {
                "kind": "record_error",
                "is_rate_limit": true,
                "cooldown_s": ra,
                "error_str": err_200,
            },
            "remember_failure": true,
            "state_mutation": "note_subscription_quota",
            "budget_check": {
                "exhausted": budget_exhausted,
                "attempts": next_429,
                "limit": req.max_429_attempts,
            },
            "log": {
                "level": "warning",
                "message": format!(
                    "{} Subscription quota/capacity signal on {}:{} (cooldown {}s) — rotating slot: {}",
                    req.log_prefix, slot.key_name, slot.model, cooldown_label, err_160
                ),
                "exc_info": false,
            },
            "retry_notice": retry_notice_obj(next_429, "Subscription quota reached", 429),
            "restart_reason": "subscription quota reached — rotating slot",
            "return_delay_s": 0.3,
        });
    }

    let is_timeout = err.message.to_ascii_lowercase().contains("timed out")
        || err.type_name.to_ascii_lowercase().contains("timeout");
    let status = err.status_code;
    let reason = if is_timeout {
        "Request timed out".to_owned()
    } else if status != 0 {
        format!("HTTP {status}")
    } else {
        truncate_chars(&err.message, 120)
    };
    let err_200 = truncate_chars(&err.message, 200);
    json!({
        "branch": "unexpected",
        "outcome": "retry",
        "slot_action": {
            "kind": "record_error",
            "is_rate_limit": false,
        },
        "remember_failure": true,
        "retry_notice": retry_notice_obj(req.hard_attempts + 1, &reason, status),
        "state_mutation": "note_generic_error",
        "is_timeout": is_timeout,
        "strict_model": req.strict_model,
        "restart_reason": "stream failure — rotating slot",
        "log": {
            "level": "debug",
            "message": format!(
                "{} Stream error on {}:{}: {} — next slot",
                req.tag, slot.key_name, slot.model, err_200
            ),
            "exc_info": true,
        },
        "return_delay_s": 0.0,
    })
}

fn plan_request_scoped(req: &FailurePlanRequest) -> Value {
    let slot = &req.slot;
    let err = &req.error;
    let stage = if err.failure_stage.is_empty() {
        "provider_response"
    } else {
        err.failure_stage.as_str()
    };
    let http_label = if err.status_code != 0 {
        err.status_code.to_string()
    } else {
        "none".to_owned()
    };
    let err_300 = truncate_chars(&err.message, 300);
    json!({
        "branch": "request_scoped",
        "outcome": "raise_error",
        "slot_action": {"kind": "release"},
        "log": {
            "level": "warning",
            "message": format!(
                "{} Request-scoped failure ({}, stage={}, HTTP={}) on {}:{} — surfacing to caller: {}",
                req.log_prefix, err.type_name, stage, http_label, slot.key_name, slot.model, err_300
            ),
            "exc_info": false,
        },
    })
}

fn plan_rate_limit_continuation(
    req: &FailurePlanRequest,
    err_str_200: &str,
    window_held: bool,
    hold_model: bool,
) -> Value {
    let slot = &req.slot;
    let err = &req.error;
    if err.is_quota {
        let next_hard = req.hard_attempts + 1;
        return json!({
            "outcome": "retry",
            "state_mutation": "note_quota_key",
            "log": {
                "level": "warning",
                "message": format!(
                    "{} Quota exhausted on {}:{} — disabling key for today: {}",
                    req.log_prefix, slot.key_name, slot.model, err_str_200
                ),
                "exc_info": false,
            },
            "retry_notice": retry_notice_obj(next_hard, "Key balance exhausted", 429),
            "restart_reason": "key balance exhausted",
            "return_delay_s": 0.0,
            "use_contention_retry_delay": false,
        });
    }

    let next_429 = req.count_429 + 1;
    let (next_anom, anom_exhausted, anom_limit) = advance_credential_delivery_anomaly(
        err.is_credential_delivery_anomaly,
        req.credential_delivery_anomaly_count,
    );
    let budget_exhausted = !window_held && req.max_429_attempts.is_some_and(|m| next_429 >= m);
    if budget_exhausted {
        return json!({
            "outcome": "raise_budget_exceeded",
            "note_free_429": {"is_gateway": err.is_gateway, "quota_hold": false},
            "hold_app_minute_limit": hold_model,
            "anomaly": {
                "next_count": next_anom,
                "exhausted": anom_exhausted,
                "limit": anom_limit,
                "is_anomaly": err.is_credential_delivery_anomaly,
            },
            "budget_check": {
                "exhausted": true,
                "attempts": next_429,
                "limit": req.max_429_attempts,
            },
        });
    }
    if anom_exhausted {
        return json!({
            "outcome": "raise_error",
            "note_free_429": {"is_gateway": err.is_gateway, "quota_hold": false},
            "hold_app_minute_limit": hold_model,
            "anomaly": {
                "next_count": next_anom,
                "exhausted": true,
                "limit": anom_limit,
                "is_anomaly": err.is_credential_delivery_anomaly,
            },
            "log": {
                "level": "error",
                "message": format!(
                    "{} Credential-delivery anomaly persisted for {} actual responses on {} — stopping bounded gateway rotation without excluding the key or recording an auth failure",
                    req.log_prefix, next_anom, slot.model
                ),
                "exc_info": false,
            },
        });
    }

    let log_rejection = if hold_model {
        !req.holding_app_minute_limit
    } else {
        next_429 <= 3 || next_429 % 100 == 0
    };
    let log_obj = if log_rejection {
        json!({
            "level": "info",
            "message": format!(
                "{} 429 rate-limited on {}:{} (cycle #{}) — body: {}",
                req.log_prefix, slot.key_name, slot.model, next_429, truncate_chars(&err.message, 300)
            ),
            "exc_info": false,
        })
    } else {
        json!({
            "level": "debug",
            "message": format!(
                "{} 429 rate-limited on {}:{} (cycle #{})",
                req.log_prefix, slot.key_name, slot.model, next_429
            ),
            "exc_info": false,
        })
    };

    let (record_acct_health, note_acct_excl, retry_notice) = if err.is_subscription_quota {
        let timed_reset = err.retry_after_s.is_some_and(|v| v.is_finite() && v > 0.0);
        (
            account_health_plan(
                req,
                "subscription_quota_exhausted",
                "429",
                err.retry_after_s,
            ),
            !timed_reset,
            retry_notice_obj(next_429, "Subscription quota reached", 429),
        )
    } else if err.is_gateway {
        (
            Value::Null,
            false,
            retry_notice_obj(next_429, "Upstream error", err.status_code),
        )
    } else if err.is_shared_contention {
        (
            Value::Null,
            false,
            retry_notice_obj(next_429, "Waiting for model (shared project limit)", 429),
        )
    } else {
        (
            Value::Null,
            false,
            retry_notice_obj(next_429, "Rate limited (429)", 429),
        )
    };

    json!({
        "outcome": "retry",
        "note_free_429": {"is_gateway": err.is_gateway, "quota_hold": false},
        "hold_app_minute_limit": hold_model,
        "anomaly": {
            "next_count": next_anom,
            "exhausted": false,
            "limit": anom_limit,
            "is_anomaly": err.is_credential_delivery_anomaly,
        },
        "log": log_obj,
        "account_health": record_acct_health,
        "note_account_exclusion": note_acct_excl,
        "retry_notice": retry_notice,
        "restart_reason": "rate limited (429) — rotating slot",
        "use_contention_retry_delay": true,
        "return_delay_s": 0.0,
    })
}

fn plan_rate_limit(req: &FailurePlanRequest) -> Value {
    let slot = &req.slot;
    let err = &req.error;
    let is_account_quota = err.is_quota && err.status_code == 402;
    let billing_stop = if err.is_quota {
        billing_stop_evidence(&BillingStopEvidenceInput {
            api_key: slot.api_key.clone(),
            key_tail: slot.key_tail.clone(),
            routing_provider_id: slot.routing_provider_id.clone(),
            provider_id: slot.provider_id.clone(),
            route_credential_id: slot.route_credential_id.clone(),
            route_deployment_id: slot.route_deployment_id.clone(),
            model: slot.model.clone(),
            status_code: err.status_code,
            account_quota: is_account_quota,
            observed_at_ms: (req.now_epoch * 1000.0) as i64,
        })
    } else {
        Value::Null
    };
    let err_str_200 = truncate_chars(&err.message, 200);
    let provider_hold_s = provider_hold_seconds(
        err.retry_after_s,
        err.signal_retry_after,
        err.signal_remaining,
        err.signal_reset_s,
    );

    if req.active_quota_permits
        && !err.is_gateway
        && (!err.is_shared_contention || provider_hold_s > 0.0)
        && !err.is_credential_delivery_anomaly
        && (err.is_quota || err.is_subscription_quota || err.status_code == 429)
    {
        let oauth_quota = err.is_quota && !slot.oauth.is_empty();
        let billing = err.is_quota && !oauth_quota;
        let account_wide = is_account_quota && !oauth_quota;
        let subscription = err.is_subscription_quota || oauth_quota;
        return json!({
            "branch": "rate_limit_hold_quota",
            "outcome": "hold_quota",
            "note_paced_send_refused": true,
            "billing_stop": billing_stop,
            "hold_quota": {
                "seconds": provider_hold_s,
                "billing": billing,
                "account_wide": account_wide,
                "subscription": subscription,
                "slot_error": if billing { "provider quota exhausted" } else { "" },
            },
            "observe_rejection": true,
            "remember_failure": true,
            "note_free_429": {"is_gateway": false, "quota_hold": true},
            "note_rate_limited_model": !billing,
            "restart_reason": "provider limit — waiting for recovery or another eligible route",
            "return_delay_s": 0.0,
        });
    }

    let provider_retry_at = if provider_hold_s > 0.0 {
        req.now_epoch + provider_hold_s
    } else {
        0.0
    };
    let provider_wait_cause = json!({
        "reason": if err.is_quota || err.is_subscription_quota { "quota" } else { "rate_limit" },
        "model": slot.model,
        "provider": effective_provider(&slot.routing_provider_id, &slot.provider_id),
        "action": if err.is_quota || err.is_subscription_quota || err.billing_action_required {
            "recharge"
        } else {
            ""
        },
        "action_hint": truncate_chars(&err.reason, 200),
    });

    let credential_limit = minute_limit(&err.message).is_some();
    let gated_minute_limit =
        err.is_shared_contention && credential_limit && req.has_past_window_hook;
    let window_held = gated_minute_limit && req.max_429_attempts.is_some();
    let record_minute_limit_since = window_held && req.minute_limit_since.is_none();
    let own_past_window = window_held
        && req
            .minute_limit_since
            .is_some_and(|s| minute_limit_window_elapsed(s, req.now_monotonic, req.window_s));
    let effective_keep =
        req.keep_model_on_app_minute_limit && req.strict_model && req.max_429_attempts.is_none();
    let hold_model = gated_minute_limit
        && effective_keep
        && !(err.is_quota || err.is_gateway || err.is_subscription_quota)
        && err.status_code == 429;

    let leave_pair_plan = json!({
        "outcome": "retry",
        "state_mutation": "note_credential_model_limit",
        "log": {
            "level": "info",
            "message": format!(
                "{} {}:{} rejected for a provider window — leaving this pair for the request",
                req.log_prefix, slot.key_name, slot.model
            ),
            "exc_info": false,
        },
        "retry_notice": retry_notice_obj(req.count_429, "Key request limit for this model", 429),
        "restart_reason": "per-key minute limit past its window — next route",
        "return_delay_s": 0.0,
        "use_contention_retry_delay": false,
    });

    let check_past_window = gated_minute_limit && !hold_model && !own_past_window;
    let continuation = if gated_minute_limit && !hold_model && own_past_window {
        leave_pair_plan.clone()
    } else {
        plan_rate_limit_continuation(req, &err_str_200, window_held, hold_model)
    };

    json!({
        "branch": "rate_limit",
        "note_paced_send_refused": true,
        "billing_stop": billing_stop,
        "provider_retry_at": provider_retry_at,
        "provider_wait_announced": false,
        "provider_wait_cause": provider_wait_cause,
        "slot_action": {
            "kind": "record_error",
            "is_rate_limit": true,
            "is_quota_exhausted": err.is_quota,
            "is_account_quota": is_account_quota,
            "is_gateway": err.is_gateway,
            "is_shared_contention": err.is_shared_contention,
            "cooldown_s": err.retry_after_s,
            "error_str": if err.is_quota { err_str_200 } else { String::new() },
        },
        "observe_rejection": true,
        "remember_failure": true,
        "note_rate_limited_model": !err.is_quota,
        "credential_limit": credential_limit,
        "record_minute_limit_since": record_minute_limit_since,
        "check_past_window": check_past_window,
        "past_window_plan": if check_past_window { leave_pair_plan } else { Value::Null },
        "continuation": continuation,
    })
}

/// Plan the exact failure-handling actions for `DispatchFailurePolicy` / `ChatFailurePolicy`.
pub fn plan_failure(req: &FailurePlanRequest) -> Value {
    let slot = &req.slot;
    let err = &req.error;

    if slot.has_subscription_account && !slot.subscription_account_rotation {
        if err.kind == "permission" && err.status_code == 401 {
            return json!({
                "branch": "pinned_account_rejected",
                "outcome": "reject_pinned_account",
                "slot_action": {"kind": "release"},
                "reauth_message": "Selected Codex account needs reauthorization",
                "save_failed_message": "Selected Codex account rejected; status could not be saved",
            });
        }
        return json!({
            "branch": "pinned_account_error",
            "outcome": "raise_error",
            "slot_action": {"kind": "release"},
        });
    }

    if slot.subscription_account_rotation && err.kind == "permission" && err.status_code == 401 {
        let next_hard = req.hard_attempts + 1;
        return json!({
            "branch": "account_rejected",
            "outcome": "retry",
            "slot_action": {"kind": "release"},
            "remember_failure": true,
            "reject_bound_account": true,
            "reject_persist_warning": format!(
                "{} account rejection could not be persisted; rotating on learned health",
                req.log_prefix
            ),
            "account_health": account_health_plan(
                req,
                "subscription_account_rejected",
                "auth_rejected",
                None,
            ),
            "note_account_exclusion": true,
            "inc_hard_attempts": true,
            "log": {
                "level": "warning",
                "message": format!(
                    "{} Subscription account rejected on {} — rotating to a sibling account",
                    req.log_prefix, slot.key_name
                ),
                "exc_info": false,
            },
            "retry_notice": retry_notice_obj(
                next_hard,
                "Subscription account needs reauthorization",
                401,
            ),
            "restart_reason": "account rejected — rotating account",
            "return_delay_s": 0.0,
        });
    }

    match err.kind.as_str() {
        "local_preparation" => {
            if err.is_protocol_conversion_error
                && err.protocol_conversion_code == "mandatory_continuity_unrepresentable"
            {
                json!({
                    "branch": "local_preparation_unrepresentable",
                    "outcome": "retry",
                    "slot_action": {"kind": "release"},
                    "state_mutation": "note_unrepresentable_route",
                    "set_last_err_if_none": !req.has_last_err,
                    "observer_note_cause": err.type_name,
                    "log": {
                        "level": "info",
                        "message": format!(
                            "{} {} cannot represent this request's native continuity — route excluded for the call, trying other eligible routes",
                            req.tag, slot.model
                        ),
                        "exc_info": false,
                    },
                    "return_delay_s": 0.0,
                })
            } else {
                json!({
                    "branch": "local_preparation_credential_outage",
                    "outcome": "absorb_credential_outage",
                    "slot_action": {"kind": "release"},
                    "remember_failure": true,
                    "observer_note_cause": err.type_name,
                    "return_delay_s": 0.0,
                })
            }
        }
        "deferred" => json!({
            "branch": "deferred",
            "outcome": "raise_error",
            "slot_action": {"kind": "release"},
        }),
        "route_unavailable" => {
            let next_429 = req.count_429 + 1;
            let budget_exhausted = req.max_429_attempts.is_some_and(|m| next_429 >= m);
            let reason = route_unavailable_reason(&err.gateway_message, &err.message);
            json!({
                "branch": "route_unavailable",
                "outcome": if budget_exhausted { "raise_budget_exceeded" } else { "retry" },
                "slot_action": {"kind": "release"},
                "remember_failure": true,
                "absorb_route_unavailable": true,
                "note_free_429": {"is_gateway": true, "quota_hold": false},
                "budget_check": {
                    "exhausted": budget_exhausted,
                    "attempts": next_429,
                    "limit": req.max_429_attempts,
                },
                "log_route_unavailable": true,
                "retry_notice": retry_notice_obj(next_429, &reason, err.status_code),
                "restart_reason": "model route unavailable — holding route",
                "return_delay_s": 0.0,
            })
        }
        "rate_limit" => plan_rate_limit(req),
        "permission" => {
            let try_oauth_refresh = !slot.oauth.is_empty()
                && !req.oauth_refresh_used
                && slot.bound_account_id.is_empty();
            let whole_key = !slot.oauth.is_empty() && err.status_code == 401;
            json!({
                "branch": "permission",
                "outcome": "permission",
                "try_oauth_refresh": try_oauth_refresh,
                "oauth_refresh_ok": {
                    "slot_action": {"kind": "release"},
                    "log": {
                        "level": "warning",
                        "message": format!(
                            "{} Auth rejected on OAuth slot {}:{} ({}) — token refreshed, retrying once",
                            req.log_prefix, slot.key_name, slot.model, slot.oauth
                        ),
                        "exc_info": false,
                    },
                    "restart_reason": "oauth token refreshed — retrying",
                    "return_delay_s": 0.0,
                },
                "oauth_refresh_fail_log": format!(
                    "{} Auth rejected on OAuth slot {}:{} ({}) — forced refresh failed; normal failover",
                    req.log_prefix, slot.key_name, slot.model, slot.oauth
                ),
                "slot_action": {
                    "kind": "record_error",
                    "is_rate_limit": false,
                    "pass_error": true,
                },
                "remember_failure": true,
                "permission_mode": if whole_key { "whole_key" } else { "pair" },
                "whole_key_log": format!(
                    "{} OAuth credential rejected on {} — excluding whole key",
                    req.log_prefix, slot.key_name
                ),
                "pair_log_prefix": format!(
                    "{} Permission denied on {}:{} — excluding pair, remaining slots: ",
                    req.log_prefix, slot.key_name, slot.model
                ),
                "restart_reason": "permission denied — rotating slot",
                "return_delay_s": 0.0,
            })
        }
        "endpoint_unreachable" => {
            let unbudgeted = req.max_429_attempts.is_none();
            let next_hard = req.hard_attempts + 1;
            json!({
                "branch": "endpoint_unreachable",
                "outcome": "retry",
                "slot_action": {"kind": "release"},
                "remember_failure": true,
                "absorb_endpoint_outage": true,
                "note_endpoint_outage": unbudgeted,
                "inc_hard_attempts": !unbudgeted,
                "attempt_source": if unbudgeted { "outage_observations" } else { "hard_attempts" },
                "next_hard_attempts": next_hard,
                "log_endpoint_outage": true,
                "retry_notice_reason": "Endpoint unreachable",
                "retry_notice_status_code": 0,
                "restart_reason": "endpoint unreachable — holding network endpoint",
                "return_delay_s": 0.0,
            })
        }
        "aborted" => json!({
            "branch": "aborted",
            "outcome": "raise_error",
            "slot_action": {"kind": "release"},
            "log": {
                "level": "debug",
                "message": format!("{} User aborted — stopping dispatch immediately", req.tag),
                "exc_info": false,
            },
        }),
        "content_filter" => {
            let logical = if !slot.logical_model.is_empty() {
                slot.logical_model.as_str()
            } else {
                slot.model.as_str()
            };
            json!({
                "branch": "content_filter",
                "outcome": "raise_error",
                "set_error_logical_model": logical,
                "slot_action": {"kind": "release"},
                "log": {
                    "level": "warning",
                    "message": format!("{} Provider content rejection — not retrying", req.tag),
                    "exc_info": true,
                },
            })
        }
        "prompt_too_long" => json!({
            "branch": "prompt_too_long",
            "outcome": "raise_error",
            "slot_action": {"kind": "release"},
            "log": {
                "level": "warning",
                "message": format!(
                    "{} Prompt/request too large — not retrying on other slots (same payload = same rejection)",
                    req.tag
                ),
                "exc_info": false,
            },
        }),
        "invalid_image" => json!({
            "branch": "invalid_image",
            "outcome": "raise_error",
            "slot_action": {"kind": "release"},
            "log": {
                "level": "warning",
                "message": format!(
                    "{} Image content error — not retrying on other slots (same image = same rejection)",
                    req.tag
                ),
                "exc_info": false,
            },
        }),
        "stream_only" => {
            if req.is_chat {
                json!({
                    "branch": "chat_stream_only",
                    "outcome": "retry",
                    "set_slot_stream_only": true,
                    "slot_action": {
                        "kind": "record_error",
                        "is_rate_limit": false,
                    },
                    "remember_failure": true,
                    "state_mutation": "note_stream_only",
                    "log": {
                        "level": "warning",
                        "message": format!(
                            "{} Model {} only supports streaming — excluding from non-streaming dispatch, trying next model",
                            req.log_prefix, slot.model
                        ),
                        "exc_info": false,
                    },
                    "return_delay_s": 0.0,
                })
            } else {
                plan_unexpected(req)
            }
        }
        "transport" => {
            if req.is_chat {
                plan_request_scoped(req)
            } else if err.failure_stage != "read" {
                json!({
                    "branch": "transport_non_read",
                    "outcome": "raise_error",
                    "slot_action": {"kind": "release"},
                    "log": {
                        "level": "warning",
                        "message": format!(
                            "{} Transport failure ({}, stage={}) on {}:{} — surfacing to caller: {}",
                            req.log_prefix,
                            err.type_name,
                            err.failure_stage,
                            slot.key_name,
                            slot.model,
                            truncate_chars(&err.message, 300)
                        ),
                        "exc_info": false,
                    },
                })
            } else {
                let next_hard = req.hard_attempts + 1;
                json!({
                    "branch": "transport_read",
                    "outcome": "retry",
                    "slot_action": {
                        "kind": "record_error",
                        "is_rate_limit": false,
                    },
                    "remember_failure": true,
                    "state_mutation": "note_generic_error",
                    "is_timeout": true,
                    "strict_model": req.strict_model,
                    "retry_notice": retry_notice_obj(next_hard, "Request timed out", 0),
                    "log": {
                        "level": "warning",
                        "message": format!(
                            "{} Transport timeout on {}:{} (stage={}) — excluded pair, rotating: {}",
                            req.log_prefix,
                            slot.key_name,
                            slot.model,
                            err.failure_stage,
                            truncate_chars(&err.message, 200)
                        ),
                        "exc_info": false,
                    },
                    "restart_reason": "transport timeout — rotating slot",
                    "return_delay_s": 0.0,
                })
            }
        }
        "request_scoped" => plan_request_scoped(req),
        "model_missing" => {
            let next_hard = req.hard_attempts + 1;
            let status = if err.status_code != 0 {
                err.status_code
            } else {
                400
            };
            json!({
                "branch": "model_missing",
                "outcome": "retry",
                "slot_action": {"kind": "release"},
                "state_mutation": "note_route_missing_model",
                "note_failure_cause": err.type_name,
                "record_route_missing_model": true,
                "log": {
                    "level": "warning",
                    "message": format!(
                        "{} Model {} has no route on this gateway (HTTP {}) — excluded model, trying next: {}",
                        req.log_prefix, slot.model, status, truncate_chars(&err.message, 300)
                    ),
                    "exc_info": false,
                },
                "retry_notice": retry_notice_obj(next_hard, "Upstream error", status),
                "restart_reason": "model route missing — rotating slot",
                "return_delay_s": 0.0,
            })
        }
        "bad_request" => json!({
            "branch": "bad_request",
            "outcome": "retry",
            "slot_action": {"kind": "release"},
            "remember_failure": true,
            "set_first_bad_request_if_none": !req.has_first_bad_request_err,
            "state_mutation": "note_bad_request_route",
            "log": {
                "level": "warning",
                "message": format!(
                    "{} Bad request (HTTP 400, deterministic) on {}:{} — excluded route without credential retry: {}",
                    req.log_prefix, slot.key_name, slot.model, truncate_chars(&err.message, 500)
                ),
                "exc_info": false,
            },
            "restart_reason": "bad request — different route only",
            "return_delay_s": 0.0,
        }),
        "unexpected" => plan_unexpected(req),
        "cancelled" => json!({
            "branch": "cancelled",
            "outcome": "raise_error",
            "slot_action": {"kind": "release"},
        }),
        _ => json!({
            "branch": "invalid",
            "outcome": "raise_type_error",
            "message": "A stream failure must be an exception",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_slot() -> FailureSlotInput {
        FailureSlotInput {
            key_name: "k1".into(),
            model: "gpt-5".into(),
            logical_model: "gpt-5-logical".into(),
            provider_id: "p1".into(),
            routing_provider_id: "rp1".into(),
            route_credential_id: "cred-1".into(),
            route_deployment_id: "dep-1".into(),
            routing_owner_user_id: 7,
            routing_tenant_id: "t1".into(),
            api_key: "sk-secret-abcd".into(),
            ..Default::default()
        }
    }

    #[test]
    fn billing_stop_evidence_redacts_key_to_last4() {
        let ev = billing_stop_evidence(&BillingStopEvidenceInput {
            api_key: "sk-secret-1234".into(),
            routing_provider_id: "rp1".into(),
            provider_id: "p1".into(),
            route_credential_id: "c1".into(),
            route_deployment_id: "d1".into(),
            model: "m1".into(),
            status_code: 402,
            account_quota: true,
            observed_at_ms: 1700000000000,
            ..Default::default()
        });
        assert_eq!(ev["keyTail"], json!("1234"));
        assert_eq!(ev["scope"], json!("key"));
        assert_eq!(ev["providerId"], json!("rp1"));
        assert_eq!(ev["statusCode"], json!(402));
    }

    #[test]
    fn pinned_subscription_401_rejects_without_rotating() {
        let mut slot = base_slot();
        slot.has_subscription_account = true;
        slot.subscription_account_rotation = false;
        let req = FailurePlanRequest {
            slot,
            error: FailureErrorInput {
                kind: "permission".into(),
                status_code: 401,
                ..Default::default()
            },
            ..Default::default()
        };
        let plan = plan_failure(&req);
        assert_eq!(plan["outcome"], json!("reject_pinned_account"));
        assert_eq!(plan["slot_action"]["kind"], json!("release"));
    }

    #[test]
    fn chat_policy_overrides_stream_only_and_transport() {
        let req_so = FailurePlanRequest {
            is_chat: true,
            slot: base_slot(),
            error: FailureErrorInput {
                kind: "stream_only".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let p_so = plan_failure(&req_so);
        assert_eq!(p_so["branch"], json!("chat_stream_only"));
        assert_eq!(p_so["set_slot_stream_only"], json!(true));

        let req_tr = FailurePlanRequest {
            is_chat: true,
            slot: base_slot(),
            error: FailureErrorInput {
                kind: "transport".into(),
                type_name: "RequestTransportError".into(),
                failure_stage: "read".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let p_tr = plan_failure(&req_tr);
        assert_eq!(p_tr["branch"], json!("request_scoped"));
        assert_eq!(p_tr["outcome"], json!("raise_error"));
    }

    #[test]
    fn rate_limit_quota_hold_and_minute_limit_window() {
        let req_hold = FailurePlanRequest {
            active_quota_permits: true,
            slot: base_slot(),
            error: FailureErrorInput {
                kind: "rate_limit".into(),
                status_code: 402,
                is_quota: true,
                retry_after_s: Some(120.0),
                ..Default::default()
            },
            now_epoch: 1000.0,
            ..Default::default()
        };
        let ph = plan_failure(&req_hold);
        assert_eq!(ph["branch"], json!("rate_limit_hold_quota"));
        assert_eq!(ph["hold_quota"]["billing"], json!(true));
        assert_eq!(ph["hold_quota"]["account_wide"], json!(true));
        assert_eq!(ph["billing_stop"]["keyTail"], json!("abcd"));

        let req_win = FailurePlanRequest {
            max_429_attempts: Some(3),
            has_past_window_hook: true,
            minute_limit_since: Some(10.0),
            now_monotonic: 80.0,
            window_s: 60.0,
            slot: base_slot(),
            error: FailureErrorInput {
                kind: "rate_limit".into(),
                status_code: 429,
                is_shared_contention: true,
                message: "App:**4861在模型:gpt-5每分钟请求次数超过限制".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let pw = plan_failure(&req_win);
        assert_eq!(pw["branch"], json!("rate_limit"));
        assert_eq!(pw["credential_limit"], json!(true));
        assert_eq!(
            pw["continuation"]["state_mutation"],
            json!("note_credential_model_limit")
        );
    }
}
