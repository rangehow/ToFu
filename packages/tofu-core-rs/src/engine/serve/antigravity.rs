//! Execute an authorized personal Antigravity Turn through the native ACP adapter.

use super::*;
use crate::engine::events::Emitter;
use crate::engine::provider_routing::ModelRoutingStore;
use crate::engine::settlement::{self, TerminalCandidate, TurnSettlement};
use std::collections::BTreeMap;
use tofu_agent_runtime::acp::AcpRuntime;
use tofu_agent_runtime::context::{render_handoff, HandoffSummary};
use tofu_agent_runtime::contracts::{
    EventKind, RuntimeBinding, RuntimeError, RuntimeUsage, TurnRequest, TurnStatus,
};
use tofu_agent_runtime::routing::{require_runtime_for_purpose, ExecutionPurpose};
use tofu_contracts::coordinator_report::ATTEMPT_SCOPE as COORDINATOR_REPORT_SCOPE;
use tofu_conversation_sync::execution_identity::{
    has_external_runtime_admission, has_external_runtime_antigravity_admission, IdentityContract,
    OPENCODE_EXTERNAL_RUNTIME_ACTION,
};
use tofu_oauth::antigravity;
use tofu_tasks::external_runtime::{
    check_external_runtime_interactive_only, extract_turn_prompt_and_handoff,
    map_external_runtime_error_for,
};

pub(super) fn selected(config: &Value) -> bool {
    !config["externalRuntime"].is_null() || !config[antigravity::ATTEMPT_ACCOUNT].is_null()
}

/// The registry `(driver, subscription)` pair for a config, if it selects a
/// known external runtime. Antigravity keeps its legacy `acp` driver name.
pub(super) fn selection(config: &Value) -> Option<(&'static str, &'static str)> {
    let raw = config["externalRuntime"].as_object()?;
    match (
        raw.get("runtime").and_then(Value::as_str),
        raw.get("subscription").and_then(Value::as_str),
    ) {
        (Some("acp"), Some("antigravity")) => Some(("acp", "antigravity")),
        (Some("opencode_acp"), Some("opencode")) => Some(("opencode_acp", "opencode")),
        _ => None,
    }
}

fn is_worker(config: &Value) -> bool {
    config["sessionRole"].as_str() == Some("task_worker_l2")
        && config["_delegatedWorkerScope"].is_object()
}

pub(super) fn admitted(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    config: &Value,
    principal: &Value,
) -> bool {
    let Some((driver, subscription)) = selection(config) else {
        return false;
    };
    let worker = is_worker(config);
    if !cfg!(unix)
        || identity.owner_user_id != 1
        || config["model"]
            .as_str()
            .is_none_or(|model| model.trim().is_empty())
        || !antigravity::personal_host_enabled(&ctx.data_root)
        || (!worker && config["chatMode"] != "chat")
        || config
            .get("_projectDispatchAdmission")
            .is_some_and(|v| !v.is_null())
    {
        return false;
    }
    let Some(mut config_obj) = config.as_object().cloned() else {
        return false;
    };
    if check_external_runtime_interactive_only(&config_obj, false, false)
        || [
            COORDINATOR_REPORT_SCOPE,
            "_resumeSource",
            tofu_contracts::automation_agent::ATTEMPT_FIELD,
        ]
        .into_iter()
        .any(|field| config_obj.get(field).is_some_and(|value| !value.is_null()))
    {
        return false;
    }
    let tenant = ctx.client.tenant_id().map(|tenant| tenant.to_string());
    if principal["tenant_id"] != json!(tenant) {
        return false;
    }
    if worker {
        // Delegated-worker admission derives from the engine-authored
        // assignment scope (created only by delegate_project_work after the
        // parent conversation's workerRuntime setting matched) — never from
        // a user-turn capability envelope, which worker turns do not carry.
        let scope = &config["_delegatedWorkerScope"];
        let read_only = scope["readOnly"].as_bool().unwrap_or(false)
            || config["workerReadOnly"].as_bool().unwrap_or(false);
        return (!read_only || subscription == "opencode")
            && scope["assignmentId"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
            && scope["parentConversationId"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
            && scope["owner"].as_u64() == Some(1);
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
    config_obj.insert("_turnId".into(), json!(identity.turn_id));
    config_obj.insert("_attemptId".into(), json!(identity.attempt_id));
    match subscription {
        "antigravity" => has_external_runtime_antigravity_admission(
            contract,
            &config_obj,
            1,
            principal,
            &identity.conversation_id,
        ),
        "opencode" => {
            let _ = driver;
            has_external_runtime_admission(
                contract,
                &config_obj,
                1,
                principal,
                &identity.conversation_id,
                OPENCODE_EXTERNAL_RUNTIME_ACTION,
            )
        }
        _ => false,
    }
}

fn failure(code: &str, detail: impl Into<String>) -> StoreError {
    StoreError {
        code: code.into(),
        message: detail.into(),
        transient: false,
        not_dispatched: false,
    }
}

fn verify_account(
    ctx: &ServeContext,
    config: &Map<String, Value>,
    subscription: &str,
) -> Result<(), StoreError> {
    // OpenCode carries no Tofu-side account fingerprint: the CLI owns its
    // credential (or anonymous free tier) and Tofu never reads it. Only
    // Antigravity re-verifies its bound local-CLI account.
    if subscription != "antigravity" {
        return Ok(());
    }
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

fn runtime_error_for(vendor: &str, error: RuntimeError) -> StoreError {
    let kind = match &error {
        RuntimeError::Unavailable { kind } => kind.clone(),
        other => other.kind().to_owned(),
    };
    let safe = map_external_runtime_error_for(vendor, &kind, "");
    failure(
        safe["kind"]
            .as_str()
            .unwrap_or("external_runtime_unavailable"),
        safe["detail"]
            .as_str()
            .unwrap_or("The external runtime could not execute the request"),
    )
}

fn resolve_workspace_for_handoff(config: &Map<String, Value>) -> Option<&str> {
    config
        .get("_delegatedWorkerScope")
        .and_then(|s| s.get("workspace"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            config
                .get("projectPath")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        })
}

fn execute(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    config: &Map<String, Value>,
    turn: &Value,
    cancel: &CancelToken,
    events: &mut dyn FnMut(&tofu_agent_runtime::contracts::RuntimeEvent),
) -> Result<(TurnStatus, Option<RuntimeUsage>), StoreError> {
    let (driver, subscription) =
        selection(&Value::Object(config.clone())).unwrap_or(("acp", "antigravity"));
    let err = |error: RuntimeError| runtime_error_for(subscription, error);
    if turn["actor"] != "assistant"
        || turn["laneId"] != "main"
        || turn["currentAttemptId"] != identity.attempt_id
    {
        return Err(failure(
            "external_runtime_admission_required",
            "The external runtime requires the original Turn",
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
            "The external runtime requires a text prompt",
        )
    })?;
    let project_workspace_for_handoff = resolve_workspace_for_handoff(config);
    let project_memory_handoff = project_workspace_for_handoff
        .map(std::path::Path::new)
        .and_then(HandoffSummary::from_project_memory_dir);
    let mut handoff_summary: Option<HandoffSummary> = if input["handoff"].is_null() {
        project_memory_handoff
    } else {
        let mut summary: HandoffSummary = serde_json::from_value(input["handoff"].clone())
            .map_err(|_| {
                failure(
                    "external_runtime_context_unavailable",
                    "Invalid ACP context handoff",
                )
            })?;
        if let Some(pm) = project_memory_handoff {
            if summary.objective.trim().is_empty() {
                summary.objective = pm.objective;
            }
            for c in pm.constraints {
                if !summary.constraints.contains(&c) {
                    summary.constraints.push(c);
                }
            }
            for e in pm.evidence {
                if !summary.evidence.contains(&e) {
                    summary.evidence.push(e);
                }
            }
        }
        Some(summary)
    };
    // OpenCode ACP does not expose a dedicated systemPrompt field, so fold any
    // explicit conversation systemPrompt into handoff constraints instead of
    // silently dropping it.
    if subscription == "opencode" {
        if let Some(sys) = config
            .get("systemPrompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let target = handoff_summary.get_or_insert_with(HandoffSummary::default);
            target.constraints.insert(0, sys.to_owned());
        }
    }
    let handoff = handoff_summary
        .as_ref()
        .map(|s| {
            let max_chars = if input["handoff"].is_null() {
                Some(4_000)
            } else {
                None
            };
            render_handoff(s, max_chars)
        })
        .unwrap_or_default();
    let text = if handoff.is_empty() {
        prompt.to_owned()
    } else {
        format!("{handoff}\n\n{prompt}")
    };
    // Workers run in their prepared worktree; ordinary project chats run in the
    // selected project directory; plain chats use a stable conversation-scoped
    // local working directory so native sessions can stay anchored across turns.
    let worker = is_worker(&Value::Object(config.clone()));
    let cwd_owned: String = if worker {
        let workspace = config
            .get("_delegatedWorkerScope")
            .and_then(|s| s.get("workspace"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| config.get("projectPath").and_then(Value::as_str))
            .ok_or_else(|| {
                failure(
                    "external_runtime_unavailable",
                    "Delegated worker has no workspace",
                )
            })?;
        if !Path::new(workspace).is_dir() {
            return Err(failure(
                "external_runtime_unavailable",
                "Delegated worker workspace is missing",
            ));
        }
        workspace.to_owned()
    } else if let Some(project) = config
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty() && Path::new(path).is_dir())
    {
        project.to_owned()
    } else {
        let safe_conv: String = identity
            .conversation_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .take(64)
            .collect();
        let conv_dir = ctx
            .data_root
            .join("scratch")
            .join("ext-sessions")
            .join(format!("u{}", identity.owner_user_id))
            .join(if safe_conv.is_empty() {
                "default"
            } else {
                &safe_conv
            });
        std::fs::create_dir_all(&conv_dir).map_err(|_| {
            failure(
                "external_runtime_unavailable",
                "Could not prepare the working directory",
            )
        })?;
        conv_dir
            .to_str()
            .ok_or_else(|| failure("external_runtime_unavailable", "Invalid working directory"))?
            .to_owned()
    };
    let cwd = cwd_owned.as_str();
    verify_account(ctx, config, subscription)?;
    if cancel.is_cancelled() {
        return Ok((TurnStatus::Cancelled, None));
    }
    let runtime_cancel = cancel.clone();
    // Delegated writable workers run unattended inside their scoped worktree with
    // the same OS authority as native workers, so vendor permission prompts are
    // allowed. Read-only workers and interactive turns keep the strict deny default.
    let worker_read_only = config
        .get("_delegatedWorkerScope")
        .and_then(|s| s.get("readOnly"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || config
            .get("workerReadOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let options = if worker && !worker_read_only {
        BTreeMap::from([("approval_mode".to_owned(), json!("allow"))])
    } else {
        BTreeMap::new()
    };
    let mut runtime = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: identity.attempt_id.clone(),
        driver: driver.into(),
        environment_id: "local".into(),
        executable: String::new(),
        cwd: cwd.into(),
        model_provider: subscription.into(),
        options,
    })
    .map_err(err)?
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
        .map_err(|error| runtime_error_for(subscription, error))?;
    require_runtime_for_purpose(&runtime.capabilities(), ExecutionPurpose::AgentTurn)
        .map_err(|error| runtime_error_for(subscription, error))?;
    let requested_model = config
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // The vendor catalog is authoritative for model ids: refuse models the
    // CLI did not list instead of letting set_config_option fail obscurely.
    if subscription == "opencode" {
        let catalog = runtime.models();
        if !catalog.is_empty() && !catalog.iter().any(|model| model.id == requested_model) {
            return Err(failure(
                "external_runtime_model_unavailable",
                "The selected OpenCode model is not in the CLI catalog",
            ));
        }
    }
    let mut turn_meta = BTreeMap::new();
    if let Some(depth) = config
        .get("thinkingDepth")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        turn_meta.insert("thinking_depth".to_owned(), json!(depth));
    }
    let outcome = runtime
        .run_turn(
            &session,
            &TurnRequest {
                text,
                model: requested_model.into(),
                workspace: cwd.into(),
                approval_policy: "never".into(),
                metadata: turn_meta,
            },
            events,
        )
        .map_err(|error| runtime_error_for(subscription, error))?;
    Ok((outcome.status, outcome.usage))
}

/// Outcome of executing an external runtime attempt (`antigravity` or `opencode_acp`).
/// When a free OpenCode worker fails operationally (429 / quota / crash / empty output)
/// and `autoFallbackOnFreeFailure` is enabled with a `nativeFallbackModel`, returns
/// `FallbackToNative` WITHOUT settling a terminal error so `execute_job.rs` seamlessly
/// continues the SAME attempt on ToFu's native subscription/credit/BYO loop.
pub(super) enum ExternalRunOutcome {
    Settled(&'static str, Value, String),
    FallbackToNative {
        native_model: String,
        trail: Vec<Value>,
        worktree_status: String,
    },
}

fn worktree_porcelain_status(cwd: &str) -> String {
    if cwd.trim().is_empty() || !Path::new(cwd).is_dir() {
        return String::new();
    }
    let Ok(output) = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(cwd)
        .output()
    else {
        return String::new();
    };
    if !output.status.success() {
        return String::new();
    }
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

pub(super) fn run(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    claim: &WorkerClaim,
    config: &Map<String, Value>,
    cancel: &CancelToken,
) -> Result<ExternalRunOutcome, StoreError> {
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
        Arc::new(StorageQueueSteerRequeue::new(
            Arc::clone(&ctx.client),
            Value::Object(config.clone()),
        )),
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

    let (driver, subscription) =
        selection(&Value::Object(config.clone())).unwrap_or(("acp", "antigravity"));
    let worker = is_worker(&Value::Object(config.clone()));
    let auto_fallback_enabled = subscription == "opencode"
        && worker
        && config
            .get("autoFallbackOnFreeFailure")
            .and_then(Value::as_bool)
            .unwrap_or(true);
    let native_fallback_model = config
        .get("nativeFallbackModel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let primary_model = config
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut candidates = vec![primary_model.clone()];
    if subscription == "opencode" {
        if let Some(arr) = config
            .get("opencodeFallbackModels")
            .and_then(Value::as_array)
        {
            for item in arr {
                if let Some(m) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if !candidates.iter().any(|c| c == m) {
                        candidates.push(m.to_owned());
                    }
                }
            }
        }
    }

    let mut trail: Vec<Value> = Vec::new();
    let mut round_num: u32 = 0;
    let mut last_result: Result<(TurnStatus, Option<RuntimeUsage>), StoreError> = Err(failure(
        "external_runtime_turn_failed",
        "The external runtime did not complete the Turn",
    ));
    let mut last_model = primary_model.clone();
    let mut content = String::new();

    for (idx, candidate_model) in candidates.iter().enumerate() {
        round_num = round_num.saturating_add(1);
        last_model = candidate_model.clone();
        content.clear();
        emit("round_start", json!({"roundNum": round_num}))?;

        let mut candidate_cfg = config.clone();
        candidate_cfg.insert("model".into(), json!(candidate_model));

        let mut event_error = None;
        let result = execute(ctx, identity, &candidate_cfg, &turn, cancel, &mut |event| {
            if cancel.is_cancelled() || event_error.is_some() {
                return;
            }
            if matches!(event.kind, EventKind::ToolCall | EventKind::Plan) {
                let fields = json!({
                    "toolCallId": event.payload["tool_call_id"].as_str().unwrap_or_default(),
                    "title": event.payload["title"].as_str().unwrap_or("plan"),
                    "status": event.payload["status"].as_str().unwrap_or("running"),
                });
                if let Err(error) = emit("tool_progress", fields) {
                    event_error = Some(error);
                    cancel.cancel("storage_failed");
                }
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

        // User cancellation: stop immediately, NEVER failover!
        if cancel.is_cancelled() || matches!(result, Ok((TurnStatus::Cancelled, _))) {
            last_result = result;
            break;
        }

        // Healthy non-empty completion: mark free supply healthy (self-healing!) and settle.
        let empty_output = matches!(result, Ok((TurnStatus::Completed, _)))
            && content.trim().is_empty()
            && subscription == "opencode"
            && worker;
        if matches!(result, Ok((TurnStatus::Completed, _))) && !empty_output {
            if subscription == "opencode" {
                super::super::tools::resource_brief::record_supply_success(
                    &ctx.client,
                    identity.owner_user_id,
                    &format!("opencode:{candidate_model}"),
                    now_unix_ms() as i64,
                );
            }
            last_result = result;
            break;
        }

        // Failure or empty output on free supply: classify and trip circuit breaker!
        let err = if empty_output {
            failure(
                "external_runtime_empty_output",
                "OpenCode free model completed with empty output",
            )
        } else {
            result.err().unwrap_or_else(|| {
                failure(
                    "external_runtime_turn_failed",
                    "The external runtime did not complete the Turn",
                )
            })
        };
        let failure_class =
            tofu_resource_fabric::supply::classify_supply_failure(&err.code, &err.message, None);
        if subscription == "opencode" {
            super::super::tools::resource_brief::record_supply_failure(
                &ctx.client,
                identity.owner_user_id,
                &format!("opencode:{candidate_model}"),
                failure_class,
                &err.message,
                None,
                now_unix_ms() as i64,
            );
        }
        trail.push(json!({
            "runtime": driver,
            "model": candidate_model,
            "failure_class": failure_class.as_str(),
            "code": err.code,
            "detail": err.message,
        }));

        if auto_fallback_enabled && failure_class.allows_automatic_failover() {
            let worktree_cwd = resolve_workspace_for_handoff(config).unwrap_or("");
            let wt_status = worktree_porcelain_status(worktree_cwd);
            let next_free = candidates.get(idx + 1);
            if wt_status.is_empty() {
                if let Some(next_model) = next_free {
                    let _ = emit(
                        "model_fallback",
                        json!({
                            "fromModel": candidate_model,
                            "toModel": next_model,
                            "reason": format!("free_rotation:{}", failure_class.as_str()),
                        }),
                    );
                    let _ = emit(
                        "round_end",
                        json!({"roundNum": round_num, "reason": "fallback"}),
                    );
                    continue;
                }
            }
            if let Some(native_model) = native_fallback_model {
                let _ = emit(
                    "model_fallback",
                    json!({
                        "fromModel": candidate_model,
                        "toModel": native_model,
                        "reason": format!("free_supply_failover:{}", failure_class.as_str()),
                    }),
                );
                let _ = emit(
                    "round_end",
                    json!({"roundNum": round_num, "reason": "fallback"}),
                );
                return Ok(ExternalRunOutcome::FallbackToNative {
                    native_model,
                    trail,
                    worktree_status: wt_status,
                });
            }
        }

        last_result = Err(err);
        break;
    }

    let model = last_model.as_str();
    let usage = match &last_result {
        Ok((_, usage)) => usage.clone(),
        Err(_) => None,
    };
    let usage_fields = |terminal: &mut Value| {
        if let Some(usage) = &usage {
            terminal["usage"] = json!({
                "inputTokens": usage.input_tokens,
                "outputTokens": usage.output_tokens,
                "totalTokens": usage.total_tokens,
                "costUsd": usage.cost_usd,
            });
        }
    };
    let (terminal, status, settlement_status, reason, error) = match last_result {
        _ if cancel.is_cancelled() || matches!(last_result, Ok((TurnStatus::Cancelled, _))) => {
            let done = settlement::stop_done_event(
                &cancel.reason().unwrap_or_default(),
                "user",
                "",
                model,
            );
            let mut terminal = serde_json::to_value(done).unwrap();
            usage_fields(&mut terminal);
            (terminal, "cancelled", "aborted", "aborted", json!({}))
        }
        Ok((TurnStatus::Completed, _)) => {
            let mut terminal = json!({"finishReason":"stop","model":model});
            usage_fields(&mut terminal);
            (terminal, "succeeded", "done", "complete", json!({}))
        }
        Ok(_) | Err(_) => {
            let error = last_result.err().unwrap_or_else(|| {
                failure(
                    "external_runtime_turn_failed",
                    "The external runtime did not complete the Turn",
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
    emit(
        "round_end",
        json!({"roundNum": round_num, "reason": reason}),
    )?;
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
                std::thread::yield_now();
                continue;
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
    Ok(ExternalRunOutcome::Settled(status, error, content))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_worker_config_without_optional_keys_never_panics() {
        let mut plain = Map::new();
        plain.insert("model".into(), json!("opencode/muse-ember-1.1-free"));
        assert_eq!(resolve_workspace_for_handoff(&plain), None);
        assert!(!is_worker(&Value::Object(plain.clone())));

        let mut project_cfg = plain.clone();
        project_cfg.insert("projectPath".into(), json!("/tmp/demo-project"));
        assert_eq!(
            resolve_workspace_for_handoff(&project_cfg),
            Some("/tmp/demo-project")
        );

        let mut worker_cfg = project_cfg;
        worker_cfg.insert(
            "_delegatedWorkerScope".into(),
            json!({"workspace": "/tmp/worker-tree"}),
        );
        assert_eq!(
            resolve_workspace_for_handoff(&worker_cfg),
            Some("/tmp/worker-tree")
        );
    }

    #[test]
    fn selection_recognizes_opencode_and_antigravity_runtimes() {
        let oc = json!({
            "externalRuntime": {
                "runtime": "opencode_acp",
                "subscription": "opencode",
                "candidateModels": ["opencode/minimax-m2.5-free", "opencode/nemotron-3-super-free"],
                "nativeFallbackModel": "gpt-5.4",
                "autoFallbackOnFreeFailure": true
            }
        });
        assert_eq!(selection(&oc), Some(("opencode_acp", "opencode")));

        let ag = json!({
            "externalRuntime": {
                "runtime": "acp",
                "subscription": "antigravity"
            }
        });
        assert_eq!(selection(&ag), Some(("acp", "antigravity")));
        assert_eq!(selection(&json!({})), None);
    }
}
