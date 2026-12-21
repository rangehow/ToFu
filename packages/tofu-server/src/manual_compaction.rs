//! Manual text compaction over the native Turn and archive authorities.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::direct_model_price::DirectModelPrice;
use crate::dispatch_effects::content_addressed_command_id;
use crate::execution_host::compaction_worker::{
    deliver_summary_delta, deliver_summary_done, deliver_summary_failed, deliver_summary_start,
};
use crate::execution_host::direct_billing::{
    DirectRequestAdmission, DirectRequestBilling, DirectRequestRecovery,
};
use http::{StatusCode, Uri};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_compaction::{
    anchor::MAX_PRESERVE_TURNS,
    common::{estimate_msg_tokens, estimate_total_tokens, is_request_message},
    manual::{assemble_manual_plan_indices, manual_preserve_budget, raw_turn_boundary_from_costs},
    pipeline_resume::manual_stamp_summary_stats,
    receipt::build_compaction_receipt,
    wave2_compact::manual_apply_plan,
};
use tofu_core_rs::engine::{
    cancel::CancelToken,
    compaction::summary_verdict,
    context::{build_summary_prompt, estimate_messages_tokens},
    oauth::OAuthTokenManager,
    ports::{ProviderRequest, StreamItem},
    provider_routing::{
        ModelRoutingStore, ResolvedProviderRoute, RouteLookup, StorageProviderResolver,
    },
    provider_wire::{
        ProviderCircuitBreaker, ResilientStreamingProvider, RetryBackoffConfig,
        StreamingTransportPort, WireEndpointTarget,
    },
    types::{Message, ProviderOutcome, Role},
};
use tofu_front_host::push::hub::PushHub;
use tofu_front_host::routes::execution::{CompactionBilling, TaskExecutionFailure};
use tofu_storage_client::{StorageError, StorageV2Client};
use tofu_tasks::compaction_payload::build_turn_compaction_payload;

const MANUAL_COMPACT_MIN_TOKENS: usize = 4_000;
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 4_096;
const PAID_RESPONSE_NAMESPACE: &str = "conversation.manual_compaction.response.v1";

fn refused(status: StatusCode, code: &str, detail: &str) -> TaskExecutionFailure {
    TaskExecutionFailure::new(status, code, "Manual compaction", detail)
}

fn storage_failure(error: StorageError) -> TaskExecutionFailure {
    if error.code == "database_conflict" {
        return stale();
    }
    refused(
        StatusCode::SERVICE_UNAVAILABLE,
        "compaction_storage_unavailable",
        "Storage could not confirm the manual compaction operation.",
    )
}

fn stale() -> TaskExecutionFailure {
    refused(
        StatusCode::CONFLICT,
        "compaction_source_changed",
        "The conversation changed before the compaction could be published.",
    )
}

fn nothing_to_compact() -> TaskExecutionFailure {
    refused(
        StatusCode::UNPROCESSABLE_ENTITY,
        "nothing_to_compact",
        "The conversation has no eligible older history to compact.",
    )
}

fn settlement_unavailable() -> TaskExecutionFailure {
    refused(
        StatusCode::CONFLICT,
        "compaction_requires_execution_host",
        "This compaction needs a verified model route and an authenticated billing account when the model charges for usage.",
    )
}

struct CompactionRoute {
    route: ResolvedProviderRoute,
    sibling_routes: Vec<ResolvedProviderRoute>,
    context_window: u64,
    price: DirectModelPrice,
}

impl CompactionRoute {
    fn is_safe_route(authority: &Value, route: &ResolvedProviderRoute) -> bool {
        let Ok(uri) = route.base_url.parse::<Uri>() else {
            return false;
        };
        let local = route.keyless_local
            && route.api_key.is_empty()
            && route.extra_headers.is_empty()
            && (is_numeric_loopback(&route.base_url) || uri.host() == Some("localhost"));
        authority["revision"].as_u64() == Some(route.revision)
            && uri
                .authority()
                .is_some_and(|authority| !authority.as_str().contains('@'))
            && (local || uri.scheme_str() == Some("https"))
    }

    fn load(
        client: &Arc<StorageV2Client>,
        config_dir: &Path,
        owner: u64,
        tenant: &str,
        model: &str,
        oauth_manager: Option<&Arc<OAuthTokenManager>>,
    ) -> Result<Self, TaskExecutionFailure> {
        let mut lookup = RouteLookup::for_model(owner, model);
        lookup.tenant_id = tenant.to_owned();
        let authority = client
            .get_authority(owner, &lookup.tenant_id)
            .ok()
            .flatten()
            .ok_or_else(settlement_unavailable)?;
        let mut resolver =
            StorageProviderResolver::for_storage_client(client.clone(), config_dir.to_owned());
        if let Some(oauth) = oauth_manager {
            resolver = resolver.with_oauth_manager(Arc::clone(oauth));
        }
        let mut all_routes = resolver
            .resolve_all(&lookup)
            .map_err(|_| settlement_unavailable())?;
        if all_routes.is_empty() {
            return Err(settlement_unavailable());
        }
        let route = all_routes.remove(0);
        if !Self::is_safe_route(&authority, &route) {
            return Err(settlement_unavailable());
        }
        let offering = authority["document"]["offerings"]
            .as_array()
            .and_then(|offerings| {
                offerings
                    .iter()
                    .find(|entry| entry["offering_id"] == route.offering_id)
            })
            .ok_or_else(settlement_unavailable)?;
        let pricing = &offering["actual_pricing"];
        let price = DirectModelPrice::from_offering(pricing).ok_or_else(settlement_unavailable)?;
        let context_window = route.context_window.ok_or_else(settlement_unavailable)?;
        // For unbilled/free models only, retain verified safe free sibling
        // endpoints so 429/5xx fails over transparently across accounts/sources.
        let sibling_routes = if price.is_free() {
            all_routes
                .into_iter()
                .filter(|cand| {
                    Self::is_safe_route(&authority, cand)
                        && authority["document"]["offerings"]
                            .as_array()
                            .and_then(|offs| {
                                offs.iter().find(|e| e["offering_id"] == cand.offering_id)
                            })
                            .and_then(|off| DirectModelPrice::from_offering(&off["actual_pricing"]))
                            .is_some_and(|p| p.is_free())
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            route,
            sibling_routes,
            context_window,
            price,
        })
    }
}

fn is_numeric_loopback(base_url: &str) -> bool {
    let Ok(uri) = base_url.parse::<Uri>() else {
        return false;
    };
    matches!(uri.scheme_str(), Some("http" | "https"))
        && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
        && uri
            .host()
            .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
            .is_some_and(tofu_contracts::net::is_loopback_or_mapped)
}

struct TextPlan {
    retained_prefix: Vec<usize>,
    boundary: usize,
    prompt: Vec<Message>,
    source_count: usize,
    tokens_before: usize,
}

fn plan(messages: &[Value], context: u64, output: u64) -> Result<TextPlan, TaskExecutionFailure> {
    // One estimation pass per message: the total is their sum and each
    // per-request cost is a prefix-sum difference. The previous code
    // re-estimated every message once for the total and again inside its
    // request segment (twice the whole-history work per plan).
    let per_message: Vec<usize> = messages.iter().map(estimate_msg_tokens).collect();
    let tokens_before: usize = per_message.iter().sum();
    if tokens_before < MANUAL_COMPACT_MIN_TOKENS {
        return Err(nothing_to_compact());
    }
    let requests: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| is_request_message(m))
        .map(|(index, _)| index)
        .collect();
    let prefix: Vec<usize> = std::iter::once(0)
        .chain(per_message.iter().copied())
        .scan(0, |acc, value| {
            *acc += value;
            Some(*acc)
        })
        .collect();
    let costs: Vec<i64> = requests
        .iter()
        .enumerate()
        .map(|(index, &start)| {
            let end = requests.get(index + 1).copied().unwrap_or(messages.len());
            (prefix[end] - prefix[start]) as i64
        })
        .collect();
    let input_window = context.saturating_sub(output);
    let boundary = raw_turn_boundary_from_costs(
        &requests,
        &costs,
        messages.len(),
        manual_preserve_budget(input_window),
        MAX_PRESERVE_TURNS,
    );
    let indices = assemble_manual_plan_indices(messages, boundary, &HashSet::new());
    if indices["mode"] != "turns" || requests.is_empty() {
        return Err(nothing_to_compact());
    }
    let list = |key: &str| {
        indices[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|index| index.as_u64().map(|i| i as usize))
    };
    let source: Vec<_> = list("old_indices")
        .map(|index| {
            let message = &messages[index];
            let role = if message["role"] == "user" {
                Role::User
            } else {
                Role::Assistant
            };
            Message::text(role, message["content"].as_str().unwrap_or_default())
        })
        .collect();
    if source.is_empty() {
        return Err(nothing_to_compact());
    }
    let prompt = build_summary_prompt(&source, input_window);
    if estimate_messages_tokens(&prompt) > input_window {
        return Err(refused(
            StatusCode::UNPROCESSABLE_ENTITY,
            "compaction_summary_input_too_large",
            "The intended summary input does not fit the selected model's context window.",
        ));
    }
    let mut retained_prefix: Vec<_> = list("system_indices")
        .chain(indices["anchor_idx"].as_u64().map(|index| index as usize))
        .chain(list("retained_user_indices"))
        .collect();
    retained_prefix.sort_unstable();
    retained_prefix.dedup();
    Ok(TextPlan {
        retained_prefix,
        boundary,
        prompt,
        source_count: source.len(),
        tokens_before,
    })
}

fn ensure_idle_plain_text(messages: &[Value]) -> Result<(), TaskExecutionFailure> {
    for message in messages {
        if message["_turnStatus"] != "completed" {
            return Err(refused(
                StatusCode::CONFLICT,
                "compaction_conversation_busy",
                "Manual compaction needs an idle, completed transcript.",
            ));
        }
        let carries_replay = |key: &str| match &message[key] {
            Value::Null => false,
            Value::Array(items) => !items.is_empty(),
            Value::Object(items) => !items.is_empty(),
            Value::String(text) => !text.is_empty(),
            _ => true,
        };
        if !matches!(
            message["role"].as_str(),
            Some("user" | "assistant" | "system" | "developer")
        ) || !message["content"].is_string()
            || !message["_turnId"].as_str().is_some_and(|id| !id.is_empty())
            || message["_turnKind"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("coordinator_report."))
            || [
                "toolRounds",
                "tool_calls",
                "toolCalls",
                "images",
                "attachments",
                "videos",
                "audio",
                "_llmReplay",
                "_compactionHandoff",
                "_compactionObservation",
            ]
            .iter()
            .any(|key| carries_replay(key))
        {
            return Err(refused(
                StatusCode::CONFLICT,
                "compaction_requires_execution_host",
                "This transcript needs additional replay or media compaction support.",
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn summary_provider(
    owner_user_id: u64,
    route: ResolvedProviderRoute,
    sibling_routes: Vec<ResolvedProviderRoute>,
    request_id: &str,
    transport: Arc<dyn StreamingTransportPort>,
    is_paid: bool,
    circuit_breaker: Option<Arc<ProviderCircuitBreaker>>,
    oauth_manager: Option<Arc<OAuthTokenManager>>,
) -> ResilientStreamingProvider<Arc<dyn StreamingTransportPort>> {
    let model = route.logical_model_id.clone();
    let mut targets = vec![WireEndpointTarget::from_resolved(
        route,
        DEFAULT_MAX_OUTPUT_TOKENS,
    )];
    if !is_paid {
        for sibling in sibling_routes {
            targets.push(WireEndpointTarget::from_resolved(
                sibling,
                DEFAULT_MAX_OUTPUT_TOKENS,
            ));
        }
    }
    let retry = if is_paid {
        RetryBackoffConfig {
            max_total_attempts: 1,
            max_retries_per_endpoint: 0,
            ..RetryBackoffConfig::default()
        }
    } else {
        RetryBackoffConfig {
            max_retries_per_endpoint: 1,
            max_total_attempts: 3,
            ..RetryBackoffConfig::default()
        }
    };
    ResilientStreamingProvider {
        routes: HashMap::from([(model, targets)]),
        transport,
        retry,
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: "manual_compaction".into(),
        working_dir: String::new(),
        trace_id: request_id.to_owned(),
        sleep_fn: None,
        circuit_breaker,
        wire_extras: None,
        oauth_manager,
        owner_user_id,
        lazy_fallback_routes: None,
    }
}

fn summarize_once(
    provider: &ResilientStreamingProvider<Arc<dyn StreamingTransportPort>>,
    model: String,
    prompt: Vec<Message>,
    on_delta: &mut dyn FnMut(&str),
) -> (ProviderOutcome, u32) {
    provider.stream_with_stats(
        &ProviderRequest::new(model, prompt, 1, false),
        &mut |item| {
            if let StreamItem::Text(chunk) = item {
                if !chunk.is_empty() {
                    on_delta(&chunk);
                }
            }
        },
        &CancelToken::new(),
    )
}

fn failure_receipt(reason: &str) -> Map<String, Value> {
    let mut receipt = Map::new();
    receipt.insert("trigger".to_owned(), json!("manual"));
    receipt.insert("status".to_owned(), json!("failed"));
    receipt.insert("reason".to_owned(), json!(reason));
    receipt
}

fn emit_publish_outcome(
    push_hub: Option<&Arc<PushHub>>,
    owner_scope: u64,
    conversation: &str,
    archive_id: &str,
    result: &Result<Value, TaskExecutionFailure>,
) {
    let Some(hub) = push_hub else {
        return;
    };
    match result {
        Ok(payload) => {
            deliver_summary_done(hub, owner_scope, conversation, payload);
        }
        Err(failure) => {
            deliver_summary_failed(
                hub,
                owner_scope,
                conversation,
                Some(json!(archive_id)),
                &failure.code,
                Some(failure_receipt(&failure.code)),
            );
        }
    }
}

fn summary_failed() -> TaskExecutionFailure {
    refused(
        StatusCode::BAD_GATEWAY,
        "compaction_summary_failed",
        "The provider did not return a complete summary with observed token usage.",
    )
}

fn pending_billing(request_id: &str, pending_usage: bool) -> TaskExecutionFailure {
    let code = if pending_usage {
        "billing_pending_usage"
    } else {
        "billing_pending_settlement"
    };
    refused(
        StatusCode::SERVICE_UNAVAILABLE,
        code,
        &format!("The compaction charge is unresolved. Billing request {request_id}."),
    )
}

#[derive(Deserialize, Serialize)]
struct CompactionResponse {
    summary: Option<String>,
    quote: Value,
    route: Value,
    observed_at_ms: u64,
    duration_ms: u64,
    retained_prefix: Vec<usize>,
    boundary: usize,
    source_count: usize,
    tokens_before: usize,
}

#[derive(Deserialize, Serialize)]
struct PaidCompactionRecord {
    wallet: String,
    held_micro: i64,
    source_digest: String,
    response: Option<CompactionResponse>,
}

fn already_admitted() -> TaskExecutionFailure {
    refused(
        StatusCode::CONFLICT,
        "compaction_already_admitted",
        "This conversation revision already has a paid compaction admission.",
    )
}

fn read_paid_record(
    client: &StorageV2Client,
    request_id: &str,
) -> Result<Option<(u64, PaidCompactionRecord)>, TaskExecutionFailure> {
    let payload = json!({"namespace": PAID_RESPONSE_NAMESPACE, "key": request_id});
    let row = client
        .query("record.get", payload.as_object(), None, None)
        .map_err(storage_failure)?;
    if row.is_null() {
        return Ok(None);
    }
    let version = row["version"].as_u64().ok_or_else(already_admitted)?;
    let record = serde_json::from_value(row["value"].clone()).map_err(|_| already_admitted())?;
    Ok(Some((version, record)))
}

fn paid_record_command_id(
    owner_user_id: u64,
    request_id: &str,
    version: u64,
    payload: Value,
) -> (Value, String) {
    let candidate_prefix = format!("manual-compact-paid:{request_id}:{version}");
    let fallback_prefix = format!("manual-compact-paid:{owner_user_id}:{version}");
    content_addressed_command_id(
        "record.put",
        owner_user_id as i64,
        &candidate_prefix,
        &fallback_prefix,
        payload,
    )
}

fn save_paid_record(
    client: &StorageV2Client,
    request_id: &str,
    version: u64,
    record: &PaidCompactionRecord,
) -> Result<u64, TaskExecutionFailure> {
    let payload = json!({
        "namespace": PAID_RESPONSE_NAMESPACE, "key": request_id,
        "expected_version": version, "value": record,
    });
    let (payload, command_id) =
        paid_record_command_id(client.owner_id(), request_id, version, payload);
    let receipt = client
        .command("record.put", payload.as_object(), Some(&command_id), None)
        .map_err(storage_failure)?;
    receipt["version"]
        .as_u64()
        .filter(|next| *next > version)
        .ok_or_else(stale)
}

fn settle_paid_response(
    billing: &DirectRequestBilling<'_>,
    owner: u64,
    request_id: &str,
    record: &PaidCompactionRecord,
) -> Result<i64, TaskExecutionFailure> {
    let quote = record.response.as_ref().map(|response| &response.quote);
    let actual = match quote {
        Some(quote) => quote["cost_micro"]
            .as_i64()
            .ok_or_else(|| pending_billing(request_id, true))?,
        None => 0,
    };
    let result = billing
        .persist_and_settle(&json!({
            "version":1, "wallet_user_id":record.wallet, "owner_user_id":owner,
            "request_id":request_id, "reserved_micro":record.held_micro,
            "prepared_attempt_count":1, "quotes":quote.into_iter().collect::<Vec<_>>(),
            "cost_micro":actual,
        }))
        .map_err(|_| pending_billing(request_id, false))?;
    match result {
        DirectRequestRecovery::Settled { cost_micro } if cost_micro == actual => Ok(cost_micro),
        _ => Err(pending_billing(request_id, false)),
    }
}

#[allow(clippy::too_many_arguments, dead_code)]
pub(crate) fn compact(
    storage: Option<&(Arc<StorageV2Client>, PathBuf)>,
    owner: i64,
    tenant: &str,
    conversation: &str,
    document: &Value,
    account: Option<&CompactionBilling>,
    network: Option<Arc<dyn StreamingTransportPort>>,
    push_hub: Option<&Arc<PushHub>>,
) -> Result<Value, TaskExecutionFailure> {
    compact_with_resilience(
        storage,
        owner,
        tenant,
        conversation,
        document,
        account,
        network,
        push_hub,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compact_with_resilience(
    storage: Option<&(Arc<StorageV2Client>, PathBuf)>,
    owner: i64,
    tenant: &str,
    conversation: &str,
    document: &Value,
    account: Option<&CompactionBilling>,
    network: Option<Arc<dyn StreamingTransportPort>>,
    push_hub: Option<&Arc<PushHub>>,
    circuit_breaker: Option<Arc<ProviderCircuitBreaker>>,
    oauth_manager: Option<Arc<OAuthTokenManager>>,
) -> Result<Value, TaskExecutionFailure> {
    let owner_scope = u64::try_from(owner)
        .ok()
        .filter(|owner| *owner != 0)
        .ok_or_else(settlement_unavailable)?;
    let (client, config_dir) = storage
        .filter(|(client, _)| client.owner_id() == owner_scope)
        .ok_or_else(settlement_unavailable)?;
    let messages = document["messages"]
        .as_array()
        .ok_or_else(nothing_to_compact)?;
    if messages.is_empty() {
        return Err(nothing_to_compact());
    }
    ensure_idle_plain_text(messages)?;
    let revision = document["metadata"]["rev"].as_i64().ok_or_else(stale)?;
    let active_query = json!({"user_id": owner, "task_kinds": ["conversation-attempt"]});
    let active = client
        .query(
            "worker_job.active.list",
            active_query.as_object(),
            None,
            None,
        )
        .map_err(storage_failure)?;
    let jobs = active.as_array().ok_or_else(|| {
        refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "compaction_storage_unavailable",
            "Storage could not verify active conversation jobs.",
        )
    })?;
    if jobs
        .iter()
        .any(|job| job["conversationId"] == conversation || job["convId"] == conversation)
    {
        return Err(refused(
            StatusCode::CONFLICT,
            "compaction_conversation_busy",
            "The conversation has an active worker job.",
        ));
    }
    let key = json!([owner_scope, tenant, conversation, revision]);
    let paid_request_id = format!("manual-compact-{:x}", Sha256::digest(key.to_string()));
    let source_digest = || {
        serde_json::to_vec(messages)
            .map(|bytes| format!("{:x}", Sha256::digest(bytes)))
            .map_err(|_| stale())
    };
    if let Some((version, mut record)) = read_paid_record(client, &paid_request_id)? {
        let account = account
            .filter(|account| account.wallet == record.wallet)
            .ok_or_else(settlement_unavailable)?;
        if record.source_digest != source_digest()? {
            return Err(stale());
        }
        let response = record.response.as_ref().ok_or_else(already_admitted)?;
        let billing = DirectRequestBilling::new(
            client,
            owner_scope,
            &account.wallet,
            &paid_request_id,
            record.held_micro,
        );
        let billable = settle_paid_response(&billing, owner_scope, &paid_request_id, &record)?;
        let resume_archive_id = format!("manual-{paid_request_id}");
        if let Some(hub) = push_hub {
            deliver_summary_start(
                hub,
                owner_scope,
                conversation,
                Some(json!(resume_archive_id)),
            );
        }
        let result = publish_response(
            client,
            owner,
            conversation,
            revision,
            messages,
            &paid_request_id,
            response,
            billable,
        );
        emit_publish_outcome(
            push_hub,
            owner_scope,
            conversation,
            &resume_archive_id,
            &result,
        );
        if result.is_ok() {
            record.response = None;
            let _ = save_paid_record(client, &paid_request_id, version, &record);
        }
        return result;
    }
    let model = document
        .get("settings")
        .or_else(|| document["metadata"].get("settings"))
        .and_then(|settings| settings["model"].as_str())
        .ok_or_else(settlement_unavailable)?;
    let CompactionRoute {
        route,
        sibling_routes,
        context_window,
        price,
    } = CompactionRoute::load(
        client,
        config_dir,
        owner_scope,
        tenant,
        model,
        oauth_manager.as_ref(),
    )?;
    let account = if price.is_free() {
        None
    } else {
        Some(account.ok_or_else(settlement_unavailable)?)
    };
    let output = route.max_output_tokens.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    let TextPlan {
        retained_prefix,
        boundary,
        prompt,
        source_count,
        tokens_before,
    } = plan(messages, context_window, output)?;
    let request_id = if account.is_some() {
        paid_request_id
    } else {
        uuid::Uuid::new_v4().to_string()
    };
    let archive_id = format!("manual-{request_id}");
    let model = route.logical_model_id.clone();
    let provider_id = route.provider_id.clone();
    let dialect = route.dialect;
    let route_revision = route.revision;
    let offering_id = route.offering_id.clone();
    let deployment_id = route.deployment_id.clone();
    let redactor = route.credential_redactor();
    let transport = network.ok_or_else(settlement_unavailable)?;
    let provider = summary_provider(
        owner_scope,
        route,
        sibling_routes,
        &request_id,
        transport,
        account.is_some(),
        circuit_breaker,
        oauth_manager,
    );
    let billing = if let Some(account) = account {
        let held = price
            .reserve(context_window, output, account.margin)
            .ok_or_else(settlement_unavailable)?;
        let billing =
            DirectRequestBilling::new(client, owner_scope, &account.wallet, &request_id, held);
        match billing
            .admit(&model, &provider_id)
            .map_err(storage_failure)?
        {
            DirectRequestAdmission::Granted => {
                let record = PaidCompactionRecord {
                    wallet: account.wallet.clone(),
                    held_micro: held,
                    source_digest: source_digest()?,
                    response: None,
                };
                let version = save_paid_record(client, &request_id, 0, &record)?;
                Some((billing, record, version))
            }
            DirectRequestAdmission::AlreadyAdmitted => return Err(already_admitted()),
            DirectRequestAdmission::InsufficientFunds => {
                return Err(refused(
                    StatusCode::PAYMENT_REQUIRED,
                    "insufficient_funds",
                    "The wallet cannot cover the compaction reservation.",
                ))
            }
        }
    } else {
        None
    };
    let capture = json!({
        "archive_id": archive_id, "conversation_id": conversation, "user_id": owner,
        "trigger": "manual", "tokens_before": tokens_before, "messages": messages,
        "receipt": {"status": "pending", "trigger": "manual", "sourceConversationRevision": revision}
    });
    if let Err(error) = client.command(
        "compaction_archive.create",
        capture.as_object(),
        Some(&archive_id),
        None,
    ) {
        if let Some((billing, record, _)) = &billing {
            settle_paid_response(billing, owner_scope, &request_id, record)?;
        }
        return Err(storage_failure(error));
    }
    if let Some(hub) = push_hub {
        deliver_summary_start(hub, owner_scope, conversation, Some(json!(archive_id)));
    }
    let started = Instant::now();
    let (outcome, attempts) = summarize_once(&provider, model.clone(), prompt, &mut |chunk| {
        if let Some(hub) = push_hub {
            deliver_summary_delta(
                hub,
                owner_scope,
                conversation,
                Some(json!(archive_id)),
                chunk,
            );
        }
    });
    let emit_failed = |failure: TaskExecutionFailure| -> TaskExecutionFailure {
        if let Some(hub) = push_hub {
            deliver_summary_failed(
                hub,
                owner_scope,
                conversation,
                Some(json!(archive_id)),
                &failure.code,
                Some(failure_receipt(&failure.code)),
            );
        }
        failure
    };
    if attempts == 0 {
        if let Some((billing, record, _)) = &billing {
            settle_paid_response(billing, owner_scope, &request_id, record)
                .map_err(&emit_failed)?;
        }
        return Err(emit_failed(summary_failed()));
    }
    let unknown_usage = || {
        if billing.is_some() {
            pending_billing(&request_id, true)
        } else {
            summary_failed()
        }
    };
    let ProviderOutcome::Completed { usage, .. } = &outcome else {
        return Err(emit_failed(unknown_usage()));
    };
    if attempts != 1 {
        return Err(emit_failed(unknown_usage()));
    }
    let quote = price
        .quote(
            &model,
            &provider_id,
            usage,
            account.map_or(0.0, |account| account.margin),
            dialect,
        )
        .ok_or_else(|| emit_failed(unknown_usage()))?;
    let response = CompactionResponse {
        summary: summary_verdict(&outcome)
            .ok()
            .map(|summary| redactor.redact(&summary)),
        quote,
        route: json!({
            "modelId": model,
            "providerId": provider_id,
            "policy": "manual_compaction",
            "reason": "manual",
            "offeringId": offering_id,
            "deploymentId": deployment_id,
            "modelRoutingRevision": route_revision,
            "providerAttempts": attempts,
        }),
        duration_ms: started.elapsed().as_millis() as u64,
        observed_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        retained_prefix,
        boundary,
        source_count,
        tokens_before,
    };
    if let Some((billing, mut record, version)) = billing {
        record.response = Some(response);
        // Freeze the accepted response before any invoice or debit. A
        // resumed request never consults the provider for this revision.
        let version =
            save_paid_record(client, &request_id, version, &record).map_err(&emit_failed)?;
        // Use the stored representation on both paths, including any
        // normalization performed by the command's write redactor.
        let (stored_version, mut record) = read_paid_record(client, &request_id)
            .map_err(&emit_failed)?
            .ok_or_else(|| emit_failed(pending_billing(&request_id, false)))?;
        if stored_version != version || record.response.is_none() {
            return Err(emit_failed(already_admitted()));
        }
        let billable = settle_paid_response(&billing, owner_scope, &request_id, &record)
            .map_err(&emit_failed)?;
        let result = publish_response(
            client,
            owner,
            conversation,
            revision,
            messages,
            &request_id,
            record.response.as_ref().expect("response was stored"),
            billable,
        );
        emit_publish_outcome(push_hub, owner_scope, conversation, &archive_id, &result);
        if result.is_ok() {
            record.response = None;
            let _ = save_paid_record(client, &request_id, version, &record);
        }
        return result;
    }
    let result = publish_response(
        client,
        owner,
        conversation,
        revision,
        messages,
        &request_id,
        &response,
        0,
    );
    emit_publish_outcome(push_hub, owner_scope, conversation, &archive_id, &result);
    result
}

fn publish_response(
    client: &StorageV2Client,
    owner: i64,
    conversation: &str,
    revision: i64,
    messages: &[Value],
    request_id: &str,
    response: &CompactionResponse,
    billable: i64,
) -> Result<Value, TaskExecutionFailure> {
    let summary = response.summary.as_deref().ok_or_else(summary_failed)?;
    let archive_id = format!("manual-{request_id}");
    let boundary = response.boundary;
    let retained_prefix = &response.retained_prefix;
    if boundary > messages.len() || retained_prefix.iter().any(|index| *index >= boundary) {
        return Err(stale());
    }
    let tokens_before = response.tokens_before;
    let mut route_evidence = response.route.clone();
    route_evidence
        .as_object_mut()
        .ok_or_else(stale)?
        .insert("billableMicro".into(), json!(billable));
    let after = manual_apply_plan(&json!({
        "summary_text": summary, "archive_id": archive_id, "raw_messages": messages,
        "reserve_raw": &messages[boundary..], "retained_prefix_indices": retained_prefix,
        "ts_sec": response.observed_at_ms / 1000, "ts_ms": response.observed_at_ms
    }));
    let post = after["messages"].as_array().ok_or_else(stale)?;
    let tokens_after = estimate_total_tokens(post);
    if tokens_after >= tokens_before {
        return Err(nothing_to_compact());
    }
    let stamped = manual_stamp_summary_stats(
        post,
        tokens_before as i64,
        tokens_after as i64,
        messages.len(),
        post.len(),
        0,
    );
    let post = stamped["messages"].as_array().ok_or_else(stale)?;
    let mut summary_projection = post.get(retained_prefix.len()).cloned().ok_or_else(stale)?;
    summary_projection
        .as_object_mut()
        .ok_or_else(stale)?
        .extend([(
            "compaction".to_owned(),
            json!({
                "blockId": "compaction", "archiveId": archive_id, "trigger": "manual"
            }),
        )]);
    let quote_usage = &response.quote["usage"];
    let norm_usage = tofu_core_rs::engine::cost::extract_usage_counts(quote_usage);
    let usage_details = json!({
        "inputTokens": norm_usage.input_tokens,
        "outputTokens": norm_usage.output_tokens,
        "totalTokens": norm_usage.input_tokens.saturating_add(norm_usage.output_tokens),
        "cacheReadTokens": norm_usage.cache_read_tokens,
        "cacheWriteTokens": norm_usage.cache_write_tokens,
        "thinkingTokens": norm_usage.thinking_tokens,
    });
    let quote_cost_usd = response
        .quote
        .get("cost_usd")
        .or_else(|| response.quote.get("costUsd"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .or_else(|| {
            response
                .quote
                .get("billable_micro")
                .or_else(|| response.quote.get("billableMicro"))
                .and_then(Value::as_f64)
                .map(|m| m / 1_000_000.0)
        });
    let cost_details = json!({
        "costUsd": quote_cost_usd,
        "knownCostUsd": quote_cost_usd,
        "costBasis": "metered_api_equivalent",
        "calls": [],
        "known": quote_cost_usd.is_some(),
        "callCount": 1,
        "unknownCallCount": if quote_cost_usd.is_some() { 0 } else { 1 },
    });
    let mut receipt = build_compaction_receipt(&json!({
        "trigger": "manual", "status": "completed", "strategy": "turns",
        "implementation": "native", "mode": "turns",
        "summary_generated": true, "summary_text": summary,
        "usage_details": usage_details,
        "cost_details": cost_details,
        "summary_route": route_evidence,
        "summary_duration_ms": response.duration_ms,
        "summarized_messages": response.source_count,
        "context_budget": {
            "tokensBefore": tokens_before as i64,
            "tokensAfter": tokens_after as i64,
        },
    }));
    receipt["summary"]["complete"] = Value::Bool(true);
    receipt["summary"]["accepted"] = Value::Bool(true);
    receipt["summary"]["providerUsage"] = quote_usage.clone();
    if let (Some(dst), Some(src)) = (
        receipt
            .pointer_mut("/summary/route")
            .and_then(Value::as_object_mut),
        route_evidence.as_object(),
    ) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    } else {
        receipt["summary"]["route"] = route_evidence;
    }
    let command_id = format!("manual-compaction:{request_id}");
    let mut commit = build_turn_compaction_payload(
        conversation,
        messages,
        post,
        &Map::new(),
        &Map::new(),
        &summary_projection,
        revision,
        &command_id,
        owner,
    )
    .map_err(|_| stale())?;
    commit.as_object_mut().ok_or_else(stale)?.insert("manual_archive".into(), json!({
        "summary": summary, "tokens_after": tokens_after, "receipt": receipt, "post_messages": post,
    }));
    let committed = client
        .command("turn.compact", commit.as_object(), Some(&command_id), None)
        .map_err(storage_failure)?;
    if committed["applied"] != true {
        return Err(stale());
    }
    Ok(json!({
        "ok": true, "archiveId": archive_id, "tokensBefore": tokens_before, "tokensAfter": tokens_after,
        "tokenCountKind": "estimated", "msgsBefore": messages.len(), "msgsAfter": post.len(),
        "reductionPct": stamped["reductionPct"], "summaryPreview": summary.chars().take(500).collect::<String>(),
        "receipt": receipt,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_host::compaction_worker::COMPACTION_PUSH_CHANNEL;
    use crate::test_support::{
        seed_local_routing, seed_wallet, sse_chat_body, wallet_balance, ScriptTransport,
        TestAuthority,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use tofu_core_rs::engine::provider_wire::TransportFailure;
    use tofu_front_host::push::client::{Outgoing, PushClient};

    const OWNER: u64 = 2;

    fn completed_msg(role: &str, turn_id: &str, content: &str) -> Value {
        json!({
            "role": role,
            "content": content,
            "_turnId": turn_id,
            "_turnStatus": "completed",
        })
    }

    fn seed_large_conversation(client: &StorageV2Client, owner: u64, conv: &str) -> Value {
        let large = format!(
            "HISTORICAL_MARKER {}",
            "historical analysis detail ".repeat(1_150)
        );
        for (id, actor, text) in [
            ("mc-old-user", "human", "Preserve the core objective."),
            ("mc-old-reply", "assistant", large.as_str()),
            ("mc-latest", "human", "LATEST_MUST_REMAIN_VERBATIM"),
        ] {
            let payload = json!({
                "conversation_id": conv,
                "user_id": owner,
                "command_id": id,
                "turn_id": id,
                "actor": actor,
                "projection": {"content": text},
                "conversation_defaults": {
                    "allowCreate": true,
                    "settings": {"model": "local/fold"},
                },
            });
            client
                .command("turn.append_settled", payload.as_object(), Some(id), None)
                .expect("append settled turn");
        }
        client
            .query(
                "conversation.get",
                json!({"conv_id": conv, "user_id": owner, "derive_messages": true}).as_object(),
                None,
                None,
            )
            .expect("read seeded conversation")
    }

    fn drain_push_frames(client: &PushClient) -> Vec<Value> {
        let mut out = Vec::new();
        while let Some(Outgoing::Text(text)) = client.try_next() {
            out.push(serde_json::from_str(&text).expect("valid push JSON frame"));
        }
        out
    }

    #[test]
    fn is_numeric_loopback_and_ensure_idle_plain_text_enforce_strict_guards() {
        assert!(is_numeric_loopback("http://127.0.0.1:11434/v1"));
        assert!(is_numeric_loopback("https://[::1]:8443/v1"));
        assert!(is_numeric_loopback("http://[::ffff:127.0.0.1]:11434/v1"));
        assert!(is_numeric_loopback("https://[::ffff:127.0.0.2]:8443/v1"));
        assert!(!is_numeric_loopback("http://[::ffff:1.1.1.1]:11434/v1"));
        assert!(!is_numeric_loopback("http://[::ffff:10.0.0.1]:11434/v1"));
        assert!(!is_numeric_loopback(
            "http://user@[::ffff:127.0.0.1]:11434/v1"
        ));
        assert!(!is_numeric_loopback("ftp://[::ffff:127.0.0.1]/v1"));
        assert!(!is_numeric_loopback("http://localhost:11434/v1"));
        assert!(!is_numeric_loopback("http://user@127.0.0.1:11434/v1"));
        assert!(!is_numeric_loopback("http://10.0.0.1:11434/v1"));
        assert!(!is_numeric_loopback("ftp://127.0.0.1/v1"));
        assert!(!is_numeric_loopback("not a uri"));

        // Plain completed transcript passes.
        let valid = vec![
            completed_msg("system", "t0", "sys"),
            completed_msg("user", "t1", "hi"),
            completed_msg("assistant", "t2", "hello"),
            completed_msg("developer", "t3", "note"),
        ];
        ensure_idle_plain_text(&valid).expect("plain completed messages accepted");

        // Non-completed turn -> 409 compaction_conversation_busy.
        let busy = vec![json!({
            "role": "user", "content": "working", "_turnId": "t1", "_turnStatus": "running"
        })];
        let err = ensure_idle_plain_text(&busy).expect_err("running turn refused");
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.code, "compaction_conversation_busy");

        // Replay/media/coordinator_report/malformed fields -> 409 compaction_requires_execution_host.
        let rejected_cases = [
            json!({"role": "tool", "content": "x", "_turnId": "t1", "_turnStatus": "completed"}),
            json!({"role": "user", "content": ["blocks"], "_turnId": "t1", "_turnStatus": "completed"}),
            json!({"role": "user", "content": "x", "_turnId": "", "_turnStatus": "completed"}),
            json!({"role": "assistant", "content": "x", "_turnId": "t1", "_turnStatus": "completed", "_turnKind": "coordinator_report.checkpoint"}),
            json!({"role": "assistant", "content": "x", "_turnId": "t1", "_turnStatus": "completed", "toolRounds": [{"round": 1}]}),
            json!({"role": "user", "content": "x", "_turnId": "t1", "_turnStatus": "completed", "images": ["a.png"]}),
            json!({"role": "assistant", "content": "x", "_turnId": "t1", "_turnStatus": "completed", "_llmReplay": {"v": 1}}),
        ];
        for bad in rejected_cases {
            let err = ensure_idle_plain_text(&[bad]).expect_err("unsupported message shape");
            assert_eq!(err.status, StatusCode::CONFLICT);
            assert_eq!(err.code, "compaction_requires_execution_host");
        }
    }

    #[test]
    fn plan_short_circuits_small_history_and_oversized_prompt_and_plans_valid_boundary() {
        // Too short (< MANUAL_COMPACT_MIN_TOKENS) -> 422 nothing_to_compact.
        let small = vec![
            completed_msg("user", "t1", "short question"),
            completed_msg("assistant", "t2", "short answer"),
        ];
        let err = plan(&small, 16_384, 2_048)
            .err()
            .expect("small transcript refused");
        assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(err.code, "nothing_to_compact");

        // Multi-turn transcript exceeding threshold plans a non-empty boundary.
        let large_body = "detailed reasoning evidence ".repeat(1_200);
        let large = vec![
            completed_msg("user", "t1", "Initial objective"),
            completed_msg("assistant", "t2", &large_body),
            completed_msg("user", "t3", "Latest turn stays verbatim"),
        ];
        let planned = plan(&large, 16_384, 2_048).expect("valid plan");
        assert!(planned.tokens_before >= MANUAL_COMPACT_MIN_TOKENS);
        assert!(planned.source_count >= 1);
        assert!(planned.boundary > 0 && planned.boundary < large.len());
        assert!(!planned.prompt.is_empty());

        // Tiny input window (context - output = 8) cannot even hold the summary prompt header.
        let err = plan(&large, 4_096, 4_088)
            .err()
            .expect("oversized summary input refused");
        assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(err.code, "compaction_summary_input_too_large");
    }

    #[test]
    fn compact_rejects_invalid_owner_empty_messages_missing_rev_and_active_worker_job() {
        let authority = TestAuthority::start(OWNER);
        let client = authority.client();
        let cfg_dir = tempfile::tempdir().expect("config dir");
        let storage = (Arc::clone(&client), cfg_dir.path().to_path_buf());

        // Non-positive owner or missing storage -> 409 compaction_requires_execution_host.
        let err = compact(
            Some(&storage),
            0,
            "",
            "conv-1",
            &json!({}),
            None,
            None,
            None,
        )
        .expect_err("zero owner refused");
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.code, "compaction_requires_execution_host");

        let err = compact(
            None,
            OWNER as i64,
            "",
            "conv-1",
            &json!({}),
            None,
            None,
            None,
        )
        .expect_err("missing storage refused");
        assert_eq!(err.code, "compaction_requires_execution_host");

        // Owner mismatch against client scope -> refused.
        let err = compact(
            Some(&storage),
            (OWNER + 1) as i64,
            "",
            "conv-1",
            &json!({}),
            None,
            None,
            None,
        )
        .expect_err("mismatched owner refused");
        assert_eq!(err.code, "compaction_requires_execution_host");

        // Empty messages -> 422 nothing_to_compact.
        let err = compact(
            Some(&storage),
            OWNER as i64,
            "",
            "conv-1",
            &json!({"messages": []}),
            None,
            None,
            None,
        )
        .expect_err("empty messages refused");
        assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(err.code, "nothing_to_compact");

        // Missing metadata.rev -> 409 compaction_source_changed.
        let err = compact(
            Some(&storage),
            OWNER as i64,
            "",
            "conv-1",
            &json!({"messages": [completed_msg("user", "t1", "hi")], "metadata": {}}),
            None,
            None,
            None,
        )
        .expect_err("missing revision refused");
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.code, "compaction_source_changed");

        // Active conversation worker job -> 409 compaction_conversation_busy.
        let pair = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": "conv-busy",
                    "user_id": OWNER,
                    "command_id": "busy-pair",
                    "input_projection": {"content": "running"},
                    "config": {"model": "local/fold"},
                    "now": 1000,
                    "conversation_defaults": {"allowCreate": true, "title": "busy", "createdAt": 1000, "settings": {}},
                })
                .as_object(),
                Some("busy-pair"),
                None,
            )
            .expect("create active turn pair");
        let attempt_id = pair["attempt"]["attemptId"].as_str().expect("attemptId");
        tofu_core_rs::engine::storage_v2::dispatch_attempt_worker(
            &client,
            OWNER,
            attempt_id,
            1000,
            "busy-enqueue",
        )
        .expect("enqueue active worker job");
        let err = compact(
            Some(&storage),
            OWNER as i64,
            "",
            "conv-busy",
            &json!({"messages": [completed_msg("user", "t1", "hi")], "metadata": {"rev": 1}}),
            None,
            None,
            None,
        )
        .expect_err("busy conversation refused");
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.code, "compaction_conversation_busy");
    }

    #[test]
    fn compact_free_local_route_emits_push_events_and_handles_turn_compact_conflict() {
        let authority = TestAuthority::start(OWNER);
        let client = authority.client();
        let cfg_dir = tempfile::tempdir().expect("config dir");
        std::fs::write(cfg_dir.path().join("server_config.json"), "{}").unwrap();
        seed_local_routing(
            &client,
            OWNER,
            "",
            "fold",
            &["text"],
            json!({"currency":"USD","unit":"per_million_tokens","input":0,"output":0,"cache_read":0,"cache_write":0}),
            16_384,
            2_048,
        );
        let doc = seed_large_conversation(&client, OWNER, "conv-free");
        let storage = (Arc::clone(&client), cfg_dir.path().to_path_buf());

        let hub = Arc::new(PushHub::new());
        let subscriber = Arc::new(PushClient::new(OWNER.to_string(), "sub-1".into(), 64));
        let sid = hub
            .register(Arc::clone(&subscriber), hub.generation())
            .unwrap();
        hub.subscribe(sid, COMPACTION_PUSH_CHANNEL, "conv-free");

        // 1. Storage conflict on turn.compact returns 409 and emits summary_failed.
        authority.set_fault(|op, _| (op == "turn.compact").then_some("database_conflict"));
        let conflict_transport = ScriptTransport::new(vec![Ok(sse_chat_body(
            &["Compact summary part 1. ", "Part 2."],
            "stop",
            json!({"prompt_tokens": 500, "completion_tokens": 25}),
        ))]);
        let err = compact(
            Some(&storage),
            OWNER as i64,
            "",
            "conv-free",
            &doc,
            None,
            Some(conflict_transport as Arc<dyn StreamingTransportPort>),
            Some(&hub),
        )
        .expect_err("conflict on turn.compact must fail cleanly");
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.code, "compaction_source_changed");
        let conflict_frames = drain_push_frames(&subscriber);
        let types: Vec<&str> = conflict_frames
            .iter()
            .filter_map(|f| f["type"].as_str())
            .collect();
        assert_eq!(types.first().copied(), Some("summary_start"));
        assert_eq!(types.last().copied(), Some("summary_failed"));
        let delta_text: String = conflict_frames
            .iter()
            .filter(|f| f["type"] == "summary_delta")
            .filter_map(|f| f["text"].as_str())
            .collect();
        assert_eq!(delta_text, "Compact summary part 1. Part 2.");
        assert_eq!(
            conflict_frames.last().unwrap()["reason"],
            "compaction_source_changed"
        );

        // 2. Clear fault -> happy path commits turn.compact and emits summary_done.
        authority.clear_fault();
        let ok_transport = ScriptTransport::new(vec![Ok(sse_chat_body(
            &["Concise owner summary of prior history."],
            "stop",
            json!({"prompt_tokens": 500, "completion_tokens": 20}),
        ))]);
        let result = compact(
            Some(&storage),
            OWNER as i64,
            "",
            "conv-free",
            &doc,
            None,
            Some(ok_transport as Arc<dyn StreamingTransportPort>),
            Some(&hub),
        )
        .expect("free local compaction succeeds");
        assert_eq!(result["ok"], true);
        assert!(result["tokensAfter"].as_u64().unwrap() < result["tokensBefore"].as_u64().unwrap());
        assert_eq!(result["receipt"]["status"], "completed");
        let ok_frames = drain_push_frames(&subscriber);
        let ok_types: Vec<&str> = ok_frames
            .iter()
            .filter_map(|f| f["type"].as_str())
            .collect();
        assert_eq!(
            ok_types,
            vec!["summary_start", "summary_delta", "summary_done"]
        );
        assert_eq!(ok_frames[2]["archiveId"], result["archiveId"]);
    }

    #[test]
    fn compact_paid_route_refunds_on_archive_or_provider_failure_and_resumes_without_double_call() {
        let paid_pricing = json!({"currency":"USD","unit":"per_million_tokens","input":1.0,"output":2.0,"cache_read":0.0,"cache_write":0.0});

        // 1. Insufficient wallet funds -> 402 insufficient_funds without calling provider.
        {
            let authority = TestAuthority::start(OWNER);
            let client = authority.client();
            let cfg_dir = tempfile::tempdir().expect("config dir");
            std::fs::write(cfg_dir.path().join("server_config.json"), "{}").unwrap();
            seed_local_routing(
                &client,
                OWNER,
                "",
                "fold",
                &["text"],
                paid_pricing.clone(),
                16_384,
                2_048,
            );
            let storage = (Arc::clone(&client), cfg_dir.path().to_path_buf());
            seed_wallet(&client, "poor-wallet", 1);
            let doc_poor = seed_large_conversation(&client, OWNER, "conv-poor");
            let transport_poor = ScriptTransport::new(vec![]);
            let err = compact(
                Some(&storage),
                OWNER as i64,
                "",
                "conv-poor",
                &doc_poor,
                Some(&CompactionBilling {
                    wallet: "poor-wallet".into(),
                    margin: 0.0,
                }),
                Some(Arc::clone(&transport_poor) as Arc<dyn StreamingTransportPort>),
                None,
            )
            .expect_err("insufficient funds refused");
            assert_eq!(err.status, StatusCode::PAYMENT_REQUIRED);
            assert_eq!(err.code, "insufficient_funds");
            assert_eq!(transport_poor.calls(), 0);
            assert_eq!(wallet_balance(&client, "poor-wallet"), 1);
        }

        // 2. Storage failure on compaction_archive.create rolls back / refunds full hold (cost 0).
        {
            let authority = TestAuthority::start(OWNER);
            let client = authority.client();
            let cfg_dir = tempfile::tempdir().expect("config dir");
            std::fs::write(cfg_dir.path().join("server_config.json"), "{}").unwrap();
            seed_local_routing(
                &client,
                OWNER,
                "",
                "fold",
                &["text"],
                paid_pricing.clone(),
                16_384,
                2_048,
            );
            let storage = (Arc::clone(&client), cfg_dir.path().to_path_buf());
            seed_wallet(&client, "refund-wallet", 50_000);
            let doc_archive_fail = seed_large_conversation(&client, OWNER, "conv-archive-fail");
            authority.set_fault(|op, _| {
                (op == "compaction_archive.create").then_some("storage_unavailable")
            });
            let transport_unused = ScriptTransport::new(vec![]);
            let err = compact(
                Some(&storage),
                OWNER as i64,
                "",
                "conv-archive-fail",
                &doc_archive_fail,
                Some(&CompactionBilling {
                    wallet: "refund-wallet".into(),
                    margin: 0.0,
                }),
                Some(Arc::clone(&transport_unused) as Arc<dyn StreamingTransportPort>),
                None,
            )
            .expect_err("archive creation failure must abort compaction");
            assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(err.code, "compaction_storage_unavailable");
            assert_eq!(transport_unused.calls(), 0);
            assert_eq!(wallet_balance(&client, "refund-wallet"), 50_000);
        }

        // 3. Paid compaction whose first publish fails at turn.compact freezes response & settles
        // exact cost once, then a retry resumes and publishes with 0 additional provider calls.
        {
            let authority = TestAuthority::start(OWNER);
            let client = authority.client();
            let cfg_dir = tempfile::tempdir().expect("config dir");
            std::fs::write(cfg_dir.path().join("server_config.json"), "{}").unwrap();
            seed_local_routing(
                &client,
                OWNER,
                "",
                "fold",
                &["text"],
                paid_pricing,
                16_384,
                2_048,
            );
            let storage = (Arc::clone(&client), cfg_dir.path().to_path_buf());
            seed_wallet(&client, "paid-wallet", 50_000);
            let doc_paid = seed_large_conversation(&client, OWNER, "conv-paid-resume");
            let fail_once = Arc::new(AtomicBool::new(true));
            let fail_flag = Arc::clone(&fail_once);
            authority.set_fault(move |op, _| {
                (op == "turn.compact" && fail_flag.swap(false, Ordering::SeqCst))
                    .then_some("storage_unavailable")
            });
            let paid_transport = ScriptTransport::new(vec![Ok(sse_chat_body(
                &["Frozen paid compaction summary."],
                "stop",
                json!({"prompt_tokens": 1_000, "completion_tokens": 500}),
            ))]);
            let billing_cfg = CompactionBilling {
                wallet: "paid-wallet".into(),
                margin: 0.0,
            };
            let first_err = compact(
                Some(&storage),
                OWNER as i64,
                "",
                "conv-paid-resume",
                &doc_paid,
                Some(&billing_cfg),
                Some(Arc::clone(&paid_transport) as Arc<dyn StreamingTransportPort>),
                None,
            )
            .expect_err("first turn.compact fault surfaces 503");
            assert_eq!(first_err.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(first_err.code, "compaction_storage_unavailable");
            assert_eq!(paid_transport.calls(), 1);
            // Exact cost: 1000 * $1/M (1000 micro) + 500 * $2/M (1000 micro) = 2000 micro.
            let balance_after_first = wallet_balance(&client, "paid-wallet");
            assert_eq!(balance_after_first, 50_000 - 2_000);

            // Retry with an empty transport (zero allowed calls) resumes from the frozen PaidCompactionRecord!
            let resume_transport = ScriptTransport::new(vec![Err(TransportFailure::Internal(
                "must not call provider on resume".into(),
            ))]);
            let resumed = compact(
                Some(&storage),
                OWNER as i64,
                "",
                "conv-paid-resume",
                &doc_paid,
                Some(&billing_cfg),
                Some(Arc::clone(&resume_transport) as Arc<dyn StreamingTransportPort>),
                None,
            )
            .expect("resume publishes frozen summary without calling provider");
            assert_eq!(resumed["ok"], true);
            assert_eq!(resume_transport.calls(), 0);
            assert_eq!(wallet_balance(&client, "paid-wallet"), balance_after_first);
        }
    }

    #[test]
    fn save_paid_record_uses_canonical_command_id_and_deduplicates_retries() {
        use crate::test_support::TEST_TOKEN;
        use std::io::BufReader;
        use std::net::{TcpListener, TcpStream};
        use std::sync::Mutex;
        use std::thread;
        use tofu_db::protocol::{read_frame, write_frame, Message, Response};
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};

        let is_lower_hex_of_len = |s: &str, len: usize| {
            s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        };

        let sample_record = |held_micro: i64, swapped: bool| PaidCompactionRecord {
            wallet: "wallet-1".into(),
            held_micro,
            source_digest: "d".repeat(64),
            response: Some(CompactionResponse {
                summary: Some("summary".into()),
                quote: if swapped {
                    json!({"currency": "USD", "cost_micro": 42})
                } else {
                    json!({"cost_micro": 42, "currency": "USD"})
                },
                route: if swapped {
                    json!({"providerId": "p1", "modelId": "m1"})
                } else {
                    json!({"modelId": "m1", "providerId": "p1"})
                },
                observed_at_ms: 1_700_000_000_000,
                duration_ms: 120,
                retained_prefix: vec![0],
                boundary: 2,
                source_count: 1,
                tokens_before: 5_000,
            }),
        };

        // 1. Capture exact wire `command_id` values sent by `save_paid_record`.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind capture server");
        let port = listener.local_addr().expect("addr").port();
        let captured: Arc<Mutex<Vec<(String, Option<String>)>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let cap_ref = Arc::clone(&captured);
        let stop_ref = Arc::clone(&stop);
        let server = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_ref.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut writer) = stream else {
                    break;
                };
                let Ok(cloned) = writer.try_clone() else {
                    continue;
                };
                let cap_conn = Arc::clone(&cap_ref);
                thread::spawn(move || {
                    let mut reader = BufReader::new(cloned);
                    let Ok(Message::Hello(hello)) = read_frame(&mut reader) else {
                        return;
                    };
                    let ack = Message::Response(Response {
                        correlation_id: hello.correlation_id,
                        schema_id: hello.schema_ids[0],
                        payload: Vec::new(),
                        status: 0,
                        error_code: None,
                        error_message: None,
                        retryable: false,
                    });
                    if write_frame(&mut writer, &ack).is_err() {
                        return;
                    }
                    while let Ok(Message::Request(req)) = read_frame(&mut reader) {
                        let body: Value =
                            serde_json::from_slice(&req.payload).unwrap_or(Value::Null);
                        let next_ver = body["expected_version"].as_u64().unwrap_or(0) + 1;
                        cap_conn
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((req.operation, req.command_id));
                        let resp = Message::Response(Response {
                            correlation_id: req.correlation_id,
                            schema_id: req.schema_id,
                            payload: serde_json::to_vec(&json!({"version": next_ver}))
                                .expect("encode response"),
                            status: 0,
                            error_code: None,
                            error_message: None,
                            retryable: false,
                        });
                        if write_frame(&mut writer, &resp).is_err() {
                            return;
                        }
                    }
                });
            }
        });

        let make_client = |owner: u64| {
            let client = StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                port,
                TEST_TOKEN.as_bytes(),
                owner,
                Some(1),
            ))
            .expect("client");
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
        };
        let client = make_client(OWNER);
        let other_client = make_client(OWNER + 1);
        let rec_a = sample_record(100, false);
        let rec_a_swapped = sample_record(100, true);
        let rec_b = sample_record(200, false);

        assert_eq!(save_paid_record(&client, "req-1", 0, &rec_a).unwrap(), 1);
        assert_eq!(save_paid_record(&client, "req-1", 0, &rec_a).unwrap(), 1);
        assert_eq!(
            save_paid_record(&client, "req-1", 0, &rec_a_swapped).unwrap(),
            1
        );
        assert_eq!(save_paid_record(&client, "req-1", 1, &rec_a).unwrap(), 2);
        assert_eq!(save_paid_record(&client, "req-1", 0, &rec_b).unwrap(), 1);
        assert_eq!(
            save_paid_record(&other_client, "req-1", 0, &rec_a).unwrap(),
            1
        );
        let bad_ids = [
            "r".repeat(250),
            "s".repeat(250),
            "req\rbad".to_owned(),
            "req\nbad".to_owned(),
            "req\0bad".to_owned(),
        ];
        for bad in &bad_ids {
            assert_eq!(save_paid_record(&client, bad, 0, &rec_a).unwrap(), 1);
        }
        drop(client);
        drop(other_client);
        stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = server.join();

        let seen = captured.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(seen.len(), 6 + bad_ids.len());
        let cmd = |idx: usize| -> String {
            assert_eq!(seen[idx].0, "record.put");
            seen[idx]
                .1
                .clone()
                .expect("save_paid_record must supply non-None command_id")
        };
        let cmd_a = cmd(0);
        assert!(is_lower_hex_of_len(
            cmd_a
                .strip_prefix("manual-compact-paid:req-1:0:")
                .expect("readable prefix"),
            16
        ));
        assert_eq!(cmd(1), cmd_a, "identical retry must match command_id");
        assert_eq!(cmd(2), cmd_a, "JSON key order must not change command_id");
        assert_ne!(cmd(3), cmd_a, "different version must differ");
        assert_ne!(cmd(4), cmd_a, "different payload must differ");
        assert_ne!(cmd(5), cmd_a, "different owner must differ");
        let limit = crate::dispatch_effects::MAX_RECEIPT_COMMAND_ID_BYTES;
        for i in 0..bad_ids.len() {
            let fb = cmd(6 + i);
            assert!(fb.len() <= limit, "fallback exceeds {limit} bytes: {fb}");
            assert!(!fb.bytes().any(|b| b.is_ascii_control()));
            let digest = fb
                .strip_prefix(&format!("manual-compact-paid:{OWNER}:0:"))
                .unwrap_or_else(|| panic!("unexpected fallback {fb}"));
            assert!(is_lower_hex_of_len(digest, 64));
        }
        assert_ne!(
            cmd(6),
            cmd(7),
            "distinct oversized request_ids must not collide"
        );
        let (_, extreme) = paid_record_command_id(
            u64::MAX,
            &"r".repeat(250),
            u64::MAX,
            json!({"namespace": PAID_RESPONSE_NAMESPACE, "key": "r".repeat(250), "expected_version": u64::MAX}),
        );
        assert!(extreme.len() <= limit);

        // 2. Real AuthorityDatabase deduplicates an identical retry and rejects a conflicting write.
        let authority = TestAuthority::start(OWNER);
        let auth_client = authority.client();
        assert_eq!(
            save_paid_record(&auth_client, "replay-req-1", 0, &rec_a).unwrap(),
            1
        );
        assert_eq!(
            save_paid_record(&auth_client, "replay-req-1", 0, &rec_a).unwrap(),
            1,
            "identical retry must replay receipt version instead of conflicting"
        );
        let conflict = save_paid_record(&auth_client, "replay-req-1", 0, &rec_b)
            .expect_err("different payload at same version must not collide");
        assert_eq!(conflict.code, "compaction_source_changed");
        assert_eq!(
            save_paid_record(&auth_client, "replay-req-1", 1, &rec_b).unwrap(),
            2
        );
    }
}
