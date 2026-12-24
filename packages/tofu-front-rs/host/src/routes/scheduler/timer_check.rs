//! Owner-scoped HTTP handoff for the authority's exact literal readiness check.

use super::{local_iso_now, random_hex, timer_identity, NativeRoutes, RouteStorageError};
use crate::auth::AuthContext;
use crate::routes::execution::{CompactionBilling, PaidTimerCheckRequest, TaskExecutionFailure};
use serde_json::{json, Map, Value};
use tofu_contracts::timer_management::literal_condition;

pub(super) async fn check_literal(
    routes: &NativeRoutes,
    owner: u64,
    timer_id: &str,
    timer: &Value,
    due: bool,
) -> Result<Value, RouteStorageError> {
    let Some(count) = timer["poll_count"]
        .as_i64()
        .filter(|count| (0..i64::MAX).contains(count))
    else {
        return Ok(json!({"outcome":"unsupported"}));
    };
    if literal_condition(timer).is_none() {
        return Ok(json!({"outcome":"unsupported"}));
    }
    let nonce = random_hex(16).map_err(|_| {
        RouteStorageError::new(
            "database_internal",
            "Cannot assign a timer check",
            false,
            None,
            None,
        )
    })?;
    let mut check = json!({
        "poll_count":count, "now":local_iso_now(), "worker_id":format!("timer-check:{nonce}"),
    });
    if due {
        check["due"] = json!(true);
    }
    let mut payload = timer_identity(owner, timer_id);
    payload.insert("literal_check".into(), check);
    routes
        .command(
            "timer.update",
            payload,
            Some(format!("timer.check:{nonce}")),
        )
        .await
}

pub(super) async fn check_paid_model(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: u64,
    timer_id: &str,
    timer: &Value,
) -> Result<Option<Value>, TaskExecutionFailure> {
    if tofu_contracts::timer_management::model_check_instruction(timer).is_none() {
        return Ok(None);
    }
    let paid_billing = !principal.via_open_mode
        && !principal.account_user_id.is_empty()
        && crate::routes::billing::billing_enabled_async(routes.data_dir()).await;
    if paid_billing {
        if let Some(result) = recover_paid_model(routes, principal, owner, timer_id, timer).await? {
            return Ok(Some(result));
        }
    }
    // Allow personal/open-mode model-check timers using an unbilled wallet (`""`)
    // instead of returning 503 when billing is off or open mode is active.
    let wallet = if paid_billing {
        principal.account_user_id.clone()
    } else {
        String::new()
    };
    let tenant = principal.tenant_id.clone().unwrap_or_default();
    evaluate_model_timer(routes, owner, tenant, wallet, timer_id, timer).await
}

/// Evaluate a due model-check timer from the background timer loop in
/// personal/open mode (unbilled). Hosted billed deployments with authenticated
/// owner credentials require an authenticated wallet principal and are skipped.
pub(super) async fn check_model_background(
    routes: &NativeRoutes,
    owner: u64,
    timer_id: &str,
    timer: &Value,
) -> Result<Option<Value>, TaskExecutionFailure> {
    if tofu_contracts::timer_management::model_check_instruction(timer).is_none() {
        return Ok(None);
    }
    if crate::routes::billing::billing_enabled_async(routes.data_dir()).await {
        let mut cred_query = Map::new();
        cred_query.insert("owner_user_id".into(), json!(owner));
        cred_query.insert("tenant_id".into(), json!(""));
        let has_credentials = routes
            .query("credential.exists", cred_query)
            .await
            .ok()
            .and_then(|res| res.get("exists").and_then(Value::as_bool))
            .unwrap_or(false);
        if has_credentials {
            return Ok(None);
        }
    }
    evaluate_model_timer(routes, owner, String::new(), String::new(), timer_id, timer).await
}

async fn evaluate_model_timer(
    routes: &NativeRoutes,
    owner: u64,
    tenant: String,
    wallet: String,
    timer_id: &str,
    timer: &Value,
) -> Result<Option<Value>, TaskExecutionFailure> {
    let Some(instruction) = tofu_contracts::timer_management::model_check_instruction(timer) else {
        return Ok(None);
    };
    let Some(executor) = routes.task_execution().cloned() else {
        return Ok(None);
    };
    let target = Map::from_iter([
        ("user_id".to_owned(), json!(owner)),
        ("conv_id".to_owned(), timer["conv_id"].clone()),
        ("derive_messages".to_owned(), json!(false)),
    ]);
    let conversation = routes
        .query("conversation.get", target)
        .await
        .map_err(|_| unavailable())?;
    let Some(settings) = conversation.pointer("/metadata/settings") else {
        return Ok(None);
    };
    let present = |value: &Value| match value {
        Value::Null => false,
        Value::String(value) => !value.trim().is_empty(),
        Value::Object(value) => !value.is_empty(),
        _ => true,
    };
    if present(&settings["externalRuntime"]) {
        return Ok(None);
    }
    let reference = crate::routes::conversations::normalize_model_ref(settings.get("modelRef"));
    if reference.is_none() && present(&settings["modelRef"]) {
        return Ok(None);
    }
    let reference_text = |key| {
        reference
            .as_ref()
            .and_then(|reference| reference.get(key))
            .and_then(Value::as_str)
    };
    let configured_model = settings["model"]
        .as_str()
        .filter(|model| !model.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| crate::routes::server_config::default_conversation_model(routes));
    let model = match (reference_text("creator_id"), reference_text("model_id")) {
        (Some(creator), Some(model)) => format!("{creator}/{model}"),
        _ => configured_model,
    };
    let preferred_provider = reference_text("provider_id")
        .or_else(|| {
            settings["preferredProviderId"]
                .as_str()
                .map(str::trim)
                .filter(|provider| !provider.is_empty())
        })
        .map(str::to_owned);
    let Some(poll_count) = timer["poll_count"].as_i64() else {
        return Ok(None);
    };
    let margin = if wallet.is_empty() {
        0.0
    } else {
        crate::routes::billing::read_default_margin_async(routes.data_dir()).await
    };
    let request = PaidTimerCheckRequest {
        owner,
        tenant,
        timer: timer_id.to_owned(),
        model,
        preferred_provider,
        offering: reference_text("offering_id").map(str::to_owned),
        instruction: instruction.to_owned(),
        poll_count,
        billing: CompactionBilling { wallet, margin },
    };
    crate::spawn_blocking(move || executor.check_paid_timer(request))
        .await
        .map_err(|_| unavailable())?
        .map(Some)
}

/// Recover an admitted billable evaluation without selecting a new route.
pub(super) async fn recover_paid_model(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: u64,
    timer_id: &str,
    timer: &Value,
) -> Result<Option<Value>, TaskExecutionFailure> {
    use tofu_contracts::timer_management::{evaluation_job_id, model_check_instruction};
    if principal.via_open_mode
        || principal.account_user_id.is_empty()
        || model_check_instruction(timer).is_none()
    {
        return Ok(None);
    }
    let Some(poll_count) = timer["poll_count"].as_i64() else {
        return Ok(None);
    };
    let worker = routes
        .query(
            "worker_job.get",
            Map::from_iter([
                ("user_id".into(), json!(owner)),
                (
                    "task_id".into(),
                    json!(evaluation_job_id(owner, timer_id, poll_count)),
                ),
            ]),
        )
        .await
        .map_err(|_| unavailable())?;
    if worker["replayCursor"].as_u64().unwrap_or(0) == 0
        || !worker["payload"]["payer"]["price"].is_object()
    {
        return Ok(None);
    }
    let nonce = random_hex(16).map_err(|_| unavailable())?;
    let mut payload = timer_identity(owner, timer_id);
    payload.insert(
        "paid_recover".into(),
        json!({"wallet":principal.account_user_id,"poll_count":poll_count}),
    );
    let result = routes
        .command(
            "timer.update",
            payload,
            Some(format!("timer.recover:{nonce}")),
        )
        .await
        .map_err(|_| pending())?;
    if result["outcome"] == "no_observation" {
        return Err(pending());
    }
    Ok(Some(result))
}

fn pending() -> TaskExecutionFailure {
    TaskExecutionFailure::new(
        http::StatusCode::SERVICE_UNAVAILABLE,
        "timer_usage_pending",
        "Timer usage pending",
        "The exact provider result or its usage is not yet confirmed.",
    )
}

fn unavailable() -> TaskExecutionFailure {
    TaskExecutionFailure::new(
        http::StatusCode::SERVICE_UNAVAILABLE,
        "timer_readiness_unavailable",
        "Timer readiness unavailable",
        "The native model executor could not confirm the timer check.",
    )
}

/// A check that obtained a ready verdict can share a racing delivery's
/// receipt. A later check against an already-triggered timer never calls this.
pub(super) async fn recover_observed_delivery(
    routes: &NativeRoutes,
    owner: u64,
    timer_id: &str,
    conversation: &str,
    poll_count: u64,
) -> Result<Option<Value>, RouteStorageError> {
    let timer = routes
        .query("timer.get", timer_identity(owner, timer_id))
        .await?;
    if timer["id"] != timer_id
        || timer["user_id"] != owner
        || timer["conv_id"] != conversation
        || timer["status"] != "triggered"
        || timer["last_poll_decision"] != "started"
        || timer["poll_count"].as_u64() != Some(poll_count)
    {
        return Ok(None);
    }
    let Some(task) = timer["execution_task_id"].as_str() else {
        return Ok(None);
    };
    let Some(attempt) = task
        .strip_prefix("conversation-attempt:")
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    let mut payload = Map::new();
    payload.insert("attempt_id".to_owned(), Value::String(attempt.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    let attempt = routes.query("turn.attempt.get", payload).await?;
    if attempt["taskId"] != task
        || attempt["conversationId"] != conversation
        || attempt["commandId"] != format!("timer:{timer_id}")
    {
        return Ok(None);
    }
    Ok(Some(json!({
        "ready":true,"decision":"ready","reason":timer["last_poll_reason"].as_str().unwrap_or(""),
        "delivery":"started","execution_task_id":task,
    })))
}
