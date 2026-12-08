//! Execute the Optimizer's tool-free model call once and retain billing evidence.

use crate::execution_host::direct_billing::{
    DirectRequestAdmission, DirectRequestBilling, DirectRequestRecovery,
};
use crate::{direct_model_price::DirectModelPrice, metered_text};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tofu_contracts::{
    direct_model_pricing::direct_chat_request_id,
    optimizer_run::{RunScope, NAMESPACE},
};
use tofu_core_rs::engine::{
    cancel::CancelToken,
    context::estimate_messages_tokens,
    provider_routing::{ModelRoutingStore, RouteLookup, StorageProviderResolver},
    provider_wire::StreamingTransportPort,
    types::{Message, ProviderOutcome, Role},
};
use tofu_front_host::routes::execution::{OptimizerRunRequest, TaskExecutionFailure};
use tofu_storage_client::{StorageError, StorageV2Client};

// Retained Daily Optimizer proposer output budget.
const OUTPUT_TOKENS: u64 = 2048;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Invocation {
    scope: RunScope,
    contender: String,
    started_at: String,
    evidence: Option<Value>,
    billing: Option<Billing>,
    result: Option<Observation>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Billing {
    request_id: String,
    reserved_micro: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    finished_at: String,
    text: Option<String>,
    quote: Option<Value>,
    insufficient_funds: bool,
}

fn error(status: StatusCode, code: &str, detail: &str) -> TaskExecutionFailure {
    TaskExecutionFailure::new(status, code, "Daily Optimizer", detail)
}

fn unavailable() -> TaskExecutionFailure {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "optimizer_execution_unavailable",
        "The native Optimizer execution owner is unavailable.",
    )
}

fn model_unavailable() -> TaskExecutionFailure {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "optimizer_model_unavailable",
        "The selected verified low-cost chat model is unavailable.",
    )
}

fn pending(attempt: &str) -> TaskExecutionFailure {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "optimizer_run_pending",
        &format!("The model result or its usage is still unconfirmed for optimizer run {attempt}."),
    )
}

fn insufficient_funds() -> TaskExecutionFailure {
    error(
        StatusCode::PAYMENT_REQUIRED,
        "insufficient_funds",
        "The authenticated wallet cannot cover the optimizer proposal.",
    )
}

fn current_time() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    tofu_contracts::utc::format_utc_iso8601(seconds)
}

fn read(
    client: &StorageV2Client,
    key: &str,
) -> Result<Option<(u64, Invocation)>, TaskExecutionFailure> {
    let args = json!({"namespace":NAMESPACE,"key":key});
    let result = client
        .query("record.get", args.as_object(), None, None)
        .map_err(|_| unavailable())?;
    if result.is_null() {
        return Ok(None);
    }
    let version = result["version"]
        .as_u64()
        .filter(|version| *version > 0)
        .ok_or_else(unavailable)?;
    let record = Invocation::deserialize(&result["value"]).map_err(|_| unavailable())?;
    Ok(Some((version, record)))
}

fn write(
    client: &StorageV2Client,
    key: &str,
    revision: u64,
    record: &Invocation,
) -> Result<Value, StorageError> {
    let args = json!({"namespace":NAMESPACE,"key":key,"expected_version":revision,"value":record});
    client.command(
        "record.put",
        args.as_object(),
        Some(&format!("optimizer-run:{}:{revision}", record.contender)),
        None,
    )
}

fn report(client: &StorageV2Client, record: &Invocation) -> Result<Value, TaskExecutionFailure> {
    let attempt = &record.scope.request_digest;
    let observed = record.result.as_ref().ok_or_else(|| pending(attempt))?;
    if observed.insufficient_funds {
        return Err(insufficient_funds());
    }
    if let Some(billing) = &record.billing {
        let cost = match observed.quote.as_ref() {
            Some(quote) => quote["cost_micro"]
                .as_i64()
                .filter(|cost| (0..=billing.reserved_micro).contains(cost))
                .ok_or_else(|| pending(attempt))?,
            None if observed.text.is_none() => 0,
            None => return Err(pending(attempt)),
        };
        let invoice = json!({
            "version":1,"wallet_user_id":record.scope.account,"owner_user_id":record.scope.owner,
            "request_id":billing.request_id,"reserved_micro":billing.reserved_micro,"prepared_attempt_count":1,
            "quotes":observed.quote.iter().collect::<Vec<_>>(),"cost_micro":cost,
        });
        let billing = DirectRequestBilling::new(
            client,
            record.scope.owner,
            &record.scope.account,
            &billing.request_id,
            billing.reserved_micro,
        );
        if !matches!(billing.persist_and_settle(&invoice), Ok(DirectRequestRecovery::Settled {cost_micro}) if cost_micro == cost)
        {
            return Err(pending(attempt));
        }
    }
    let text = observed.text.as_deref().ok_or_else(|| {
        error(
            StatusCode::BAD_GATEWAY,
            "optimizer_proposal_invalid",
            "The model returned no complete optimizer proposal.",
        )
    })?;
    Ok(json!({
        "text":text,"started_at":record.started_at,"finished_at":observed.finished_at,
        "evidence":record.evidence,
    }))
}

pub(crate) fn execute(
    storage: Option<&(Arc<StorageV2Client>, PathBuf)>,
    request: OptimizerRunRequest,
    transport: Option<Arc<dyn StreamingTransportPort>>,
) -> Result<Value, TaskExecutionFailure> {
    let (client, config_dir) = storage.ok_or_else(unavailable)?;
    let scope = request.scope;
    let key = scope
        .key()
        .filter(|_| client.owner_id() == scope.owner)
        .ok_or_else(unavailable)?;
    let replay = |saved: Invocation| {
        if saved.scope != scope {
            return Err(error(
                StatusCode::CONFLICT,
                "optimizer_run_input_changed",
                "This Idempotency-Key already identifies different optimizer inputs.",
            ));
        }
        report(client, &saved)
    };
    if let Some((_, saved)) = read(client, &key)? {
        return replay(saved);
    }
    let selected = request.model.ok_or_else(model_unavailable)?;
    let transport = transport.ok_or_else(unavailable)?;
    let mut lookup = RouteLookup::for_model(scope.owner, &selected.model);
    lookup.tenant_id = scope.tenant.clone();
    lookup.preferred_provider_id = Some(selected.provider);
    lookup.offering_id = Some(selected.offering);
    let authority = client
        .get_authority(scope.owner, &scope.tenant)
        .ok()
        .flatten()
        .ok_or_else(model_unavailable)?;
    let route = StorageProviderResolver::for_storage_client(client.clone(), config_dir.clone())
        .resolve(&lookup)
        .map_err(|_| model_unavailable())?;
    if !metered_text::verified_chat_route(&route, authority["revision"].as_u64()) {
        return Err(model_unavailable());
    }
    let offer = authority["document"]["offerings"]
        .as_array()
        .and_then(|entries| {
            entries
                .iter()
                .find(|entry| entry["offering_id"] == route.offering_id)
        })
        .ok_or_else(model_unavailable)?;
    let pricing =
        DirectModelPrice::from_offering(&offer["actual_pricing"]).ok_or_else(model_unavailable)?;
    let window = offer["context_window"]
        .as_u64()
        .filter(|value| *value > 0)
        .ok_or_else(model_unavailable)?;
    let output = route
        .max_output_tokens
        .unwrap_or(OUTPUT_TOKENS)
        .min(OUTPUT_TOKENS);
    let messages = request
        .messages
        .iter()
        .map(|message| {
            let role = match message["role"].as_str() {
                Some("system") => Role::System,
                Some("user") => Role::User,
                _ => return Err(unavailable()),
            };
            let content = message["content"]
                .as_str()
                .filter(|text| !text.is_empty())
                .ok_or_else(unavailable)?;
            Ok(Message::text(role, content))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if messages.is_empty()
        || output == 0
        || estimate_messages_tokens(&messages)
            .checked_add(output)
            .is_none_or(|total| total > window)
    {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "optimizer_model_context",
            "The sealed evidence does not fit the selected model's context.",
        ));
    }
    let margin = request
        .billing
        .as_ref()
        .map_or(0.0, |account| account.margin);
    let billing = if pricing.is_free() {
        None
    } else {
        if request
            .billing
            .as_ref()
            .is_none_or(|account| account.wallet != scope.account)
        {
            return Err(error(
                StatusCode::PAYMENT_REQUIRED,
                "optimizer_wallet_required",
                "An authenticated wallet is required for the selected optimizer model.",
            ));
        }
        Some(Billing {
            request_id: direct_chat_request_id(scope.owner, &scope.request_digest)
                .ok_or_else(unavailable)?,
            reserved_micro: pricing
                .reserve(window, output, margin)
                .ok_or_else(model_unavailable)?,
        })
    };
    let attempt = scope.request_digest.clone();
    let mut record = Invocation {
        scope: scope.clone(),
        contender: uuid::Uuid::new_v4().to_string(),
        started_at: current_time(),
        evidence: request.evidence,
        billing,
        result: None,
    };
    // An acknowledged compare-and-set is required even when the model is free.
    match write(client, &key, 0, &record) {
        Ok(ack) if ack["version"].as_u64() == Some(1) => {}
        Err(error) if error.code == "database_conflict" => {
            return read(client, &key)?
                .map_or_else(|| Err(pending(&attempt)), |(_, saved)| replay(saved));
        }
        _ => return Err(pending(&attempt)),
    }
    let (version, saved) = read(client, &key)?.ok_or_else(|| pending(&attempt))?;
    if version != 1 || saved.contender != record.contender {
        return replay(saved);
    }
    if saved.scope != scope {
        return Err(pending(&attempt));
    }
    if let Some(billing) = &record.billing {
        let authority = DirectRequestBilling::new(
            client,
            scope.owner,
            &scope.account,
            &billing.request_id,
            billing.reserved_micro,
        );
        match authority
            .admit(&route.logical_model_id, &route.provider_id)
            .map_err(|error| {
                eprintln!("event=optimizer.wallet_admission code={}", error.code);
                pending(&attempt)
            })? {
            DirectRequestAdmission::Granted => {}
            DirectRequestAdmission::AlreadyAdmitted => {
                eprintln!("event=optimizer.duplicate_admission");
                return Err(pending(&attempt));
            }
            DirectRequestAdmission::InsufficientFunds => {
                record.result = Some(Observation {
                    finished_at: current_time(),
                    text: None,
                    quote: None,
                    insufficient_funds: true,
                });
                write(client, &key, 1, &record).map_err(|_| pending(&attempt))?;
                return Err(insufficient_funds());
            }
        }
    }
    let redactor = route.credential_redactor();
    let dialect = route.dialect;
    let provider = route.provider_id.clone();
    let model = route.logical_model_id.clone();
    let (outcome, entered) = metered_text::invoke(
        route,
        output,
        transport,
        "daily_optimizer",
        attempt.clone(),
        messages,
        &CancelToken::new(),
    );
    let (quote, text) = match (entered, outcome) {
        (false, _) => (None, None),
        (
            true,
            ProviderOutcome::Completed {
                text,
                tool_calls,
                finish_reason,
                usage,
                ..
            },
        ) => {
            let quote = pricing
                .quote(&model, &provider, &usage, margin, dialect)
                .ok_or_else(|| pending(&attempt))?;
            let text =
                (finish_reason == "stop" && tool_calls.is_empty() && !text.trim().is_empty())
                    .then(|| redactor.redact(&text));
            (Some(quote), text)
        }
        (_, outcome) => {
            let kind = match &outcome {
                ProviderOutcome::Completed { .. } => "complete",
                ProviderOutcome::ContentFilter { .. } => "content_filter",
                ProviderOutcome::HttpError { .. } => "http_error",
                ProviderOutcome::Dropped { .. } => "dropped",
                ProviderOutcome::Cancelled { .. } => "cancelled",
                ProviderOutcome::Internal { .. } => "internal",
            };
            eprintln!("event=optimizer.provider_pending outcome={kind}");
            return Err(pending(&attempt));
        }
    };
    record.result = Some(Observation {
        finished_at: current_time(),
        text,
        quote,
        insufficient_funds: false,
    });
    let ack = write(client, &key, 1, &record).map_err(|_| pending(&attempt))?;
    let (version, saved) = read(client, &key)?.ok_or_else(|| pending(&attempt))?;
    if ack["version"].as_u64() != Some(version)
        || version != 2
        || saved.contender != record.contender
        || saved.scope != scope
    {
        return Err(pending(&attempt));
    }
    report(client, &saved)
}
