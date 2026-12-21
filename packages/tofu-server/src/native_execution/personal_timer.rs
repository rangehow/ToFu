use std::sync::Arc;
use std::time::SystemTime;

use http::StatusCode;
use serde_json::{json, Value};
use tofu_core_rs::engine::oauth::OAuthTokenManager;
use tofu_core_rs::engine::provider_wire::{ProviderCircuitBreaker, StreamingTransportPort};
use tofu_front_host::routes::execution::TaskExecutionFailure;

pub(super) fn utc_iso_now() -> String {
    let secs = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}")
}

pub(super) fn parse_personal_timer_verdict(raw: &str) -> (bool, String) {
    let trimmed = raw.trim();
    let candidate = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|rest| rest.trim().strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    let parsed = serde_json::from_str::<Value>(candidate).ok().or_else(|| {
        let start = candidate.find('{')?;
        let end = candidate.rfind('}')?;
        (end > start)
            .then(|| serde_json::from_str::<Value>(&candidate[start..=end]).ok())
            .flatten()
    });
    if let Some(obj) = parsed.as_ref().and_then(Value::as_object) {
        let ready = obj.get("ready").and_then(Value::as_bool).unwrap_or(false);
        let reason = obj
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(if ready {
                "Condition met"
            } else {
                "Condition not yet met"
            })
            .chars()
            .take(500)
            .collect();
        return (ready, reason);
    }
    (false, "Model returned an unparseable timer verdict".into())
}

pub(super) fn check_unbilled_personal_timer(
    storage: &Arc<tofu_storage_client::StorageV2Client>,
    config_dir: &std::path::Path,
    request: tofu_front_host::routes::execution::PaidTimerCheckRequest,
    transport: Arc<dyn StreamingTransportPort>,
    circuit_breaker: Option<Arc<ProviderCircuitBreaker>>,
    oauth_manager: Option<Arc<OAuthTokenManager>>,
) -> Result<Value, TaskExecutionFailure> {
    use tofu_core_rs::engine::{
        cancel::CancelToken,
        provider_routing::{RouteLookup, StorageProviderResolver},
        types::{Message as CoreMessage, ProviderOutcome, Role as CoreRole},
    };
    use tofu_front_host::routes::execution::timer_contract::EVALUATION_WORKER_LEASE_MS;

    let unavailable = || {
        TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "timer_readiness_unavailable",
            "Timer readiness unavailable",
            "The configured model cannot complete a readiness check.",
        )
    };
    if request.owner != storage.owner_id() {
        return Err(unavailable());
    }
    let current = storage
        .query(
            "timer.get",
            json!({"timer_id": request.timer, "user_id": request.owner}).as_object(),
            None,
            None,
        )
        .map_err(|_| unavailable())?;
    if current.is_null() {
        return Ok(json!({"outcome": "missing"}));
    }
    if current["status"] != "active" {
        return Ok(json!({
            "outcome": "inactive",
            "status": current["status"],
        }));
    }
    if current["poll_count"].as_i64() != Some(request.poll_count) {
        return Ok(json!({
            "outcome": "stale_poll",
            "poll_count": current["poll_count"],
        }));
    }

    let mut lookup = RouteLookup::for_model(request.owner, &request.model);
    lookup.tenant_id = request.tenant;
    lookup.preferred_provider_id = request.preferred_provider;
    lookup.offering_id = request.offering;
    let mut resolver =
        StorageProviderResolver::for_storage_client(Arc::clone(storage), config_dir.to_path_buf());
    if let Some(oauth) = oauth_manager.as_ref() {
        resolver = resolver.with_oauth_manager(Arc::clone(oauth));
    }
    let route = resolver.resolve(&lookup).map_err(|_| unavailable())?;
    let route_model = route.logical_model_id.clone();
    let redactor = route.credential_redactor();
    let output = route.max_output_tokens.unwrap_or(1024).clamp(64, 1024);
    let messages = vec![
        CoreMessage::text(
            CoreRole::System,
            "Evaluate the readiness check and reply only with JSON containing a boolean ready and a short string reason. Use only the supplied check instruction. A missing or uncertain condition is not ready.",
        ),
        CoreMessage::text(CoreRole::User, request.instruction.as_str()),
    ];
    let cancel = CancelToken::new();
    let timeout = tokio::runtime::Handle::try_current().ok().map(|handle| {
        let cancel = cancel.clone();
        handle.spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(EVALUATION_WORKER_LEASE_MS)).await;
            cancel.cancel("timer evaluation lease elapsed");
        })
    });
    let request_id = format!(
        "timer-personal-check:{}:{}:{}",
        request.owner, request.poll_count, request.timer
    );
    let (outcome, entered) = crate::metered_text::invoke(crate::metered_text::InvokeRequest {
        owner_user_id: request.owner,
        route,
        output_tokens: output,
        transport,
        lineage: "timer_check",
        trace_id: request_id,
        messages,
        cancel: &cancel,
        circuit_breaker,
        oauth_manager,
    });
    if let Some(handle) = timeout {
        handle.abort();
    }
    let (true, ProviderOutcome::Completed { text, usage, .. }) = (entered, outcome) else {
        return Err(unavailable());
    };
    let redacted_text = redactor.redact(&text);
    let (ready, reason) = parse_personal_timer_verdict(&redacted_text);
    let next_poll = request.poll_count.saturating_add(1);
    let decision = if ready { "ready" } else { "wait" };
    let poll_time = utc_iso_now();
    let poll_id = format!("personal.{}.p{next_poll}", request.timer);
    let input_tokens = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let tokens_used = input_tokens
        .saturating_add(output_tokens)
        .min(i64::MAX as u64) as i64;
    storage
        .command(
            "timer.poll.commit",
            json!({
                "timer_id": request.timer,
                "user_id": request.owner,
                "poll_id": poll_id,
                "poll_time": poll_time,
                "decision": decision,
                "reason": reason,
                "check_output": decision,
                "tokens_used": tokens_used,
                "model": route_model,
                "raw_output": redacted_text,
                "tier": "llm",
            })
            .as_object(),
            Some(&format!("timer-personal-poll:{poll_id}")),
            None,
        )
        .map_err(|_| unavailable())?;
    let updated = storage
        .query(
            "timer.get",
            json!({"timer_id": request.timer, "user_id": request.owner}).as_object(),
            None,
            None,
        )
        .ok();
    let outcome = if updated
        .as_ref()
        .is_some_and(|row| row["status"].as_str() == Some("exhausted"))
    {
        "exhausted"
    } else {
        decision
    };
    let final_poll_count = updated
        .as_ref()
        .and_then(|row| row["poll_count"].as_i64())
        .unwrap_or(next_poll);
    Ok(json!({
        "outcome": outcome,
        "poll_count": final_poll_count,
        "reason": reason,
    }))
}
