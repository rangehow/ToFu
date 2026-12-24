//! One attended, paid timer exchange using the selected owner's provider and wallet.

use crate::metered_text;
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use http::StatusCode;
use serde_json::{json, Value};
use tofu_core_rs::engine::{
    cancel::CancelToken,
    context::estimate_messages_tokens,
    oauth::OAuthTokenManager,
    provider_routing::{ModelRoutingStore, RouteLookup, StorageProviderResolver},
    provider_wire::{ProviderCircuitBreaker, StreamingTransportPort},
    types::{Message, ProviderOutcome, Role},
};
use tofu_core_utils::cost_engine::{billable_usage_evidence, validate_reported_usage_counters};
use tofu_core_utils::network_auth::route_specs::{NetworkRoutePolicy, ProxyEnvironment};
use tofu_front_host::routes::execution::timer_contract::{self, EVALUATION_WORKER_LEASE_MS};
use tofu_front_host::routes::execution::{PaidTimerCheckRequest, TaskExecutionFailure};
use tofu_storage_client::StorageV2Client;

fn unavailable() -> TaskExecutionFailure {
    TaskExecutionFailure::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "timer_readiness_unavailable",
        "Timer readiness unavailable",
        "The configured model cannot complete a paid readiness check.",
    )
}

fn pending() -> TaskExecutionFailure {
    TaskExecutionFailure::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "timer_usage_pending",
        "Timer usage pending",
        "The exact provider result or its usage is not yet confirmed.",
    )
}

#[allow(dead_code)]
pub(crate) fn check(
    client: &Arc<StorageV2Client>,
    config_dir: &Path,
    request: PaidTimerCheckRequest,
    transport: Arc<dyn StreamingTransportPort>,
) -> Result<Value, TaskExecutionFailure> {
    check_with_resilience(client, config_dir, request, transport, None, None)
}

pub(crate) fn check_with_resilience(
    client: &Arc<StorageV2Client>,
    config_dir: &Path,
    request: PaidTimerCheckRequest,
    transport: Arc<dyn StreamingTransportPort>,
    circuit_breaker: Option<Arc<ProviderCircuitBreaker>>,
    oauth_manager: Option<Arc<OAuthTokenManager>>,
) -> Result<Value, TaskExecutionFailure> {
    if request.owner != client.owner_id() {
        return Err(unavailable());
    }
    // The shared transport refuses missing or invalid saved policy. Detect
    // that configuration failure before creating a financial hold.
    NetworkRoutePolicy::load(config_dir, ProxyEnvironment::capture(), [], 0)
        .map_err(|_| unavailable())?;
    let mut lookup = RouteLookup::for_model(request.owner, &request.model);
    lookup.tenant_id = request.tenant;
    lookup.preferred_provider_id = request.preferred_provider;
    lookup.offering_id = request.offering;
    let authority = client
        .get_authority(request.owner, &lookup.tenant_id)
        .ok()
        .flatten()
        .ok_or_else(unavailable)?;
    let mut resolver =
        StorageProviderResolver::for_storage_client(client.clone(), config_dir.to_owned());
    if let Some(oauth) = oauth_manager.as_ref() {
        resolver = resolver.with_oauth_manager(Arc::clone(oauth));
    }
    let route = resolver.resolve(&lookup).map_err(|_| unavailable())?;
    if !metered_text::verified_chat_route(&route, authority["revision"].as_u64()) {
        return Err(unavailable());
    }
    let offer = authority["document"]["offerings"]
        .as_array()
        .and_then(|offers| {
            offers
                .iter()
                .find(|offer| offer["offering_id"] == route.offering_id)
        })
        .ok_or_else(unavailable)?;
    let context = offer["context_window"].as_u64().ok_or_else(unavailable)?;
    let messages = vec![
        Message::text(Role::System, "Evaluate the readiness check and reply only with JSON containing a boolean ready and a short string reason. Use only the supplied check instruction. A missing or uncertain condition is not ready."),
        Message::text(Role::User, request.instruction.as_str()),
    ];
    let output = route.max_output_tokens.unwrap_or(context).min(context);
    if output == 0
        || estimate_messages_tokens(&messages)
            .checked_add(output)
            .is_none_or(|input| input > context)
    {
        return Err(unavailable());
    }
    let charge =
        timer_contract::model_check_request_id(request.owner, request.poll_count, &request.timer);
    let payer = json!({
        "wallet":request.billing.wallet,"request_id":charge,
        "price":{"revision":route.revision,"offering":route.offering_id,"deployment":route.deployment_id,
            "model":route.logical_model_id,"provider":route.provider_id,"tenant_label":lookup.tenant_id,
            "output_tokens":output,"margin":request.billing.margin},
    });
    let worker = format!("timer-check:{}", uuid::Uuid::new_v4());
    let update = |field: &str, value: Value, phase: &str| {
        let mut body = serde_json::Map::new();
        body.insert("timer_id".to_owned(), Value::String(request.timer.clone()));
        body.insert("user_id".to_owned(), Value::from(request.owner));
        body.insert(field.to_owned(), value);
        client.command(
            "timer.update",
            Some(&body),
            Some(&format!("{worker}:{phase}")),
            None,
        )
    };
    let starting = Instant::now();
    let admitted = update(
        "paid_check",
        json!({
            "poll_count":request.poll_count,"worker_id":worker,"payer":payer,"instruction":request.instruction,
        }),
        "admit",
    )
    .map_err(|error| {
        if error.code == "database_conflict" { pending() } else { unavailable() }
    })?;
    match admitted["outcome"].as_str() {
        Some("insufficient_funds") => {
            return Err(TaskExecutionFailure::new(
                StatusCode::PAYMENT_REQUIRED,
                "insufficient_funds",
                "Insufficient funds",
                "The authenticated wallet cannot cover this timer check.",
            ))
        }
        Some("admitted") => {}
        Some("already_admitted") => return Err(pending()),
        Some(_) => return Ok(admitted),
        None => return Err(unavailable()),
    }
    let evaluation = admitted["evaluation"].clone();
    let model_step = |action: &str, observation: Option<Value>| {
        let mut step = json!({"action":action,"evaluation":evaluation});
        if let Some(observation) = observation {
            step["observation"] = observation;
        }
        update("model_transport", step, action)
    };
    if !model_step("begin", None).is_ok_and(|grant| grant["outcome"] == "entered") {
        if model_step("cancel_unstarted", None).is_ok() {
            return Ok(json!({"outcome":"inactive"}));
        }
        return Err(pending());
    }
    let redactor = route.credential_redactor();
    let cancel = CancelToken::new();
    let remaining =
        Duration::from_millis(EVALUATION_WORKER_LEASE_MS).saturating_sub(starting.elapsed());
    if remaining.is_zero() {
        cancel.cancel("timer evaluation lease elapsed");
    }
    let timeout = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(remaining).await;
            cancel.cancel("timer evaluation lease elapsed");
        })
    };
    let (outcome, entered) = metered_text::invoke(metered_text::InvokeRequest {
        owner_user_id: request.owner,
        route,
        output_tokens: output,
        transport,
        lineage: "timer_check",
        trace_id: charge,
        messages,
        cancel: &cancel,
        circuit_breaker,
        oauth_manager,
    });
    timeout.abort();
    let (
        true,
        ProviderOutcome::Completed {
            text,
            tool_calls,
            finish_reason,
            usage,
            reasoning_blocks: _,
        },
    ) = (entered, outcome)
    else {
        let _ = model_step("cancel_unstarted", None);
        return Err(pending());
    };
    if !tool_calls.is_empty()
        || validate_reported_usage_counters(&usage).is_err()
        || !model_step(
            "observe",
            Some(json!({
                "text":redactor.redact(&text),"finish_reason":finish_reason,
                "usage":billable_usage_evidence(&usage),
            })),
        )
        .is_ok_and(|observed| observed["outcome"] == "observed")
    {
        let _ = model_step("cancel_unstarted", None);
        return Err(pending());
    }
    let result = match model_step("publish_observation", None) {
        Ok(result) => result,
        Err(_) => {
            // A lost lease or failed poll projection cannot erase a completed provider charge.
            let _ = model_step("settle_observation", None);
            return Err(pending());
        }
    };
    if result["outcome"] == "inactive" {
        let _ = model_step("cancel_unstarted", None);
    }
    Ok(result)
}
