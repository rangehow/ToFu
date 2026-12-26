//! Bounded runtime health table and failure classification, ported from
//! `packages/tofu-model-routing/src`.

use serde_json::{json, Map, Value};

pub const CREDENTIAL_SOURCE_UNAVAILABLE: &str = "credential_source_unavailable";

/// Native Gemini outbound wire protocol identifiers accepted by both
/// `tofu_core_rs::engine::provider_routing::ProviderDialect::parse` and
/// `tofu_front_host::routes::conversations_ext::turn_submit`.
pub const GEMINI_WIRE_PROTOCOLS: &[&str] = &[
    "gemini",
    "google",
    "google_gemini",
    "gemini_native",
    "vertex_gemini",
];

/// Canonical OpenAI-compatible wire protocols (Chat Completions, non-chat
/// OpenAI-shaped operations, and local inference servers).
pub const OPENAI_COMPAT_WIRE_PROTOCOLS: &[&str] =
    &["openai", "openai_chat", "local", "local_serve"];

/// Canonical native outbound wire protocols accepted for candidate compilation
/// in `turn_submit`, `native_route`, `controls`, `ProviderDialect::parse`, and
/// `tofu_core_rs::wire::Protocol::parse`.
pub const SUPPORTED_NATIVE_WIRE_PROTOCOLS: &[&str] = &[
    "openai",
    "openai_chat",
    "openai_responses",
    "anthropic",
    "anthropic_messages",
    "gemini",
    "google",
    "google_gemini",
    "gemini_native",
    "vertex_gemini",
    "local",
    "local_serve",
];

/// Normalized view of a JSON-encoded upstream provider HTTP error envelope.
///
/// Single authority shared by `tofu-model-routing`, `tofu-core-rs`, and
/// `tofu-front-host`. Handles top-level `{"error": {...}}` or flat JSON
/// objects, Gemini streaming array wrappers `[{"error": {...}}]`, and
/// nested/stringified JSON inside `error.message`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderErrorEnvelope {
    pub status: Option<String>,
    pub code: Option<String>,
    pub err_type: Option<String>,
    pub message: Option<String>,
    pub details: Vec<Value>,
    pub raw_error_obj: Map<String, Value>,
    layers: Vec<Map<String, Value>>,
}

impl ProviderErrorEnvelope {
    /// All outer-to-inner JSON object layers inspected while extracting this
    /// envelope (both wrapper roots and nested `error` objects).
    pub fn error_objects(&self) -> &[Map<String, Value>] {
        &self.layers
    }

    /// Returns `true` when any structured `code`, `error_code`, `type`, or
    /// `status` field across the envelope layers matches one of `needles`
    /// (case-insensitively; callers pass lowercase needles).
    pub fn has_any_code(&self, needles: &[&str]) -> bool {
        let matches = |raw: &str| {
            let lower = raw.trim().to_ascii_lowercase();
            needles.iter().any(|needle| *needle == lower)
        };
        if [
            self.code.as_deref(),
            self.err_type.as_deref(),
            self.status.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(matches)
        {
            return true;
        }
        self.layers.iter().any(|obj| {
            ["code", "type", "error_code", "status"]
                .into_iter()
                .filter_map(|key| obj.get(key).and_then(Value::as_str))
                .any(matches)
        })
    }
}

fn envelope_root_and_error(
    val: &Value,
) -> Option<(&Map<String, Value>, Option<&Map<String, Value>>)> {
    let root = match val {
        Value::Object(map) => map,
        Value::Array(arr) => arr.first()?.as_object()?,
        _ => return None,
    };
    Some((root, root.get("error").and_then(Value::as_object)))
}

fn non_empty_trimmed(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_layer_code(obj: &Map<String, Value>) -> Option<(String, bool)> {
    for key in ["code", "error_code"] {
        if let Some(s) = non_empty_trimmed(obj, key) {
            let is_symbolic = s.bytes().any(|b| !b.is_ascii_digit());
            return Some((s, is_symbolic));
        }
    }
    for key in ["code", "error_code"] {
        if let Some(val) = obj.get(key) {
            if let Some(n) = val.as_i64() {
                return Some((n.to_string(), false));
            }
            if let Some(n) = val.as_u64() {
                return Some((n.to_string(), false));
            }
        }
    }
    None
}

fn extract_layer_message(
    root: &Map<String, Value>,
    err: Option<&Map<String, Value>>,
) -> Option<String> {
    if let Some(err_obj) = err {
        for key in ["message", "detail", "error_description"] {
            if let Some(msg) = non_empty_trimmed(err_obj, key) {
                return Some(msg);
            }
        }
    }
    for key in ["message", "detail", "error_description", "error"] {
        if let Some(msg) = non_empty_trimmed(root, key) {
            return Some(msg);
        }
    }
    None
}

fn value_has_nested_envelope_fields(val: &Value) -> bool {
    envelope_root_and_error(val).is_some_and(|(root, err)| {
        root.get("error")
            .is_some_and(|v| v.is_object() || v.is_string())
            || root.get("message").is_some_and(Value::is_string)
            || err.is_some()
    })
}

/// Parse an upstream provider error body into a normalized
/// [`ProviderErrorEnvelope`], returning `None` for empty, malformed, or
/// non-object/non-object-array payloads.
///
/// Stringified JSON envelopes embedded inside `error.message` are unwrapped
/// iteratively until the message stops decoding as an object/array carrying an
/// `error` or `message` field. Because each unwrapped string is strictly
/// shorter in bytes than its enclosing JSON encoding, termination is
/// guaranteed without an arbitrary depth constant.
pub fn extract_provider_error_envelope(raw: &str) -> Option<ProviderErrorEnvelope> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut current_val = serde_json::from_str::<Value>(trimmed).ok()?;
    envelope_root_and_error(&current_val)?;
    let mut current_len = trimmed.len();
    let mut env = ProviderErrorEnvelope::default();
    let mut code_is_symbolic = false;

    while let Some((root, err)) = envelope_root_and_error(&current_val) {
        for obj in std::iter::once(root).chain(err) {
            if let Some(status) = non_empty_trimmed(obj, "status") {
                env.status = Some(status);
            }
            if let Some(err_type) = non_empty_trimmed(obj, "type") {
                env.err_type = Some(err_type);
            }
            if let Some((code, is_symbolic)) = extract_layer_code(obj) {
                if env.code.is_none() || is_symbolic || !code_is_symbolic {
                    env.code = Some(code);
                    code_is_symbolic = is_symbolic;
                }
            }
            if let Some(details) = obj.get("details").and_then(Value::as_array) {
                env.details.extend(details.iter().cloned());
            }
            for (k, v) in obj {
                if !v.is_null() || !env.raw_error_obj.contains_key(k) {
                    env.raw_error_obj.insert(k.clone(), v.clone());
                }
            }
            env.layers.push(obj.clone());
        }

        let Some(msg) = extract_layer_message(root, err) else {
            break;
        };
        env.message = Some(msg.clone());
        env.raw_error_obj
            .insert("message".to_owned(), Value::String(msg.clone()));

        let next_trimmed = msg.trim();
        if next_trimmed.len() >= current_len
            || !(next_trimmed.starts_with('{') || next_trimmed.starts_with('['))
        {
            break;
        }
        let Ok(inner_val) = serde_json::from_str::<Value>(next_trimmed) else {
            break;
        };
        if !value_has_nested_envelope_fields(&inner_val) {
            break;
        }
        current_len = next_trimmed.len();
        current_val = inner_val;
    }

    Some(env)
}

fn is_quota_exhausted_code(raw: &str, resource_ex: &mut bool) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    if lower == "resource_exhausted" {
        *resource_ex = true;
        return false;
    }
    matches!(
        lower.as_str(),
        "insufficient_quota"
            | "quota_exhausted"
            | "quota_exceeded"
            | "billing_hard_limit_reached"
            | "usage_limit_reached"
            | "usage_limit_exceeded"
            | "token_plan_exhausted"
            | "allocation_quota_exceeded"
            | "allocation_quota"
            | "insufficient_balance"
            | "insufficient_credits"
            | "out_of_credits"
            | "credit_limit_exceeded"
            | "credit_balance_too_low"
            | "credit_balance_exhausted"
            | "payment_required"
            | "plan_limit_reached"
            | "plan_limit_exceeded"
            | "daily_limit_exceeded"
            | "daily_limit_reached"
            | "weekly_limit_exceeded"
            | "weekly_limit_reached"
            | "monthly_limit_exceeded"
            | "monthly_limit_reached"
            | "free_tier_exhausted"
            | "free_quota_exhausted"
            | "spend_limit_reached"
            | "spending_limit_reached"
            | "budget_exceeded"
            | "account_deactivated"
            | "billing_not_active"
            | "arrearage"
    )
}

/// Strip `http://...` / `https://...` URLs before scanning prose for rate-limit
/// terms so documentation links such as `https://aistudio.google.com/docs/rate-limits`
/// inside genuine billing/quota errors never masquerade as burst rate limits.
fn strip_urls_for_prose_match(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = &text[i..];
        if rest.starts_with("https://") || rest.starts_with("http://") {
            while i < bytes.len()
                && !matches!(
                    bytes[i],
                    b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b')' | b']' | b'}' | b',' | b'\\'
                )
            {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_short_window_burst_metric(prose: &str) -> bool {
    prose.contains("per minute")
        || prose.contains("per second")
        || prose.contains("perminute")
        || prose.contains("persecond")
        || prose.contains("rpm")
        || prose.contains("tpm")
        || prose.contains("qps")
        || prose.contains("qpm")
        || prose.contains("每分钟")
        || prose.contains("每秒")
}

fn is_rate_limit_prose(prose: &str) -> bool {
    is_short_window_burst_metric(prose)
        || prose.contains("spend-based rate limit")
        || prose.contains("spend based rate limit")
        || prose.contains("spending rate")
        || prose.contains("spend rate limit")
        || prose.contains("rate-limit")
        || prose.contains("rate limit")
        || prose.contains("rate_limit")
        || prose.contains("ratelimit")
        || prose.contains("reduce the rate")
        || prose.contains("request rate")
        || prose.contains("token rate")
        || prose.contains("too many requests")
        || prose.contains("too many tokens")
        || prose.contains("throttl")
        || prose.contains("slow down")
        || prose.contains("请求过于频繁")
        || prose.contains("触发限流")
        || prose.contains("临时限流")
        || prose.contains("暂时限流")
        || prose.contains("速率限制")
        || prose.contains("频率限制")
}

/// Explicitly temporary or preventive rate-limiting prose (such as Google AI
/// Studio's rolling spend-based rate limit or `"Your project is temporarily
/// rate-limited to prevent exceeding its monthly spending cap. Please raise
/// your project spend cap or wait before retrying."`). Unlike hard billing or
/// quota exhaustion, these transient 429s recover after backoff and must never
/// poison a credential until UTC midnight.
fn is_temporary_preventive_rate_limit_prose(prose: &str) -> bool {
    let is_temp_rate_limit = prose.contains("temporarily rate-limited")
        || prose.contains("temporarily rate limited")
        || prose.contains("temporarily throttled")
        || prose.contains("spend-based rate limit")
        || prose.contains("spend based rate limit")
        || prose.contains("spending rate")
        || prose.contains("spend rate limit");
    let is_preventive_throttle =
        (prose.contains("rate-limit") || prose.contains("rate limit") || prose.contains("throttl"))
            && prose.contains("to prevent exceeding");
    is_temp_rate_limit || is_preventive_throttle
}

/// Hard account/balance/billing depletion signals that override temporary
/// rate-limit prose when an upstream error carries both.
fn has_hard_balance_or_account_exhaustion_signal(prose: &str) -> bool {
    prose.contains("exceeded your current quota")
        || prose.contains("quota has been exhausted")
        || prose.contains("insufficient_balance")
        || prose.contains("insufficient balance")
        || prose.contains("balance is too low")
        || prose.contains("balance is insufficient")
        || prose.contains("zero balance")
        || prose.contains("negative balance")
        || prose.contains("credit_balance_exhausted")
        || prose.contains("credit balance is too low")
        || prose.contains("out of credits")
        || prose.contains("no credits")
        || prose.contains("credit exhausted")
        || prose.contains("credits exhausted")
        || prose.contains("add credits")
        || prose.contains("add funds")
        || prose.contains("adding funds")
        || prose.contains("purchase credits")
        || prose.contains("top up")
        || prose.contains("billing_hard_limit")
        || prose.contains("billing not active")
        || prose.contains("payment required")
        || prose.contains("payment_required")
        || prose.contains("arrearage")
        || prose.contains("in arrears")
        || prose.contains("overdue")
        || prose.contains("余额不足")
        || prose.contains("欠费")
}

/// Returns `true` when a persisted `Exhausted` detail string clearly describes
/// a transient rate limit (not quota/plan/balance exhaustion) under the
/// current classifier — e.g. a legacy misclassified Google spend-based or
/// temporary spend-cap rate-limit row written before a classifier fix.
///
/// Hydration boundaries (`serve.rs`, `bootstrap_turn.rs`, `provider_wire.rs`,
/// `tofu-front-rs`) use this single authority to self-heal stale poisoned
/// durable entries on restart without dropping genuine quota exhaustions.
pub fn is_misclassified_transient_rate_limit_detail(detail: &str) -> bool {
    let trimmed = detail.trim();
    if trimmed.is_empty() || is_quota_exhausted_http_error(429, trimmed) {
        return false;
    }
    let decoded_msg = extract_provider_error_envelope(trimmed)
        .and_then(|env| env.message)
        .unwrap_or_default();
    let lower = if decoded_msg.is_empty() {
        trimmed.to_ascii_lowercase()
    } else {
        format!(
            "{}\n{}",
            decoded_msg.to_ascii_lowercase(),
            trimmed.to_ascii_lowercase()
        )
    };
    let prose = strip_urls_for_prose_match(&lower);
    is_rate_limit_prose(&prose)
}

fn has_hard_quota_or_billing_signal(prose: &str) -> bool {
    prose.contains("daily")
        || prose.contains("weekly")
        || prose.contains("monthly")
        || prose.contains("per day")
        || prose.contains("perday")
        || prose.contains("rpd")
        || prose.contains("tpd")
        || prose.contains("5-hour")
        || prose.contains("5 hour")
        || prose.contains("token-plan")
        || prose.contains("token plan")
        || prose.contains("coding-plan")
        || prose.contains("coding plan")
        || prose.contains("free tier")
        || prose.contains("free-tier")
        || prose.contains("free_tier")
        || prose.contains("free pool")
        || prose.contains("free-pool")
        || prose.contains("free_pool")
        || prose.contains("current quota")
        || prose.contains("plan and billing")
        || prose.contains("billing detail")
        || prose.contains("billing_hard_limit")
        || prose.contains("billing limit")
        || prose.contains("billing not active")
        || prose.contains("payment required")
        || prose.contains("payment_required")
        || prose.contains("insufficient_balance")
        || prose.contains("insufficient balance")
        || prose.contains("balance is too low")
        || prose.contains("balance is insufficient")
        || prose.contains("zero balance")
        || prose.contains("negative balance")
        || prose.contains("insufficient_credit")
        || prose.contains("insufficient credit")
        || prose.contains("credit balance")
        || prose.contains("out of credits")
        || prose.contains("no credits")
        || prose.contains("credit exhausted")
        || prose.contains("credits exhausted")
        || prose.contains("add credits")
        || prose.contains("add funds")
        || prose.contains("adding funds")
        || prose.contains("purchase credits")
        || prose.contains("top up")
        || prose.contains("arrearage")
        || prose.contains("in arrears")
        || prose.contains("overdue")
        || prose.contains("余额不足")
        || prose.contains("欠费")
        || prose.contains("免费额度")
        || prose.contains("套餐")
        || prose.contains("资源包")
}

/// Deterministically classify an HTTP error as upstream quota/plan/balance
/// exhaustion (monthly/weekly/daily/token-plan quota exhausted, free-tier
/// exhausted, billing hard limit, or depleted credit balance) as opposed to a
/// short-lived per-minute/per-second burst rate limit.
///
/// Single authority shared by `tofu-core-rs` (`provider_wire`, `fallback`) and
/// `tofu-front-host` (`compat_llm`).
pub fn is_quota_exhausted_http_error(status: u16, detail: &str) -> bool {
    if status == 402 {
        return true;
    }
    if !matches!(status, 429 | 403) {
        return false;
    }
    let trimmed = detail.trim();
    let mut is_resource_exhausted_status = false;
    let envelope = extract_provider_error_envelope(trimmed);
    if let Some(ref env) = envelope {
        for candidate in [
            env.code.as_deref(),
            env.err_type.as_deref(),
            env.status.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if is_quota_exhausted_code(candidate, &mut is_resource_exhausted_status) {
                return true;
            }
        }
        for obj in env.error_objects() {
            for key in ["code", "type", "error_code", "status"] {
                if let Some(raw) = obj.get(key).and_then(Value::as_str) {
                    if is_quota_exhausted_code(raw, &mut is_resource_exhausted_status) {
                        return true;
                    }
                }
            }
        }
    }
    let decoded_msg = envelope
        .as_ref()
        .and_then(|env| env.message.as_deref())
        .unwrap_or("");
    let lower = if decoded_msg.is_empty() {
        trimmed.to_ascii_lowercase()
    } else {
        format!(
            "{}\n{}",
            decoded_msg.to_ascii_lowercase(),
            trimmed.to_ascii_lowercase()
        )
    };
    let prose = strip_urls_for_prose_match(&lower);
    let has_depletion_word = prose.contains("exhaust")
        || prose.contains("exceed")
        || prose.contains("limit")
        || prose.contains("deplet")
        || prose.contains("insufficient")
        || prose.contains("used up")
        || prose.contains("reached");
    let has_reset_phrase = prose.contains("will reset at")
        || prose.contains("resets at")
        || prose.contains("reset at")
        || prose.contains("resets in")
        || prose.contains("reset in");
    let is_short_window_burst = is_short_window_burst_metric(&prose);
    let is_rate_limit = is_rate_limit_prose(&prose);

    // Per-minute / per-second burst metrics (e.g. Google's "Quota exceeded for
    // quota metric 'Generate Content API requests per minute'") stay transient
    // rate limits unless paired with a hard billing/plan/multi-day quota marker.
    if is_short_window_burst && !has_hard_quota_or_billing_signal(&prose) {
        return false;
    }

    // Explicitly temporary or preventive spend/rate throttles (e.g. Google's
    // "Your project is temporarily rate-limited to prevent exceeding its
    // monthly spending cap. Please raise your project spend cap or wait before
    // retrying." or "spend-based rate limit") stay retryable rate limits unless
    // paired with a hard balance/account depletion signal.
    if is_temporary_preventive_rate_limit_prose(&prose)
        && !has_hard_balance_or_account_exhaustion_signal(&prose)
    {
        return false;
    }

    // Google/Vertex gRPC `RESOURCE_EXHAUSTED` covers both rolling rate limits
    // (RPM/TPM/spend-based/temporary spend-cap rate limits) and real quota
    // exhaustion. Exclude explicit rate-limit prose so burst/spend 429s stay
    // retryable.
    if is_resource_exhausted_status && !is_rate_limit && has_depletion_word {
        return true;
    }

    if lower.contains("insufficient_quota")
        || lower.contains("quota_exhausted")
        || lower.contains("quota_exceeded")
        || lower.contains("quota exceeded")
        || lower.contains("quota has been exhausted")
        || lower.contains("exceeded your current quota")
        || lower.contains("exceeded the quota")
        || lower.contains("exceeded quota")
        || lower.contains("quota limit")
        || lower.contains("quota depleted")
        || lower.contains("out of quota")
        || lower.contains("no quota")
        || lower.contains("free quota")
        || lower.contains("account quota")
        || lower.contains("allocationquota")
        || lower.contains("allocation_quota")
        || lower.contains("billing_hard_limit")
        || lower.contains("billing limit")
        || lower.contains("billing detail")
        || lower.contains("plan and billing")
        || lower.contains("billing not active")
        || lower.contains("payment required")
        || lower.contains("payment_required")
        || lower.contains("account is in arrears")
        || lower.contains("arrearage")
        || lower.contains("overdue")
        || lower.contains("credit balance is too low")
        || lower.contains("insufficient_balance")
        || lower.contains("insufficient balance")
        || lower.contains("balance is too low")
        || lower.contains("balance is insufficient")
        || lower.contains("zero balance")
        || lower.contains("negative balance")
        || lower.contains("insufficient_credit")
        || lower.contains("insufficient credit")
        || lower.contains("out of credits")
        || lower.contains("no credits")
        || lower.contains("credit exhausted")
        || lower.contains("credits exhausted")
        || lower.contains("credit limit")
        || lower.contains("add credits")
        || lower.contains("purchase credits")
        || lower.contains("top up")
        || lower.contains("plan limit")
        || lower.contains("plan quota")
        || lower.contains("usage limit")
        || lower.contains("usage_limit")
        || lower.contains("usage cap")
        || lower.contains("spend limit")
        || lower.contains("spending limit")
        || ((lower.contains("spending cap") || lower.contains("spend cap")) && has_depletion_word)
        || lower.contains("budget exceeded")
        || lower.contains("hard limit")
        || lower.contains("tokens per day")
        || lower.contains("requests per day")
        || lower.contains("per day limit")
        || lower.contains("perday")
        || lower.contains("rpd limit")
        || lower.contains("tpd limit")
        || lower.contains("daily limit")
        || lower.contains("weekly limit")
        || lower.contains("monthly limit")
        || lower.contains("exhausted your capacity")
        || lower.contains("capacity has been exhausted")
        || ((lower.contains("token-plan")
            || lower.contains("token plan")
            || lower.contains("coding-plan")
            || lower.contains("coding plan"))
            && has_depletion_word)
        || ((lower.contains("monthly quota")
            || lower.contains("weekly quota")
            || lower.contains("daily quota")
            || lower.contains("hourly quota")
            || lower.contains("5-hour")
            || lower.contains("5 hour"))
            && has_depletion_word)
        || ((lower.contains("free tier")
            || lower.contains("free_tier")
            || lower.contains("free-tier")
            || lower.contains("free pool")
            || lower.contains("free_pool")
            || lower.contains("free-pool"))
            && (has_depletion_word || lower.contains("not available")))
        || ((lower.contains("quota") || lower.contains("plan")) && has_reset_phrase)
    {
        return true;
    }

    // Standard Chinese upstream quota/balance exhaustion messages.
    [
        "余额不足",
        "账户余额",
        "额度不足",
        "额度已用尽",
        "额度已耗尽",
        "额度耗尽",
        "额度用完",
        "超出额度",
        "配额不足",
        "配额已用尽",
        "配额已耗尽",
        "配额耗尽",
        "配额用完",
        "超出配额",
        "资源包已用尽",
        "资源包已耗尽",
        "资源包耗尽",
        "资源包不足",
        "免费额度",
        "欠费",
        "套餐已用尽",
        "套餐额度",
        "用量已达上限",
        "达到上限",
    ]
    .iter()
    .any(|needle| decoded_msg.contains(needle) || trimmed.contains(needle))
}

/// Non-retryable provider **credential** rejection ("authentication failure").
///
/// Providers disagree on the HTTP spelling of a bad key: OpenAI/Anthropic answer
/// `401 invalid_api_key`, while Google/Gemini answers `400 INVALID_ARGUMENT:
/// API key not valid. Please pass a valid API key.` Retrying these can never
/// succeed, so callers mark the credential unhealthy and route around it.
///
/// Ordinary `400 INVALID_ARGUMENT` request/payload errors do not name a key or
/// credential and must stay request errors (never a provider cooldown).
pub fn is_credential_rejection_http_error(status: u16, detail: &str) -> bool {
    if status == 401 {
        return true;
    }
    if !matches!(status, 400 | 403 | 422) {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    let needles = [
        "please pass a valid api key",
        "api key not valid",
        "api_key_invalid",
        "invalid api key",
        "api key is invalid",
        "api key is not valid",
        "api key expired",
        "api key has expired",
        "incorrect api key",
        "invalid_api_key",
        "invalid x-api-key",
        "invalid authentication",
        "authentication_error",
        "unauthorized_client",
        "invalid_grant",
        "invalid credential",
        "credential_rejected",
        "credentials are invalid",
        "credential is invalid",
    ];
    if needles.iter().any(|needle| lower.contains(needle)) {
        return true;
    }
    if let Some(env) = extract_provider_error_envelope(detail.trim()) {
        let codes = [
            env.code.as_deref(),
            env.err_type.as_deref(),
            env.status.as_deref(),
        ]
        .into_iter()
        .flatten()
        .chain(env.error_objects().iter().flat_map(|obj| {
            ["code", "type", "error_code", "status", "reason"]
                .into_iter()
                .filter_map(|key| obj.get(key).and_then(Value::as_str))
        }));
        for code in codes {
            let normalized = code.to_ascii_lowercase();
            if normalized.contains("api_key_invalid")
                || normalized.contains("invalid_api_key")
                || normalized.contains("credential_rejected")
                || normalized.contains("authentication_error")
                || normalized.contains("unauthorized_client")
                || normalized.contains("invalid_grant")
                || normalized.contains("unauthenticated")
            {
                return true;
            }
        }
    }
    false
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HealthTarget {
    pub scope: String,
    pub entity_id: String,
    pub related_id: String,
}

impl HealthTarget {
    pub fn new(
        scope: impl Into<String>,
        entity_id: impl Into<String>,
        related_id: impl Into<String>,
    ) -> Self {
        Self {
            scope: scope.into(),
            entity_id: entity_id.into(),
            related_id: related_id.into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct HealthEntry {
    pub failures: u32,
    pub unavailable_until: f64,
    pub expires_at: f64,
    pub reason: String,
}

/// Map one typed failure to its narrowest truthful health scope.
pub fn classify_failure(status_code: Option<i64>, kind: &str) -> &'static str {
    let normalized = kind.to_lowercase();
    if matches!(
        normalized.as_str(),
        "subscription_quota_exhausted"
            | "subscription_account_rejected"
            | "quota"
            | "insufficient_quota"
            | "quota_exhausted"
    ) {
        return "subscription_account";
    }
    if status_code == Some(404)
        || matches!(
            normalized.as_str(),
            "route_missing"
                | "model_not_found"
                | "deployment_not_found"
                | "upstream_model_not_found"
        )
    {
        return "deployment";
    }
    if matches!(status_code, Some(401 | 402))
        || matches!(
            normalized.as_str(),
            "credential_rejected"
                | "payment_required"
                | "invalid_api_key"
                | "credential_source_unavailable"
        )
    {
        return "credential";
    }
    if status_code == Some(403)
        || matches!(
            normalized.as_str(),
            "credential_deployment_forbidden" | "model_entitlement_denied"
        )
    {
        return "credential_deployment";
    }
    if matches!(
        normalized.as_str(),
        "network"
            | "connect_timeout"
            | "connection_error"
            | "tls_error"
            | "proxy_error"
            | "stream_idle_timeout"
    ) {
        return "connection";
    }
    "deployment"
}

pub fn target_for_failure(
    provider_id: &str,
    deployment_id: &str,
    connection_id: &str,
    credential_id: &str,
    subscription_account_id: &str,
    status_code: Option<i64>,
    kind: &str,
) -> HealthTarget {
    let scope = classify_failure(status_code, kind);
    match scope {
        "subscription_account" => {
            if !subscription_account_id.is_empty() {
                HealthTarget::new(scope, subscription_account_id, provider_id)
            } else {
                HealthTarget::new("credential", credential_id, "")
            }
        }
        "connection" => HealthTarget::new(scope, connection_id, ""),
        "credential" => HealthTarget::new(scope, credential_id, ""),
        "credential_deployment" => HealthTarget::new(scope, credential_id, deployment_id),
        _ => HealthTarget::new("deployment", deployment_id, ""),
    }
}

/// Process-local LRU-bounded health table matching `RouteHealthRegistry`.
#[derive(Clone, Debug)]
pub struct HealthTable {
    pub max_entries: usize,
    pub ttl_seconds: f64,
    // Ordered oldest-to-newest (matches Python OrderedDict with move_to_end/popitem(last=False)).
    entries: Vec<(HealthTarget, HealthEntry)>,
}

impl HealthTable {
    pub fn new(max_entries: i64, ttl_seconds: f64) -> Self {
        Self {
            max_entries: max_entries.clamp(64, 16_384) as usize,
            ttl_seconds: ttl_seconds.clamp(60.0, 24.0 * 3600.0),
            entries: Vec::new(),
        }
    }

    pub fn prune(&mut self, now: f64) -> usize {
        let before = self.entries.len();
        self.entries.retain(|(_, entry)| entry.expires_at > now);
        let expired = before - self.entries.len();
        if self.entries.len() > self.max_entries {
            let drop_count = self.entries.len() - self.max_entries;
            self.entries.drain(0..drop_count);
        }
        expired
    }

    pub fn clear_failure(&mut self, target: &HealthTarget, reason_prefix: &str) -> bool {
        let Some(pos) = self.entries.iter().position(|(t, _)| t == target) else {
            return false;
        };
        if !reason_prefix.is_empty() && !self.entries[pos].1.reason.starts_with(reason_prefix) {
            return false;
        }
        self.entries.remove(pos);
        true
    }

    pub fn clear_target(&mut self, target: &HealthTarget) {
        if let Some(pos) = self.entries.iter().position(|(t, _)| t == target) {
            self.entries.remove(pos);
        }
    }

    pub fn record_failure(
        &mut self,
        target: HealthTarget,
        reason: &str,
        cooldown_seconds: Option<f64>,
        now: f64,
    ) {
        self.prune(now);
        if let Some(pos) = self.entries.iter().position(|(t, _)| t == &target) {
            if cooldown_seconds.is_none() && self.entries[pos].1.unavailable_until > now {
                let item = self.entries.remove(pos);
                self.entries.push(item);
                return;
            }
            let (_, prev) = self.entries.remove(pos);
            let failures = (prev.failures + 1).min(16);
            self.insert_entry(target, failures, reason, cooldown_seconds, now);
        } else {
            self.insert_entry(target, 1, reason, cooldown_seconds, now);
        }
        self.prune(now);
    }

    fn insert_entry(
        &mut self,
        target: HealthTarget,
        failures: u32,
        reason: &str,
        cooldown_seconds: Option<f64>,
        now: f64,
    ) {
        let base = match target.scope.as_str() {
            "deployment" => 60.0,
            "connection" => 30.0,
            "credential" => 300.0,
            "credential_deployment" => 600.0,
            "subscription_account" => 300.0,
            _ => 60.0,
        };
        let cooldown = match cooldown_seconds {
            Some(c) => c.max(0.0).min(self.ttl_seconds),
            None => (base * 2.0f64.powi((failures as i32) - 1)).min(self.ttl_seconds),
        };
        let reason_text = if reason.is_empty() { "failure" } else { reason };
        let bounded_reason: String = reason_text.chars().take(256).collect();
        self.entries.push((
            target,
            HealthEntry {
                failures,
                unavailable_until: now + cooldown,
                expires_at: now + self.ttl_seconds,
                reason: bounded_reason,
            },
        ));
    }

    /// Record an upstream-declared exact reset timestamp (e.g. a multi-day
    /// monthly token-plan quota reset) without truncating it to `ttl_seconds`.
    pub fn record_unavailable_until(
        &mut self,
        target: HealthTarget,
        reason: &str,
        unavailable_until: f64,
        now: f64,
    ) {
        if !unavailable_until.is_finite() || unavailable_until <= now {
            return;
        }
        self.prune(now);
        let prev_failures = if let Some(pos) = self.entries.iter().position(|(t, _)| t == &target) {
            let (_, prev) = self.entries.remove(pos);
            let merged_until = prev.unavailable_until.max(unavailable_until);
            let failures = (prev.failures + 1).min(16);
            let reason_text = if reason.is_empty() {
                "quota_exhausted"
            } else {
                reason
            };
            let bounded_reason: String = reason_text.chars().take(256).collect();
            self.entries.push((
                target,
                HealthEntry {
                    failures,
                    unavailable_until: merged_until,
                    expires_at: merged_until.max(now + self.ttl_seconds),
                    reason: bounded_reason,
                },
            ));
            self.prune(now);
            return;
        } else {
            0
        };
        let reason_text = if reason.is_empty() {
            "quota_exhausted"
        } else {
            reason
        };
        let bounded_reason: String = reason_text.chars().take(256).collect();
        self.entries.push((
            target,
            HealthEntry {
                failures: prev_failures + 1,
                unavailable_until,
                expires_at: unavailable_until.max(now + self.ttl_seconds),
                reason: bounded_reason,
            },
        ));
        self.prune(now);
    }

    pub fn record_success(
        &mut self,
        provider_id: &str,
        deployment_id: &str,
        connection_id: &str,
        credential_id: &str,
        subscription_account_id: &str,
    ) {
        self.record_success_with_model(
            provider_id,
            "",
            deployment_id,
            connection_id,
            credential_id,
            subscription_account_id,
        );
    }

    pub fn record_success_with_model(
        &mut self,
        provider_id: &str,
        logical_model_id: &str,
        deployment_id: &str,
        connection_id: &str,
        credential_id: &str,
        subscription_account_id: &str,
    ) {
        let mut targets = vec![
            HealthTarget::new("deployment", deployment_id, ""),
            HealthTarget::new("connection", connection_id, ""),
            HealthTarget::new("credential", credential_id, ""),
            HealthTarget::new("credential_deployment", credential_id, deployment_id),
        ];
        if !provider_id.is_empty() {
            targets.push(HealthTarget::new("external_runtime", provider_id, ""));
        }
        if !provider_id.is_empty() && !logical_model_id.is_empty() {
            targets.push(HealthTarget::new(
                "provider_model",
                logical_model_id,
                provider_id,
            ));
        }
        if !subscription_account_id.is_empty() {
            targets.push(HealthTarget::new(
                "subscription_account",
                subscription_account_id,
                provider_id,
            ));
        }
        self.entries.retain(|(t, _)| !targets.contains(t));
    }

    pub fn target_unavailable(&self, target: &HealthTarget, now: f64) -> bool {
        self.entries
            .iter()
            .find(|(t, _)| t == target)
            .is_some_and(|(_, entry)| entry.unavailable_until > now)
    }

    pub fn candidate_state(
        &mut self,
        provider_id: &str,
        deployment_id: &str,
        connection_id: &str,
        credential_id: &str,
        subscription_account_id: &str,
        now: f64,
    ) -> (bool, f64, Vec<String>) {
        self.candidate_state_with_model(
            provider_id,
            "",
            deployment_id,
            connection_id,
            credential_id,
            subscription_account_id,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn candidate_state_with_model(
        &mut self,
        provider_id: &str,
        logical_model_id: &str,
        deployment_id: &str,
        connection_id: &str,
        credential_id: &str,
        subscription_account_id: &str,
        now: f64,
    ) -> (bool, f64, Vec<String>) {
        let mut targets = vec![
            HealthTarget::new("deployment", deployment_id, ""),
            HealthTarget::new("connection", connection_id, ""),
            HealthTarget::new("credential", credential_id, ""),
            HealthTarget::new("credential_deployment", credential_id, deployment_id),
        ];
        if !provider_id.is_empty() {
            targets.push(HealthTarget::new("external_runtime", provider_id, ""));
        }
        if !provider_id.is_empty() && !logical_model_id.is_empty() {
            targets.push(HealthTarget::new(
                "provider_model",
                logical_model_id,
                provider_id,
            ));
        }
        if !subscription_account_id.is_empty() {
            targets.push(HealthTarget::new(
                "subscription_account",
                subscription_account_id,
                provider_id,
            ));
        }
        self.prune(now);
        let mut penalty = 0.0;
        let mut reasons = Vec::new();
        let mut unavailable = false;
        for target in &targets {
            if let Some(pos) = self.entries.iter().position(|(t, _)| t == target) {
                let item = self.entries.remove(pos);
                penalty += f64::from(item.1.failures);
                if item.1.unavailable_until > now {
                    unavailable = true;
                    reasons.push(format!("{}:{}", item.0.scope, item.1.reason));
                }
                self.entries.push(item);
            }
        }
        (unavailable, penalty, reasons)
    }

    pub fn snapshot(&mut self, limit: i64, now: f64) -> Value {
        let pruned = self.prune(now);
        let capped = limit.clamp(1, 256) as usize;
        let start = self.entries.len().saturating_sub(capped);
        let rows: Vec<Value> = self.entries[start..]
            .iter()
            .map(|(target, entry)| {
                json!({
                    "scope": target.scope,
                    "entity_id": target.entity_id,
                    "related_id": target.related_id,
                    "failures": entry.failures,
                    "cooldown_remaining": (entry.unavailable_until - now).max(0.0),
                    "expires_in": (entry.expires_at - now).max(0.0),
                    "reason": entry.reason,
                })
            })
            .collect();
        json!({
            "entries": rows,
            "count": self.entries.len(),
            "capacity": self.max_entries,
            "ttl_seconds": self.ttl_seconds,
            "pruned": pruned,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_failure_and_target_map_each_fault_to_its_narrowest_scope() {
        assert_eq!(
            classify_failure(Some(429), "subscription_quota_exhausted"),
            "subscription_account"
        );
        assert_eq!(classify_failure(Some(404), "unknown"), "deployment");
        assert_eq!(classify_failure(None, "MODEL_NOT_FOUND"), "deployment");
        assert_eq!(classify_failure(Some(401), "anything"), "credential");
        assert_eq!(classify_failure(Some(402), ""), "credential");
        assert_eq!(
            classify_failure(None, CREDENTIAL_SOURCE_UNAVAILABLE),
            "credential"
        );
        assert_eq!(
            classify_failure(Some(403), "forbidden"),
            "credential_deployment"
        );
        assert_eq!(
            classify_failure(None, "model_entitlement_denied"),
            "credential_deployment"
        );
        assert_eq!(classify_failure(None, "tls_error"), "connection");
        assert_eq!(classify_failure(None, "stream_idle_timeout"), "connection");
        assert_eq!(classify_failure(Some(500), "upstream_500"), "deployment");

        // Subscription failure with account_id scopes to subscription_account; without falls back to credential.
        assert_eq!(
            target_for_failure(
                "openai_codex",
                "dep-1",
                "conn-1",
                "cred-1",
                "acct-1",
                Some(429),
                "subscription_quota_exhausted"
            ),
            HealthTarget::new("subscription_account", "acct-1", "openai_codex")
        );
        assert_eq!(
            target_for_failure(
                "openai_codex",
                "dep-1",
                "conn-1",
                "cred-1",
                "",
                Some(429),
                "subscription_quota_exhausted"
            ),
            HealthTarget::new("credential", "cred-1", "")
        );
        assert_eq!(
            target_for_failure("p", "dep-1", "conn-1", "cred-1", "", Some(403), ""),
            HealthTarget::new("credential_deployment", "cred-1", "dep-1")
        );
        assert_eq!(
            target_for_failure(
                "p",
                "dep-1",
                "conn-1",
                "cred-1",
                "",
                None,
                "connect_timeout"
            ),
            HealthTarget::new("connection", "conn-1", "")
        );
    }

    #[test]
    fn health_table_backoff_active_cooldown_dedup_pruning_and_recovery_are_deterministic() {
        // Bounds clamp max_entries to [64, 16384] and ttl_seconds to [60, 86400].
        let clamped_low = HealthTable::new(1, 5.0);
        assert_eq!(clamped_low.max_entries, 64);
        assert_eq!(clamped_low.ttl_seconds, 60.0);
        let clamped_high = HealthTable::new(999_999, 999_999.0);
        assert_eq!(clamped_high.max_entries, 16_384);
        assert_eq!(clamped_high.ttl_seconds, 86_400.0);

        let mut table = HealthTable::new(64, 1800.0);
        let dep = HealthTarget::new("deployment", "dep-1", "");
        let conn = HealthTarget::new("connection", "conn-1", "");

        // First deployment failure sets 60s cooldown (1000..1060).
        table.record_failure(dep.clone(), "upstream_502", None, 1000.0);
        assert!(table.target_unavailable(&dep, 1000.0));
        assert!(table.target_unavailable(&dep, 1059.9));
        assert!(!table.target_unavailable(&dep, 1060.0));

        // Repeat failure while still inside active cooldown (without explicit override) does NOT double-increment failures.
        table.record_failure(dep.clone(), "ignored_duplicate", None, 1020.0);
        let snap1 = table.snapshot(10, 1020.0);
        assert_eq!(snap1["entries"][0]["failures"], 1);
        assert_eq!(snap1["entries"][0]["reason"], "upstream_502");
        assert_eq!(snap1["entries"][0]["cooldown_remaining"], 40.0);

        // Once cooldown has elapsed, a second failure increments failures to 2 and doubles backoff to 120s.
        table.record_failure(dep.clone(), "upstream_503", None, 1070.0);
        let snap2 = table.snapshot(10, 1070.0);
        assert_eq!(snap2["entries"][0]["failures"], 2);
        assert_eq!(snap2["entries"][0]["reason"], "upstream_503");
        assert_eq!(snap2["entries"][0]["cooldown_remaining"], 120.0);

        // Explicit cooldown overrides backoff even while currently unavailable, capped at ttl_seconds.
        table.record_failure(dep.clone(), "retry_after", Some(9999.0), 1080.0);
        let snap3 = table.snapshot(10, 1080.0);
        assert_eq!(snap3["entries"][0]["failures"], 3);
        assert_eq!(snap3["entries"][0]["cooldown_remaining"], 1800.0);

        // Connection failure + deployment failure combine penalty and reasons in candidate_state.
        table.record_failure(conn.clone(), "connect_timeout", None, 1080.0);
        let (unavail, penalty, reasons) =
            table.candidate_state("prov", "dep-1", "conn-1", "cred-1", "acct-1", 1090.0);
        assert!(unavail);
        assert_eq!(penalty, 4.0);
        assert_eq!(
            reasons,
            vec![
                "deployment:retry_after".to_owned(),
                "connection:connect_timeout".to_owned()
            ]
        );

        // clear_failure respects reason_prefix.
        assert!(!table.clear_failure(&conn, "tls_"));
        assert!(table.clear_failure(&conn, "connect_"));
        assert!(!table.target_unavailable(&conn, 1090.0));

        // record_success clears all scopes for the candidate (including subscription_account).
        let sub = HealthTarget::new("subscription_account", "acct-1", "prov");
        table.record_failure(sub.clone(), "quota", Some(300.0), 1090.0);
        table.record_success("prov", "dep-1", "conn-1", "cred-1", "acct-1");
        let (unavail_after, penalty_after, reasons_after) =
            table.candidate_state("prov", "dep-1", "conn-1", "cred-1", "acct-1", 1095.0);
        assert!(!unavail_after);
        assert_eq!(penalty_after, 0.0);
        assert!(reasons_after.is_empty());
        assert!(!table.target_unavailable(&sub, 1095.0));
    }

    #[test]
    fn health_table_evicts_lru_over_capacity_and_prunes_expired_entries() {
        let mut table = HealthTable::new(64, 100.0);
        // Insert 70 distinct deployments at t=100..170; oldest 6 (dep-0..dep-5) must be evicted.
        for i in 0..70 {
            table.record_failure(
                HealthTarget::new("deployment", format!("dep-{i}"), ""),
                "",
                Some(10.0),
                100.0 + i as f64,
            );
        }
        let snap = table.snapshot(256, 169.0);
        assert_eq!(snap["count"], 64);
        assert_eq!(snap["capacity"], 64);
        // Empty reason normalized to "failure".
        assert_eq!(snap["entries"][0]["entity_id"], "dep-6");
        assert_eq!(snap["entries"][0]["reason"], "failure");

        // Snapshot limit returns the newest N entries.
        let tail = table.snapshot(2, 169.0);
        let tail_rows = tail["entries"].as_array().unwrap();
        assert_eq!(tail_rows.len(), 2);
        assert_eq!(tail_rows[0]["entity_id"], "dep-68");
        assert_eq!(tail_rows[1]["entity_id"], "dep-69");

        // Advancing time past expires_at (100 + 69 + 100 = 269) prunes everything.
        let expired_snap = table.snapshot(10, 300.0);
        assert_eq!(expired_snap["count"], 0);
        assert_eq!(expired_snap["pruned"], 64);
    }

    #[test]
    fn quota_exhaustion_classifier_covers_token_plan_free_pool_and_chinese_while_preserving_bursts()
    {
        for (status, body) in [
            (402, "Payment Required"),
            (
                429,
                r#"{"error":{"code":"insufficient_quota","message":"Your token plan usage limit has been reached"}}"#,
            ),
            (
                429,
                r#"{"error":{"message":"Your free-tier daily quota of requests per day has been exceeded"}}"#,
            ),
            (
                429,
                r#"{"error":{"message":"Your coding plan weekly limit is reached"}}"#,
            ),
            (
                429,
                r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"You have exhausted your capacity on this model"}}"#,
            ),
            (
                429,
                r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"Quota exceeded for GenerateRequestsPerDayPerProjectPerModel-FreeTier"}}"#,
            ),
            (
                429,
                r#"{"error":{"message":"Insufficient balance, please top up your account"}}"#,
            ),
            (
                403,
                r#"{"error":{"code":"Arrearage","message":"Access denied, account overdue"}}"#,
            ),
            (429, r#"{"error":{"message":"当前账户余额不足，请充值"}}"#),
            (429, r#"{"error":{"message":"本月免费额度已耗尽"}}"#),
            (429, r#"{"error":{"message":"配额不足，请升级套餐"}}"#),
        ] {
            assert!(
                is_quota_exhausted_http_error(status, body),
                "expected quota exhaustion for ({status}, {body})"
            );
        }

        for (status, body) in [
            (
                429,
                r#"{"error":{"message":"Rate limit reached: too many requests per minute","type":"rate_limit_error"}}"#,
            ),
            (
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"Too many requests"}}"#,
            ),
            (429, "rate limit"),
            (429, "API HTTP error"),
            (
                429,
                r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"GenerateContentInputTokensPerModelPerMinute exceeded"}}"#,
            ),
            (500, "insufficient_quota"),
            (529, r#"{"error":{"type":"overloaded_error"}}"#),
        ] {
            assert!(
                !is_quota_exhausted_http_error(status, body),
                "expected non-quota for ({status}, {body})"
            );
        }
    }

    #[test]
    fn provider_error_envelope_unwraps_arrays_double_encoded_and_flat_and_rejects_malformed() {
        // Double-encoded JSON inside error.message: innermost message wins and outer fields backfill.
        let double_encoded = r#"{"error":{"type":"insufficient_quota","code":"insufficient_quota","message":"{\"error\":{\"message\":\"Your token-plan 1-month quota has been exhausted.\",\"id\":\"req-123\"}}"}}"#;
        let env = extract_provider_error_envelope(double_encoded).expect("envelope");
        assert_eq!(
            env.message.as_deref(),
            Some("Your token-plan 1-month quota has been exhausted.")
        );
        assert_eq!(env.code.as_deref(), Some("insufficient_quota"));
        assert_eq!(env.err_type.as_deref(), Some("insufficient_quota"));

        // Numeric outer code is overridden by symbolic inner code; symbolic outer survives numeric inner.
        let inner_symbolic = r#"{"error":{"code":400,"message":"{\"error\":{\"code\":\"model_not_found\",\"message\":\"No such model\"}}"}}"#;
        let env_sym = extract_provider_error_envelope(inner_symbolic).expect("sym envelope");
        assert_eq!(env_sym.code.as_deref(), Some("model_not_found"));
        assert_eq!(env_sym.message.as_deref(), Some("No such model"));
        assert!(env_sym.has_any_code(&["model_not_found"]));

        let outer_symbolic = r#"{"error":{"code":"insufficient_quota","message":"{\"error\":{\"code\":429,\"message\":\"Out of quota\"}}"}}"#;
        let env_outer = extract_provider_error_envelope(outer_symbolic).expect("outer envelope");
        assert_eq!(env_outer.code.as_deref(), Some("insufficient_quota"));
        assert_eq!(env_outer.message.as_deref(), Some("Out of quota"));

        // Gemini streaming array wrapper with details.
        let gemini_arr = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Quota exceeded","details":[{"retryDelay":"42s"}]}}]"#;
        let env_gem = extract_provider_error_envelope(gemini_arr).expect("gemini envelope");
        assert_eq!(env_gem.code.as_deref(), Some("429"));
        assert_eq!(env_gem.status.as_deref(), Some("RESOURCE_EXHAUSTED"));
        assert_eq!(env_gem.message.as_deref(), Some("Quota exceeded"));
        assert_eq!(env_gem.details.len(), 1);
        assert_eq!(env_gem.details[0]["retryDelay"], "42s");

        // Flat object.
        let flat = r#"{"code":"rate_limit_exceeded","message":"Slow down"}"#;
        let env_flat = extract_provider_error_envelope(flat).expect("flat envelope");
        assert_eq!(env_flat.code.as_deref(), Some("rate_limit_exceeded"));
        assert_eq!(env_flat.message.as_deref(), Some("Slow down"));

        // Non-envelope JSON object string inside message is preserved verbatim.
        let non_env_msg = r#"{"error":{"message":"{\"foo\":1}"}}"#;
        let env_plain = extract_provider_error_envelope(non_env_msg).expect("plain envelope");
        assert_eq!(env_plain.message.as_deref(), Some(r#"{"foo":1}"#));

        // Empty, malformed, primitive, empty array, and non-object array return None.
        for bad in [
            "", "   ", "not json", "{broken", "[]", "[123]", "\"str\"", "42", "null",
        ] {
            assert!(
                extract_provider_error_envelope(bad).is_none(),
                "expected None for {bad:?}"
            );
        }
    }

    #[test]
    fn quota_exhaustion_classifier_detects_gemini_array_and_double_encoded_envelopes() {
        assert!(is_quota_exhausted_http_error(
            429,
            r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Quota exceeded"}}]"#
        ));
        // Without the literal word "quota", structured RESOURCE_EXHAUSTED must still match.
        assert!(is_quota_exhausted_http_error(
            429,
            r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Limit reached"}}]"#
        ));
        // Double-encoded JSON with escaped unicode/code must match.
        assert!(is_quota_exhausted_http_error(
            429,
            r#"{"error":{"message":"{\"error\":{\"code\":\"insufficient_quota\",\"message\":\"\u4f59\u989d\u4e0d\u8db3\"}}"}}"#
        ));
        // Gemini array per-minute burst must remain non-quota.
        assert!(!is_quota_exhausted_http_error(
            429,
            r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"GenerateContentInputTokensPerModelPerMinute exceeded"}}]"#
        ));
        // Google Gemini "Quota exceeded for quota metric ... requests per minute"
        // is a per-minute burst rate limit, not daily/billing quota exhaustion.
        assert!(!is_quota_exhausted_http_error(
            429,
            r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Quota exceeded for quota metric 'Generate Content API requests per minute' and limit 'GenerateContent request limit per minute for a region'."}}]"#
        ));
        // Google AI Studio spend-based rate limit (rolling spending-rate throttle
        // under RESOURCE_EXHAUSTED) must stay a retryable rate limit, never quota.
        let google_spend_rate_limit_arr = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You exceeded your spend-based rate limit. Your spending rate has exceeded the allowed limit for your account's billing history and tier. Please reduce the rate of your requests or wait before retrying. For more information, head to: https://aistudio.google.com/docs/rate-limits#spend-rate-limits"}}]"#;
        let google_spend_rate_limit_obj = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You exceeded your spend-based rate limit. Your spending rate has exceeded the allowed limit for your account's billing history and tier. Please reduce the rate of your requests or wait before retrying. For more information, head to: https://aistudio.google.com/docs/rate-limits#spend-rate-limits"}}"#;
        assert!(!is_quota_exhausted_http_error(
            429,
            google_spend_rate_limit_arr
        ));
        assert!(!is_quota_exhausted_http_error(
            429,
            google_spend_rate_limit_obj
        ));
        // Google AI Studio temporary monthly-spending-cap throttle (production shape
        // `mxxtr070bhr8bl` / `03775878-32ee-42ff-ae9e-c5fe7e02e9b5`) uses hyphenated
        // `rate-limited` and preventive wording ("to prevent exceeding") and recovers
        // seconds later; it must stay a transient rate limit, never quota exhaustion.
        let google_temp_spend_cap_arr = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Your project is temporarily rate-limited to prevent exceeding its monthly spending cap. Please raise your project spend cap or wait before retrying."}}]"#;
        let google_temp_spend_cap_obj = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Your project is temporarily rate-limited to prevent exceeding its monthly spending cap. Please raise your project spend cap or wait before retrying."}}"#;
        let google_temp_spend_cap_plain = "Your project is temporarily rate-limited to prevent exceeding its monthly spending cap. Please raise your project spend cap or wait before retrying.";
        let google_temp_spend_limit_variant = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Your project is temporarily rate-limited to prevent exceeding its monthly spend limit. Please raise your project spend limit or wait before retrying."}}]"#;
        for body in [
            google_temp_spend_cap_arr,
            google_temp_spend_cap_obj,
            google_temp_spend_cap_plain,
            google_temp_spend_limit_variant,
        ] {
            assert!(
                !is_quota_exhausted_http_error(429, body),
                "temporary preventive rate limit must stay retryable: {body}"
            );
            assert!(
                is_misclassified_transient_rate_limit_detail(body),
                "stale durable row carrying temporary rate-limit detail must self-heal: {body}"
            );
        }
        assert!(is_misclassified_transient_rate_limit_detail(
            google_spend_rate_limit_arr
        ));
        // Genuine hard monthly spending-cap exhaustion (without temporary/preventive
        // rate-limit prose) and depleted credit balances MUST still classify as quota.
        let hard_spend_cap_exceeded = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Your project has exceeded its monthly spending cap. Please raise your project spend cap."}}"#;
        let codex_credit_exhausted = r#"{"error":{"code":"credit_balance_exhausted","message":"credit_balance_exhausted: You have no credits remaining. Add credits to continue using the API at https://platform.openai.com/settings/organization/billing/."}}"#;
        assert!(is_quota_exhausted_http_error(429, hard_spend_cap_exceeded));
        assert!(is_quota_exhausted_http_error(429, codex_credit_exhausted));
        assert!(!is_misclassified_transient_rate_limit_detail(
            hard_spend_cap_exceeded
        ));
        assert!(!is_misclassified_transient_rate_limit_detail(
            codex_credit_exhausted
        ));
        assert!(!is_misclassified_transient_rate_limit_detail(""));
        assert!(!is_misclassified_transient_rate_limit_detail(
            "OAuth plan quota exhausted"
        ));
        // Conversely, Google AI Studio's genuine billing/current-quota exhaustion
        // STILL includes `https://aistudio.google.com/docs/rate-limits` in its URL
        // and MUST still classify as quota exhaustion.
        let google_real_quota = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You exceeded your current quota, please check your plan and billing details. For more information on this error, head to: https://aistudio.google.com/docs/rate-limits. To monitor your current usage, head to: https://aistudio.google.com/rate-limit. Prepay accounts can move to a higher tier by adding funds at https://aistudio.google.com/billing."}}]"#;
        assert!(is_quota_exhausted_http_error(429, google_real_quota));
        assert!(!is_misclassified_transient_rate_limit_detail(
            google_real_quota
        ));
        // Chinese gateway RESOURCE_EXHAUSTED rate-limit throttling must stay non-quota.
        assert!(!is_quota_exhausted_http_error(
            429,
            r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"请求过于频繁，触发限流，请稍后重试"}}"#
        ));
    }

    #[test]
    fn credential_rejection_classifier_covers_google_400_and_401_without_payload_400() {
        for (status, body) in [
            (
                400,
                r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}"#,
            ),
            (
                400,
                r#"[{"error":{"code":400,"message":"Please pass a valid API key","status":"INVALID_ARGUMENT"}}]"#,
            ),
            (
                401,
                r#"{"error":{"type":"invalid_request_error","code":"invalid_api_key","message":"Incorrect API key provided"}}"#,
            ),
            (401, ""),
        ] {
            assert!(
                is_credential_rejection_http_error(status, body),
                "expected credential rejection for ({status}, {body})"
            );
        }
        for (status, body) in [
            (
                400,
                r#"{"error":{"code":400,"message":"Invalid field: temperature","status":"INVALID_ARGUMENT"}}"#,
            ),
            (
                400,
                r#"{"error":{"code":"invalid_request_error","message":"max_tokens must be positive"}}"#,
            ),
            (402, "payment required"),
            (
                429,
                r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"Quota exceeded"}}"#,
            ),
            (500, "internal error"),
            (307, "API key not valid. Please pass a valid API key."),
        ] {
            assert!(
                !is_credential_rejection_http_error(status, body),
                "expected non-credential for ({status}, {body})"
            );
        }
    }
}
