//! Manual text compaction over the native Turn and archive authorities.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::direct_model_price::DirectModelPrice;
use http::{StatusCode, Uri};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_compaction::{
    anchor::MAX_PRESERVE_TURNS,
    common::{estimate_total_tokens, is_request_message},
    manual::{assemble_manual_plan_indices, raw_turn_boundary_from_costs},
    pipeline_resume::manual_stamp_summary_stats,
    receipt::build_compaction_receipt,
    wave2_compact::manual_apply_plan,
};
use tofu_core_rs::engine::{
    cancel::CancelToken,
    compaction::summary_verdict,
    context::{build_summary_prompt, estimate_messages_tokens},
    ports::ProviderRequest,
    provider_routing::{
        ModelRoutingStore, ResolvedProviderRoute, RouteLookup, StorageProviderResolver,
    },
    provider_wire::{
        ResilientStreamingProvider, RetryBackoffConfig, StreamingTransportPort, WireEndpointTarget,
    },
    types::{Message, ProviderOutcome, Role},
};
use tofu_execution_host::direct_billing::{
    DirectRequestAdmission, DirectRequestBilling, DirectRequestRecovery,
};
use tofu_front_host::routes::execution::{CompactionBilling, TaskExecutionFailure};
use tofu_storage_client::{StorageError, StorageV2Client};
use tofu_tasks_core::runtime_and_workspace::build_turn_compaction_payload;

const MANUAL_COMPACT_MIN_TOKENS: usize = 4_000;
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 4_096;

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
    context_window: u64,
    price: DirectModelPrice,
}

impl CompactionRoute {
    fn load(
        client: &Arc<StorageV2Client>,
        config_dir: &Path,
        owner: u64,
        tenant: &str,
        model: &str,
    ) -> Result<Self, TaskExecutionFailure> {
        let mut lookup = RouteLookup::for_model(owner, model);
        lookup.tenant_id = tenant.to_owned();
        let authority = client
            .get_authority(owner, &lookup.tenant_id)
            .ok()
            .flatten()
            .ok_or_else(settlement_unavailable)?;
        let route =
            StorageProviderResolver::for_storage_client(client.clone(), config_dir.to_owned())
                .resolve(&lookup)
                .map_err(|_| settlement_unavailable())?;
        let uri = route
            .base_url
            .parse::<Uri>()
            .map_err(|_| settlement_unavailable())?;
        let local = route.keyless_local
            && route.api_key.is_empty()
            && route.extra_headers.is_empty()
            && (is_numeric_loopback(&route.base_url) || uri.host() == Some("localhost"));
        if authority["revision"].as_u64() != Some(route.revision)
            || !uri
                .authority()
                .is_some_and(|authority| !authority.as_str().contains('@'))
            || (!local && uri.scheme_str() != Some("https"))
        {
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
        let context_window = offering["context_window"]
            .as_u64()
            .filter(|window| *window > 0)
            .ok_or_else(settlement_unavailable)?;
        Ok(Self {
            route,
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
            .is_some_and(|ip| ip.is_loopback())
}

struct TextPlan {
    retained_prefix: Vec<usize>,
    boundary: usize,
    prompt: Vec<Message>,
    source_count: usize,
    tokens_before: usize,
}

fn plan(messages: &[Value], context: u64, output: u64) -> Result<TextPlan, TaskExecutionFailure> {
    let tokens_before = estimate_total_tokens(messages);
    if tokens_before < MANUAL_COMPACT_MIN_TOKENS {
        return Err(nothing_to_compact());
    }
    let requests: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| is_request_message(m))
        .map(|(index, _)| index)
        .collect();
    let costs: Vec<i64> = requests
        .iter()
        .enumerate()
        .map(|(index, start)| {
            estimate_total_tokens(
                &messages[*start..requests.get(index + 1).copied().unwrap_or(messages.len())],
            ) as i64
        })
        .collect();
    // The existing manual compaction policy reserves 30 percent for recent turns.
    let input_window = context.saturating_sub(output);
    let retain_budget = (input_window.saturating_mul(3) / 10) as i64;
    let boundary = raw_turn_boundary_from_costs(
        &requests,
        &costs,
        messages.len(),
        retain_budget.max(1),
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
    let prompt = build_summary_prompt(&source);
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

fn summary_provider(
    route: ResolvedProviderRoute,
    request_id: &str,
    transport: Arc<dyn StreamingTransportPort>,
) -> ResilientStreamingProvider<Arc<dyn StreamingTransportPort>> {
    let model = route.logical_model_id.clone();
    ResilientStreamingProvider {
        routes: HashMap::from([(
            model.clone(),
            vec![WireEndpointTarget::from_resolved(
                route,
                DEFAULT_MAX_OUTPUT_TOKENS,
            )],
        )]),
        transport,
        retry: RetryBackoffConfig {
            max_total_attempts: 1,
            max_retries_per_endpoint: 0,
            ..RetryBackoffConfig::default()
        },
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: "manual_compaction".into(),
        working_dir: String::new(),
        trace_id: request_id.to_owned(),
        sleep_fn: None,
        circuit_breaker: None,
    }
}

fn summarize_once(
    provider: &ResilientStreamingProvider<Arc<dyn StreamingTransportPort>>,
    model: String,
    prompt: Vec<Message>,
) -> (ProviderOutcome, u32) {
    provider.stream_with_stats(
        &ProviderRequest {
            model,
            messages: prompt,
            round: 1,
        },
        &mut |_| {},
        &CancelToken::new(),
    )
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

pub(crate) fn compact(
    storage: Option<&(Arc<StorageV2Client>, PathBuf)>,
    owner: i64,
    tenant: &str,
    conversation: &str,
    document: &Value,
    account: Option<&CompactionBilling>,
    network: Option<Arc<dyn StreamingTransportPort>>,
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
    let model = document
        .get("settings")
        .or_else(|| document["metadata"].get("settings"))
        .and_then(|settings| settings["model"].as_str())
        .ok_or_else(settlement_unavailable)?;
    let CompactionRoute {
        route,
        context_window,
        price,
    } = CompactionRoute::load(client, config_dir, owner_scope, tenant, model)?;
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
        let key = json!([owner_scope, tenant, conversation, revision]);
        format!("manual-compact-{:x}", Sha256::digest(key.to_string()))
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
    let provider = summary_provider(route, &request_id, transport);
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
            DirectRequestAdmission::Granted => Some((billing, held)),
            DirectRequestAdmission::AlreadyAdmitted => {
                return Err(refused(
                    StatusCode::CONFLICT,
                    "compaction_already_admitted",
                    "This conversation revision already has a paid compaction admission.",
                ))
            }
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
    let settle = |quote: Option<&Value>| -> Result<i64, TaskExecutionFailure> {
        let Some((billing, held)) = &billing else {
            return Ok(0);
        };
        let actual = match quote {
            Some(quote) => quote["cost_micro"]
                .as_i64()
                .ok_or_else(|| pending_billing(&request_id, true))?,
            None => 0,
        };
        let quotes: Vec<_> = quote.into_iter().collect();
        let result = billing.persist_and_settle(&json!({
            "version":1,"wallet_user_id":account.map(|account| &account.wallet),
            "owner_user_id":owner_scope,"request_id":request_id,
            "reserved_micro":held,"prepared_attempt_count":1,"quotes":quotes,"cost_micro":actual,
        })).map_err(|_| pending_billing(&request_id, false))?;
        match result {
            DirectRequestRecovery::Settled { cost_micro } if cost_micro == actual => Ok(cost_micro),
            _ => Err(pending_billing(&request_id, false)),
        }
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
        settle(None)?;
        return Err(storage_failure(error));
    }
    let started = Instant::now();
    let (outcome, attempts) = summarize_once(&provider, model.clone(), prompt);
    if attempts == 0 {
        settle(None)?;
        return Err(summary_failed());
    }
    let unknown_usage = || {
        if billing.is_some() {
            pending_billing(&request_id, true)
        } else {
            summary_failed()
        }
    };
    let ProviderOutcome::Completed { usage, .. } = &outcome else {
        return Err(unknown_usage());
    };
    if attempts != 1 {
        return Err(unknown_usage());
    }
    let quote = price
        .quote(
            &model,
            &provider_id,
            usage,
            account.map_or(0.0, |account| account.margin),
            dialect,
        )
        .ok_or_else(unknown_usage)?;
    let billable = settle(Some(&quote))?;
    let summary = redactor.redact(&summary_verdict(&outcome).map_err(|_| summary_failed())?);
    let route_evidence = json!({
        "offeringId":offering_id, "deploymentId":deployment_id,
        "modelRoutingRevision":route_revision, "billableMicro":billable, "providerAttempts":attempts,
    });
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let after = manual_apply_plan(&json!({
        "summary_text": summary, "archive_id": archive_id, "raw_messages": messages,
        "reserve_raw": &messages[boundary..], "retained_prefix_indices": retained_prefix,
        "ts_sec": now.as_secs(), "ts_ms": now.as_millis() as u64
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
    let mut summary_projection = post[retained_prefix.len()].clone();
    summary_projection
        .as_object_mut()
        .ok_or_else(stale)?
        .extend([(
            "compaction".to_owned(),
            json!({
                "blockId": "compaction", "archiveId": archive_id, "trigger": "manual"
            }),
        )]);
    let mut receipt = build_compaction_receipt(&json!({
        "trigger": "manual", "status": "completed", "strategy": "turns",
        "implementation": "native", "mode": "turns",
        "summary_generated": true, "summary_text": summary, "summary_usage": usage,
        "summary_duration_ms": started.elapsed().as_millis() as u64,
        "summarized_messages": source_count,
    }));
    receipt["summary"]["complete"] = Value::Bool(true);
    receipt["summary"]["accepted"] = Value::Bool(true);
    receipt["summary"]["providerUsage"] = quote["usage"].clone();
    receipt["summary"]["route"] = route_evidence;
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
