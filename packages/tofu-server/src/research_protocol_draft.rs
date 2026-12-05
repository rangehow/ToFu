//! One owner-model protocol proposal with recoverable, receipt-backed billing.

use crate::direct_model_price::DirectModelPrice;
use http::{StatusCode, Uri};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, net::IpAddr, path::PathBuf, sync::Arc};
use tofu_core_rs::engine::{
    cancel::CancelToken,
    context::estimate_messages_tokens,
    ports::ProviderRequest,
    provider_routing::{ModelRoutingStore, ProviderDialect, RouteLookup, StorageProviderResolver},
    provider_wire::{
        ResilientStreamingProvider, RetryBackoffConfig, StreamingTransportPort, WireEndpointTarget,
    },
    types::{Message, ProviderOutcome, Role},
};
use tofu_execution_host::direct_billing::{
    DirectRequestAdmission, DirectRequestBilling, DirectRequestRecovery,
};
use tofu_front_host::routes::execution::research_draft_contract::{
    request_id, DraftScope, MAX_OUTPUT_TOKENS, NAMESPACE,
};
use tofu_front_host::routes::execution::{
    research_draft_prompt_digest, ResearchDraftRequest, TaskExecutionFailure,
};
use tofu_storage_client::StorageV2Client;

#[derive(Serialize, Deserialize)]
struct PaidDraft {
    owner: u64,
    wallet: String,
    scope: DraftScope,
    margin: f64,
    held_micro: i64,
    routing: Value,
    response: Option<ObservedResponse>,
}

#[derive(Serialize, Deserialize)]
struct ObservedResponse {
    quote: Option<Value>,
    text: Option<String>,
}

fn failure(status: StatusCode, code: &str, detail: &str) -> TaskExecutionFailure {
    TaskExecutionFailure::new(status, code, "Research protocol draft", detail)
}

fn unavailable() -> TaskExecutionFailure {
    failure(
        StatusCode::SERVICE_UNAVAILABLE,
        "research_draft_worker_unavailable",
        "Protocol drafting requires a verified metered owner model route.",
    )
}

fn invalid_reply() -> TaskExecutionFailure {
    failure(
        StatusCode::BAD_GATEWAY,
        "research_draft_invalid_proposal",
        "The provider did not return a complete tool-free protocol proposal.",
    )
}

fn pending(request_id: &str, usage: bool) -> TaskExecutionFailure {
    let code = if usage {
        "billing_pending_usage"
    } else {
        "billing_pending_settlement"
    };
    failure(
        StatusCode::SERVICE_UNAVAILABLE,
        code,
        &format!("The protocol draft charge is unresolved. Billing request {request_id}."),
    )
}

fn read_draft(
    client: &StorageV2Client,
    key: &str,
) -> Result<Option<(u64, PaidDraft)>, TaskExecutionFailure> {
    let row = client
        .query(
            "record.get",
            json!({"namespace":NAMESPACE,"key":key}).as_object(),
            None,
            None,
        )
        .map_err(|_| unavailable())?;
    if row.is_null() {
        return Ok(None);
    }
    let revision = row["version"]
        .as_u64()
        .filter(|version| *version > 0)
        .ok_or_else(unavailable)?;
    let draft = serde_json::from_value(row["value"].clone()).map_err(|_| unavailable())?;
    Ok(Some((revision, draft)))
}

fn write_draft(
    client: &StorageV2Client,
    key: &str,
    version: u64,
    draft: &PaidDraft,
) -> Result<u64, TaskExecutionFailure> {
    let write = json!({"namespace":NAMESPACE,"key":key,"expected_version":version,"value":draft});
    // Command retries use this invocation's identity; contenders retain distinct IDs.
    let invocation = format!("research-draft-record:{}", uuid::Uuid::new_v4());
    let row = client
        .command("record.put", write.as_object(), Some(&invocation), None)
        .map_err(|_| unavailable())?;
    row["version"]
        .as_u64()
        .filter(|next| Some(*next) == version.checked_add(1))
        .ok_or_else(unavailable)
}

fn settle(
    client: &StorageV2Client,
    request: &str,
    draft: PaidDraft,
) -> Result<String, TaskExecutionFailure> {
    let response = draft.response.ok_or_else(|| pending(request, true))?;
    let cost = match &response.quote {
        Some(quote) => quote["cost_micro"]
            .as_i64()
            .ok_or_else(|| pending(request, true))?,
        None => 0,
    };
    let billing = DirectRequestBilling::new(
        client,
        draft.owner,
        &draft.wallet,
        request,
        draft.held_micro,
    );
    let invoice = json!({
        "version":1,"wallet_user_id":draft.wallet,"owner_user_id":draft.owner,
        "request_id":request,"reserved_micro":draft.held_micro,"prepared_attempt_count":1,
        "quotes":response.quote.into_iter().collect::<Vec<_>>(),"cost_micro":cost,
    });
    match billing.persist_and_settle(&invoice) {
        Ok(DirectRequestRecovery::Settled { cost_micro }) if cost_micro == cost => {
            response.text.ok_or_else(invalid_reply)
        }
        _ => Err(pending(request, false)),
    }
}

pub(crate) fn execute(
    storage: Option<&(Arc<StorageV2Client>, PathBuf)>,
    owner: i64,
    request: ResearchDraftRequest,
    network: Option<Arc<dyn StreamingTransportPort>>,
) -> Result<String, TaskExecutionFailure> {
    let owner = u64::try_from(owner)
        .ok()
        .filter(|owner| *owner > 0)
        .ok_or_else(unavailable)?;
    let (client, config_dir) = storage.ok_or_else(unavailable)?;
    if request.scope.owner != owner
        || request.scope.prompt_digest != research_draft_prompt_digest(&request.messages)
        || request.scope.wallet.as_deref()
            != request
                .billing
                .as_ref()
                .map(|account| account.wallet.as_str())
    {
        return Err(unavailable());
    }
    let encoded_scope = request
        .scope
        .identity_material()
        .map_err(|_| unavailable())?;
    let identity =
        request_id(&format!("{:x}", Sha256::digest(encoded_scope))).ok_or_else(unavailable)?;
    let key = format!("{owner}:{identity}");
    let saved = read_draft(client, &key)?;
    if let Some((_, draft)) = saved.as_ref() {
        if draft.owner != owner
            || request
                .billing
                .as_ref()
                .is_none_or(|account| account.wallet != draft.wallet)
        {
            return Err(unavailable());
        }
    }
    if saved
        .as_ref()
        .is_some_and(|(_, draft)| draft.scope != request.scope)
    {
        return Err(failure(
            StatusCode::CONFLICT,
            "research_draft_input_changed",
            "This protocol draft retry key already identifies different Research inputs.",
        ));
    }
    if let Some((_, draft)) = saved.as_ref().filter(|(_, draft)| draft.response.is_none()) {
        let authority =
            DirectRequestBilling::new(client, owner, &draft.wallet, &identity, draft.held_micro);
        match authority.recover() {
            Ok(DirectRequestRecovery::NoAdmission) => {}
            Ok(DirectRequestRecovery::PendingUsage) => return Err(pending(&identity, true)),
            _ => return Err(pending(&identity, false)),
        }
    }
    let saved = match saved {
        Some((_, draft)) if draft.response.is_some() => return settle(client, &identity, draft),
        saved => saved,
    };

    let mut lookup = RouteLookup::for_model(owner, &request.scope.model);
    lookup.tenant_id = request.scope.tenant.clone();
    let authority = client
        .get_authority(owner, &lookup.tenant_id)
        .ok()
        .flatten()
        .ok_or_else(unavailable)?;
    let route = StorageProviderResolver::for_storage_client(client.clone(), config_dir.clone())
        .resolve(&lookup)
        .map_err(|_| unavailable())?;
    let uri = route.base_url.parse::<Uri>().map_err(|_| unavailable())?;
    let trusted_local = route.keyless_local
        && route.api_key.is_empty()
        && route.extra_headers.is_empty()
        && uri.host().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
    if route.dialect != ProviderDialect::Chat
        || authority["revision"].as_u64() != Some(route.revision)
        || !uri
            .authority()
            .is_some_and(|part| !part.as_str().contains('@'))
        || (uri.scheme_str() != Some("https")
            && !(uri.scheme_str() == Some("http") && trusted_local))
    {
        return Err(unavailable());
    }
    let offering = authority["document"]["offerings"]
        .as_array()
        .and_then(|offerings| {
            offerings
                .iter()
                .find(|entry| entry["offering_id"] == route.offering_id)
        })
        .ok_or_else(unavailable)?;
    let price =
        DirectModelPrice::from_offering(&offering["actual_pricing"]).ok_or_else(unavailable)?;
    let context_window = offering["context_window"]
        .as_u64()
        .filter(|context| *context > 0)
        .ok_or_else(unavailable)?;
    let output = route
        .max_output_tokens
        .unwrap_or(MAX_OUTPUT_TOKENS)
        .min(MAX_OUTPUT_TOKENS);
    let prompt = request
        .messages
        .iter()
        .map(|message| {
            let role = match message["role"].as_str() {
                Some("system") => Role::System,
                Some("user") => Role::User,
                _ => return Err(unavailable()),
            };
            Ok(Message::text(
                role,
                message["content"].as_str().ok_or_else(unavailable)?,
            ))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if estimate_messages_tokens(&prompt)
        .checked_add(output)
        .is_none_or(|tokens| tokens > context_window)
    {
        return Err(failure(
            StatusCode::UNPROCESSABLE_ENTITY,
            "research_draft_model_context",
            "The verified source and proposal budget do not fit the chosen model.",
        ));
    }
    let transport = network.ok_or_else(unavailable)?;
    let model = route.logical_model_id.clone();
    let provider_id = route.provider_id.clone();
    let dialect = route.dialect;
    let redactor = route.credential_redactor();
    let routing = json!({"revision":route.revision,"provider":provider_id,
        "offering":route.offering_id,"deployment":route.deployment_id,"model":model,
        "output_tokens":output,"context_window":context_window,"pricing":offering["actual_pricing"]});
    let billing = if !price.is_free() || saved.is_some() {
        let account = request.billing.as_ref().ok_or_else(|| {
            failure(
                StatusCode::PAYMENT_REQUIRED,
                "research_draft_wallet_required",
                "An authenticated wallet is required for this model.",
            )
        })?;
        let held = price
            .reserve(context_window, output, account.margin)
            .ok_or_else(unavailable)?;
        let (version, draft) = match saved {
            Some((version, draft))
                if draft.routing == routing
                    && draft.held_micro == held
                    && draft.margin == account.margin =>
            {
                (version, draft)
            }
            Some(_) => return Err(pending(&identity, true)),
            None => {
                let draft = PaidDraft {
                    owner,
                    wallet: account.wallet.clone(),
                    scope: request.scope,
                    margin: account.margin,
                    held_micro: held,
                    routing,
                    response: None,
                };
                let version = write_draft(client, &key, 0, &draft)?;
                (version, draft)
            }
        };
        let authority = DirectRequestBilling::new(client, owner, &account.wallet, &identity, held);
        match authority
            .admit(&model, &provider_id)
            .map_err(|_| pending(&identity, false))?
        {
            DirectRequestAdmission::Granted => Some((version, draft)),
            DirectRequestAdmission::AlreadyAdmitted => return Err(pending(&identity, true)),
            DirectRequestAdmission::InsufficientFunds => {
                return Err(failure(
                    StatusCode::PAYMENT_REQUIRED,
                    "insufficient_funds",
                    "The wallet cannot cover the protocol draft reservation.",
                ));
            }
        }
    } else {
        None
    };
    let provider = ResilientStreamingProvider {
        routes: HashMap::from([(
            model.clone(),
            vec![WireEndpointTarget::from_resolved(route, output)],
        )]),
        transport,
        retry: RetryBackoffConfig::default(),
        temperature: Some(0.0),
        tools: None,
        reasoning: Some(json!({"thinking_enabled":false})),
        lineage: "research_protocol_draft".into(),
        working_dir: String::new(),
        trace_id: identity.clone(),
        sleep_fn: None,
        circuit_breaker: None,
    };
    let (outcome, attempts) = provider.stream_metered_chat_with_stats(
        &ProviderRequest {
            allow_tools: true,
            model: model.clone(),
            messages: prompt,
            round: 1,
        },
        &CancelToken::new(),
    );
    let unknown_usage = || {
        if billing.is_some() {
            pending(&identity, true)
        } else {
            invalid_reply()
        }
    };
    let response = match (attempts, outcome) {
        (0, _) => ObservedResponse {
            quote: None,
            text: None,
        },
        (
            1,
            ProviderOutcome::Completed {
                text,
                tool_calls,
                finish_reason,
                usage,
            },
        ) => {
            let quote = price
                .quote(
                    &model,
                    &provider_id,
                    &usage,
                    request
                        .billing
                        .as_ref()
                        .map_or(0.0, |account| account.margin),
                    dialect,
                )
                .ok_or_else(unknown_usage)?;
            let text =
                (finish_reason == "stop" && tool_calls.is_empty() && !text.trim().is_empty())
                    .then(|| redactor.redact(&text));
            ObservedResponse {
                quote: Some(quote),
                text,
            }
        }
        _ => return Err(unknown_usage()),
    };
    if let Some((version, mut draft)) = billing {
        draft.response = Some(response);
        let next =
            write_draft(client, &key, version, &draft).map_err(|_| pending(&identity, false))?;
        // Use the acknowledged durable representation before creating the invoice.
        let (read_version, durable) = read_draft(client, &key)
            .map_err(|_| pending(&identity, false))?
            .ok_or_else(|| pending(&identity, false))?;
        if read_version != next
            || durable.owner != owner
            || durable.wallet != draft.wallet
            || durable.routing != draft.routing
        {
            return Err(pending(&identity, false));
        }
        settle(client, &identity, durable)
    } else {
        response.text.ok_or_else(invalid_reply)
    }
}
