//! One owner-model protocol proposal with recoverable, receipt-backed billing.

use crate::execution_host::direct_billing::{
    DirectRequestAdmission, DirectRequestBilling, DirectRequestRecovery,
};
use crate::{direct_model_price::DirectModelPrice, metered_text};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, sync::Arc};
use tofu_core_rs::engine::{
    cancel::CancelToken,
    context::estimate_messages_tokens,
    oauth::OAuthTokenManager,
    provider_routing::{ModelRoutingStore, RouteLookup, StorageProviderResolver},
    provider_wire::{ProviderCircuitBreaker, StreamingTransportPort},
    types::{Message, ProviderOutcome, Role},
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

#[allow(dead_code)]
pub(crate) fn execute(
    storage: Option<&(Arc<StorageV2Client>, PathBuf)>,
    owner: i64,
    request: ResearchDraftRequest,
    network: Option<Arc<dyn StreamingTransportPort>>,
) -> Result<String, TaskExecutionFailure> {
    execute_with_resilience(storage, owner, request, network, None, None)
}

pub(crate) fn execute_with_resilience(
    storage: Option<&(Arc<StorageV2Client>, PathBuf)>,
    owner: i64,
    request: ResearchDraftRequest,
    network: Option<Arc<dyn StreamingTransportPort>>,
    circuit_breaker: Option<Arc<ProviderCircuitBreaker>>,
    oauth_manager: Option<Arc<OAuthTokenManager>>,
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
    let mut resolver =
        StorageProviderResolver::for_storage_client(client.clone(), config_dir.clone());
    if let Some(oauth) = oauth_manager.as_ref() {
        resolver = resolver.with_oauth_manager(Arc::clone(oauth));
    }
    let route = resolver.resolve(&lookup).map_err(|_| unavailable())?;
    if !metered_text::verified_chat_route(&route, authority["revision"].as_u64()) {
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
    let cancel = CancelToken::new();
    let (outcome, entered) = metered_text::invoke(metered_text::InvokeRequest {
        owner_user_id: owner,
        route,
        output_tokens: output,
        transport,
        lineage: "research_protocol_draft",
        trace_id: identity.clone(),
        messages: prompt,
        cancel: &cancel,
        circuit_breaker,
        oauth_manager,
    });
    let unknown_usage = || {
        if billing.is_some() {
            pending(&identity, true)
        } else {
            invalid_reply()
        }
    };
    let response = match (entered, outcome) {
        (false, _) => ObservedResponse {
            quote: None,
            text: None,
        },
        (
            true,
            ProviderOutcome::Completed {
                text,
                tool_calls,
                finish_reason,
                usage,
                reasoning_blocks: _,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        seed_local_routing, seed_wallet, sse_chat_body, sse_tool_call_body, wallet_balance,
        ScriptTransport, TestAuthority,
    };
    use tofu_core_rs::engine::provider_wire::TransportFailure;
    use tofu_front_host::routes::execution::CompactionBilling;

    const OWNER: u64 = 2;

    fn sample_messages() -> Vec<Value> {
        vec![
            json!({"role": "system", "content": "Write a concise experimental protocol."}),
            json!({"role": "user", "content": "Propose an ablation plan for dataset X."}),
        ]
    }

    fn make_request(
        owner: u64,
        model: &str,
        messages: Vec<Value>,
        wallet: Option<&str>,
        retry_digest: Option<&str>,
        idea_id: &str,
    ) -> ResearchDraftRequest {
        let prompt_digest = research_draft_prompt_digest(&messages);
        ResearchDraftRequest {
            messages,
            scope: DraftScope {
                owner,
                tenant: String::new(),
                wallet: wallet.map(str::to_owned),
                retry_digest: retry_digest.map(str::to_owned),
                source_task_id: "research-task-1".into(),
                source_version: 1,
                idea_id: idea_id.into(),
                model: model.into(),
                prompt_digest,
            },
            billing: wallet.map(|w| CompactionBilling {
                wallet: w.to_owned(),
                margin: 0.0,
            }),
        }
    }

    #[test]
    fn execute_refuses_invalid_owner_missing_storage_scope_mismatch_and_context_overflow() {
        let authority = TestAuthority::start(OWNER);
        let client = authority.client();
        let cfg_dir = tempfile::tempdir().expect("config dir");
        std::fs::write(cfg_dir.path().join("server_config.json"), "{}").unwrap();
        let storage = (Arc::clone(&client), cfg_dir.path().to_path_buf());

        // Zero owner or missing storage -> 503 research_draft_worker_unavailable.
        let req = make_request(
            OWNER,
            "local/proto",
            sample_messages(),
            None,
            None,
            "idea-1",
        );
        let err = execute(Some(&storage), 0, req, None).expect_err("zero owner refused");
        assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err.code, "research_draft_worker_unavailable");

        let req = make_request(
            OWNER,
            "local/proto",
            sample_messages(),
            None,
            None,
            "idea-1",
        );
        let err = execute(None, OWNER as i64, req, None).expect_err("missing storage refused");
        assert_eq!(err.code, "research_draft_worker_unavailable");

        // Scope owner mismatch or tampered prompt_digest or mismatched wallet -> 503.
        let bad_owner = make_request(OWNER + 1, "local/proto", sample_messages(), None, None, "i");
        assert_eq!(
            execute(Some(&storage), OWNER as i64, bad_owner, None)
                .expect_err("scope owner mismatch")
                .code,
            "research_draft_worker_unavailable"
        );
        let mut bad_digest = make_request(OWNER, "local/proto", sample_messages(), None, None, "i");
        bad_digest.scope.prompt_digest = "tampered".into();
        assert_eq!(
            execute(Some(&storage), OWNER as i64, bad_digest, None)
                .expect_err("prompt digest mismatch")
                .code,
            "research_draft_worker_unavailable"
        );
        let mut bad_wallet = make_request(
            OWNER,
            "local/proto",
            sample_messages(),
            Some("w1"),
            None,
            "i",
        );
        bad_wallet.scope.wallet = Some("w2".into());
        assert_eq!(
            execute(Some(&storage), OWNER as i64, bad_wallet, None)
                .expect_err("wallet mismatch")
                .code,
            "research_draft_worker_unavailable"
        );

        // Missing routing authority -> 503.
        let missing_route = make_request(OWNER, "local/proto", sample_messages(), None, None, "i");
        assert_eq!(
            execute(Some(&storage), OWNER as i64, missing_route, None)
                .expect_err("missing routing")
                .code,
            "research_draft_worker_unavailable"
        );

        // Seed tiny-context free local route to test role validation & context overflow.
        seed_local_routing(
            &client,
            OWNER,
            "",
            "proto",
            &["text"],
            json!({"currency":"USD","unit":"per_million_tokens","input":0,"output":0,"cache_read":0,"cache_write":0}),
            256,
            200,
        );

        // Unsupported role ("assistant") -> 503.
        let bad_role = make_request(
            OWNER,
            "local/proto",
            vec![json!({"role": "assistant", "content": "invalid"})],
            None,
            None,
            "i",
        );
        assert_eq!(
            execute(Some(&storage), OWNER as i64, bad_role, None)
                .expect_err("unsupported role")
                .code,
            "research_draft_worker_unavailable"
        );

        // Prompt + output > context_window (256) -> 422 research_draft_model_context.
        let huge_prompt = make_request(
            OWNER,
            "local/proto",
            vec![json!({"role": "user", "content": "token ".repeat(400)})],
            None,
            None,
            "i",
        );
        let err = execute(Some(&storage), OWNER as i64, huge_prompt, None)
            .expect_err("context overflow refused");
        assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(err.code, "research_draft_model_context");
    }

    #[test]
    fn execute_free_local_route_accepts_valid_proposal_and_rejects_empty_or_tool_calls() {
        let authority = TestAuthority::start(OWNER);
        let client = authority.client();
        let cfg_dir = tempfile::tempdir().expect("config dir");
        std::fs::write(cfg_dir.path().join("server_config.json"), "{}").unwrap();
        seed_local_routing(
            &client,
            OWNER,
            "",
            "proto",
            &["text"],
            json!({"currency":"USD","unit":"per_million_tokens","input":0,"output":0,"cache_read":0,"cache_write":0}),
            16_384,
            1_024,
        );
        let storage = (Arc::clone(&client), cfg_dir.path().to_path_buf());

        // Valid completion returns exact proposal text.
        let ok_transport = ScriptTransport::new(vec![Ok(sse_chat_body(
            &["# Frozen Protocol\n", "Step 1: baseline run."],
            "stop",
            json!({"prompt_tokens": 40, "completion_tokens": 12}),
        ))]);
        let req = make_request(
            OWNER,
            "local/proto",
            sample_messages(),
            None,
            None,
            "idea-ok",
        );
        let draft = execute(
            Some(&storage),
            OWNER as i64,
            req,
            Some(ok_transport as Arc<dyn StreamingTransportPort>),
        )
        .expect("free draft succeeds");
        assert_eq!(draft, "# Frozen Protocol\nStep 1: baseline run.");

        // Whitespace-only reply -> 502 research_draft_invalid_proposal.
        let blank_transport = ScriptTransport::new(vec![Ok(sse_chat_body(
            &["   \n  "],
            "stop",
            json!({"prompt_tokens": 40, "completion_tokens": 2}),
        ))]);
        let req = make_request(
            OWNER,
            "local/proto",
            sample_messages(),
            None,
            None,
            "idea-blank",
        );
        let err = execute(
            Some(&storage),
            OWNER as i64,
            req,
            Some(blank_transport as Arc<dyn StreamingTransportPort>),
        )
        .expect_err("blank proposal rejected");
        assert_eq!(err.status, StatusCode::BAD_GATEWAY);
        assert_eq!(err.code, "research_draft_invalid_proposal");

        // Tool-call reply -> 502 research_draft_invalid_proposal.
        let tool_transport = ScriptTransport::new(vec![Ok(sse_tool_call_body(
            "run_command",
            json!({"prompt_tokens": 40, "completion_tokens": 5}),
        ))]);
        let req = make_request(
            OWNER,
            "local/proto",
            sample_messages(),
            None,
            None,
            "idea-tool",
        );
        let err = execute(
            Some(&storage),
            OWNER as i64,
            req,
            Some(tool_transport as Arc<dyn StreamingTransportPort>),
        )
        .expect_err("tool-call proposal rejected");
        assert_eq!(err.status, StatusCode::BAD_GATEWAY);
        assert_eq!(err.code, "research_draft_invalid_proposal");
    }

    #[test]
    fn execute_paid_route_enforces_wallet_settles_replays_idempotently_and_rejects_input_drift() {
        let paid_pricing = json!({"currency":"USD","unit":"per_million_tokens","input":1.0,"output":2.0,"cache_read":0.0,"cache_write":0.0});

        // 1. Paid model without wallet -> 402 research_draft_wallet_required; insufficient funds -> 402.
        {
            let authority = TestAuthority::start(OWNER);
            let client = authority.client();
            let cfg_dir = tempfile::tempdir().expect("config dir");
            std::fs::write(cfg_dir.path().join("server_config.json"), "{}").unwrap();
            seed_local_routing(
                &client,
                OWNER,
                "",
                "proto",
                &["text"],
                paid_pricing.clone(),
                16_384,
                2_048,
            );
            let storage = (Arc::clone(&client), cfg_dir.path().to_path_buf());

            let no_wallet = make_request(
                OWNER,
                "local/proto",
                sample_messages(),
                None,
                None,
                "idea-1",
            );
            let err = execute(
                Some(&storage),
                OWNER as i64,
                no_wallet,
                Some(ScriptTransport::new(vec![]) as Arc<dyn StreamingTransportPort>),
            )
            .expect_err("paid draft without wallet refused");
            assert_eq!(err.status, StatusCode::PAYMENT_REQUIRED);
            assert_eq!(err.code, "research_draft_wallet_required");

            seed_wallet(&client, "tiny-wallet", 1);
            let poor_req = make_request(
                OWNER,
                "local/proto",
                sample_messages(),
                Some("tiny-wallet"),
                Some("retry-poor"),
                "idea-1",
            );
            let err = execute(
                Some(&storage),
                OWNER as i64,
                poor_req,
                Some(ScriptTransport::new(vec![]) as Arc<dyn StreamingTransportPort>),
            )
            .expect_err("insufficient funds refused");
            assert_eq!(err.status, StatusCode::PAYMENT_REQUIRED);
            assert_eq!(err.code, "insufficient_funds");
        }

        // 2. Funded wallet: first execution settles exact cost, replay returns cached proposal with 0 calls,
        // and reusing retry_digest with changed inputs fails with 409 research_draft_input_changed.
        {
            let authority = TestAuthority::start(OWNER);
            let client = authority.client();
            let cfg_dir = tempfile::tempdir().expect("config dir");
            std::fs::write(cfg_dir.path().join("server_config.json"), "{}").unwrap();
            seed_local_routing(
                &client,
                OWNER,
                "",
                "proto",
                &["text"],
                paid_pricing,
                16_384,
                2_048,
            );
            let storage = (Arc::clone(&client), cfg_dir.path().to_path_buf());
            seed_wallet(&client, "draft-wallet", 50_000);
            let transport = ScriptTransport::new(vec![Ok(sse_chat_body(
                &["Verified paid protocol draft."],
                "stop",
                json!({"prompt_tokens": 1_000, "completion_tokens": 500}),
            ))]);
            let paid_req = make_request(
                OWNER,
                "local/proto",
                sample_messages(),
                Some("draft-wallet"),
                Some("retry-key-1"),
                "idea-1",
            );
            let text = execute(
                Some(&storage),
                OWNER as i64,
                paid_req,
                Some(Arc::clone(&transport) as Arc<dyn StreamingTransportPort>),
            )
            .expect("paid draft succeeds");
            assert_eq!(text, "Verified paid protocol draft.");
            assert_eq!(transport.calls(), 1);
            assert_eq!(wallet_balance(&client, "draft-wallet"), 50_000 - 2_000);

            let replay_transport = ScriptTransport::new(vec![Err(TransportFailure::Internal(
                "must not call provider on replay".into(),
            ))]);
            let replay_req = make_request(
                OWNER,
                "local/proto",
                sample_messages(),
                Some("draft-wallet"),
                Some("retry-key-1"),
                "idea-1",
            );
            let replayed = execute(
                Some(&storage),
                OWNER as i64,
                replay_req,
                Some(Arc::clone(&replay_transport) as Arc<dyn StreamingTransportPort>),
            )
            .expect("replay returns frozen proposal");
            assert_eq!(replayed, "Verified paid protocol draft.");
            assert_eq!(replay_transport.calls(), 0);
            assert_eq!(wallet_balance(&client, "draft-wallet"), 50_000 - 2_000);

            let drifted_req = make_request(
                OWNER,
                "local/proto",
                sample_messages(),
                Some("draft-wallet"),
                Some("retry-key-1"),
                "idea-changed",
            );
            let err = execute(
                Some(&storage),
                OWNER as i64,
                drifted_req,
                Some(ScriptTransport::new(vec![]) as Arc<dyn StreamingTransportPort>),
            )
            .expect_err("input drift on retry key must fail with 409");
            assert_eq!(err.status, StatusCode::CONFLICT);
            assert_eq!(err.code, "research_draft_input_changed");
        }
    }
}
