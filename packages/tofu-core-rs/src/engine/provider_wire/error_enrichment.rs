//! Multi-source error enrichment, usage metadata stamping, region/geo classification, and prompt-cache keys.

use super::*;

pub(in crate::engine) fn target_source_label(target: &WireEndpointTarget) -> String {
    if !target.provider_id.is_empty() {
        target.provider_id.clone()
    } else if !target.base_url.is_empty() {
        target.base_url.clone()
    } else {
        target.wire_model_id.clone()
    }
}

pub(in crate::engine) fn build_failed_source_entry(
    target: &WireEndpointTarget,
    status: u16,
    kind: &str,
    now_ms: u64,
    reset_at_ms: Option<u64>,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("provider_id".to_owned(), json!(target_source_label(target)));
    obj.insert("wire_model_id".to_owned(), json!(target.wire_model_id));
    if !target.credential_id.is_empty() {
        obj.insert("credential_id".to_owned(), json!(target.credential_id));
    }
    if !target.account_id.is_empty() {
        obj.insert("account_id".to_owned(), json!(target.account_id));
    }
    obj.insert("status".to_owned(), json!(status));
    obj.insert("kind".to_owned(), json!(kind));
    if let Some(ms) = reset_at_ms.filter(|&m| m > now_ms) {
        let delta_secs = ms.saturating_sub(now_ms).div_ceil(1000);
        obj.insert("resets_at".to_owned(), json!(ms / 1000));
        obj.insert("retry_after_seconds".to_owned(), json!(delta_secs));
    }
    Value::Object(obj)
}

/// A Codex ChatGPT-account capability boundary: the provider rejects the
/// requested model as not in its accessible catalog. This is a deterministic
/// provider-wide fact (all linked accounts share the same ChatGPT-account
/// catalog), never a transient fault to retry.
pub(in crate::engine) fn is_codex_chatgpt_account_unsupported_detail(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("not supported when using codex with a chatgpt account")
        || lower.contains("model_not_in_accessible_catalog")
}

pub(in crate::engine) fn is_codex_chatgpt_account_endpoint(target: &WireEndpointTarget) -> bool {
    target.provider_id.eq_ignore_ascii_case("oauth_codex")
        || target
            .base_url
            .to_ascii_lowercase()
            .contains("chatgpt.com/backend-api/codex")
}

pub(in crate::engine) fn is_model_not_found_detail(detail: &str) -> bool {
    is_codex_chatgpt_account_unsupported_detail(detail)
        || extract_provider_error_envelope(detail).is_some_and(|env| {
            env.has_any_code(&[
                "model_not_found",
                "deployment_not_found",
                "upstream_model_not_found",
            ])
        })
}

pub(in crate::engine) fn enrich_multi_source_error_detail(
    status: u16,
    model: &str,
    raw_detail: &str,
    failed_sources: &[Value],
) -> String {
    let env = extract_provider_error_envelope(raw_detail);
    let base_msg = unwrap_provider_error_message(raw_detail)
        .unwrap_or_else(|| format!("HTTP {status} for model `{model}`"));
    let summary: Vec<String> = failed_sources
        .iter()
        .map(|s| {
            let prov = s
                .get("provider_id")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let st = s
                .get("status")
                .and_then(Value::as_u64)
                .unwrap_or(u64::from(status));
            let kind = s.get("kind").and_then(Value::as_str).unwrap_or("error");
            format!("{prov} ({st} {kind})")
        })
        .collect();
    let message = if summary.is_empty() {
        base_msg
    } else {
        format!("{base_msg} [failed sources: {}]", summary.join(", "))
    };
    let mut err_obj = serde_json::Map::new();
    if let Some(ref e) = env {
        if let Some(ref code) = e.code {
            err_obj.insert("code".to_owned(), json!(code));
        }
        if let Some(ref st) = e.status {
            err_obj.insert("status".to_owned(), json!(st));
        }
        if let Some(ref ty) = e.err_type {
            err_obj.insert("type".to_owned(), json!(ty));
        }
    }
    err_obj.insert("message".to_owned(), json!(message));
    err_obj.insert("sources".to_owned(), Value::Array(failed_sources.to_vec()));
    json!({ "error": err_obj }).to_string()
}

pub(in crate::engine) fn build_all_open_error_detail(
    model: &str,
    targets: &[WireEndpointTarget],
    cb: &ProviderCircuitBreaker,
    owner_user_id: u64,
    now_ms: u64,
) -> Option<String> {
    let mut sources = Vec::new();
    let mut earliest_ms: Option<u64> = None;
    let mut all_quota = true;
    let mut first_prev_detail: Option<String> = None;
    for target in targets {
        let (reset_ms, _exact, is_quota, prev_detail) =
            cb.target_open_until_for_owner(owner_user_id, target)?;
        all_quota &= is_quota;
        earliest_ms = Some(earliest_ms.map_or(reset_ms, |prev| prev.min(reset_ms)));
        if first_prev_detail.is_none() {
            first_prev_detail = prev_detail
                .as_deref()
                .and_then(unwrap_provider_error_message);
        }
        let kind = if is_quota { "quota" } else { "ratelimit" };
        sources.push(build_failed_source_entry(
            target,
            429,
            kind,
            now_ms,
            Some(reset_ms),
        ));
    }
    let reset_ms = earliest_ms?;
    let delta_secs = reset_ms.saturating_sub(now_ms).div_ceil(1000);
    let err_type = if all_quota {
        "insufficient_quota"
    } else {
        "rate_limit_error"
    };
    let err_code = if all_quota {
        "insufficient_quota"
    } else {
        "rate_limit_exceeded"
    };
    let source_names: Vec<String> = targets.iter().map(target_source_label).collect();
    let message = first_prev_detail.unwrap_or_else(|| {
        if all_quota {
            format!(
                "All configured sources for model `{model}` ({}) are quota-exhausted until unix_ms={reset_ms} (retry in {delta_secs}s).",
                source_names.join(", ")
            )
        } else {
            format!(
                "All configured sources for model `{model}` ({}) are cooling down after HTTP 429 (earliest retry in {delta_secs}s, unix_ms={reset_ms}).",
                source_names.join(", ")
            )
        }
    });
    Some(
        json!({
            "error": {
                "type": err_type,
                "code": err_code,
                "resets_at": reset_ms / 1000,
                "retry_after_seconds": delta_secs,
                "sources": sources,
                "message": message,
            }
        })
        .to_string(),
    )
}

/// Build an immediate synthetic [`ProviderOutcome::HttpError`] when every target
/// for `model` is blocked in either legacy exact-reset quota maps or the unified
/// [`tofu_model_routing::resilience::SupplyHealthAuthority`] (e.g. persistent
/// 401/403/404 `NeedsAttention` or dead loopback `TransportOrUpstream` cooling).
pub(in crate::engine) fn build_all_unavailable_outcome(
    model: &str,
    targets: &[WireEndpointTarget],
    cb: &ProviderCircuitBreaker,
    owner_user_id: u64,
    now_ms: u64,
) -> Option<ProviderOutcome> {
    if targets.is_empty() {
        return None;
    }
    use tofu_model_routing::resilience::{FailureClass, RouteAvailability};
    let authority = cb.authority();
    let has_non_429_authority_block = targets.iter().any(|target| {
        let route = target.to_route_identity(model, 0);
        matches!(
            authority.evaluate_route("", owner_user_id, &route, 0, now_ms),
            RouteAvailability::Unavailable {
                failure_class: Some(
                    FailureClass::AuthInvalid
                        | FailureClass::PermissionOrRegion
                        | FailureClass::ModelUnsupported
                        | FailureClass::TransportOrUpstream
                        | FailureClass::EmptyOrMalformed
                        | FailureClass::RequestInvalid
                        | FailureClass::ContentPolicy
                        | FailureClass::ContextOverflow
                ),
                ..
            }
        )
    });
    if !has_non_429_authority_block {
        if let Some(detail_json) =
            build_all_open_error_detail(model, targets, cb, owner_user_id, now_ms)
        {
            return Some(ProviderOutcome::HttpError {
                status: 429,
                partial_text: String::new(),
                detail: detail_json,
            });
        }
    }
    let mut sources = Vec::new();
    let mut best_status: Option<u16> = None;
    let mut best_class: Option<FailureClass> = None;
    let mut earliest_wake: Option<u64> = None;
    let mut first_detail: Option<String> = None;
    for target in targets {
        let route = target.to_route_identity(model, 0);
        let (failure_class, earliest_wake_at_ms, detail) =
            match authority.evaluate_route("", owner_user_id, &route, 0, now_ms) {
                RouteAvailability::Unavailable {
                    failure_class,
                    earliest_wake_at_ms,
                    detail,
                    ..
                } => (failure_class, earliest_wake_at_ms, detail),
                _ => {
                    let (reset_ms, _exact, is_quota, prev_detail) =
                        cb.target_open_until_for_owner(owner_user_id, target)?;
                    let class = if is_quota {
                        Some(FailureClass::QuotaExhausted)
                    } else {
                        Some(FailureClass::RateLimitBurst)
                    };
                    (class, Some(reset_ms), prev_detail)
                }
            };
        let status = match failure_class {
            Some(FailureClass::QuotaExhausted | FailureClass::RateLimitBurst) => 429,
            Some(FailureClass::AuthInvalid) => 401,
            Some(FailureClass::PermissionOrRegion) => 403,
            Some(FailureClass::ModelUnsupported) => 404,
            Some(FailureClass::TransportOrUpstream) | None => 503,
            Some(FailureClass::EmptyOrMalformed) => 502,
            Some(FailureClass::RequestInvalid) => 400,
            Some(FailureClass::ContentPolicy) => 450,
            Some(FailureClass::ContextOverflow) => 413,
        };
        let kind = match failure_class {
            Some(FailureClass::QuotaExhausted) => "quota",
            Some(FailureClass::RateLimitBurst) => "ratelimit",
            Some(FailureClass::AuthInvalid) => "unauthorized",
            Some(FailureClass::PermissionOrRegion) => "permission",
            Some(FailureClass::ModelUnsupported) => "not_found",
            _ => "unavailable",
        };
        if best_status.is_none() {
            best_status = Some(status);
            best_class = failure_class;
        }
        if let Some(wake) = earliest_wake_at_ms.filter(|&ms| ms > now_ms) {
            earliest_wake = Some(earliest_wake.map_or(wake, |prev| prev.min(wake)));
        }
        if first_detail.is_none() {
            first_detail = detail
                .as_deref()
                .and_then(unwrap_provider_error_message)
                .or(detail);
        }
        sources.push(build_failed_source_entry(
            target,
            status,
            kind,
            now_ms,
            earliest_wake_at_ms,
        ));
    }
    let status = best_status.unwrap_or(503);
    let (err_type, err_code) = match best_class {
        Some(FailureClass::QuotaExhausted) => ("insufficient_quota", "insufficient_quota"),
        Some(FailureClass::RateLimitBurst) => ("rate_limit_error", "rate_limit_exceeded"),
        Some(FailureClass::AuthInvalid) => ("authentication_error", "unauthorized"),
        Some(FailureClass::PermissionOrRegion) => ("permission_error", "forbidden"),
        Some(FailureClass::ModelUnsupported) => ("not_found_error", "model_not_found"),
        _ => ("endpoint_unreachable", "endpoint_unreachable"),
    };
    let source_names: Vec<String> = targets.iter().map(target_source_label).collect();
    let message = first_detail.unwrap_or_else(|| {
        format!(
            "All configured sources for model `{model}` ({}) are currently unavailable ({err_code}).",
            source_names.join(", ")
        )
    });
    let mut err_obj = serde_json::Map::new();
    err_obj.insert("type".to_owned(), json!(err_type));
    err_obj.insert("code".to_owned(), json!(err_code));
    if let Some(wake) = earliest_wake {
        err_obj.insert("resets_at".to_owned(), json!(wake / 1000));
        err_obj.insert(
            "retry_after_seconds".to_owned(),
            json!(wake.saturating_sub(now_ms).div_ceil(1000)),
        );
    }
    err_obj.insert("sources".to_owned(), Value::Array(sources));
    err_obj.insert("message".to_owned(), json!(message));
    Some(ProviderOutcome::HttpError {
        status,
        partial_text: String::new(),
        detail: json!({ "error": err_obj }).to_string(),
    })
}

pub(in crate::engine) fn enrich_rate_limit_error_detail(
    status: u16,
    model: &str,
    raw_detail: &str,
    failed_sources: &[Value],
) -> String {
    if failed_sources.is_empty() {
        return raw_detail.to_owned();
    }
    let was_quota = is_quota_exhausted_http_error(status, raw_detail)
        || failed_sources
            .iter()
            .all(|s| s.get("kind").and_then(Value::as_str) == Some("quota"));
    let earliest_resets_at = failed_sources
        .iter()
        .filter_map(|s| s.get("resets_at").and_then(Value::as_u64))
        .min();
    let earliest_retry_secs = failed_sources
        .iter()
        .filter_map(|s| s.get("retry_after_seconds").and_then(Value::as_u64))
        .min();
    let raw_message = unwrap_provider_error_message(raw_detail)
        .unwrap_or_else(|| format!("HTTP {status} for model `{model}`"));
    let (err_type, err_code) = if was_quota {
        ("insufficient_quota", "insufficient_quota")
    } else if status == 529 {
        ("overloaded_error", "overloaded_error")
    } else {
        ("rate_limit_error", "rate_limit_exceeded")
    };
    let mut err_obj = serde_json::Map::new();
    err_obj.insert("type".to_owned(), json!(err_type));
    err_obj.insert("code".to_owned(), json!(err_code));
    err_obj.insert("message".to_owned(), json!(raw_message));
    if let Some(resets_at) = earliest_resets_at {
        err_obj.insert("resets_at".to_owned(), json!(resets_at));
    }
    if let Some(secs) = earliest_retry_secs {
        err_obj.insert("retry_after_seconds".to_owned(), json!(secs));
    }
    err_obj.insert("sources".to_owned(), Value::Array(failed_sources.to_vec()));
    json!({ "error": err_obj }).to_string()
}

pub(in crate::engine) fn stamp_dispatch_usage_metadata(
    usage: &mut Value,
    target: &WireEndpointTarget,
    trace_id: &str,
    stream_elapsed_ms: u64,
    first_token_ms: Option<u64>,
) {
    if !usage.is_object() {
        *usage = Value::Object(serde_json::Map::new());
    }
    let Some(map) = usage.as_object_mut() else {
        return;
    };
    map.entry("stream_elapsed_ms".to_owned())
        .or_insert_with(|| json!(stream_elapsed_ms));
    if let Some(ttft_ms) = first_token_ms {
        map.entry("ttft_ms".to_owned())
            .or_insert_with(|| json!(ttft_ms));
    }
    if !trace_id.is_empty() {
        map.entry("trace_id".to_owned())
            .or_insert_with(|| json!(trace_id));
    }
    let mut dispatch = map
        .get("_dispatch")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if !target.wire_model_id.is_empty() {
        dispatch
            .entry("model".to_owned())
            .or_insert_with(|| json!(target.wire_model_id));
    }
    dispatch
        .entry("protocol".to_owned())
        .or_insert_with(|| json!(target.protocol.name()));
    if !target.provider_id.is_empty() {
        dispatch
            .entry("provider_id".to_owned())
            .or_insert_with(|| json!(target.provider_id));
    }
    if !target.credential_id.is_empty() {
        dispatch
            .entry("key".to_owned())
            .or_insert_with(|| json!(target.credential_id));
    }
    if !target.key_tail.is_empty() {
        dispatch
            .entry("key_tail".to_owned())
            .or_insert_with(|| json!(target.key_tail));
    }
    if !target.subscription_provider.is_empty() {
        dispatch
            .entry("subscription_provider".to_owned())
            .or_insert_with(|| json!(target.subscription_provider));
    }
    if !target.account_id.is_empty() {
        dispatch
            .entry("account_id".to_owned())
            .or_insert_with(|| json!(target.account_id));
    }
    if !target.account_label.is_empty() {
        dispatch
            .entry("account_label".to_owned())
            .or_insert_with(|| json!(target.account_label));
    }
    if !dispatch.is_empty() {
        map.insert("_dispatch".to_owned(), Value::Object(dispatch));
    }
}

pub(in crate::engine) fn codex_lineage_uuid(lineage: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("tofu-codex-session:{lineage}").as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

pub(in crate::engine) fn fresh_request_uuid() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    use sha2::{Digest, Sha256};
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut b = [0u8; 16];
    #[cfg(unix)]
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .is_ok();
    #[cfg(not(unix))]
    let filled = false;
    if !filled {
        let digest =
            Sha256::digest(format!("tofu-req:{now_ns}:{seq}:{}", std::process::id()).as_bytes());
        b.copy_from_slice(&digest[..16]);
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

pub(in crate::engine) fn project_subscription_quota_json(
    current: &UpstreamQuotaSnapshot,
    previous: Option<&UpstreamQuotaSnapshot>,
) -> Option<Value> {
    let build_win = |win: &UpstreamQuotaWindow, prev: Option<&UpstreamQuotaWindow>| -> Value {
        let used = win.used_percent.clamp(0.0, 100.0);
        let remaining = (100.0 - used).clamp(0.0, 100.0);
        let mut obj = serde_json::Map::new();
        if let Some(mins) = win.window_minutes {
            obj.insert("window_minutes".to_owned(), json!(mins));
        }
        obj.insert("used_percent".to_owned(), json!(used));
        obj.insert("remaining_percent".to_owned(), json!(remaining));
        if let Some(reset_ms) = win.reset_at_ms {
            obj.insert("reset_at_ms".to_owned(), json!(reset_ms));
        }
        if let Some(p) = prev {
            let delta = (used - p.used_percent).max(0.0);
            obj.insert("has_previous_snapshot".to_owned(), json!(true));
            obj.insert("observed_delta_percent".to_owned(), json!(delta));
        }
        Value::Object(obj)
    };
    let mut out = serde_json::Map::new();
    if let Some(ref pri) = current.primary {
        out.insert(
            "primary".to_owned(),
            build_win(pri, previous.and_then(|p| p.primary.as_ref())),
        );
    }
    if let Some(ref sec) = current.secondary {
        out.insert(
            "secondary".to_owned(),
            build_win(sec, previous.and_then(|p| p.secondary.as_ref())),
        );
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

pub(in crate::engine) fn is_invalid_encrypted_content_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("encrypted_content")
        || lower.contains("invalid_encrypted")
        || (lower.contains("reasoning") && lower.contains("decrypt"))
}

pub(in crate::engine) fn is_stream_options_unsupported_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("stream_options")
        && (lower.contains("unsupported")
            || lower.contains("unknown")
            || lower.contains("unrecognized")
            || lower.contains("not allowed")
            || lower.contains("invalid")
            || lower.contains("extra_forbidden"))
}

pub(in crate::engine) fn is_prompt_cache_key_unsupported_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("prompt_cache_key")
        && (lower.contains("unsupported")
            || lower.contains("unknown")
            || lower.contains("unrecognized")
            || lower.contains("not allowed")
            || lower.contains("not permitted")
            || lower.contains("not supported")
            || lower.contains("unexpected")
            || lower.contains("invalid")
            || lower.contains("extra_forbidden"))
}

pub(in crate::engine) fn is_function_calling_unsupported_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("function calling is not enabled")
        || lower.contains("does not support tools")
        || lower.contains("does not support function")
        || lower.contains("tool use is not supported")
        || lower.contains("tools is not supported")
        || lower.contains("tools are not supported")
}

pub(in crate::engine) fn is_developer_instruction_unsupported_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("developer instruction is not enabled")
        || lower.contains("system instruction is not enabled")
        || lower.contains("system role is not supported")
        || lower.contains("system messages are not supported")
}

pub(in crate::engine) fn fold_system_messages(messages: &[Arc<Message>]) -> Vec<Arc<Message>> {
    let mut sys_parts: Vec<&str> = Vec::new();
    let mut rest: Vec<Arc<Message>> = Vec::with_capacity(messages.len());
    for msg in messages {
        if msg.role == crate::engine::types::Role::System {
            let trimmed = msg.content.trim();
            if !trimmed.is_empty() {
                sys_parts.push(trimmed);
            }
        } else {
            rest.push(Arc::clone(msg));
        }
    }
    if sys_parts.is_empty() {
        return rest;
    }
    let joined = sys_parts.join("\n\n");
    if let Some(pos) = rest
        .iter()
        .position(|m| m.role == crate::engine::types::Role::User)
    {
        let mut first_user = (*rest[pos]).clone();
        first_user.content = if first_user.content.is_empty() {
            joined
        } else {
            format!("[Instructions]\n{joined}\n\n{}", first_user.content)
        };
        rest[pos] = Arc::new(first_user);
    } else {
        rest.insert(
            0,
            Arc::new(Message::text(crate::engine::types::Role::User, joined)),
        );
    }
    rest
}

/// Explicit provider denial, distinct from a transient transport or account error.
pub fn is_region_restriction(status: u16, detail: &str) -> bool {
    status == 403
        && tofu_model_routing::health::extract_provider_error_envelope(detail)
            .is_some_and(|e| e.has_any_code(&["regionerror"]))
}

pub(in crate::engine) fn is_geo_blocked_http_error(status: u16, detail: &str) -> bool {
    if !matches!(status, 400 | 403) {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("user location is not supported for the api use")
        || lower.contains("unsupported_country_region_territory")
        || lower.contains("country, region, or territory not supported")
}

/// Default gateway profile traits for third-party Anthropic-protocol Claude
/// gateways (e.g. FRIDAY / Bedrock-backed proxies) whose upstream enforces a
/// 448-byte tool-name list budget (`route.rs::tool_name_budget_bytes`).
///
/// Direct `api.anthropic.com` / `*.anthropic.com` endpoints and loopback mocks
/// do not carry this gateway constraint and return an empty profile list.
pub fn default_gateway_profiles(
    base_url: &str,
    protocol: Protocol,
    wire_model_id: &str,
) -> Vec<Value> {
    if protocol != Protocol::Anthropic || !crate::route::is_claude(wire_model_id) {
        return Vec::new();
    }
    let host = url::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default();
    if host.is_empty()
        || host == "anthropic.com"
        || host.ends_with(".anthropic.com")
        || target_is_loopback(&host)
    {
        return Vec::new();
    }
    vec![json!({
        "hosts": [host],
        "traits": {
            "anthropic_claude_tool_name_budget_bytes": 448
        }
    })]
}

/// Official OpenAI/Codex host-suffix check on the parsed `base_url` host:
/// `api.openai.com`, `chatgpt.com`, or any subdomain of `openai.com` /
/// `chatgpt.com` (case-insensitive). Scheme and proxy/direct routing are not
/// inspected; compatible third-party hosts stay opt-in.
pub(in crate::engine) fn is_official_openai_endpoint(base_url: &str) -> bool {
    let Ok(url) = url::Url::parse(base_url) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    host == "api.openai.com"
        || host == "chatgpt.com"
        || host.ends_with(".openai.com")
        || host.ends_with(".chatgpt.com")
}

/// Default-safe gate for OpenAI-wire `prompt_cache_key`:
/// - explicit `"supported"` on the matching wire enables it;
/// - explicit `"unsupported"` or `"unknown"` never enables it (so `unknown`
///   opts out even when a declaration is present on an official endpoint);
/// - without a declaration, only an official OpenAI/Codex host suffix enables
///   it (see `is_official_openai_endpoint`); compatible endpoints stay opt-in.
pub(in crate::engine) fn supports_openai_prompt_cache_key(target: &WireEndpointTarget) -> bool {
    let wire = match target.protocol {
        Protocol::OpenAi => "openai",
        Protocol::Responses => "responses",
        _ => return false,
    };
    match crate::route::route_feature_declaration(
        target.inference_profile.as_ref(),
        "prompt_cache_key",
        wire,
    ) {
        Some("supported") => true,
        Some(_) => false,
        None => is_official_openai_endpoint(&target.base_url),
    }
}

pub(in crate::engine) fn derive_prompt_cache_key(lineage: &str, model: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(lineage.as_bytes());
    hasher.update(b":");
    hasher.update(model.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("tofu:{}", &digest[..24])
}

pub(in crate::engine) fn contains_system_section(payload: &[u8], section: &str) -> bool {
    let Ok(body) = serde_json::from_slice::<Value>(payload) else {
        return false;
    };
    let contains = |text: &Value| text.as_str().is_some_and(|text| text.contains(section));
    let contains_parts = |value: &Value| {
        contains(value)
            || value
                .as_array()
                .into_iter()
                .flatten()
                .any(|part| contains(&part["text"]))
    };
    ["system", "instructions"]
        .into_iter()
        .any(|key| contains_parts(&body[key]))
        || ["systemInstruction", "system_instruction"]
            .into_iter()
            .any(|key| contains_parts(&body[key]["parts"]))
        || ["messages", "input"].into_iter().any(|key| {
            body[key].as_array().into_iter().flatten().any(|message| {
                matches!(
                    message["role"].as_str(),
                    Some("system" | "developer" | "user")
                ) && contains_parts(&message["content"])
            })
        })
        || body["contents"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|content| contains_parts(&content["parts"]))
}
