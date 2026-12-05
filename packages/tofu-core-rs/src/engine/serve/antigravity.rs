//! Execute an authorized personal Antigravity Turn through the native ACP adapter.

use super::*;
use crate::engine::events::Emitter;
use crate::engine::provider_routing::ModelRoutingStore;
use crate::engine::settlement::{self, TerminalCandidate, TurnSettlement};
use std::collections::BTreeMap;
use tofu_agent_runtime::acp::AcpRuntime;
use tofu_agent_runtime::context::{render_handoff, HandoffSummary};
use tofu_agent_runtime::contracts::{EventKind, RuntimeBinding, TurnRequest, TurnStatus};
use tofu_agent_runtime::routing::{require_runtime_for_purpose, ExecutionPurpose};
use tofu_contracts::coordinator_report::ATTEMPT_SCOPE as COORDINATOR_REPORT_SCOPE;
use tofu_conversation_sync::execution_identity::{
    has_external_runtime_antigravity_admission, IdentityContract,
};
use tofu_core_utils::antigravity;
use tofu_tasks_core::runtime_and_workspace::{
    check_external_runtime_interactive_only, extract_turn_prompt_and_handoff,
    map_external_runtime_error,
};

pub(super) fn selected(config: &Value) -> bool {
    !config["externalRuntime"].is_null() || !config[antigravity::ATTEMPT_ACCOUNT].is_null()
}

pub(super) fn admitted(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    config: &Value,
    principal: &Value,
) -> bool {
    if !cfg!(unix)
        || identity.owner_user_id != 1
        || config["externalRuntime"] != json!({"runtime":"acp","subscription":"antigravity"})
        || config["chatMode"] != "chat"
        || config["model"]
            .as_str()
            .is_none_or(|model| model.trim().is_empty())
        || !antigravity::personal_host_enabled(&ctx.data_root)
    {
        return false;
    }
    let Some(mut config) = config.as_object().cloned() else {
        return false;
    };
    if check_external_runtime_interactive_only(&config, false, false)
        || [
            COORDINATOR_REPORT_SCOPE,
            "_resumeSource",
            tofu_contracts::automation_agent::ATTEMPT_FIELD,
        ]
        .into_iter()
        .any(|field| config.get(field).is_some_and(|value| !value.is_null()))
    {
        return false;
    }
    let tenant = ctx.client.tenant_id().map(|tenant| tenant.to_string());
    if principal["tenant_id"] != json!(tenant) {
        return false;
    }
    static CONTRACT: std::sync::OnceLock<IdentityContract> = std::sync::OnceLock::new();
    let contract = CONTRACT.get_or_init(|| {
        let source =
            include_str!("../../../../../contracts/conversation_execution_identity_v1.json");
        IdentityContract::from_value(
            &serde_json::from_str(source).expect("execution identity JSON"),
        )
        .expect("execution identity contract")
    });
    config.insert("_turnId".into(), json!(identity.turn_id));
    config.insert("_attemptId".into(), json!(identity.attempt_id));
    has_external_runtime_antigravity_admission(
        contract,
        &config,
        1,
        principal,
        &identity.conversation_id,
    )
}

fn failure(code: &str, detail: impl Into<String>) -> StoreError {
    StoreError {
        code: code.into(),
        message: detail.into(),
        transient: false,
        not_dispatched: false,
    }
}

fn verify_account(ctx: &ServeContext, config: &Map<String, Value>) -> Result<(), StoreError> {
    let current = ctx
        .client
        .get_authority(ctx.owner_user_id, "")
        .map_err(|error| failure("external_runtime_unavailable", error.to_string()))?;
    let account = current.as_ref().and_then(antigravity::verified_account);
    if account.is_none()
        || account
            != config
                .get(antigravity::ATTEMPT_ACCOUNT)
                .and_then(Value::as_str)
    {
        return Err(failure(
            "external_runtime_not_connected",
            "The verified Antigravity CLI account changed",
        ));
    }
    Ok(())
}

fn runtime_error(error: tofu_agent_runtime::contracts::RuntimeError) -> StoreError {
    let safe = map_external_runtime_error(error.kind(), "");
    failure(
        safe["kind"]
            .as_str()
            .unwrap_or("external_runtime_unavailable"),
        safe["detail"]
            .as_str()
            .unwrap_or("Antigravity could not execute the request"),
    )
}

fn execute(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    config: &Map<String, Value>,
    turn: &Value,
    cancel: &CancelToken,
    events: &mut dyn FnMut(&tofu_agent_runtime::contracts::RuntimeEvent),
) -> Result<TurnStatus, StoreError> {
    if turn["actor"] != "assistant"
        || turn["laneId"] != "main"
        || turn["currentAttemptId"] != identity.attempt_id
    {
        return Err(failure(
            "external_runtime_admission_required",
            "Antigravity requires the original interactive Turn",
        ));
    }
    let messages = load_initial_messages(
        &ctx.client,
        identity.owner_user_id,
        &identity.conversation_id,
        turn,
        config,
    )
    .map_err(|error| failure("external_runtime_context_unavailable", error))?;
    let text_messages: Vec<_> = messages
        .iter()
        .map(|message| json!({"role":message.role.as_str(),"content":message.content}))
        .collect();
    let input = extract_turn_prompt_and_handoff(&text_messages);
    let prompt = input["prompt"].as_str().ok_or_else(|| {
        failure(
            "external_runtime_empty_prompt",
            "Antigravity requires a text prompt",
        )
    })?;
    let handoff = if input["handoff"].is_null() {
        String::new()
    } else {
        let summary: HandoffSummary =
            serde_json::from_value(input["handoff"].clone()).map_err(|_| {
                failure(
                    "external_runtime_context_unavailable",
                    "Invalid ACP context handoff",
                )
            })?;
        render_handoff(&summary, None)
    };
    let text = if handoff.is_empty() {
        prompt.to_owned()
    } else {
        format!("{handoff}\n\n{prompt}")
    };
    let Some(ScratchBinding::Ready(scratch)) = ctx.scratch.as_ref() else {
        return Err(failure(
            "external_runtime_unavailable",
            "Antigravity requires an isolated local working directory",
        ));
    };
    let directory = scratch
        .acquire(identity.owner_user_id, &identity.task_id, Path::new("."))
        .map_err(|_| {
            failure(
                "external_runtime_unavailable",
                "Could not prepare the Antigravity working directory",
            )
        })?;
    let cwd = directory.path().to_str().ok_or_else(|| {
        failure(
            "external_runtime_unavailable",
            "Invalid Antigravity working directory",
        )
    })?;
    verify_account(ctx, config)?;
    if cancel.is_cancelled() {
        return Ok(TurnStatus::Cancelled);
    }
    let runtime_cancel = cancel.clone();
    let mut runtime = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: identity.attempt_id.clone(),
        driver: "acp".into(),
        environment_id: "local".into(),
        executable: String::new(),
        cwd: cwd.into(),
        model_provider: "antigravity".into(),
        options: BTreeMap::new(),
    })
    .map_err(runtime_error)?
    .observe_cancellation(move |handle| {
        Box::new(runtime_cancel.on_cancel(move || handle.request_cancel()))
    });
    let metadata = config
        .get("systemPrompt")
        .and_then(Value::as_str)
        .map(|prompt| BTreeMap::from([("system_prompt".to_owned(), json!(prompt))]))
        .unwrap_or_default();
    let session = runtime
        .open_session(&identity.conversation_id, cwd, &metadata)
        .map_err(runtime_error)?;
    require_runtime_for_purpose(&runtime.capabilities(), ExecutionPurpose::AgentTurn)
        .map_err(runtime_error)?;
    let outcome = runtime
        .run_turn(
            &session,
            &TurnRequest {
                text,
                model: config["model"].as_str().unwrap_or_default().into(),
                workspace: cwd.into(),
                approval_policy: "never".into(),
                metadata: BTreeMap::new(),
            },
            events,
        )
        .map_err(runtime_error)?;
    Ok(outcome.status)
}

pub(super) fn run(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    claim: &WorkerClaim,
    config: &Map<String, Value>,
    cancel: &CancelToken,
) -> Result<(&'static str, Value), StoreError> {
    let turn = read_turn_record(
        &ctx.client,
        identity.owner_user_id,
        &identity.conversation_id,
        &identity.turn_id,
    )?;
    let revision = turn["projectionRevision"].as_u64().ok_or_else(|| {
        failure(
            "external_runtime_unavailable",
            "Invalid Antigravity Turn projection",
        )
    })?;
    let projection = Arc::new(LiveProjection::new(
        revision,
        1,
        String::new(),
        String::new(),
        Vec::new(),
    ));
    let store = StorageV2DurableStore::new(
        Arc::clone(&ctx.client),
        identity.clone(),
        CheckpointArchive {
            archive_id: format!("ckpt-{}", identity.attempt_id),
            created_at_ms: now_unix_ms(),
        },
        projection,
        Arc::new(NoopRequeue),
    )?
    .with_publication_fence(claim.to_json(), None);
    let sink = ConversationWakeSink::new(
        Arc::clone(&ctx.client),
        identity.owner_user_id,
        &identity.conversation_id,
        &identity.task_id,
        &identity.attempt_id,
    );
    let mut emitter = Emitter::new(&identity.task_id, &identity.attempt_id);
    let mut emit = |kind, fields| -> Result<(), StoreError> {
        let event = emitter.emit(kind, fields).map_err(|_| {
            failure(
                "external_runtime_protocol_error",
                "Invalid Antigravity Turn event",
            )
        })?;
        store.record_events(std::slice::from_ref(&event))?;
        sink.publish(&event);
        Ok(())
    };
    emit("round_start", json!({"roundNum":1}))?;
    let mut content = String::new();
    let mut event_error = None;
    let result = execute(ctx, identity, config, &turn, cancel, &mut |event| {
        if cancel.is_cancelled() || event_error.is_some() {
            return;
        }
        let Some(text) = event.payload["text"]
            .as_str()
            .filter(|text| !text.is_empty())
        else {
            return;
        };
        let fields = match event.kind {
            EventKind::AgentMessageDelta => json!({"content":text}),
            EventKind::Reasoning => json!({"thinking":text}),
            _ => return,
        };
        if let Err(error) = emit("delta", fields) {
            event_error = Some(error);
            cancel.cancel("storage_failed");
        } else if event.kind == EventKind::AgentMessageDelta {
            content.push_str(text);
        }
    });
    if let Some(error) = event_error {
        return Err(error);
    }
    let model = config["model"].as_str().unwrap_or_default();
    let (terminal, status, settlement_status, reason, error) = match result {
        _ if cancel.is_cancelled() || matches!(result, Ok(TurnStatus::Cancelled)) => {
            let done = settlement::stop_done_event(
                &cancel.reason().unwrap_or_default(),
                "user",
                "",
                model,
            );
            (
                serde_json::to_value(done).unwrap(),
                "cancelled",
                "aborted",
                "aborted",
                json!({}),
            )
        }
        Ok(TurnStatus::Completed) => (
            json!({"finishReason":"stop","model":model}),
            "succeeded",
            "done",
            "complete",
            json!({}),
        ),
        Ok(_) | Err(_) => {
            let error = result.err().unwrap_or_else(|| {
                failure(
                    "external_runtime_turn_failed",
                    "Antigravity did not complete the Turn",
                )
            });
            (
                json!({"finishReason":"error","model":model,"error":{"kind":error.code,"detail":error.message}}),
                "failed",
                "error",
                "error",
                json!({"code":error.code}),
            )
        }
    };
    emit("round_end", json!({"roundNum":1,"reason":reason}))?;
    let event = emitter.emit("done", terminal).map_err(|_| {
        failure(
            "external_runtime_protocol_error",
            "Invalid Antigravity completion event",
        )
    })?;
    let mut settlement = TurnSettlement::new();
    settlement
        .propose(TerminalCandidate {
            kind: settlement::TerminalKind::Done,
            event,
            projection: json!({"turnId":identity.turn_id,"attemptId":identity.attempt_id,
            "status":settlement_status,"content":content}),
        })
        .expect("fresh Antigravity settlement");
    loop {
        match settlement.commit(&store, &sink) {
            Ok(_) => break,
            Err(settlement::CommitError::Store(error))
                if error.transient && !cancel.is_cancelled() =>
            {
                continue
            }
            Err(settlement::CommitError::Store(error)) => return Err(error),
            Err(_) => {
                return Err(failure(
                    "external_runtime_protocol_error",
                    "Could not settle the Antigravity Turn",
                ))
            }
        }
    }
    Ok((status, error))
}
