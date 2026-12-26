//! Single unified signal & error classifier for all supply sources:
//! HTTP responses, HTTP 200 SSE embedded errors, OAuth token refresh errors,
//! External CLI/ACP runtimes, route resolution failures, and proactive quota reads.
//!
//! Zero tuning hyperparameters: every outage horizon comes directly from
//! upstream protocol timestamps/headers, the shared ToFu backoff ladder, or
//! exact `routing_revision` invalidation.

use serde_json::Value;
use tofu_contracts::generated_supply_resilience::{
    FailureClass, ObservationSource, OutageHorizon, SupplyScope,
};

use crate::health::{
    extract_provider_error_envelope, is_credential_rejection_http_error,
    is_quota_exhausted_http_error,
};
use crate::rate_limit::{
    parse_upstream_response_meta, resolve_exact_reset_at_ms, unwrap_provider_error_message,
    UpstreamQuotaSnapshot,
};

use super::{next_utc_midnight_ms, MAX_BACKOFF_LADDER_MS};

/// Identity metadata of the route/slot that produced a failure or observation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RouteIdentity {
    pub provider_id: String,
    pub connection_id: String,
    pub deployment_id: String,
    pub credential_id: String,
    pub account_id: String,
    pub logical_model_id: String,
    pub wire_model_id: String,
    pub routing_revision: u64,
    /// Present for external CLI/ACP targets (`(runtime, subscription)`).
    pub external_runtime: Option<(String, String)>,
    /// True for ChatGPT-account Codex OAuth endpoints whose catalog is provider-wide.
    pub is_codex_chatgpt_account: bool,
}

impl RouteIdentity {
    pub fn credential_scope(&self) -> SupplyScope {
        if let Some((ref runtime, ref subscription)) = self.external_runtime {
            return SupplyScope::ExternalRuntime {
                runtime: runtime.clone(),
                subscription: subscription.clone(),
                model_id: if !self.logical_model_id.is_empty() {
                    self.logical_model_id.clone()
                } else {
                    self.wire_model_id.clone()
                },
            };
        }
        SupplyScope::Credential {
            provider_id: self.provider_id.clone(),
            credential_id: self.credential_id.clone(),
            account_id: self.account_id.clone(),
        }
    }

    pub fn connection_scope(&self) -> SupplyScope {
        if let Some((ref runtime, ref subscription)) = self.external_runtime {
            return SupplyScope::ExternalRuntime {
                runtime: runtime.clone(),
                subscription: subscription.clone(),
                model_id: if !self.logical_model_id.is_empty() {
                    self.logical_model_id.clone()
                } else {
                    self.wire_model_id.clone()
                },
            };
        }
        let conn = if !self.connection_id.is_empty() {
            self.connection_id.clone()
        } else {
            self.provider_id.clone()
        };
        SupplyScope::Connection {
            provider_id: self.provider_id.clone(),
            connection_id: conn,
        }
    }

    pub fn deployment_scope(&self) -> SupplyScope {
        if let Some((ref runtime, ref subscription)) = self.external_runtime {
            return SupplyScope::ExternalRuntime {
                runtime: runtime.clone(),
                subscription: subscription.clone(),
                model_id: if !self.logical_model_id.is_empty() {
                    self.logical_model_id.clone()
                } else {
                    self.wire_model_id.clone()
                },
            };
        }
        let conn = if !self.connection_id.is_empty() {
            self.connection_id.clone()
        } else {
            self.provider_id.clone()
        };
        let dep = if !self.deployment_id.is_empty() {
            self.deployment_id.clone()
        } else if !self.wire_model_id.is_empty() {
            self.wire_model_id.clone()
        } else {
            self.logical_model_id.clone()
        };
        SupplyScope::Deployment {
            provider_id: self.provider_id.clone(),
            connection_id: conn,
            deployment_id: dep,
        }
    }

    pub fn provider_model_scope(&self) -> SupplyScope {
        let model = if !self.logical_model_id.is_empty() {
            self.logical_model_id.clone()
        } else {
            self.wire_model_id.clone()
        };
        SupplyScope::ProviderModel {
            provider_id: self.provider_id.clone(),
            logical_model_id: model,
        }
    }

    pub fn has_credential_identity(&self) -> bool {
        !self.credential_id.trim().is_empty() || !self.account_id.trim().is_empty()
    }
}

/// Raw upstream failure signal from any protocol or execution layer.
#[derive(Clone, Debug)]
pub struct RawFailureSignal<'a> {
    pub source: ObservationSource,
    pub http_status: Option<u16>,
    pub headers: &'a [(String, String)],
    pub error_code: Option<&'a str>,
    pub body_or_detail: &'a str,
    pub route: &'a RouteIdentity,
    pub now_ms: u64,
    /// True when an OAuth route already attempted singleflight refresh and failed.
    pub oauth_refresh_exhausted: bool,
}

/// Normalized, actionable verdict produced by [`classify_supply_signal`].
#[derive(Clone, Debug, PartialEq)]
pub struct FailureVerdict {
    pub class: FailureClass,
    pub scope: SupplyScope,
    pub horizon: OutageHorizon,
    pub persist_durable: bool,
    pub upstream_code: Option<String>,
    pub reset_at_ms: Option<u64>,
    pub quota_snapshot: Option<UpstreamQuotaSnapshot>,
    pub detail: String,
}

impl FailureVerdict {
    /// Canonical HTTP-equivalent status code for wire boundaries that represent
    /// stream/CLI failures alongside HTTP responses (`ProviderOutcome::HttpError`).
    pub const fn synthesized_http_status(&self, original_status: Option<u16>) -> u16 {
        if let Some(s) = original_status {
            if s >= 400 {
                return s;
            }
        }
        match self.class {
            FailureClass::QuotaExhausted => 429,
            FailureClass::RateLimitBurst => 429,
            FailureClass::AuthInvalid => 401,
            FailureClass::PermissionOrRegion => 403,
            FailureClass::ModelUnsupported => 404,
            FailureClass::TransportOrUpstream => 503,
            FailureClass::EmptyOrMalformed => 502,
            FailureClass::RequestInvalid => 400,
            FailureClass::ContentPolicy => 450,
            FailureClass::ContextOverflow => 413,
        }
    }
}

/// Context-overflow detector shared across HTTP 400/413 and SSE stream errors.
pub fn is_context_overflow_detail(status: Option<u16>, detail: &str) -> bool {
    if status == Some(413) {
        return true;
    }
    let lower = detail.to_ascii_lowercase();
    [
        "prompt is too long",
        "context length exceeded",
        "maximum context length",
        "prompt too long",
        "input too long",
        "exceeds the model",
        "context_length_exceeded",
        "max_prompt_tokens",
        "request too large",
        "prompttoolongerror",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Geo-block / regional restriction detector shared across HTTP and SSE errors.
pub fn is_geo_blocked_detail(status: Option<u16>, detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("user location is not supported for the api use")
        || lower.contains("unsupported_country_region_territory")
        || lower.contains("country, region, or territory not supported")
    {
        return true;
    }
    matches!(status, Some(403) | None)
        && extract_provider_error_envelope(detail)
            .is_some_and(|env| env.has_any_code(&["regionerror"]))
}

/// Codex ChatGPT-account catalog restriction (applies across all ChatGPT accounts).
fn is_codex_chatgpt_catalog_unsupported(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("not supported when using codex with a chatgpt account")
        || lower.contains("model_not_in_accessible_catalog")
}

/// Deterministic model-unavailable / model-removed detector across HTTP & CLI.
pub fn is_model_unsupported_detail(status: Option<u16>, code: Option<&str>, detail: &str) -> bool {
    if matches!(status, Some(404 | 410)) || is_codex_chatgpt_catalog_unsupported(detail) {
        return true;
    }
    if let Some(c) = code {
        let lower_c = c.trim().to_ascii_lowercase();
        if matches!(
            lower_c.as_str(),
            "model_not_found"
                | "deployment_not_found"
                | "upstream_model_not_found"
                | "model_unavailable"
                | "external_runtime_model_unavailable"
                | "model_removed"
                | "distributor_no_channel"
                | "modelroutemissingerror"
        ) {
            return true;
        }
    }
    if extract_provider_error_envelope(detail).is_some_and(|env| {
        env.has_any_code(&[
            "model_not_found",
            "deployment_not_found",
            "upstream_model_not_found",
            "model_unavailable",
            "model_deprecated",
        ])
    }) {
        return true;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("model_not_found")
        || lower.contains("not in the cli catalog")
        || lower.contains("does not support protocol")
        || lower.contains("model does not exist")
        || lower.contains("no available channel for model")
        || lower.contains("无可用渠道")
        || lower.contains("不支持协议")
        || lower.contains("plan not support")
}

/// Quota/balance/plan exhaustion detector independent of HTTP status code.
///
/// Gateways and proxies frequently wrap upstream quota exhaustion inside HTTP
/// 200 SSE frames, HTTP 400, HTTP 500, or HTTP 503. Passing `429` into the
/// canonical envelope/phrase checker catches those without false-positiving on
/// ordinary bad-request payloads.
pub fn is_quota_exhausted_any_status(status: Option<u16>, detail: &str) -> bool {
    if status == Some(402) {
        return true;
    }
    let lower = detail.to_ascii_lowercase();
    // Explicit subscription/SSE quota markers work across any status.
    if lower.contains("is_subscription_quota\":true")
        || lower.contains("is_subscription_quota\": true")
        || lower.contains("is_quota\":true")
        || lower.contains("is_quota\": true")
        || lower.contains("reached your 5-hour usage limit")
        || lower.contains("reached your weekly")
        || lower.contains("reached your monthly usage limit")
        || lower.contains("token_plan_exhausted")
    {
        return true;
    }
    // On HTTP 400 validation errors, avoid false-positiving on generic parameter
    // limit messages (e.g. "max_tokens exceeds hard limit of 8192"); require
    // explicit billing/quota/plan phrases.
    if status == Some(400) {
        return lower.contains("insufficient_quota")
            || lower.contains("quota_exceeded")
            || lower.contains("exceeded your current quota")
            || lower.contains("credit balance is too low")
            || lower.contains("insufficient balance")
            || lower.contains("billing")
            || lower.contains("usage limit")
            || detail.contains("余额不足")
            || detail.contains("欠费");
    }
    let effective_status = match status {
        Some(402 | 403 | 429) => status.unwrap_or(429),
        // Inspect non-standard wrapper statuses (200 SSE, 0, None, 500, 502, 503)
        // with the exact canonical quota classifier.
        Some(0 | 200 | 500 | 502 | 503) | None => 429,
        Some(_) => return false,
    };
    is_quota_exhausted_http_error(effective_status, detail)
}

/// Burst rate-limit or upstream overload detector independent of HTTP status.
pub fn is_rate_limit_or_overload_any_status(
    status: Option<u16>,
    code: Option<&str>,
    detail: &str,
) -> bool {
    if matches!(status, Some(429 | 529)) {
        return true;
    }
    if let Some(c) = code {
        let lc = c.trim().to_ascii_lowercase();
        if matches!(
            lc.as_str(),
            "rate_limit_exceeded"
                | "rate_limit_error"
                | "ratelimit"
                | "rate_limited"
                | "overloaded_error"
                | "overloaded"
                | "too_many_requests"
                | "throttling"
                | "throttled"
        ) {
            return true;
        }
    }
    if extract_provider_error_envelope(detail).is_some_and(|env| {
        env.has_any_code(&[
            "rate_limit_exceeded",
            "rate_limit_error",
            "overloaded_error",
            "too_many_requests",
            "resource_exhausted",
            "throttling",
            "throttlingexception",
            "ratelimiterror",
        ])
    }) {
        return true;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("too many requests")
        || lower.contains("too many tokens")
        || lower.contains("spend-based rate limit")
        || lower.contains("spend based rate limit")
        || lower.contains("spending rate")
        || lower.contains("temporarily rate-limited")
        || lower.contains("temporarily rate limited")
        || lower.contains("rate-limited")
        || lower.contains("reduce the rate")
        || lower.contains("rate limit exceeded")
        || lower.contains("rate_limit_exceeded")
        || lower.contains("rate_limit_error")
        || lower.contains("overloaded_error")
        || lower.contains("server overload")
        || lower.contains("service overload")
        || lower.contains("selected model is at capacity")
        || lower.contains("status code: 429")
        || lower.contains("status_code\":429")
        || lower.contains("status_code\": 429")
        || lower.contains("status code: 529")
        || lower.contains("\"status\":529")
        || lower.contains("\"status\": 529")
        || lower.contains("throttled")
        || lower.contains("throttling")
        || detail.contains("负载较高")
        || detail.contains("请求过于频繁")
        || detail.contains("限流")
}

fn is_content_policy_detail(status: Option<u16>, code: Option<&str>, detail: &str) -> bool {
    if status == Some(450) {
        return true;
    }
    if code.is_some_and(|c| {
        matches!(
            c.trim().to_ascii_lowercase().as_str(),
            "content_filter" | "contentfiltererror" | "modelrefusalerror"
        )
    }) {
        return true;
    }
    let lower = detail.trim_start().to_ascii_lowercase();
    lower.starts_with("user sensitive words detected:")
        || lower.contains("\"class\":\"contentfiltererror\"")
        || lower.contains("\"class\":\"modelrefusalerror\"")
}

fn is_empty_or_malformed_detail(code: Option<&str>, detail: &str) -> bool {
    if code.is_some_and(|c| {
        matches!(
            c.trim().to_ascii_lowercase().as_str(),
            "abnormal_stop" | "empty_response" | "external_runtime_empty_output" | "no_output"
        )
    }) {
        return true;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("completed with empty output")
        || lower.contains("empty_response")
        || lower.contains("abnormal_stop")
}

fn is_permanent_balance_or_billing_depletion(status: Option<u16>, detail: &str) -> bool {
    if status == Some(402) {
        return true;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("credit balance is too low")
        || lower.contains("insufficient_balance")
        || lower.contains("insufficient balance")
        || lower.contains("zero balance")
        || lower.contains("negative balance")
        || lower.contains("account is in arrears")
        || lower.contains("arrearage")
        || lower.contains("billing_not_active")
        || lower.contains("billing not active")
        || lower.contains("account_deactivated")
        || lower.contains("add credits")
        || lower.contains("purchase credits")
        || lower.contains("top up")
        || detail.contains("余额不足")
        || detail.contains("欠费")
}

fn is_account_level_rate_limit(detail: &str, quota: Option<&UpstreamQuotaSnapshot>) -> bool {
    if quota.is_some_and(|q| q.primary.is_some() || q.secondary.is_some()) {
        return true;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("organization")
        || lower.contains("account")
        || lower.contains("project")
        || lower.contains("subscription")
        || lower.contains("usage_limit")
        || lower.contains("5-hour")
        || lower.contains("weekly")
        || lower.contains("per day")
        || lower.contains("daily")
}

fn extract_upstream_code(explicit_code: Option<&str>, detail: &str) -> Option<String> {
    if let Some(c) = explicit_code.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(c.chars().take(128).collect());
    }
    extract_provider_error_envelope(detail)
        .and_then(|env| env.code.or(env.err_type).or(env.status))
        .map(|s| s.trim().chars().take(128).collect())
        .filter(|s: &String| !s.is_empty())
}

fn clean_detail(detail: &str) -> String {
    let base = unwrap_provider_error_message(detail).unwrap_or_else(|| detail.trim().to_owned());
    base.chars().take(500).collect()
}

/// Normalize any provider / stream / OAuth / CLI / resolution error into one
/// canonical [`FailureVerdict`] with exact blast radius and outage horizon.
pub fn classify_supply_signal(sig: &RawFailureSignal<'_>) -> FailureVerdict {
    let status = sig.http_status.filter(|&s| s > 0);
    let detail_raw = sig.body_or_detail.trim();
    let header_pairs = sig.headers.iter().map(|(k, v)| (k.as_str(), v.as_str()));
    let (hdr_retry_after, response_meta) = parse_upstream_response_meta(header_pairs, sig.now_ms);
    let exact_reset_ms =
        resolve_exact_reset_at_ms(hdr_retry_after, &response_meta, detail_raw, sig.now_ms);
    let upstream_code = extract_upstream_code(sig.error_code, detail_raw);
    let detail = clean_detail(detail_raw);
    let quota_snapshot = response_meta.quota.clone();

    // 1. Non-supply request/policy outcomes (must never contaminate supply health).
    if is_content_policy_detail(status, sig.error_code, detail_raw) {
        return FailureVerdict {
            class: FailureClass::ContentPolicy,
            scope: sig.route.deployment_scope(),
            horizon: OutageHorizon::ImmediateRepair,
            persist_durable: false,
            upstream_code,
            reset_at_ms: None,
            quota_snapshot,
            detail,
        };
    }
    if is_context_overflow_detail(status, detail_raw) {
        return FailureVerdict {
            class: FailureClass::ContextOverflow,
            scope: sig.route.deployment_scope(),
            horizon: OutageHorizon::ImmediateRepair,
            persist_durable: false,
            upstream_code,
            reset_at_ms: None,
            quota_snapshot,
            detail,
        };
    }

    // 2. Auth / credential invalidation (including Gemini 400 API_KEY_INVALID & OAuth refresh failure).
    let auth_rejected = status == Some(401)
        || sig.source == ObservationSource::OauthRefresh
        || sig.oauth_refresh_exhausted
        || is_credential_rejection_http_error(status.unwrap_or(400), detail_raw)
        || sig.error_code.is_some_and(|c| {
            let lc = c.trim().to_ascii_lowercase();
            matches!(
                lc.as_str(),
                "credential_revoked"
                    | "credential_secret_missing"
                    | "credential_secret_invalid"
                    | "invalid_api_key"
                    | "oauth_reauth"
                    | "unauthorized"
                    | "runtime_auth_required"
                    | "external_runtime_not_connected"
            ) || lc.ends_with("_login_required")
        });
    if auth_rejected {
        let scope = if sig.route.has_credential_identity() || sig.route.external_runtime.is_some() {
            sig.route.credential_scope()
        } else {
            sig.route.deployment_scope()
        };
        return FailureVerdict {
            class: FailureClass::AuthInvalid,
            scope,
            horizon: OutageHorizon::UntilConfigChange {
                routing_revision: sig.route.routing_revision,
            },
            persist_durable: true,
            upstream_code,
            reset_at_ms: None,
            quota_snapshot,
            detail,
        };
    }

    // 3. Quota / plan / balance exhaustion (any HTTP status, SSE frame, CLI, or quota header).
    let header_quota_exhausted = quota_snapshot
        .as_ref()
        .is_some_and(|q| !q.has_credits_override && q.exhausted_reset_at_ms.is_some());
    let is_quota = header_quota_exhausted
        || is_quota_exhausted_any_status(status, detail_raw)
        || sig.error_code.is_some_and(|c| {
            matches!(
                c.trim().to_ascii_lowercase().as_str(),
                "quota"
                    | "quota_exhausted"
                    | "quota_exceeded"
                    | "insufficient_quota"
                    | "payment_required"
                    | "free_limit_exceeded"
                    | "go_limit_exceeded"
                    | "budget_limit_exceeded"
                    | "usage_limit_exceeded"
            )
        });
    if is_quota {
        let scope = if sig.route.has_credential_identity() || sig.route.external_runtime.is_some() {
            sig.route.credential_scope()
        } else {
            sig.route.deployment_scope()
        };
        let (horizon, reset_at_ms) =
            if let Some(reset_ms) = exact_reset_ms.filter(|&m| m > sig.now_ms) {
                (
                    OutageHorizon::KnownResetAt {
                        reset_at_ms: reset_ms,
                        is_quota_window: true,
                    },
                    Some(reset_ms),
                )
            } else if is_permanent_balance_or_billing_depletion(status, detail_raw) {
                (
                    OutageHorizon::UntilConfigChange {
                        routing_revision: sig.route.routing_revision,
                    },
                    None,
                )
            } else {
                let midnight = next_utc_midnight_ms(sig.now_ms);
                (
                    OutageHorizon::KnownResetAt {
                        reset_at_ms: midnight,
                        is_quota_window: true,
                    },
                    Some(midnight),
                )
            };
        return FailureVerdict {
            class: FailureClass::QuotaExhausted,
            scope,
            horizon,
            persist_durable: true,
            upstream_code,
            reset_at_ms,
            quota_snapshot,
            detail,
        };
    }

    // 4. Geo-block / region restriction -> connection-scoped so proxy/other connections work.
    if is_geo_blocked_detail(status, detail_raw) {
        return FailureVerdict {
            class: FailureClass::PermissionOrRegion,
            scope: sig.route.connection_scope(),
            horizon: OutageHorizon::UntilConfigChange {
                routing_revision: sig.route.routing_revision,
            },
            persist_durable: true,
            upstream_code,
            reset_at_ms: None,
            quota_snapshot,
            detail,
        };
    }

    // 5. Model / catalog unsupported (404/410, Codex ChatGPT catalog restriction, CLI model removed).
    if is_model_unsupported_detail(status, sig.error_code, detail_raw) {
        let scope = if sig.route.external_runtime.is_some() {
            sig.route.deployment_scope()
        } else if sig.route.is_codex_chatgpt_account
            && is_codex_chatgpt_catalog_unsupported(detail_raw)
        {
            sig.route.provider_model_scope()
        } else {
            sig.route.deployment_scope()
        };
        return FailureVerdict {
            class: FailureClass::ModelUnsupported,
            scope,
            horizon: OutageHorizon::UntilConfigChange {
                routing_revision: sig.route.routing_revision,
            },
            persist_durable: true,
            upstream_code,
            reset_at_ms: None,
            quota_snapshot,
            detail,
        };
    }

    // 6. Burst rate limits and upstream capacity/overload (429/529/SSE/wrapped-500/CLI).
    if is_rate_limit_or_overload_any_status(status, sig.error_code, detail_raw) {
        let scope = if sig.route.external_runtime.is_some() {
            sig.route.deployment_scope()
        } else if sig.route.has_credential_identity()
            && status != Some(529)
            && is_account_level_rate_limit(detail_raw, quota_snapshot.as_ref())
        {
            sig.route.credential_scope()
        } else {
            sig.route.deployment_scope()
        };
        let (horizon, persist_durable, reset_at_ms) =
            if let Some(reset_ms) = exact_reset_ms.filter(|&m| m > sig.now_ms) {
                let delta = reset_ms.saturating_sub(sig.now_ms);
                (
                    OutageHorizon::KnownResetAt {
                        reset_at_ms: reset_ms,
                        is_quota_window: false,
                    },
                    delta > MAX_BACKOFF_LADDER_MS,
                    Some(reset_ms),
                )
            } else {
                (OutageHorizon::TransientBackoff, false, None)
            };
        return FailureVerdict {
            class: FailureClass::RateLimitBurst,
            scope,
            horizon,
            persist_durable,
            upstream_code,
            reset_at_ms,
            quota_snapshot,
            detail,
        };
    }

    // 7. Permission denied (non-quota, non-geo 403/451 or route admission error).
    if matches!(status, Some(403 | 451))
        || sig.error_code.is_some_and(|c| {
            matches!(
                c.trim().to_ascii_lowercase().as_str(),
                "permission"
                    | "forbidden"
                    | "policy_denied"
                    | "external_runtime_admission_required"
            )
        })
    {
        return FailureVerdict {
            class: FailureClass::PermissionOrRegion,
            scope: sig.route.deployment_scope(),
            horizon: OutageHorizon::UntilConfigChange {
                routing_revision: sig.route.routing_revision,
            },
            persist_durable: true,
            upstream_code,
            reset_at_ms: None,
            quota_snapshot,
            detail,
        };
    }

    // 8. Empty / abnormal stop.
    if is_empty_or_malformed_detail(sig.error_code, detail_raw) {
        return FailureVerdict {
            class: FailureClass::EmptyOrMalformed,
            scope: sig.route.deployment_scope(),
            horizon: OutageHorizon::TransientBackoff,
            persist_durable: false,
            upstream_code,
            reset_at_ms: None,
            quota_snapshot,
            detail,
        };
    }

    // 9. Route resolution failure (missing endpoint, unsupported protocol, bad config).
    if sig.source == ObservationSource::RouteResolution {
        return FailureVerdict {
            class: FailureClass::ModelUnsupported,
            scope: sig.route.deployment_scope(),
            horizon: OutageHorizon::UntilConfigChange {
                routing_revision: sig.route.routing_revision,
            },
            persist_durable: false,
            upstream_code,
            reset_at_ms: None,
            quota_snapshot,
            detail,
        };
    }

    // 10. Genuine payload/schema 400/422 (after quota/auth/geo/model/context checks!).
    if matches!(status, Some(400 | 422))
        || sig.error_code.is_some_and(|c| {
            matches!(
                c.trim().to_ascii_lowercase().as_str(),
                "bad_request" | "invalid_request"
            )
        })
    {
        return FailureVerdict {
            class: FailureClass::RequestInvalid,
            scope: sig.route.deployment_scope(),
            horizon: OutageHorizon::ImmediateRepair,
            persist_durable: false,
            upstream_code,
            reset_at_ms: None,
            quota_snapshot,
            detail,
        };
    }

    // 11. Transport / Gateway 5xx / DNS / TLS / Stream drop / External CLI crash.
    // On multi-model aggregator/relay providers (or when the gateway error body
    // explicitly references an upstream/model failure), scope 502..=504 to
    // Deployment so one broken backend model does not kill every other model on
    // the relay connection. Direct provider gateway 502..=504 and transport-level
    // DNS/TLS/connect/proxy faults scope to Connection.
    let lower = detail_raw.to_ascii_lowercase();
    let is_multi_model_relay = matches!(
        sig.route.provider_id.as_str(),
        "openrouter" | "together" | "fireworks" | "siliconflow" | "aihubmix" | "ppio"
    );
    let is_model_specific_gateway =
        is_multi_model_relay || lower.contains("upstream") || lower.contains("model");
    let is_connection_fault = (matches!(status, Some(502..=504)) && !is_model_specific_gateway)
        || lower.contains("dns")
        || lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("connection refused")
        || lower.contains("connect timeout")
        || lower.contains("proxy")
        || lower.contains("endpoint_unreachable")
        || lower.contains("broken pipe")
        || lower.contains("connection reset");
    let scope = if is_connection_fault {
        sig.route.connection_scope()
    } else {
        sig.route.deployment_scope()
    };
    let (horizon, reset_at_ms) = if let Some(reset_ms) = exact_reset_ms.filter(|&m| m > sig.now_ms)
    {
        (
            OutageHorizon::KnownResetAt {
                reset_at_ms: reset_ms,
                is_quota_window: false,
            },
            Some(reset_ms),
        )
    } else {
        (OutageHorizon::TransientBackoff, None)
    };
    let persist_durable =
        reset_at_ms.is_some_and(|ms| ms.saturating_sub(sig.now_ms) > MAX_BACKOFF_LADDER_MS);
    FailureVerdict {
        class: FailureClass::TransportOrUpstream,
        scope,
        horizon,
        persist_durable,
        upstream_code,
        reset_at_ms,
        quota_snapshot,
        detail,
    }
}

/// Extract normalized error code/message fields from a `StreamOutcome::Raised` JSON
/// blob (`{"class":"...","status_code":...,"message":"...","retry_after_s":...}`).
pub fn extract_raised_sse_signal_parts(
    raised_json: &Value,
) -> (Option<u16>, Option<String>, String) {
    let status = raised_json
        .get("status_code")
        .and_then(Value::as_u64)
        .and_then(|s| u16::try_from(s).ok())
        .filter(|&s| s > 0);
    let code = raised_json
        .get("error_code")
        .or_else(|| raised_json.get("class"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let detail = raised_json.to_string();
    (status, code, detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_route() -> RouteIdentity {
        RouteIdentity {
            provider_id: "bailian".into(),
            connection_id: "conn-1".into(),
            deployment_id: "dep-qwen".into(),
            credential_id: "cred-1".into(),
            account_id: "acct-1".into(),
            logical_model_id: "qwen3-max".into(),
            wire_model_id: "qwen3-max".into(),
            routing_revision: 7,
            external_runtime: None,
            is_codex_chatgpt_account: false,
        }
    }

    #[test]
    fn bailian_multiday_quota_extracts_exact_reset_and_persists_credential_scope() {
        let route = sample_route();
        // 2026-12-21T10:00:00Z
        let now_ms = 1_797_847_200_000u64;
        let body = r#"{"error":{"code":"insufficient_quota","message":"Your token-plan 1-month quota has been exhausted. The quota will reset at 12-24 16:00:00 UTC."}}"#;
        let v = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(429),
            headers: &[],
            error_code: None,
            body_or_detail: body,
            route: &route,
            now_ms,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(v.class, FailureClass::QuotaExhausted);
        assert!(v.persist_durable);
        assert_eq!(v.scope, route.credential_scope());
        assert!(matches!(
            v.horizon,
            OutageHorizon::KnownResetAt {
                is_quota_window: true,
                reset_at_ms
            } if reset_at_ms > now_ms + 2 * 86_400_000
        ));
    }

    #[test]
    fn chinese_gateway_500_balance_depletion_classifies_as_quota_until_config_change() {
        let route = sample_route();
        let v = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(500),
            headers: &[],
            error_code: None,
            body_or_detail: r#"{"error":{"message":"当前账户余额不足，请充值后重试"}}"#,
            route: &route,
            now_ms: 1_797_847_200_000,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(v.class, FailureClass::QuotaExhausted);
        assert_eq!(v.scope, route.credential_scope());
        assert!(v.persist_durable);
        assert_eq!(
            v.horizon,
            OutageHorizon::UntilConfigChange {
                routing_revision: 7
            }
        );
    }

    #[test]
    fn sse_200_stream_rate_limit_without_http_status_synthesizes_429() {
        let route = sample_route();
        let v = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveSse,
            http_status: None,
            headers: &[],
            error_code: Some("RateLimitError"),
            body_or_detail: r#"{"class":"RateLimitError","status_code":0,"message":"SSE error: Too many tokens, please wait"}"#,
            route: &route,
            now_ms: 1_797_847_200_000,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(v.class, FailureClass::RateLimitBurst);
        assert_eq!(v.synthesized_http_status(None), 429);
        assert_eq!(v.horizon, OutageHorizon::TransientBackoff);
    }

    #[test]
    fn sse_200_subscription_quota_with_future_resets_at_extracts_exact_horizon() {
        let route = sample_route();
        let now_ms = 1_797_847_200_000u64;
        let reset_s = (now_ms / 1000) + 3600;
        let body = format!(
            r#"{{"class":"RateLimitError","status_code":429,"is_subscription_quota":true,"message":"usage_limit_reached {{\"resets_at\":{reset_s}}}"}}"#
        );
        let v = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveSse,
            http_status: Some(200),
            headers: &[],
            error_code: Some("RateLimitError"),
            body_or_detail: &body,
            route: &route,
            now_ms,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(v.class, FailureClass::QuotaExhausted);
        assert!(v.persist_durable);
        assert_eq!(
            v.horizon,
            OutageHorizon::KnownResetAt {
                reset_at_ms: reset_s * 1000,
                is_quota_window: true,
            }
        );
    }

    #[test]
    fn gemini_400_invalid_api_key_is_auth_invalid_not_request_invalid() {
        let route = sample_route();
        let v = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(400),
            headers: &[],
            error_code: None,
            body_or_detail: r#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"API key not valid. Please pass a valid API key."}}"#,
            route: &route,
            now_ms: 1_797_847_200_000,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(v.class, FailureClass::AuthInvalid);
        assert_eq!(v.scope, route.credential_scope());
        assert!(v.persist_durable);
    }

    #[test]
    fn genuine_400_bad_request_does_not_contaminate_supply_health() {
        let route = sample_route();
        let v = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(400),
            headers: &[],
            error_code: None,
            body_or_detail: r#"{"error":{"code":"invalid_request_error","message":"messages.0.role must be one of user, assistant"}}"#,
            route: &route,
            now_ms: 1_797_847_200_000,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(v.class, FailureClass::RequestInvalid);
        assert!(!v.class.marks_supply_unhealthy());
        assert!(!v.persist_durable);
    }

    #[test]
    fn codex_chatgpt_catalog_unsupported_scopes_to_provider_model() {
        let mut route = sample_route();
        route.provider_id = "oauth_codex".into();
        route.logical_model_id = "gpt-6.3-astra".into();
        route.is_codex_chatgpt_account = true;
        let v = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(400),
            headers: &[],
            error_code: None,
            body_or_detail: r#"{"detail":"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account."}"#,
            route: &route,
            now_ms: 1_797_847_200_000,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(v.class, FailureClass::ModelUnsupported);
        assert_eq!(
            v.scope,
            SupplyScope::ProviderModel {
                provider_id: "oauth_codex".into(),
                logical_model_id: "gpt-6.3-astra".into(),
            }
        );
    }

    #[test]
    fn geo_block_and_502_scope_to_connection_not_credential() {
        let route = sample_route();
        let geo = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(400),
            headers: &[],
            error_code: None,
            body_or_detail: r#"{"error":{"message":"User location is not supported for the API use."}}"#,
            route: &route,
            now_ms: 1_797_847_200_000,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(geo.class, FailureClass::PermissionOrRegion);
        assert_eq!(geo.scope, route.connection_scope());

        let gw = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(502),
            headers: &[],
            error_code: None,
            body_or_detail: "Bad Gateway",
            route: &route,
            now_ms: 1_797_847_200_000,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(gw.class, FailureClass::TransportOrUpstream);
        assert_eq!(gw.scope, route.connection_scope());
    }

    #[test]
    fn header_exhausted_codex_window_trips_quota_exhausted_even_on_generic_429() {
        let mut route = sample_route();
        route.provider_id = "oauth_codex".into();
        let now_ms = 1_797_847_200_000u64;
        let headers = vec![
            ("x-codex-primary-used-percent".to_owned(), "100".to_owned()),
            (
                "x-codex-primary-reset-after-seconds".to_owned(),
                "1800".to_owned(),
            ),
        ];
        let v = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(429),
            headers: &headers,
            error_code: None,
            body_or_detail: "rate limited",
            route: &route,
            now_ms,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(v.class, FailureClass::QuotaExhausted);
        assert_eq!(v.scope, route.credential_scope());
        assert_eq!(v.reset_at_ms, Some(now_ms + 1_800_000));
        assert!(v.persist_durable);
    }

    #[test]
    fn long_retry_after_burst_429_persists_durably_while_short_stays_in_memory() {
        let route = sample_route();
        let now_ms = 1_797_847_200_000u64;
        let short_hdrs = vec![("retry-after".to_owned(), "15".to_owned())];
        let short = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(429),
            headers: &short_hdrs,
            error_code: None,
            body_or_detail: "Too many requests per minute",
            route: &route,
            now_ms,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(short.class, FailureClass::RateLimitBurst);
        assert!(!short.persist_durable);
        assert_eq!(short.reset_at_ms, Some(now_ms + 15_000));

        let long_hdrs = vec![("retry-after".to_owned(), "600".to_owned())];
        let long = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(429),
            headers: &long_hdrs,
            error_code: None,
            body_or_detail: "Too many requests",
            route: &route,
            now_ms,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(long.class, FailureClass::RateLimitBurst);
        assert!(long.persist_durable);
        assert_eq!(long.reset_at_ms, Some(now_ms + 600_000));
    }

    #[test]
    fn external_cli_failures_scope_to_external_runtime() {
        let mut route = sample_route();
        route.external_runtime = Some(("acp".into(), "opencode".into()));
        route.logical_model_id = "opencode/qwen-free".into();
        let v = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::ExternalCli,
            http_status: None,
            headers: &[],
            error_code: Some("external_runtime_empty_output"),
            body_or_detail: "OpenCode free model completed with empty output",
            route: &route,
            now_ms: 1_797_847_200_000,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(v.class, FailureClass::EmptyOrMalformed);
        assert_eq!(
            v.scope,
            SupplyScope::ExternalRuntime {
                runtime: "acp".into(),
                subscription: "opencode".into(),
                model_id: "opencode/qwen-free".into(),
            }
        );

        let now = 1_797_869_626_000u64;
        let retry_hdrs = vec![("retry-after".to_owned(), "404229".to_owned())];
        let go_limit = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::ExternalCli,
            http_status: None,
            headers: &retry_hdrs,
            error_code: Some("go_limit_exceeded"),
            body_or_detail: "OpenCode Go 用量已达上限（预计 4 天 16 小时后重置）。",
            route: &route,
            now_ms: now,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(go_limit.class, FailureClass::QuotaExhausted);
        assert_eq!(
            go_limit.horizon,
            OutageHorizon::KnownResetAt {
                reset_at_ms: now + 404_229_000,
                is_quota_window: true,
            }
        );
        assert!(go_limit.persist_durable);

        let auth = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::ExternalCli,
            http_status: None,
            headers: &[],
            error_code: Some("opencode_login_required"),
            body_or_detail: "OpenCode 本机登录已失效。",
            route: &route,
            now_ms: now,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(auth.class, FailureClass::AuthInvalid);

        let bad_req = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::ExternalCli,
            http_status: None,
            headers: &[],
            error_code: Some("bad_request"),
            body_or_detail: "OpenCode 拒绝了本次请求参数。",
            route: &route,
            now_ms: now,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(bad_req.class, FailureClass::RequestInvalid);
        assert!(!bad_req.class.allows_cross_model_failover());
    }

    #[test]
    fn google_spend_based_rate_limit_classifies_as_transient_rate_limit_not_midnight_quota() {
        let now = 1_797_891_297_000u64; // 2026-12-21T22:14:57Z (06:14:57+08)
        let route = RouteIdentity {
            provider_id: "sub_credit_antigravity".into(),
            connection_id: "conn-1".into(),
            deployment_id: "models/gemini-4-neon".into(),
            credential_id: "cred_95322c8b435cc8783eff664cd0ca5eef".into(),
            account_id: String::new(),
            logical_model_id: "gemini-4-neon".into(),
            wire_model_id: "models/gemini-4-neon".into(),
            routing_revision: 1,
            external_runtime: None,
            is_codex_chatgpt_account: false,
        };
        let spend_rate_body = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You exceeded your spend-based rate limit. Your spending rate has exceeded the allowed limit for your account's billing history and tier. Please reduce the rate of your requests or wait before retrying. For more information, head to: https://aistudio.google.com/docs/rate-limits#spend-rate-limits"}}]"#;
        let verdict = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(429),
            headers: &[],
            error_code: None,
            body_or_detail: spend_rate_body,
            route: &route,
            now_ms: now,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(verdict.class, FailureClass::RateLimitBurst);
        assert_eq!(verdict.horizon, OutageHorizon::TransientBackoff);
        assert!(!verdict.persist_durable);
        assert_eq!(verdict.reset_at_ms, None);

        // Genuine Google billing/current-quota exhaustion with the same docs URL
        // still classifies as QuotaExhausted.
        let real_quota_body = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You exceeded your current quota, please check your plan and billing details. For more information on this error, head to: https://aistudio.google.com/docs/rate-limits. Prepay accounts can move to a higher tier by adding funds at https://aistudio.google.com/billing."}}]"#;
        let quota_verdict = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(429),
            headers: &[],
            error_code: None,
            body_or_detail: real_quota_body,
            route: &route,
            now_ms: now,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(quota_verdict.class, FailureClass::QuotaExhausted);
        assert!(quota_verdict.persist_durable);

        // Google AI Studio temporary monthly-spending-cap rate-limit throttle
        // (`mxxtr070bhr8bl`) must also stay TransientBackoff and never persist
        // a UTC-midnight quota outage.
        let temp_spend_cap_body = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Your project is temporarily rate-limited to prevent exceeding its monthly spending cap. Please raise your project spend cap or wait before retrying."}}]"#;
        let temp_verdict = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(429),
            headers: &[],
            error_code: None,
            body_or_detail: temp_spend_cap_body,
            route: &route,
            now_ms: now,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(temp_verdict.class, FailureClass::RateLimitBurst);
        assert_eq!(temp_verdict.horizon, OutageHorizon::TransientBackoff);
        assert!(!temp_verdict.persist_durable);
        assert_eq!(temp_verdict.reset_at_ms, None);

        // Hard monthly spending-cap exhaustion without temporary/preventive
        // wording remains QuotaExhausted.
        let hard_spend_cap_body = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Your project has exceeded its monthly spending cap. Please raise your project spend cap."}}]"#;
        let hard_verdict = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status: Some(429),
            headers: &[],
            error_code: None,
            body_or_detail: hard_spend_cap_body,
            route: &route,
            now_ms: now,
            oauth_refresh_exhausted: false,
        });
        assert_eq!(hard_verdict.class, FailureClass::QuotaExhausted);
        assert!(hard_verdict.persist_durable);
    }
}
