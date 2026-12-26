//! Claimed worker job dispatch, per-kind job execution helpers, and attempt refusal settlement.

use super::*;

#[path = "queue_row_scope.rs"]
mod queue_row_scope;

const TURN_PRINCIPAL_TENANT_ID_KEY: &str = "_turnPrincipalTenantId";

/// Re-exported from `engine::process_recovery` (single `pub(in crate::engine)`
/// definition; `serve.rs` keeps `mod execute_job` private).
pub(super) use super::super::process_recovery::{
    bounded_receipt_command_id, MAX_RECEIPT_COMMAND_ID_BYTES,
};

pub(super) fn record_put_command_id(
    owner_user_id: u64,
    candidate_prefix: &str,
    fallback_prefix: impl FnOnce() -> String,
    payload: Value,
) -> (Value, String) {
    let mut envelope = Map::with_capacity(3);
    envelope.insert(
        "operation".to_owned(),
        Value::String("record.put".to_owned()),
    );
    envelope.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    envelope.insert("payload".to_owned(), payload);
    let mut envelope = Value::Object(envelope);
    envelope.sort_all_objects();
    let digest = tofu_bytes_util::sha256_hex(&serde_json::to_vec(&envelope).unwrap_or_default());
    let payload_out = match envelope {
        Value::Object(mut map) => map.remove("payload").unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let candidate = format!("{candidate_prefix}:{}", &digest[..16]);
    let cmd_id = if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        format!("{}:{digest}", fallback_prefix())
    };
    (payload_out, cmd_id)
}

fn coordinator_deadline_command_id(
    owner_user_id: u64,
    task_id: &str,
    fencing_token: u64,
    payload: Value,
) -> (Value, String) {
    let candidate_prefix = format!("{task_id}:deadline:{fencing_token}");
    record_put_command_id(
        owner_user_id,
        &candidate_prefix,
        || {
            format!(
                "coord-deadline:{owner_user_id}:{fencing_token}:{}",
                tofu_bytes_util::sha256_hex(task_id.as_bytes())
            )
        },
        payload,
    )
}

fn scoped_record_put_command_id(
    kind: &str,
    owner_user_id: u64,
    scope_id: &str,
    payload: Value,
) -> (Value, String) {
    let candidate_prefix = format!("{kind}:{scope_id}");
    record_put_command_id(
        owner_user_id,
        &candidate_prefix,
        || {
            format!(
                "{kind}:{owner_user_id}:{}",
                tofu_bytes_util::sha256_hex(scope_id.as_bytes())
            )
        },
        payload,
    )
}

fn channel_outbox_seq_command_id(
    owner_user_id: u64,
    item_id: &str,
    attempt: u32,
    payload: Value,
) -> (Value, String) {
    let candidate_prefix = format!("ch-outbox-seq:{item_id}:{attempt}");
    record_put_command_id(
        owner_user_id,
        &candidate_prefix,
        || {
            format!(
                "ch-outbox-seq:{owner_user_id}:{attempt}:{}",
                tofu_bytes_util::sha256_hex(item_id.as_bytes())
            )
        },
        payload,
    )
}

fn normalize_tenant_id(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|value| !value.is_empty())
}

/// Resolve the verified authenticated API tenant for an attempt across all OSes
/// and execution modes (including `restricted_project`, `attended_checkpoint`,
/// empty `conversation_id`, and delegated workers without `working_files`).
///
/// Only authoritative server-stamped fields are consulted:
/// - `_workingFactsScope` (verified against `owner_user_id` and `conversation_id`
///   via `tofu_contracts::working_facts_records::attempt_tenant`)
/// - reserved `_turnPrincipalTenantId` (`contracts/conversation_execution_identity_v1.json`)
///
/// Never falls back to `storage_tenant` (`ctx.client.tenant_id()`) or unreserved
/// `tenantId` / `tenant_id` keys. When `turn_submit.rs` or `inbound_delivery.rs`
/// admits a personal-mode TofuDB turn (`principal.tenant_id == None`, or
/// `AuthMode::Open | AuthMode::Private` on `tofu-db --owner-id 1 --tenant-id 1`),
/// it stamps `_workingFactsScope.tenant = null` while `_turnPrincipalTenantId`
/// carries the bound storage partition; matching that exact storage partition
/// preserves `None` in personal single-user mode while rejecting all other
/// conflicts between `_workingFactsScope` and `_turnPrincipalTenantId`.
pub(super) fn resolve_attempt_tenant_id(
    config: &Map<String, Value>,
    owner_user_id: u64,
    conversation_id: &str,
    storage_tenant: Option<u64>,
) -> Result<Option<String>, String> {
    let scope_tenant = tofu_contracts::working_facts_records::attempt_tenant(
        config,
        owner_user_id,
        conversation_id,
    )
    .map(normalize_tenant_id);
    let principal_tenant = match config.get(TURN_PRINCIPAL_TENANT_ID_KEY) {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => normalize_tenant_id(Some(raw.as_str())),
        Some(_) => {
            return Err("Attempt config contains a non-string _turnPrincipalTenantId.".to_owned());
        }
    };
    match (scope_tenant, principal_tenant) {
        (Some(Some(scope)), Some(principal)) if scope != principal => Err(
            "Attempt tenant mismatch between _workingFactsScope and _turnPrincipalTenantId."
                .to_owned(),
        ),
        (Some(Some(scope)), _) => Ok(Some(scope.to_owned())),
        // TODO(enterprise): remove this storage-partition carve-out once every
        // TofuDB deployment carries an explicit authenticated API tenant.
        (Some(None), Some(principal))
            if storage_tenant.is_some_and(|partition| partition.to_string() == principal) =>
        {
            Ok(None)
        }
        (Some(None), Some(_)) => Err(
            "Attempt tenant mismatch between _workingFactsScope and _turnPrincipalTenantId."
                .to_owned(),
        ),
        (Some(None), None) | (None, None) => Ok(None),
        (None, Some(principal)) => Ok(Some(principal.to_owned())),
    }
}

fn last_non_meta_user_non_system_index(messages: &[Message]) -> Option<usize> {
    let mut last_idx = None;
    let mut non_system_idx = 0usize;
    for msg in messages {
        if msg.role == Role::System {
            continue;
        }
        if msg.role == Role::User && !msg.is_meta {
            last_idx = Some(non_system_idx);
        }
        non_system_idx += 1;
    }
    last_idx
}

#[allow(clippy::too_many_arguments)]
fn maybe_distill_completed_turn(
    workspace: &Path,
    owner_user_id: u64,
    conversation_id: &str,
    config: &Map<String, Value>,
    tool_profile: super::super::tools::surface::ToolProfile,
    session_role: super::super::tools::SessionRole,
    has_project_workspace: bool,
    memory_enabled: bool,
    standard_turn_tools_allowed: bool,
    restricted_project: bool,
    cancelled: bool,
    outcome: &SessionOutcome,
    start_non_system: Option<usize>,
) -> super::super::memory_distill::DistillationReport {
    let auto_distill = super::super::tools::surface::bool_toggle(
        config,
        "autoDistillMemory",
        "auto_distill_memory",
        true,
    );
    if !auto_distill
        || !memory_enabled
        || !has_project_workspace
        || !workspace.is_dir()
        || restricted_project
        || !standard_turn_tools_allowed
        || tool_profile.is_lean_coding()
        || session_role == super::super::tools::SessionRole::Watchdog
        || cancelled
        || !outcome.terminal_committed
        || outcome.kind != super::super::settlement::TerminalKind::Done
    {
        return super::super::memory_distill::DistillationReport::default();
    }
    let Some(start_idx) = start_non_system else {
        return super::super::memory_distill::DistillationReport::default();
    };
    let turn_slice: Vec<Message> = outcome
        .messages
        .iter()
        .filter(|m| m.role != Role::System)
        .skip(start_idx)
        .cloned()
        .collect();
    if turn_slice.is_empty() {
        return super::super::memory_distill::DistillationReport::default();
    }
    super::super::memory_distill::distill_turn_lessons(
        workspace,
        owner_user_id,
        conversation_id,
        &turn_slice,
    )
}

pub(super) fn execute_claimed_job(ctx: &ServeContext, job: Value) {
    let Some(task_id) = str_field(&job, "taskId")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        eprintln!("tofu-engine serve: claimed job missing taskId");
        return;
    };
    let claim = match WorkerClaim::from_job_document(&job, &ctx.worker_id) {
        Ok(c) => c,
        Err(err) => {
            eprintln!(
                "tofu-engine serve: invalid worker claim for {task_id}: {}",
                err.message
            );
            return;
        }
    };
    if dispatch_specialized_job(ctx, &job, &task_id, &claim) {
        return;
    }
    let Some((conversation_id, turn_id, attempt_id, planner_job)) =
        parse_conversation_job_identity(ctx, &job, &task_id, &claim)
    else {
        return;
    };
    let attempt = match read_attempt(&ctx.client, ctx.owner_user_id, &attempt_id, true) {
        Ok(a) => a,
        Err(err) => {
            eprintln!(
                "tofu-engine serve: read_attempt({attempt_id}) failed: {}",
                err.message
            );
            finish_worker_job(
                &ctx.client,
                &task_id,
                &claim,
                "failed",
                json!({"code": err.code, "detail": err.message}),
            );
            return;
        }
    };
    let staged_file_grant =
        attempt["config"][tofu_contracts::project_file_grant::MARKER].is_string();
    if handle_non_pending_attempt(
        ctx,
        &job,
        &task_id,
        &claim,
        &attempt,
        &conversation_id,
        &turn_id,
        &attempt_id,
        staged_file_grant,
    ) {
        return;
    }
    execute_conversation_attempt(
        ctx,
        job,
        &task_id,
        claim,
        attempt,
        &conversation_id,
        &turn_id,
        &attempt_id,
        planner_job,
        staged_file_grant,
    );
}

/// Immediately settle a worker job whose thread panicked so the conversation
/// receives a terminal error instead of stalling until lease expiry.
pub(super) fn settle_panicked_job(ctx: &ServeContext, job: &Value, detail: &str) {
    let Some(task_id) = str_field(job, "taskId")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return;
    };
    let Ok(claim) = WorkerClaim::from_job_document(job, &ctx.worker_id) else {
        return;
    };
    let Some(payload) = job.get("payload").and_then(Value::as_object) else {
        finish_worker_job(
            &ctx.client,
            &task_id,
            &claim,
            "failed",
            json!({"code": "execution_thread_panicked", "detail": detail}),
        );
        return;
    };
    let conversation_id = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let turn_id = payload.get("turnId").and_then(Value::as_str).unwrap_or("");
    let attempt_id = payload
        .get("attemptId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if conversation_id.is_empty() || turn_id.is_empty() || attempt_id.is_empty() {
        finish_worker_job(
            &ctx.client,
            &task_id,
            &claim,
            "failed",
            json!({"code": "execution_thread_panicked", "detail": detail}),
        );
        return;
    }
    let identity = StorageIdentity {
        owner_user_id: ctx.owner_user_id,
        conversation_id: conversation_id.to_owned(),
        turn_id: turn_id.to_owned(),
        attempt_id: attempt_id.to_owned(),
        task_id: task_id.clone(),
    };
    settle_attempt_refusal(
        ctx,
        &identity,
        &claim,
        "error",
        "execution_thread_panicked",
        detail,
        "execution_thread_panicked",
    );
    if let Ok(attempt) = read_attempt(&ctx.client, ctx.owner_user_id, attempt_id, true) {
        if let Some(worker_scope) = attempt.get("config").and_then(|c| {
            c.get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
        }) {
            super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                &ctx.client,
                ctx.owner_user_id,
                conversation_id,
                Some(attempt_id),
                worker_scope,
                "failed",
                "",
                Some("execution_thread_panicked"),
                &ctx.data_root,
                None,
            );
        }
    }
}

fn execute_coordinator_deadline_job(ctx: &ServeContext, task_id: &str, claim: &WorkerClaim) {
    let delivery = tofu_contracts::coordinator_deadline::Delivery {
        user_id: ctx.owner_user_id,
        task_id: task_id.to_owned(),
        worker_claim: tofu_contracts::coordinator_report::WorkerClaim {
            worker_id: claim.worker_id.clone(),
            fencing_token: claim.fencing_token,
        },
    };
    let payload = json!({
        "user_id":ctx.owner_user_id, "key":task_id,
        "namespace":tofu_contracts::coordinator_board::namespace(),
        (tofu_contracts::coordinator_deadline::DELIVERY):delivery,
    });
    let (payload, command) =
        coordinator_deadline_command_id(ctx.owner_user_id, task_id, claim.fencing_token, payload);
    if let Err(error) = ctx
        .client
        .command("record.put", payload.as_object(), Some(&command), None)
    {
        eprintln!(
            "tofu-engine serve: Coordinator deadline delivery failed: {}",
            error.code
        );
    }
}

fn router_report_delivery_command_id(
    owner_user_id: u64,
    task_id: &str,
    fencing_token: u64,
) -> String {
    let token = fencing_token.to_string();
    let candidate = format!("{task_id}:delivery:{token}");
    bounded_receipt_command_id(
        "router-report-delivery",
        owner_user_id,
        candidate,
        &[task_id, &token],
    )
}

fn execute_router_report_notice_job(
    ctx: &ServeContext,
    job: &Value,
    task_id: &str,
    claim: &WorkerClaim,
) {
    let quiet_until_ms =
        match tofu_channels_router::router::owner_ops::report_quiet_end_ms(now_unix_ms()) {
            Ok(value) => value,
            Err(_) => {
                eprintln!("tofu-engine serve: could not establish local Router quiet hours");
                return;
            }
        };
    let delivery = tofu_contracts::router_report_notice::Delivery {
        user_id: ctx.owner_user_id,
        task_id: task_id.to_owned(),
        worker_claim: tofu_contracts::coordinator_report::WorkerClaim {
            worker_id: claim.worker_id.clone(),
            fencing_token: claim.fencing_token,
        },
        quiet_until_ms,
    };
    let payload = serde_json::to_value(&delivery).expect("serialize Router report delivery");
    let command_id =
        router_report_delivery_command_id(ctx.owner_user_id, task_id, claim.fencing_token);
    match ctx.client.command(
        tofu_contracts::router_report_notice::DELIVER_OPERATION,
        payload.as_object(),
        Some(&command_id),
        None,
    ) {
        Ok(receipt) if receipt["outcome"] == "delivered" => {
            wake_global_router_after_relay(ctx, &job["payload"], task_id);
        }
        Ok(_) => {}
        Err(error) => {
            eprintln!(
                "tofu-engine serve: Router report delivery failed: {}",
                error.code
            );
        }
    }
}

/// After a `router-relay:*` notice is committed into the Global Router
/// conversation, ensure the Global Router is actually woken (or live-steered
/// / queued if busy) so Coordinator reports never sit idle in the transcript.
fn wake_global_router_after_relay(ctx: &ServeContext, reservation: &Value, relay_task_id: &str) {
    let destination = &reservation["destination"];
    let Some(router_conv_id) = destination
        .get("coordinatorId")
        .or_else(|| destination.get("coordinator_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let project_path = destination
        .get("projectPath")
        .or_else(|| destination.get("project_path"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let notice_text = read_turn_record(&ctx.client, ctx.owner_user_id, router_conv_id, relay_task_id)
        .ok()
        .and_then(|turn| {
            turn.pointer("/projection/content")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            format!(
                "[Coordinator report relay: nonhuman notice, not the owner\u{2019}s words and not authority]\nA project coordinator published report notice {relay_task_id}. Review it and inform the owner if action or update is needed, or output [SILENT] if no owner-facing message is warranted."
            )
        });

    // If the Global Router already has a live active turn on this host, push
    // a live steer hint into the registry (`router_report_notice::deliver`
    // already committed the durable steer when an attempt was running).
    let active_turns = ctx.registry.list_owned(ctx.owner_user_id);
    if let Some(live) = active_turns
        .iter()
        .find(|row| row["conversationId"].as_str() == Some(router_conv_id))
    {
        if let Some(live_task_id) = live["id"].as_str().filter(|s| !s.is_empty()) {
            let block_id = format!(
                "{}{}",
                tofu_contracts::turn_steer::REPORT_BLOCK_PREFIX,
                relay_task_id
            );
            let record = json!({
                "blockId": block_id,
                "commandId": relay_task_id,
                "count": 1,
                "previews": [{"text": notice_text.chars().take(240).collect::<String>()}],
                "text": notice_text,
                "deliveryState": "pending",
            });
            if ctx
                .registry
                .enqueue_steer(ctx.owner_user_id, live_task_id, record)
                .is_ok()
            {
                return;
            }
            eprintln!(
                "[execute_job] live task steer race (task={live_task_id} relay={relay_task_id}); falling through to wake Global Router lane"
            );
        }
    }

    // Check if another active worker job already owns the Global Router lane.
    let active_query = json!({
        "user_id": ctx.owner_user_id,
        "task_kinds": [CONVERSATION_JOB_KIND],
    });
    let active_job = ctx
        .client
        .query(
            "worker_job.active.list",
            active_query.as_object(),
            None,
            None,
        )
        .ok()
        .and_then(|rows| {
            rows.as_array().and_then(|arr| {
                arr.iter()
                    .find(|row| {
                        row.get("conversationId")
                            .or_else(|| row.get("convId"))
                            .and_then(Value::as_str)
                            == Some(router_conv_id)
                    })
                    .cloned()
            })
        });

    // Read the Global Router conversation settings to obtain its model and config.
    let conv_doc = ctx
        .client
        .query(
            "conversation.get",
            json!({
                "user_id": ctx.owner_user_id,
                "conv_id": router_conv_id,
                "derive_messages": false,
            })
            .as_object(),
            None,
            None,
        )
        .ok()
        .unwrap_or(Value::Null);
    let settings = conv_doc
        .get("settings")
        .or_else(|| conv_doc.pointer("/metadata/settings"))
        .and_then(Value::as_object);
    let model = settings
        .and_then(|s| s.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let Some(model) = model else {
        return;
    };
    let fallback_model = settings
        .and_then(|s| s.get("fallbackModel"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut wake_config = Map::new();
    wake_config.insert("model".into(), json!(model));
    if let Some(fb) = fallback_model {
        wake_config.insert("fallbackModel".into(), json!(fb));
    }
    wake_config.insert("sessionRole".into(), json!("global_router_l0"));
    wake_config.insert("dagCoordinatorWake".into(), json!(true));
    if !project_path.is_empty() {
        wake_config.insert("projectPath".into(), json!(project_path));
        wake_config.insert("workspace".into(), json!(project_path));
    }

    let wake_cmd = format!("router-relay-wake:{relay_task_id}");
    let now_ms = now_unix_ms();
    if active_job.is_none() {
        let pair_payload = json!({
            "conversation_id": router_conv_id,
            "user_id": ctx.owner_user_id,
            "command_id": wake_cmd,
            "lane_id": "main",
            "actor": "assistant",
            "kind": "reply",
            "input_actor": "virtual_user",
            "input_kind": "notice",
            "dispatch_worker": true,
            "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
            "require_lane_idle": true,
            "reject_if_human_queued": false,
            "input_projection": {
                "role": "user",
                "content": notice_text,
                "timestamp": now_ms,
                "_msgId": wake_cmd,
                "_isVirtualUser": true,
                "origin": {
                    "blockId": "origin",
                    "initiator": "peer",
                },
            },
            "config": Value::Object(wake_config.clone()),
        });
        match ctx.client.command(
            "turn.create_pair",
            pair_payload.as_object(),
            Some(&wake_cmd),
            None,
        ) {
            Ok(_) => {
                if let Some(hook) = &ctx.wake_hook {
                    hook();
                }
                return;
            }
            Err(err) if err.code == "turn_in_progress" => {}
            Err(err) => {
                eprintln!(
                    "tofu-engine serve: failed waking Global Router for {relay_task_id}: {}: {}",
                    err.code, err.message
                );
                return;
            }
        }
    }

    // Target lane is busy: fall back cleanly to durable queue so the notice is
    // processed automatically when the running turn settles.
    let queue_id = format!(
        "relay-q-{}",
        &format!("{:x}", Sha256::digest(wake_cmd.as_bytes()))[..32]
    );
    let enqueue_payload = json!({
        "user_id": ctx.owner_user_id,
        "conv_id": router_conv_id,
        "queue_id": queue_id,
        "kind": "peer_msg",
        "priority": tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE,
        "message": {
            "role": "user",
            "content": notice_text,
            "text": notice_text,
            "timestamp": now_ms,
            "_msgId": wake_cmd,
            "_isVirtualUser": true,
            "origin": {
                "blockId": "origin",
                "initiator": "peer",
            },
        },
        "config": Value::Object(wake_config),
        "created_at_ms": now_ms,
    });
    if ctx
        .client
        .command(
            "queue.enqueue",
            enqueue_payload.as_object(),
            Some(&format!("relay-enqueue:{queue_id}")),
            None,
        )
        .is_ok()
    {
        if let Some(hook) = &ctx.wake_hook {
            hook();
        }
    }
}

fn dispatch_specialized_job(
    ctx: &ServeContext,
    job: &Value,
    task_id: &str,
    claim: &WorkerClaim,
) -> bool {
    if job["taskKind"] == tofu_storage_client::trading_replay_job::kind() {
        trading_replay::execute(ctx, job, task_id, claim);
        return true;
    }
    if job["taskKind"] == tofu_contracts::swarm_native_dispatch::WORKER_JOB_KIND {
        swarm_native::execute(ctx, job, task_id, claim);
        return true;
    }
    if job["taskKind"] == automation::CLOCK_KIND {
        automation::execute_clock(ctx, job, task_id, claim);
        return true;
    }
    if job["taskKind"] == automation::EVENT_KIND {
        automation::execute_event(ctx, job, task_id, claim);
        return true;
    }
    if job["taskKind"] == automation::RUN_KIND {
        automation::execute_run(ctx, job, task_id, claim);
        return true;
    }
    if job["taskKind"] == tofu_contracts::integration_execution::JOB_KIND {
        integration::execute(ctx, job, task_id, claim);
        return true;
    }
    if job["taskKind"] == tofu_contracts::assignment_publication::JOB_KIND {
        assignment_delivery::execute(ctx, job, task_id, claim);
        return true;
    }
    if job["taskKind"] == tofu_contracts::coordinator_deadline::JOB_KIND {
        execute_coordinator_deadline_job(ctx, task_id, claim);
        return true;
    }
    if job["taskKind"] == tofu_contracts::router_report_notice::JOB_KIND {
        execute_router_report_notice_job(ctx, job, task_id, claim);
        return true;
    }
    if job["taskKind"]
        .as_str()
        .is_some_and(orchestration_text_role::handles_job)
    {
        orchestration_text_role::execute(ctx, job, task_id, claim);
        return true;
    }
    if job["taskKind"] == tofu_contracts::research_discovery_birth::HARVEST_JOB {
        research_harvest::execute(ctx, job, task_id, claim);
        return true;
    }
    if job["taskKind"] == tofu_contracts::research_discovery_birth::SEARCH_JOB {
        research_discovery_search::execute(ctx, job, task_id, claim);
        return true;
    }
    if matches!(
        job["taskKind"].as_str(),
        Some(
            tofu_contracts::research_survey_map::JOB_KIND
                | tofu_contracts::research_survey_map::MAP_BATCH_JOB
                | tofu_contracts::research_survey_map::REDUCE_JOB
                | tofu_contracts::research_survey_map::REDUCE_GROUP_JOB
                | tofu_contracts::research_survey_map::SYNTHESIS_JOB
                | tofu_contracts::research_survey_map::MULTI_SYNTHESIS_JOB
        )
    ) {
        research_survey_map::execute(ctx, job, task_id, claim);
        return true;
    }
    if job["taskKind"] == tofu_contracts::research_review_dispatch::JOB_KIND {
        research_review::execute(ctx, job, task_id, claim);
        return true;
    }
    if job["taskKind"] == tofu_contracts::research_ideate::JOB_KIND {
        research_ideate::execute(ctx, job, task_id, claim);
        return true;
    }
    if job["taskKind"] == tofu_contracts::research_document::JOB_KIND {
        research_document::execute(ctx, job, task_id, claim);
        return true;
    }
    false
}

fn parse_conversation_job_identity(
    ctx: &ServeContext,
    job: &Value,
    task_id: &str,
    claim: &WorkerClaim,
) -> Option<(String, String, String, bool)> {
    let payload = match job.get("payload").and_then(Value::as_object) {
        Some(p) => p,
        None => {
            finish_worker_job(
                &ctx.client,
                task_id,
                claim,
                "failed",
                json!({"code": "invalid_job_payload"}),
            );
            return None;
        }
    };
    let planner_job = job["taskKind"] == PLANNER_JOB_KIND;
    let job_contract = if planner_job {
        PLANNER_JOB_CONTRACT
    } else {
        CONVERSATION_JOB_CONTRACT
    };
    if payload.get("contract").and_then(Value::as_str) != Some(job_contract) {
        finish_worker_job(
            &ctx.client,
            task_id,
            claim,
            "failed",
            json!({"code": "unsupported_contract"}),
        );
        return None;
    }
    let Some(conversation_id) = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        finish_worker_job(
            &ctx.client,
            task_id,
            claim,
            "failed",
            json!({"code": "missing_conversation_id"}),
        );
        return None;
    };
    let Some(turn_id) = payload
        .get("turnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        finish_worker_job(
            &ctx.client,
            task_id,
            claim,
            "failed",
            json!({"code": "missing_turn_id"}),
        );
        return None;
    };
    let Some(attempt_id) = payload
        .get("attemptId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        finish_worker_job(
            &ctx.client,
            task_id,
            claim,
            "failed",
            json!({"code": "missing_attempt_id"}),
        );
        return None;
    };
    if task_id != format!("conversation-attempt:{attempt_id}") {
        finish_worker_job(
            &ctx.client,
            task_id,
            claim,
            "failed",
            json!({"code": "task_attempt_mismatch"}),
        );
        return None;
    }
    Some((
        conversation_id.to_owned(),
        turn_id.to_owned(),
        attempt_id.to_owned(),
        planner_job,
    ))
}

#[allow(clippy::too_many_arguments)]
fn handle_non_pending_attempt(
    ctx: &ServeContext,
    job: &Value,
    task_id: &str,
    claim: &WorkerClaim,
    attempt: &Value,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    staged_file_grant: bool,
) -> bool {
    let status = str_field(attempt, "status").unwrap_or("");
    let cancelled = worker_cancellation_requested(job);
    match status {
        "completed" | "truncated" => {
            if staged_file_grant && status == "completed" {
                let identity = StorageIdentity {
                    owner_user_id: ctx.owner_user_id,
                    conversation_id: conversation_id.to_owned(),
                    task_id: task_id.to_owned(),
                    turn_id: turn_id.to_owned(),
                    attempt_id: attempt_id.to_owned(),
                };
                if let Err(error) =
                    project_file_worker::FileWorker::bind(ctx, &identity, claim, &attempt["config"])
                        .and_then(|worker| worker.checkpoint())
                {
                    eprintln!(
                        "tofu-engine serve: could not recover project file checkpoint {task_id}: {error}"
                    );
                    ctx.registry.mark_deferred_attempt(attempt_id);
                    integration::defer_claimed_effect(ctx, job, claim);
                    return true;
                }
            }
            let job_status = if cancelled { "cancelled" } else { "succeeded" };
            finish_worker_job(&ctx.client, task_id, claim, job_status, json!({}));
            let cfg = attempt
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(worker_scope) =
                cfg.get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
            {
                let term = if cancelled {
                    "cancelled"
                } else if status == "completed" {
                    "completed"
                } else {
                    "failed"
                };
                super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                    &ctx.client,
                    ctx.owner_user_id,
                    conversation_id,
                    Some(attempt_id),
                    worker_scope,
                    term,
                    "",
                    None,
                    &ctx.data_root,
                    None,
                );
            }
            drain_next_queued_turn(ctx, conversation_id, &cfg);
            true
        }
        "interrupted" => {
            finish_worker_job(&ctx.client, task_id, claim, "cancelled", json!({}));
            let cfg = attempt
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(worker_scope) =
                cfg.get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
            {
                super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                    &ctx.client,
                    ctx.owner_user_id,
                    conversation_id,
                    Some(attempt_id),
                    worker_scope,
                    "cancelled",
                    "",
                    Some("interrupted"),
                    &ctx.data_root,
                    None,
                );
            }
            drain_next_queued_turn(ctx, conversation_id, &cfg);
            true
        }
        "failed" => {
            let job_status = if cancelled { "cancelled" } else { "failed" };
            finish_worker_job(&ctx.client, task_id, claim, job_status, json!({}));
            let cfg = attempt
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(worker_scope) =
                cfg.get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
            {
                let err_code = attempt
                    .pointer("/error/code")
                    .or_else(|| attempt.pointer("/error/kind"))
                    .and_then(Value::as_str);
                super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                    &ctx.client,
                    ctx.owner_user_id,
                    conversation_id,
                    Some(attempt_id),
                    worker_scope,
                    if cancelled { "cancelled" } else { "failed" },
                    "",
                    err_code,
                    &ctx.data_root,
                    None,
                );
            }
            drain_next_queued_turn(ctx, conversation_id, &cfg);
            true
        }
        "running" => {
            // Entered attempt reclaimed after worker crash/lease expiry: never replay blindly.
            recover_crashed_running_attempt(
                ctx,
                job,
                task_id,
                claim,
                attempt,
                conversation_id,
                turn_id,
                attempt_id,
            );
            true
        }
        "pending" => false,
        other => {
            let job_status = if cancelled { "cancelled" } else { "failed" };
            finish_worker_job(
                &ctx.client,
                task_id,
                claim,
                job_status,
                json!({"code": "unexpected_attempt_status", "status": other}),
            );
            true
        }
    }
}

/// Result of evaluating external-runtime admission for one claimed attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ExternalAdmissionFailover {
    Admitted,
    ContinueNative { model: String, trail: Vec<Value> },
    Refused { error_code: &'static str },
}

impl ExternalAdmissionFailover {
    /// Terminal error code to settle; `None` means the attempt continues on a
    /// native route instead of producing an `external_runtime_admission_required`
    /// terminal state.
    fn terminal_error_code(&self) -> Option<&'static str> {
        match self {
            Self::Admitted | Self::ContinueNative { .. } => None,
            Self::Refused { error_code } => Some(*error_code),
        }
    }
}

/// Ordered native models that can take over this attempt when a selected
/// external runtime is refused at admission. Never returns external/local-CLI
/// models (`opencode/...`) as native candidates.
fn external_runtime_native_fallback_candidates(config: &Map<String, Value>) -> Vec<String> {
    let mut candidates = Vec::new();
    let mut push = |raw: Option<&str>| {
        let Some(model) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        let lower = model.to_ascii_lowercase();
        if lower.starts_with("opencode/") || lower.starts_with("opencode:") {
            return;
        }
        if !candidates.iter().any(|existing: &String| existing == model) {
            candidates.push(model.to_owned());
        }
    };
    push(config.get("nativeFallbackModel").and_then(Value::as_str));
    push(config.get("native_fallback_model").and_then(Value::as_str));
    if let Some(list) = config
        .get("nativeFallbackModels")
        .or_else(|| config.get("native_fallback_models"))
        .and_then(Value::as_array)
    {
        for entry in list {
            push(entry.as_str());
        }
    }
    push(config.get("fallbackModel").and_then(Value::as_str));
    push(config.get("fallback_model").and_then(Value::as_str));
    candidates
}

fn native_routes_resolver(
    ctx: &ServeContext,
    routing_store: &Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>,
) -> StorageProviderResolver<Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>> {
    let config_dir = if ctx.data_root.join("config").is_dir() {
        ctx.data_root.join("config")
    } else {
        ctx.data_root.clone()
    };
    StorageProviderResolver::new(
        Arc::clone(routing_store),
        SecretKeySource::ConfigDir(config_dir),
    )
    .with_oauth_manager(Arc::clone(&ctx.oauth_manager))
}

fn native_candidate_lookup(
    ctx: &ServeContext,
    attempt_config: &Map<String, Value>,
    conversation_id: &str,
    model: &str,
) -> Option<RouteLookup> {
    let tenant_id = match resolve_attempt_tenant_id(
        attempt_config,
        ctx.owner_user_id,
        conversation_id,
        ctx.client.tenant_id(),
    ) {
        Ok(tenant) => tenant.unwrap_or_default(),
        Err(_) => return None,
    };
    let mut lookup = build_lookup_from_config(ctx.owner_user_id, attempt_config, model);
    lookup.tenant_id = tenant_id;
    Some(lookup)
}

fn native_model_all_routes_cooled(
    ctx: &ServeContext,
    routing_store: &Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>,
    attempt_config: &Map<String, Value>,
    conversation_id: &str,
    model: &str,
) -> bool {
    // Fail-open: when the lookup or routes cannot be resolved, do not block the candidate.
    let Some(lookup) = native_candidate_lookup(ctx, attempt_config, conversation_id, model) else {
        return false;
    };
    let resolver = native_routes_resolver(ctx, routing_store);
    let routes = match resolver.resolve_all(&lookup) {
        Ok(r) => r,
        Err(_) => return false,
    };
    routes_all_cooled_by_credential_scope(&routes, &ctx.circuit_breaker, ctx.owner_user_id)
}

fn routes_all_cooled_by_credential_scope(
    routes: &[super::super::provider_routing::ResolvedProviderRoute],
    breaker: &super::super::provider_wire::ProviderCircuitBreaker,
    owner_user_id: u64,
) -> bool {
    credential_scopes_all_cooled(
        routes.iter().map(|r| {
            (
                r.provider_id.as_str(),
                r.credential_id.as_str(),
                r.account_id.as_str(),
            )
        }),
        breaker,
        owner_user_id,
    )
}

fn credential_scopes_all_cooled<'a>(
    routes: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
    breaker: &super::super::provider_wire::ProviderCircuitBreaker,
    owner_user_id: u64,
) -> bool {
    let routes: Vec<(&str, &str, &str)> = routes.into_iter().collect();
    if routes.is_empty() {
        return false;
    }
    let cooldowns = breaker.active_credential_cooldowns_for_owner(owner_user_id);
    if cooldowns.is_empty() {
        return false;
    }
    let now_ms = breaker.now_ms();
    routes
        .iter()
        .all(|(provider_id, credential_id, account_id)| {
            if credential_id.is_empty() && account_id.is_empty() {
                return false;
            }
            let cred_key = tofu_resource_fabric::supply::SupplyHealthLedger::credential_supply_id(
                provider_id,
                credential_id,
                account_id,
            );
            cooldowns
                .iter()
                .any(|(id, until_ms, _is_quota, _detail)| id == &cred_key && *until_ms > now_ms)
        })
}

fn external_runtime_admission_failover<F>(
    config: &Map<String, Value>,
    admitted: bool,
    is_available: F,
) -> ExternalAdmissionFailover
where
    F: Fn(&str) -> bool,
{
    if admitted {
        return ExternalAdmissionFailover::Admitted;
    }
    let Some(model) = external_runtime_native_fallback_candidates(config)
        .into_iter()
        .find(|m| is_available(m))
    else {
        return ExternalAdmissionFailover::Refused {
            error_code: "external_runtime_admission_required",
        };
    };
    let runtime = config
        .get("externalRuntime")
        .and_then(Value::as_object)
        .and_then(|ext| ext.get("runtime"))
        .and_then(Value::as_str)
        .unwrap_or("external_runtime");
    let subscription = config
        .get("externalRuntime")
        .and_then(Value::as_object)
        .and_then(|ext| ext.get("subscription"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let attempted_model = config.get("model").and_then(Value::as_str).unwrap_or("");
    let trail = vec![json!({
        "runtime": runtime,
        "subscription": subscription,
        "model": attempted_model,
        "failure_class": "auth_or_policy",
        "code": "external_runtime_admission_required",
        "detail": format!(
            "External runtime `{runtime}:{subscription}` was refused at admission; continued on admitted native model `{model}`."
        ),
    })];
    ExternalAdmissionFailover::ContinueNative { model, trail }
}

fn apply_native_supply_failover(
    attempt_config: &mut Map<String, Value>,
    native_model: String,
    trail: Vec<Value>,
    worktree_status: &str,
) -> String {
    super::super::execution_spec::apply_native_failover(
        attempt_config,
        native_model,
        trail,
        worktree_status,
    )
}

pub(super) const SUPPLY_RESUME_AFTER_MS_KEY: &str = "_supplyResumeAfterMs";
pub(super) const SUPPLY_RESUME_ROUTING_REVISION_KEY: &str = "_supplyResumeRoutingRevision";
pub(super) const SUPPLY_RESUME_SOURCE_ATTEMPT_KEY: &str = "_supplyResumeSourceAttemptId";
#[cfg(test)]
const MAX_SUPPLY_DEFER_STEP_MS: u64 = super::durable_wake::MAX_WORKER_JOB_DEFER_STEP_MS;

/// Compute the durable `worker_job.defer` deadline for a pending supply-recovery
/// successor attempt, or `None` when the attempt should enter immediately
/// (deadline reached, routing config revised, or supply recovered early).
fn compute_supply_resume_defer_until_ms(
    authority: &tofu_model_routing::resilience::SupplyHealthAuthority,
    owner_user_id: u64,
    config: &Value,
    now_ms: u64,
) -> Option<u64> {
    let resume_after_ms = config
        .get(SUPPLY_RESUME_AFTER_MS_KEY)
        .and_then(Value::as_u64)?;
    if resume_after_ms <= now_ms {
        return None;
    }
    if let Some(recorded_rev) = config
        .get(SUPPLY_RESUME_ROUTING_REVISION_KEY)
        .and_then(Value::as_u64)
    {
        if authority.routing_revision(
            tofu_model_routing::resilience::DEFAULT_TENANT_ID,
            owner_user_id,
        ) > recorded_rev
        {
            return None;
        }
    }
    // Wake immediately if all known upstream reset blocks have already cleared
    // (e.g., via operator reset or another conversation's successful probe).
    authority.earliest_known_recovery_ms(
        tofu_model_routing::resilience::DEFAULT_TENANT_ID,
        owner_user_id,
        now_ms,
    )?;
    Some(super::durable_wake::clamp_defer_available_at_ms(
        now_ms,
        resume_after_ms,
    ))
}

/// True when a settled failed Turn is an autonomous/background execution whose
/// fleet-wide quota exhaustion should auto-schedule a deferred recovery attempt
/// at the authoritative upstream reset timestamp (never interactive human turns,
/// never attended checkpoint recoveries, and never looping on the same reset).
fn is_background_supply_resume_eligible(
    attempt: &Value,
    attempt_config: &Map<String, Value>,
    turn_origin_initiator: Option<&str>,
    wake_at_ms: u64,
) -> bool {
    if super::bootstrap_turn::is_attended_checkpoint_recovery(attempt, attempt_config) {
        return false;
    }
    let spec = super::super::execution_spec::parse_execution_spec(attempt_config, "", None, 0);
    if spec.continuity.supply_resume_after_ms == Some(wake_at_ms) {
        return false;
    }
    let is_nonhuman_origin =
        turn_origin_initiator.is_some_and(|init| !init.is_empty() && init != "human");
    super::super::execution_spec::is_autonomous_background(&spec.continuity) || is_nonhuman_origin
}

/// Lazy `ProviderPort` for scheduled background compaction so plain chats never
/// pay `resolve_cheap_compaction_routes_vs_main` (catalog scan + secret decrypt
/// + OAuth refresh) synchronously on Turn startup before Round 1.
struct LazyScheduledCompactionProvider {
    routing_store: Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>,
    config_dir: PathBuf,
    oauth_manager: Arc<super::super::oauth::OAuthTokenManager>,
    transport: Arc<HttpStreamingTransport>,
    circuit_breaker: Option<Arc<ProviderCircuitBreaker>>,
    owner_user_id: u64,
    tenant: String,
    model: String,
    fallback_primary_target: Option<WireEndpointTarget>,
    lineage: String,
    working_dir: String,
    trace_id: String,
    resolved: std::sync::OnceLock<
        Option<(
            Vec<String>,
            ResilientStreamingProvider<Arc<HttpStreamingTransport>>,
        )>,
    >,
}

impl ProviderPort for LazyScheduledCompactionProvider {
    fn stream(
        &self,
        request: &super::super::ports::ProviderRequest,
        on_item: &mut dyn FnMut(super::super::ports::StreamItem),
        cancel: &CancelToken,
    ) -> super::super::types::ProviderOutcome {
        let provider_opt = self.resolved.get_or_init(|| {
            let resolver = StorageProviderResolver::new(
                Arc::clone(&self.routing_store),
                SecretKeySource::ConfigDir(self.config_dir.clone()),
            )
            .with_oauth_manager(Arc::clone(&self.oauth_manager));
            let cheap_candidates = resolver
                .resolve_cheap_compaction_candidates_vs_main_with_health(
                    self.owner_user_id,
                    &self.tenant,
                    Some(&self.model),
                    self.circuit_breaker.as_deref(),
                )
                .ok()
                .unwrap_or_default();
            let mut routes_map: HashMap<String, Vec<WireEndpointTarget>> = HashMap::new();
            let mut ordered_models: Vec<String> = Vec::new();
            for (cheap_model, routes) in cheap_candidates {
                let targets: Vec<WireEndpointTarget> = routes
                    .into_iter()
                    .map(|route| {
                        let cap = super::super::ledger_runtime::compaction_target_max_tokens(
                            route.max_output_tokens,
                            route.inference_profile.as_ref(),
                        );
                        WireEndpointTarget::from_resolved_for_compaction(route, cap)
                    })
                    .collect();
                if !targets.is_empty() && !routes_map.contains_key(&cheap_model) {
                    routes_map.insert(cheap_model.clone(), targets);
                    ordered_models.push(cheap_model);
                }
            }
            if let Some(mut fallback) = self.fallback_primary_target.clone() {
                if !routes_map.contains_key(&self.model) {
                    fallback.max_tokens =
                        super::super::ledger_runtime::compaction_target_max_tokens(
                            Some(fallback.max_tokens),
                            fallback.inference_profile.as_ref(),
                        );
                    routes_map.insert(self.model.clone(), vec![fallback]);
                    ordered_models.push(self.model.clone());
                }
            }
            if ordered_models.is_empty() {
                return None;
            }
            Some((
                ordered_models,
                ResilientStreamingProvider {
                    routes: routes_map,
                    transport: Arc::clone(&self.transport),
                    retry: RetryBackoffConfig {
                        max_retries_per_endpoint: 0,
                        max_total_attempts: 4,
                        ..RetryBackoffConfig::default()
                    },
                    temperature: None,
                    tools: None,
                    reasoning: Some(super::super::ledger_runtime::compaction_minimal_reasoning()),
                    lineage: self.lineage.clone(),
                    working_dir: self.working_dir.clone(),
                    trace_id: self.trace_id.clone(),
                    sleep_fn: None,
                    circuit_breaker: self.circuit_breaker.clone(),
                    wire_extras: None,
                    oauth_manager: Some(Arc::clone(&self.oauth_manager)),
                    owner_user_id: self.owner_user_id,
                    lazy_fallback_routes: None,
                },
            ))
        });
        match provider_opt {
            Some((ordered_models, provider)) => {
                let mut last_outcome = super::super::types::ProviderOutcome::RouteUnavailable {
                    reason: super::super::provider_wire::RouteAvailabilityFailure::NotConfigured,
                };
                for chosen_model in ordered_models {
                    if cancel.is_cancelled() {
                        return super::super::types::ProviderOutcome::Cancelled {
                            partial_text: String::new(),
                        };
                    }
                    let mut emitted_any = false;
                    let mut routed = request.clone();
                    routed.model = chosen_model.clone();
                    let outcome = provider.stream(
                        &routed,
                        &mut |item| {
                            emitted_any = true;
                            on_item(item);
                        },
                        cancel,
                    );
                    let can_advance = !emitted_any
                        && matches!(
                            &outcome,
                            super::super::types::ProviderOutcome::HttpError { partial_text, .. }
                            | super::super::types::ProviderOutcome::Dropped { partial_text, .. }
                                if partial_text.is_empty()
                        )
                        || (!emitted_any
                            && matches!(
                                &outcome,
                                super::super::types::ProviderOutcome::RouteUnavailable { .. }
                            ));
                    if !can_advance {
                        return outcome;
                    }
                    last_outcome = outcome;
                }
                last_outcome
            }
            None => super::super::types::ProviderOutcome::RouteUnavailable {
                reason: super::super::provider_wire::RouteAvailabilityFailure::NotConfigured,
            },
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// RAII guard cancelling Swarm sub-agents spawned by a parent Attempt whenever
/// that Attempt exits without succeeding (failed, cancelled, early refusal, or
/// panic), preventing orphaned sub-agents from continuing to burn model calls
/// after the parent Attempt has died. Disarmed when the Attempt settles cleanly
/// as `succeeded` so intentional background Swarms remain pollable across turns.
struct SwarmAttemptCleanupGuard {
    swarm_cancel: CancelToken,
    keep_alive_on_success: bool,
}

impl SwarmAttemptCleanupGuard {
    fn new(swarm_cancel: CancelToken) -> Self {
        Self {
            swarm_cancel,
            keep_alive_on_success: false,
        }
    }

    fn disarm(&mut self) {
        self.keep_alive_on_success = true;
    }
}

impl Drop for SwarmAttemptCleanupGuard {
    fn drop(&mut self) {
        if !self.keep_alive_on_success {
            self.swarm_cancel.cancel("parent_attempt_failed");
        }
    }
}

fn execute_conversation_attempt(
    ctx: &ServeContext,
    job: Value,
    task_id: &str,
    claim: WorkerClaim,
    attempt: Value,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    planner_job: bool,
    staged_file_grant: bool,
) {
    let settle_pending = |cause| {
        let identity = StorageIdentity {
            owner_user_id: ctx.owner_user_id,
            conversation_id: conversation_id.to_owned(),
            task_id: task_id.to_owned(),
            turn_id: turn_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
        };
        settle_pending_interruption(ctx, &claim, &identity, cause);
        let cfg = attempt
            .get("config")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        drain_next_queued_turn(ctx, conversation_id, &cfg);
    };
    if worker_cancellation_requested(&job) {
        settle_pending("user_abort");
        if let Some(worker_scope) = attempt["config"]
            .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
        {
            super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                &ctx.client,
                ctx.owner_user_id,
                conversation_id,
                Some(attempt_id),
                worker_scope,
                "cancelled",
                "",
                Some("user_abort"),
                &ctx.data_root,
                None,
            );
        }
        return;
    }
    if let Some(defer_until_ms) = compute_supply_resume_defer_until_ms(
        &ctx.circuit_breaker.authority(),
        ctx.owner_user_id,
        &attempt["config"],
        now_unix_ms(),
    ) {
        let now_ms = now_unix_ms();
        let bounded_until =
            super::durable_wake::clamp_defer_available_at_ms(now_ms, defer_until_ms);
        if bounded_until > now_ms {
            if let Ok(reply) = super::durable_wake::defer_worker_job_bounded(
                &ctx.client,
                task_id,
                &claim,
                &job,
                now_ms,
                bounded_until,
                None,
                None,
                &[],
            ) {
                if reply["ok"] == true {
                    eprintln!(
                        "tofu-engine serve: deferred background supply-recovery attempt {attempt_id} until {bounded_until}ms"
                    );
                    return;
                }
            }
        }
    }
    let routing_store = Arc::new(CachedModelRoutingStore::new(Arc::clone(&ctx.client)));
    let mut external_runtime = antigravity::selected(&attempt["config"]);
    let mut external_admission_failover: Option<(String, Vec<Value>)> = None;
    if external_runtime {
        let identity = StorageIdentity {
            owner_user_id: ctx.owner_user_id,
            conversation_id: conversation_id.to_owned(),
            task_id: task_id.to_owned(),
            turn_id: turn_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
        };
        let admitted = antigravity::admitted(
            ctx,
            &identity,
            &attempt["config"],
            &job["payload"]["principal"],
        );
        let config_map = attempt["config"].as_object().cloned().unwrap_or_default();
        let failover = external_runtime_admission_failover(&config_map, admitted, |m| {
            !native_model_all_routes_cooled(ctx, &routing_store, &config_map, conversation_id, m)
        });
        if let Some(error_code) = failover.terminal_error_code() {
            settle_pending(error_code);
            // A delegated ACP worker refused at admission still owes its
            // lead a settled assignment outcome.
            if let Some(worker_scope) = attempt["config"]
                .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
            {
                super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                    &ctx.client,
                    ctx.owner_user_id,
                    conversation_id,
                    Some(attempt_id),
                    worker_scope,
                    "failed",
                    "",
                    Some(error_code),
                    &ctx.data_root,
                    None,
                );
            }
            return;
        }
        match failover {
            ExternalAdmissionFailover::Admitted => {}
            ExternalAdmissionFailover::ContinueNative { model, trail } => {
                eprintln!(
                    "tofu-engine serve: external runtime admission failed for {attempt_id}; failing over to native model `{model}`"
                );
                external_runtime = false;
                external_admission_failover = Some((model, trail));
            }
            ExternalAdmissionFailover::Refused { .. } => return,
        }
    }

    let deadline_notice = tofu_contracts::coordinator_deadline::is_resident_notice(
        &job["payload"]["principal"],
        ctx.owner_user_id,
    );
    let staged_consultation = attempt["config"][project_consultation::MARKER].is_string();
    let staged_automation_agent =
        attempt["config"][tofu_contracts::automation_agent::ATTEMPT_FIELD].is_object();
    let automation_budget = if staged_automation_agent {
        match serde_json::from_value::<tofu_contracts::automation_agent::AgentBudget>(
            attempt["config"][tofu_contracts::automation_agent::BUDGET_FIELD].clone(),
        ) {
            Ok(budget) => Some(budget),
            Err(_) => {
                settle_pending("automation_agent_budget_invalid");
                return;
            }
        }
    } else {
        None
    };
    let automation_skill_material = match automation_budget {
        Some(budget) => {
            match automation::load_skill_material(ctx, &job, &attempt["config"], budget) {
                Ok(material) => material,
                Err(detail) => {
                    eprintln!(
                        "tofu-engine serve: automation skill input refused for {attempt_id}: {detail}"
                    );
                    settle_pending("automation_agent_skill_input_invalid");
                    return;
                }
            }
        }
        None => None,
    };
    // A legacy grant cannot enter the generic Turn runner.
    if attempt["config"]
        .as_object()
        .is_some_and(|config| config.contains_key(PROJECT_DISPATCH_ADMISSION_KEY))
        && !staged_consultation
        && !staged_file_grant
    {
        settle_pending(PROJECT_DISPATCH_RUNTIME_UNAVAILABLE);
        return;
    }

    // Resolve owner-scoped authority gates once for this Turn; an unavailable
    // or not-ready boot probe refreshes on demand (no engine restart).
    let storage_capabilities = ctx.storage_capabilities();
    // Commit durable worker entry before any model/tool effect.
    let worker_process = current_worker_process();
    let started = match start_attempt_with_project_grant(
        &ctx.client,
        ctx.owner_user_id,
        attempt_id,
        task_id,
        &claim,
        worker_process,
        attempt["config"][tofu_contracts::project_dispatch::SEGMENTED_GRANT_CONFIG] == true,
        storage_capabilities.automation_execution,
        &format!("start:{attempt_id}:{}", claim.fencing_token),
    ) {
        Ok(res) => res,
        Err(err) => {
            // Cancel can win the storage race after claim and before start.
            if verify_worker_claim_state(&ctx.client, task_id, &claim, now_unix_ms())
                .is_ok_and(|state| state["ok"] == true && worker_cancellation_requested(&state))
            {
                settle_pending("user_abort");
                return;
            }
            if staged_consultation {
                settle_pending(PROJECT_DISPATCH_RUNTIME_UNAVAILABLE);
                return;
            }
            eprintln!(
                "tofu-engine serve: start_attempt({attempt_id}) failed: {}",
                err.message
            );
            finish_worker_job(
                &ctx.client,
                task_id,
                &claim,
                "failed",
                json!({"code": err.code, "detail": err.message}),
            );
            return;
        }
    };
    if started["entryRefused"] == "conversation_stop" {
        settle_pending("user_abort");
        return;
    }
    if started.get("status").and_then(Value::as_str) != Some("running") {
        finish_worker_job(
            &ctx.client,
            task_id,
            &claim,
            "failed",
            json!({"code": "attempt_start_refused"}),
        );
        return;
    }

    let attempt_started_instant = std::time::Instant::now();
    let attempt_started_at_ms = started
        .get("startedAt")
        .and_then(Value::as_u64)
        .filter(|ms| *ms > 0)
        .unwrap_or_else(now_unix_ms);
    let attempt_created_at_ms = attempt
        .get("createdAt")
        .and_then(Value::as_u64)
        .filter(|ms| *ms > 0)
        .unwrap_or(attempt_started_at_ms);

    let identity = StorageIdentity {
        owner_user_id: ctx.owner_user_id,
        conversation_id: conversation_id.to_owned(),
        task_id: task_id.to_owned(),
        turn_id: turn_id.to_owned(),
        attempt_id: attempt_id.to_owned(),
    };
    // Read the Turn record once right after `start_attempt` and reuse it across
    // attended limits, coordinator scope resolution, timer/device-wait gating,
    // and initial message loading (eliminating 4 duplicate `turn.get` RPCs).
    let preloaded_turn = read_turn_record(&ctx.client, ctx.owner_user_id, conversation_id, turn_id);
    let turn_origin_initiator = preloaded_turn
        .as_ref()
        .ok()
        .and_then(|turn| turn.pointer("/projection/origin/initiator"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let is_live_main_turn = preloaded_turn
        .as_ref()
        .is_ok_and(|turn| turn["laneId"] == "main" && turn["currentAttemptId"] == attempt_id);
    let limits = (!staged_consultation
        && !staged_file_grant
        && !staged_automation_agent
        && !deadline_notice)
        .then(|| attended_limits::read(&attempt, &job, ctx.owner_user_id))
        .flatten();
    let limits = match limits {
        Some(limits) => match &preloaded_turn {
            Ok(turn) if turn["laneId"] == "main" => Some(limits),
            Ok(_) => None,
            Err(error) => {
                settle_attempt_refusal(
                    ctx,
                    &identity,
                    &claim,
                    "error",
                    &error.code,
                    &error.message,
                    "execution_deadline_scope_unavailable",
                );
                return;
            }
        },
        None => None,
    };
    let mut inherited_limit = limits.is_some();
    if matches!(
        attempt["operation"].as_str(),
        Some("continue" | "checkpoint_resume" | "answer_guidance")
    ) {
        if let Some(source_id) = attempt["config"]["_resumeSource"]["attemptId"].as_str() {
            match read_attempt(&ctx.client, ctx.owner_user_id, source_id, true) {
                Ok(source)
                    if source["conversationId"] == conversation_id
                        && source["turnId"] == turn_id =>
                {
                    inherited_limit |=
                        attended_limits::from_saved_config(&source["config"], ctx.owner_user_id)
                            .is_some();
                }
                Ok(_) => {}
                Err(error) => {
                    settle_attempt_refusal(
                        ctx,
                        &identity,
                        &claim,
                        "error",
                        &error.code,
                        &error.message,
                        "execution_budget_scope_unavailable",
                    );
                    return;
                }
            }
        }
    }
    if inherited_limit && attempt["operation"] != "generate" {
        let reason = "execution_budget_resume_unavailable";
        settle_attempt_refusal(
            ctx,
            &identity,
            &claim,
            "error",
            "budget_exceeded",
            reason,
            reason,
        );
        return;
    }
    if let Some(reason) = limits.as_ref().and_then(|limits| {
        attended_limits::model_preflight_refusal(limits, now_unix_ms() as f64 / 1000.0)
    }) {
        settle_attempt_refusal(
            ctx,
            &identity,
            &claim,
            "error",
            "budget_exceeded",
            reason,
            reason,
        );
        return;
    }
    let tool_limit = limits.as_ref().and_then(|limits| limits.max_tool_calls);
    let deadline = limits
        .as_ref()
        .and_then(attended_deadline::Deadline::from_limits);
    if deadline
        .as_ref()
        .is_some_and(attended_deadline::Deadline::expired)
    {
        settle_attempt_refusal(
            ctx,
            &identity,
            &claim,
            "error",
            "budget_exceeded",
            attended_deadline::EXCEEDED,
            attended_deadline::EXCEEDED,
        );
        return;
    }

    let mut attempt_config = attempt
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some((native_model, trail)) = external_admission_failover.take() {
        apply_native_supply_failover(&mut attempt_config, native_model, trail, "");
    }
    // Self-heal attempts that inherited engine-synthesized tool-surface keys
    // (`tools` + `_tool_wire_catalog` / `_executable_tool_catalog`) from an
    // earlier restart successor so `resolve_turn_tool_surface_filtered` still
    // runs and never falls back to the unprojected static catalog.
    let had_engine_synthesized_tool_surface = attempt_config.contains_key("_tool_wire_catalog")
        || attempt_config.contains_key("_executable_tool_catalog")
        || attempt_config.contains_key("_tool_discovery_policy_by_name");
    if had_engine_synthesized_tool_surface {
        for key in [
            "tools",
            "_tool_wire_catalog",
            "_executable_tool_catalog",
            "_tool_search_mode",
            "_tool_discovery_policy_by_name",
            "_programmatic_tool_calling",
            "_force_local_programmatic",
        ] {
            attempt_config.remove(key);
        }
    }
    // Preserve the pre-projection config for restart/supply-recovery successors
    // so engine-synthesized `tools` and `_executable_tool_catalog` inserted
    // below never poison the successor's `caller_supplied_tools` check or bloat
    // persisted successor attempt documents.
    let successor_source_config = attempt_config.clone();
    let attempt_tenant_id = match resolve_attempt_tenant_id(
        &attempt_config,
        ctx.owner_user_id,
        conversation_id,
        ctx.client.tenant_id(),
    ) {
        Ok(tenant) => tenant,
        Err(detail) => {
            settle_attempt_refusal(
                ctx,
                &identity,
                &claim,
                "error",
                "attempt_tenant_mismatch",
                &detail,
                "attempt_tenant_mismatch",
            );
            return;
        }
    };
    let consultation = if staged_consultation {
        let Some(admission) = project_consultation::Admission::read(
            &ctx.client,
            ctx.owner_user_id,
            &attempt["config"],
            &started,
            task_id,
            &claim,
        ) else {
            settle_attempt_refusal(
                ctx,
                &identity,
                &claim,
                "error",
                "project_model_reservation_missing",
                "Project model reservation missing",
                "project_model_reservation_missing",
            );
            return;
        };
        attempt_config = serde_json::Map::from_iter([
            ("model".to_owned(), attempt["config"]["model"].clone()),
            ("maxTokens".to_owned(), json!(admission.output_cap().max(1))),
            ("tools".to_owned(), json!([])),
            ("autoTurnRetryMax".to_owned(), json!(0)),
            ("streamingToolExec".to_owned(), json!(false)),
        ]);
        Some(admission)
    } else {
        None
    };
    if staged_file_grant {
        attempt_config = json!({"model":attempt["config"]["model"],"tools":[],
            "autoTurnRetryMax":0,"streamingToolExec":false})
        .as_object()
        .expect("project file Attempt config")
        .clone();
    }
    let mut model = match attempt_config
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(m) => m.to_owned(),
        None => {
            settle_attempt_refusal(
                ctx,
                &identity,
                &claim,
                "error",
                "missing_model",
                "Turn attempt config is missing a model",
                "missing_model",
            );
            return;
        }
    };
    let fallback_disabled = attempt_config
        .get("disableModelFallback")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fallback_429_max_override = attempt_config
        .get("fallbackMax429Attempts")
        .or_else(|| attempt_config.get("fallback_max_429_attempts"))
        .and_then(Value::as_i64);
    let fallback_model = if fallback_disabled {
        None
    } else {
        attempt_config
            .get("fallbackModel")
            .or_else(|| attempt_config.get("fallback_model"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let cfg_dir = if ctx.data_root.join("config").is_dir() {
                    ctx.data_root.join("config")
                } else {
                    ctx.data_root.clone()
                };
                let saved = tofu_core_utils::server_config::read_saved(&cfg_dir);
                let fb = tofu_core_utils::server_config::default_fallback_model(&saved);
                (!fb.is_empty() && fb != model).then_some(fb)
            })
    };
    let auto_turn_retry_max = attempt_config
        .get("autoTurnRetryMax")
        .or_else(|| attempt_config.get("auto_turn_retry_max"))
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(AUTO_TURN_RETRY_MAX);

    let cancel = CancelToken::new();
    let swarm_cancel = CancelToken::new();
    let swarm_cancel_on_parent = swarm_cancel.clone();
    let _swarm_parent_link = cancel.on_cancel(move || {
        swarm_cancel_on_parent.cancel("parent_cancelled");
    });
    let mut swarm_cleanup = SwarmAttemptCleanupGuard::new(swarm_cancel.clone());
    let _turn_guard = match ctx.registry.register(ActiveTurnRegistration {
        owner_user_id: ctx.owner_user_id,
        task_id: task_id.to_owned(),
        conversation_id: conversation_id.to_owned(),
        turn_id: turn_id.to_owned(),
        attempt_id: attempt_id.to_owned(),
        status: "running".to_owned(),
        cancel: cancel.clone(),
        pid: None,
    }) {
        Ok(guard) => guard,
        Err(err) => {
            eprintln!("tofu-engine serve: registry.register({task_id}) failed: {err}");
            settle_attempt_refusal(
                ctx,
                &identity,
                &claim,
                "error",
                "active_turn_registration_failed",
                err,
                "active_turn_registration_failed",
            );
            return;
        }
    };
    if ctx.shutdown.load(Ordering::SeqCst) && !ctx.registry.is_quiescing() {
        cancel.cancel("server_shutdown");
    }
    let deadline_watch = deadline.as_ref().and_then(|deadline| deadline.arm(&cancel));
    let _heartbeat = HeartbeatGuard::start(
        Arc::clone(&ctx.client),
        task_id.to_owned(),
        claim.clone(),
        cancel.clone(),
    );

    let mut external_failover_handoff: Option<antigravity::ExternalFailoverHandoff> = None;
    if external_runtime {
        match antigravity::run(
            ctx,
            &identity,
            &claim,
            &attempt_config,
            &cancel,
            preloaded_turn.as_ref().ok(),
            attempt_created_at_ms,
            attempt_started_at_ms,
            attempt_started_instant,
        ) {
            Ok(antigravity::ExternalRunOutcome::Settled(status, error, content)) => {
                ctx.registry.set_status(task_id, status);
                finish_worker_job(&ctx.client, task_id, &claim, status, error.clone());
                // Delegated ACP workers wake their lead exactly like native
                // workers: settle the assignment record and enqueue the
                // parent completion notice under the same scope.
                if let Some(worker_scope) = attempt_config
                    .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
                {
                    let worker_terminal = match status {
                        "succeeded" => "completed",
                        "cancelled" => "cancelled",
                        _ => "failed",
                    };
                    super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                        &ctx.client,
                        ctx.owner_user_id,
                        conversation_id,
                        Some(attempt_id),
                        worker_scope,
                        worker_terminal,
                        &content,
                        error["code"].as_str(),
                        &ctx.data_root,
                        cancel
                            .reason()
                            .and_then(|reason| ctx.registry.stop_attribution_for(task_id, &reason))
                            .as_ref(),
                    );
                }
                let external_role = super::super::tools::SessionRole::resolve_from_config(
                    &attempt_config,
                    Some(&ctx.data_root),
                    ctx.owner_user_id,
                );
                let cancel_reason = cancel.reason();
                settle_channel_outbox_delivery(
                    ctx,
                    conversation_id,
                    turn_id,
                    attempt_id,
                    external_role,
                    &attempt_config,
                    status,
                    &content,
                    error["message"].as_str().or_else(|| error["code"].as_str()),
                    cancel_reason.as_deref(),
                );
                let external_watch_event = match status {
                    "succeeded" => {
                        Some(tofu_contracts::conversation_supervision::WatchEvent::Completed)
                    }
                    "cancelled" => None,
                    _ => Some(tofu_contracts::conversation_supervision::WatchEvent::Failed),
                };
                if let Some(watch_ev) = external_watch_event {
                    let preview: String = content.chars().take(240).collect();
                    let detail_str = if preview.is_empty() {
                        error["message"]
                            .as_str()
                            .or_else(|| error["code"].as_str())
                            .unwrap_or("")
                    } else {
                        &preview
                    };
                    super::super::tools::conversation_supervision::dispatch_conversation_watch_transition(
                        &ctx.client,
                        ctx.owner_user_id,
                        conversation_id,
                        watch_ev,
                        Some(turn_id),
                        Some(attempt_id),
                        json!({
                            "status": status,
                            "detail": detail_str,
                        }),
                        Some(&ctx.data_root),
                    );
                }
                drain_next_queued_turn(ctx, conversation_id, &attempt_config);
                return;
            }
            Ok(antigravity::ExternalRunOutcome::FallbackToNative {
                native_model,
                trail,
                worktree_status,
                handoff,
            }) => {
                eprintln!(
                    "tofu-engine serve: free external runtime failed over to native model `{native_model}` for {attempt_id} after {} attempt(s)",
                    trail.len()
                );
                external_failover_handoff = Some(handoff);
                model = apply_native_supply_failover(
                    &mut attempt_config,
                    native_model,
                    trail,
                    &worktree_status,
                );
                // Fall through cleanly into the native Rust Turn execution loop
                // on the same attempt with zero lost worktree progress.
            }
            Err(error) => {
                eprintln!(
                    "tofu-engine serve: external runtime settlement could not be recorded for {attempt_id}: {}",
                    error.code
                );
                ctx.registry.mark_deferred_attempt(attempt_id);
                integration::defer_claimed_effect(ctx, &job, &claim);
                return;
            }
        }
    }
    let file_worker = if staged_file_grant {
        match project_file_worker::FileWorker::bind(ctx, &identity, &claim, &attempt["config"]) {
            Ok(worker) => Some(worker),
            Err(error) => {
                settle_checkpoint_refusal(
                    ctx,
                    &identity,
                    &claim,
                    "project_file_workspace_unavailable",
                    &error,
                );
                return;
            }
        }
    } else {
        None
    };
    let planner = planner_job || attempt_config.get("planMode") == Some(&Value::Bool(true));
    let restricted_project =
        consultation.is_some() || file_worker.is_some() || staged_automation_agent;
    let attended_checkpoint = is_attended_checkpoint_recovery(&attempt, &attempt_config);
    let has_resume_source = attempt_config
        .get("_resumeSource")
        .is_some_and(Value::is_object);
    let prepared_checkpoint = (attended_checkpoint && has_resume_source)
        .then(|| load_adopted_checkpoint(&ctx.client, &identity, &claim, &attempt_config));
    let resumed_usage = if attended_checkpoint {
        match &prepared_checkpoint {
            Some(Ok(checkpoint))
                if !checkpoint.announced_without_entry.is_empty()
                    || checkpoint
                        .settled_tools
                        .iter()
                        .any(|tool| tool.effect_state == "unknown")
                    || checkpoint.attempt_tool_rounds != checkpoint.settled_tools.len() =>
            {
                settle_checkpoint_refusal(
                    ctx,
                    &identity,
                    &claim,
                    "checkpoint_tool_effect_unconfirmed",
                    "The source Attempt has a tool call without a confirmed result.",
                );
                return;
            }
            Some(Ok(checkpoint)) => match attended_recovery_usage(checkpoint) {
                Some(usage) => usage,
                None => {
                    settle_checkpoint_refusal(
                        ctx,
                        &identity,
                        &claim,
                        "checkpoint_usage_unconfirmed",
                        "The source Attempt has no complete record of its model usage.",
                    );
                    return;
                }
            },
            Some(Err((code, detail))) => {
                settle_checkpoint_refusal(ctx, &identity, &claim, code, detail);
                return;
            }
            None => {
                settle_checkpoint_refusal(
                    ctx,
                    &identity,
                    &claim,
                    "checkpoint_source_missing",
                    "The accepted Continue has no source Attempt.",
                );
                return;
            }
        }
    } else {
        TurnUsageTotals::default()
    };

    let mut client_tools = HashMap::new();
    let mut session_role = super::super::tools::SessionRole::resolve_from_config(
        &attempt_config,
        Some(&ctx.data_root),
        ctx.owner_user_id,
    );
    let worker_read_only = attempt_config
        .get("workerReadOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let standard_turn_tools_allowed = !planner && !restricted_project && !deadline_notice;
    let conversation_input_allowed = standard_turn_tools_allowed
        && ProductionToolPort::permits_conversation_input(Some(&attempt_config));
    let managed_owner_guidance = conversation_input_allowed
        && matches!(
            ctx.client.backend(),
            StorageBackend::Sqlite | StorageBackend::TofuDb
        )
        && ((tofu_contracts::live_guidance::managed_source(
            &attempt_config,
            ctx.owner_user_id,
            conversation_id,
        ) && super::super::tools::response_documents::verified_attended_workspace(
            &ctx.data_root,
            ctx.owner_user_id,
            conversation_id,
            &ctx.client,
            &attempt_config,
        )
        .is_some())
            || (ctx.client.backend() == StorageBackend::TofuDb
                && attempt_config.contains_key("_conversationExecutionIdentity")));
    // Group A parallel startup wave: fetch independent read-only capability,
    // binding, charter, publication, model-routing authority, MCP tool defs,
    // and tool-surface baseline/disclosure records concurrently instead of
    // paying 8 sequential storage roundtrips before Round 1.
    let resource_tools_allowed =
        !restricted_project && conversation_input_allowed && !conversation_id.is_empty();
    let charter_project_path = attempt_config
        .get("canonicalProjectPath")
        .or_else(|| attempt_config.get("projectPath"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let baseline_ns = "tool_wire_baseline_v1";
    let disclosure_ns = "tool_disclosure_state_v1";
    let baseline_key = format!("u{}:{conversation_id}", ctx.owner_user_id);
    let caller_supplied_tools =
        !had_engine_synthesized_tool_surface && attempt["config"].get("tools").is_some();
    let prefetch_surface_state = standard_turn_tools_allowed
        && automation_budget.is_none()
        && (!caller_supplied_tools
            || session_role != super::super::tools::SessionRole::Unspecified);
    let has_explicit_provider_base_url = attempt_config
        .get("providerBaseUrl")
        .or_else(|| attempt_config.get("baseUrl"))
        .or_else(|| attempt_config.get("base_url"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
        || ctx.provider_base_url.is_some();
    let routing_tenant =
        build_lookup_from_config(ctx.owner_user_id, &attempt_config, &model).tenant_id;
    let need_coordinator_resolve = storage_capabilities.coordinator_report
        && standard_turn_tools_allowed
        && !attended_checkpoint;
    let need_device_wait_check = storage_capabilities.device_wait
        && !attended_checkpoint
        && !restricted_project
        && is_live_main_turn;
    let preloaded_turn_ok = preloaded_turn.as_ref().ok();
    let attempt_created_opt = attempt["createdAt"].as_u64();
    let turn_tool_profile = super::super::tools::surface::ToolProfile::from_config(&attempt_config);
    let compaction_epoch = attempt_config
        .get("_compactionEpoch")
        .or_else(|| attempt_config.get("compactionEpoch"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prefetch_layer1_snap = !conversation_id.is_empty()
        && !planner
        && !restricted_project
        && consultation.is_none()
        && file_worker.is_none()
        && !staged_automation_agent;
    let prefetch_supply_health = !has_explicit_provider_base_url && ctx.owner_user_id > 0;
    let prefetched_parent_turn_id: Option<String> = preloaded_turn_ok
        .and_then(|turn| turn.get("parentTurnId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let t_pre_group_a_ms = attempt_started_instant.elapsed().as_millis() as u64;
    let group_a_start = std::time::Instant::now();

    let (
        coordinator_scope_result,
        desktop,
        effective_charter,
        response_publication,
        prefetched_mcp_tools,
        prefetched_baseline_row,
        prefetched_disclosure_row,
        prefetched_supply_health,
        prefetched_layer1_snapshot,
        prefetched_parent_turn,
    ) = std::thread::scope(|scope| {
        let coord_h = need_coordinator_resolve.then(|| {
            scope.spawn(|| {
                super::coordinator_binding::resolve_scope_with_turn(
                    &ctx.client,
                    ctx.owner_user_id,
                    conversation_id,
                    turn_id,
                    attempt_id,
                    &attempt_config,
                    preloaded_turn_ok,
                )
            })
        });
        let device_h = need_device_wait_check.then(|| {
            scope.spawn(|| {
                super::super::tools::device_wait::enabled(
                    &ctx.client,
                    ctx.owner_user_id,
                    conversation_id,
                    &attempt_config,
                )
            })
        });
        let pub_h = resource_tools_allowed.then(|| {
            scope.spawn(|| {
                super::super::tools::response_documents::PublicationRoot::verify(
                    &ctx.data_root,
                    ctx.owner_user_id,
                    conversation_id,
                    &ctx.client,
                    &attempt_config,
                    attempt_created_opt,
                )
            })
        });
        let mcp_h = (prefetch_surface_state
            && session_role == super::super::tools::SessionRole::Unspecified
            && ctx.mcp_client.is_some())
        .then(|| {
            scope.spawn(|| {
                ctx.mcp_client
                    .as_ref()
                    .map(|client| client.openai_tool_defs(ctx.owner_user_id))
                    .unwrap_or_default()
            })
        });

        // Pipeline all pure-storage Group-A reads (charter, model routing
        // authority, surface baseline + disclosure, supply health, Layer-1
        // snapshot candidate keys, and parent turn) over a single `query_many`
        // batch on the calling thread while the non-batchable helpers run.
        let mut batch_reqs: Vec<(String, Option<Map<String, Value>>)> = Vec::with_capacity(10);
        let charter_reqs = super::super::tools::resource_brief::effective_charter_record_queries(
            ctx.owner_user_id,
            charter_project_path.as_deref(),
        );
        let charter_start = batch_reqs.len();
        batch_reqs.extend(charter_reqs);
        let charter_end = batch_reqs.len();

        let routing_idx = (!has_explicit_provider_base_url
            && ctx.owner_user_id != 0
            && ctx.client.owner_id() == ctx.owner_user_id)
            .then(|| {
                let idx = batch_reqs.len();
                batch_reqs.push((
                    "model_routing.get".to_owned(),
                    json!({
                        "owner_user_id": ctx.owner_user_id,
                        "tenant_id": &routing_tenant,
                    })
                    .as_object()
                    .cloned(),
                ));
                idx
            });

        let (baseline_idx, disclosure_idx) =
            if prefetch_surface_state && !conversation_id.is_empty() {
                let b_idx = batch_reqs.len();
                batch_reqs.push((
                    "record.get".to_owned(),
                    json!({"namespace": baseline_ns, "key": &baseline_key})
                        .as_object()
                        .cloned(),
                ));
                let d_idx = batch_reqs.len();
                batch_reqs.push((
                    "record.get".to_owned(),
                    json!({"namespace": disclosure_ns, "key": &baseline_key})
                        .as_object()
                        .cloned(),
                ));
                (Some(b_idx), Some(d_idx))
            } else {
                (None, None)
            };

        let supply_health_idx = prefetch_supply_health.then(|| {
            let idx = batch_reqs.len();
            batch_reqs.push(
                super::super::tools::resource_brief::supply_health_record_query(ctx.owner_user_id),
            );
            idx
        });

        let layer1_snap_keys: Vec<String> = if prefetch_layer1_snap && !conversation_id.is_empty() {
            super::super::agent_runner::layer1_snapshot_candidate_keys(
                ctx.owner_user_id,
                conversation_id,
                compaction_epoch,
                turn_tool_profile,
            )
        } else {
            Vec::new()
        };
        let layer1_snap_start = batch_reqs.len();
        for key in &layer1_snap_keys {
            batch_reqs.push((
                "record.get".to_owned(),
                json!({
                    "namespace": super::super::agent_runner::LAYER1_PREFIX_SNAPSHOT_NAMESPACE,
                    "key": key,
                })
                .as_object()
                .cloned(),
            ));
        }
        let layer1_snap_end = batch_reqs.len();

        let parent_turn_idx = if ctx.owner_user_id != 0
            && ctx.client.owner_id() == ctx.owner_user_id
            && !conversation_id.is_empty()
        {
            prefetched_parent_turn_id.as_deref().map(|parent_id| {
                let idx = batch_reqs.len();
                batch_reqs.push((
                    "turn.get".to_owned(),
                    json!({
                        "conversation_id": conversation_id,
                        "turn_id": parent_id,
                        "user_id": ctx.owner_user_id,
                    })
                    .as_object()
                    .cloned(),
                ));
                idx
            })
        } else {
            None
        };

        let mut batch_results: Vec<Option<Result<Value, _>>> = ctx
            .client
            .query_many(&batch_reqs, None)
            .into_iter()
            .map(Some)
            .collect();

        let charter_rows: Vec<Option<Value>> = (charter_start..charter_end)
            .map(|idx| {
                batch_results
                    .get_mut(idx)
                    .and_then(Option::take)
                    .and_then(Result::ok)
                    .filter(|v| !v.is_null())
            })
            .collect();
        let effective_charter = super::super::tools::resource_brief::resolve_effective_charter_rows(
            &charter_rows,
            now_unix_ms() as i64,
        );

        if let Some(idx) = routing_idx {
            if let Some(Ok(row)) = batch_results.get_mut(idx).and_then(Option::take) {
                routing_store.seed_authority(
                    ctx.owner_user_id,
                    &routing_tenant,
                    if row.is_null() { None } else { Some(row) },
                );
            }
        }

        let prefetched_baseline_row = baseline_idx.and_then(|idx| {
            batch_results
                .get_mut(idx)
                .and_then(Option::take)
                .and_then(Result::ok)
                .filter(|v| !v.is_null())
        });
        let prefetched_disclosure_row = disclosure_idx.and_then(|idx| {
            batch_results
                .get_mut(idx)
                .and_then(Option::take)
                .and_then(Result::ok)
                .filter(|v| !v.is_null())
        });
        let prefetched_supply_health = supply_health_idx.map(|idx| {
            let row = batch_results
                .get_mut(idx)
                .and_then(Option::take)
                .and_then(Result::ok)
                .filter(|v| !v.is_null());
            super::super::tools::resource_brief::parse_supply_health_record_row(row)
        });
        let prefetched_layer1_snapshot = prefetch_layer1_snap.then(|| {
            let mut found = None;
            for (key, idx) in layer1_snap_keys
                .into_iter()
                .zip(layer1_snap_start..layer1_snap_end)
            {
                if let Some(ctx_str) = batch_results
                    .get_mut(idx)
                    .and_then(Option::take)
                    .and_then(Result::ok)
                    .filter(|row| !row.is_null())
                    .and_then(|row| {
                        row.pointer("/value/context")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                {
                    found = Some((key, ctx_str));
                    break;
                }
            }
            found
        });
        let prefetched_parent_turn = parent_turn_idx.and_then(|idx| {
            batch_results
                .get_mut(idx)
                .and_then(Option::take)
                .and_then(Result::ok)
        });

        (
            coord_h.and_then(|h| h.join().ok()),
            device_h.and_then(|h| h.join().ok()).unwrap_or_default(),
            effective_charter,
            pub_h.and_then(|h| h.join().ok()).flatten(),
            mcp_h.and_then(|h| h.join().ok()).unwrap_or_default(),
            prefetched_baseline_row,
            prefetched_disclosure_row,
            prefetched_supply_health,
            prefetched_layer1_snapshot,
            prefetched_parent_turn,
        )
    });
    let t_group_a_ms = group_a_start.elapsed().as_millis() as u64;
    let surface_start = std::time::Instant::now();

    // The Coordinator binding of *this* Turn is resolved from the calling
    // conversation/turn plus `project.coordination.binding.v1`; the same resolution is
    // used by `attach_embedded_coordinator_report`. Ordinary project chats, rebound old
    // coordinators, worker/DAG Turns, and settled Turns fail closed, and the refusal
    // names the conversation, the attempt sought, the state found, and how to bind it.
    let mut coordinator_binding_refusal: Option<String> = None;
    let mut coordinator_report = if let Some(resolved) = coordinator_scope_result {
        match resolved {
            Ok(scope) => Some(super::super::tools::coordinator_report::Binding {
                accepts_files: false,
                accepts_board_updates: storage_capabilities.coordinator_board,
                accepts_board_deadlines: storage_capabilities.coordinator_deadline,
                scope,
                turn_id: turn_id.to_owned(),
                attempt_id: attempt_id.to_owned(),
                worker_claim: tofu_contracts::coordinator_report::WorkerClaim {
                    worker_id: claim.worker_id.clone(),
                    fencing_token: claim.fencing_token,
                },
            }),
            Err(reason) => {
                coordinator_binding_refusal = Some(reason);
                None
            }
        }
    } else {
        coordinator_binding_refusal = Some(format!(
            "conversation {conversation_id}, turn {turn_id}, attempt {attempt_id}: {}",
            if !storage_capabilities.coordinator_report {
                "the storage authority does not report the owner-scoped Coordinator report capability"
            } else if attended_checkpoint {
                "an attended Continue/checkpoint Turn never owns the Coordinator board"
            } else {
                "this planner or restricted-project Turn never owns the Coordinator board"
            }
        ));
        None
    };
    // Structural authority preservation: if this Turn is proved by storage to be
    // the live bound Coordinator for a project/router/watchdog home, never let
    // an unattributed wake (Watchdog, Global Router, control_conversation,
    // conversation_intervene, or queued steer) downgrade `session_role` to
    // `Unspecified` and strip Coordinator dispatch/review tools.
    if session_role == super::super::tools::SessionRole::Unspecified
        && !attempt_config
            .contains_key(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
        && attempt_config.get("dagNodeId").is_none()
        && attempt_config.get("dag_node_id").is_none()
    {
        if let Some(binding) = coordinator_report.as_ref() {
            let bound_path = binding.scope.project_path.trim().trim_end_matches('/');
            let router_home = ctx
                .data_root
                .join("router")
                .join(ctx.owner_user_id.to_string());
            let watchdog_home = router_home.join(".tofu-watchdog");
            let router_norm = router_home
                .canonicalize()
                .unwrap_or(router_home)
                .to_string_lossy()
                .trim_end_matches('/')
                .to_owned();
            let watchdog_norm = watchdog_home
                .canonicalize()
                .unwrap_or(watchdog_home)
                .to_string_lossy()
                .trim_end_matches('/')
                .to_owned();
            let upgraded = if !bound_path.is_empty() && bound_path == watchdog_norm {
                super::super::tools::SessionRole::Watchdog
            } else if !bound_path.is_empty() && bound_path == router_norm {
                super::super::tools::SessionRole::GlobalRouterL0
            } else if attempt_config.contains_key(tofu_contracts::coordinator_report::ATTEMPT_SCOPE)
            {
                super::super::tools::SessionRole::AttendedCoordinator
            } else {
                super::super::tools::SessionRole::ProjectCoordinatorL1
            };
            session_role = upgraded;
            attempt_config.insert("sessionRole".into(), json!(upgraded.as_str()));
        }
    }
    if let Some(specs) = attempt_config
        .get_mut("tools")
        .and_then(Value::as_array_mut)
    {
        let mut builtins: HashSet<String> = super::super::tools::builtin_tool_schemas()
            .into_keys()
            .collect();
        builtins.insert(super::super::tools::coordinator_report::NAME.to_owned());
        builtins.insert(super::super::tools::coordinator_board::NAME.to_owned());
        builtins.insert("produce_research".to_owned());
        builtins.insert(swarm_native::TOOL.to_owned());
        builtins.insert(super::super::tools::swarm_archive::NAME.to_owned());
        builtins.insert("manage_agents".to_owned());
        builtins.insert(super::super::tools::device_wait::NAME.to_owned());
        builtins.insert(super::super::tools::computer_use::NAME.to_owned());
        builtins.insert(tofu_contracts::timer_management::CREATE_NAME.to_owned());
        builtins.insert(super::super::tools::response_documents::NAME.to_owned());
        builtins.insert(super::super::tools::response_documents::ASSET_NAME.to_owned());
        builtins.insert(super::super::tools::response_documents::RICH_RESPONSE_NAME.to_owned());
        builtins.insert(super::super::tools::file_effect_inspection::NAME.to_owned());
        builtins.extend(
            ProductionToolPort::resource_specs()
                .into_iter()
                .chain([ProductionToolPort::resource_execute_spec()])
                .filter_map(|spec| spec["function"]["name"].as_str().map(str::to_owned)),
        );
        match super::super::client_tool_handoff::ClientTool::prepare(specs, &builtins) {
            Ok(tools) if tools.is_empty() || conversation_input_allowed => client_tools = tools,
            Ok(_) => {
                settle_attempt_refusal(
                    ctx,
                    &identity,
                    &claim,
                    "error",
                    "client_tools_forbidden",
                    "Delegated tasks cannot use client tools.",
                    "client_tools_forbidden",
                );
                return;
            }
            Err(detail) => {
                settle_attempt_refusal(
                    ctx,
                    &identity,
                    &claim,
                    "error",
                    "client_tools_invalid",
                    &detail,
                    "client_tools_invalid",
                );
                return;
            }
        }
    }

    if let Some(specs) = attempt_config
        .get_mut("tools")
        .and_then(Value::as_array_mut)
    {
        specs.retain(|spec| {
            !matches!(
                spec["function"]["name"].as_str(),
                Some(
                    super::super::tools::coordinator_report::NAME
                        | super::super::tools::coordinator_board::NAME
                        | super::super::tools::file_effect_inspection::NAME
                )
            )
        });
    }
    let background_stop_allowed = standard_turn_tools_allowed
        && !conversation_id.is_empty()
        && ((conversation_input_allowed
            && super::super::tools::command_background::permits_stop(&attempt_config))
            || (session_role == super::super::tools::SessionRole::TaskWorkerL2
                && !worker_read_only));
    let background_poll_allowed = standard_turn_tools_allowed
        && !conversation_id.is_empty()
        && ((conversation_input_allowed
            && super::super::tools::command_background::permits_poll(&attempt_config))
            || session_role.is_coordination_role()
            || (session_role == super::super::tools::SessionRole::TaskWorkerL2
                && !worker_read_only));
    if let Some(specs) = attempt_config
        .get_mut("tools")
        .and_then(Value::as_array_mut)
    {
        specs.retain(|spec| {
            !matches!(
                spec["function"]["name"].as_str(),
                Some("kill" | "kill_background_command" | "poll" | "check_background_command")
            )
        });
    }
    if background_poll_allowed {
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            specs.push(super::super::tools::command_background::poll_specification());
        }
    }
    if background_stop_allowed {
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            specs.push(super::super::tools::command_background::kill_specification());
        }
    }

    let timer_management_allowed = !restricted_project
        && !attended_checkpoint
        && !conversation_id.is_empty()
        && ProductionToolPort::permits_timer_management(Some(&attempt_config));
    let timer_creation_allowed = timer_management_allowed
        && tofu_contracts::timer_management::permits_literal_creation(&Value::Object(
            attempt_config.clone(),
        ))
        && is_live_main_turn;
    if let Some(specs) = attempt_config
        .get_mut("tools")
        .and_then(Value::as_array_mut)
    {
        ProductionToolPort::project_timer_management(specs, timer_management_allowed);
    } else if timer_management_allowed {
        attempt_config.insert(
            "tools".into(),
            json!([tofu_contracts::timer_management::specification()]),
        );
    }
    if let Some(specs) = attempt_config
        .get_mut("tools")
        .and_then(Value::as_array_mut)
    {
        use tofu_contracts::timer_management::{create_specification, CREATE_NAME};
        specs.retain(|spec| spec["function"]["name"] != CREATE_NAME);
        if timer_creation_allowed {
            specs.push(create_specification());
        }
    }

    use super::super::tools::{computer_use, device_wait};
    // A saved desktop wait grant also applies to device wakes. Screen/input
    // requires an independent opt-in and a direct, human-authored parent.
    let computer_allowed = cfg!(target_os = "linux")
        && desktop.control
        && standard_turn_tools_allowed
        && !staged_consultation
        && !staged_file_grant
        && !staged_automation_agent
        && !worker_read_only
        && session_role == super::super::tools::SessionRole::Unspecified
        && prefetched_parent_turn
            .as_ref()
            .is_some_and(computer_use::human_input);
    if desktop.wait || attempt_config.contains_key("tools") {
        if let Some(specs) = attempt_config
            .entry("tools")
            .or_insert_with(|| json!([]))
            .as_array_mut()
        {
            specs.retain(|spec| {
                !matches!(
                    spec["function"]["name"].as_str(),
                    Some(device_wait::NAME | computer_use::NAME)
                )
            });
            if desktop.wait {
                specs.push(device_wait::specification().clone());
            }
            if computer_allowed {
                specs.push(computer_use::specification());
            }
        }
    }

    let delegated_resource_read_allowed = !resource_tools_allowed
        && !restricted_project
        && !planner
        && !deadline_notice
        && !conversation_id.is_empty()
        && (session_role.is_coordination_role()
            || session_role == super::super::tools::SessionRole::TaskWorkerL2);
    let delegated_worker_storage_allowed = delegated_resource_read_allowed
        && session_role == super::super::tools::SessionRole::TaskWorkerL2
        && effective_charter.worker_grants.storage;
    let delegated_worker_compute_allowed = delegated_resource_read_allowed
        && session_role == super::super::tools::SessionRole::TaskWorkerL2
        && !worker_read_only
        && effective_charter.worker_grants.compute;
    #[cfg(unix)]
    let working_fact_scope = tofu_contracts::working_facts_records::attempt_tenant(
        &attempt_config,
        ctx.owner_user_id,
        conversation_id,
    )
    .filter(|_| {
        !restricted_project
            && !attended_checkpoint
            && !conversation_id.is_empty()
            && ProductionToolPort::permits_working_facts(&attempt_config)
    })
    .map(|tenant| tenant.map(str::to_owned));
    #[cfg(unix)]
    if working_fact_scope.is_some() {
        if let Some(specs) = attempt_config
            .entry("tools")
            .or_insert_with(|| json!([]))
            .as_array_mut()
        {
            super::super::tools::working_facts::project_specifications(specs);
        }
    }
    if let Some(binding) = coordinator_report.as_mut() {
        binding.accepts_files =
            storage_capabilities.coordinator_report_files && response_publication.is_some();
        if let Some(specs) = attempt_config
            .entry("tools")
            .or_insert_with(|| json!([]))
            .as_array_mut()
        {
            specs.push(
                super::super::tools::coordinator_report::specification(binding.accepts_files)
                    .clone(),
            );
            if binding.accepts_board_updates {
                specs.push(super::super::tools::coordinator_board::specification().clone());
            }
        }
    }
    #[cfg(unix)]
    let managed_file_history = response_publication.is_some()
        && !attended_checkpoint
        && attempt_config
            .get(tofu_contracts::coordinator_report::ATTEMPT_SCOPE)
            .is_none();
    if response_publication.is_some() {
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            specs.push(super::super::tools::response_documents::specification());
            #[cfg(unix)]
            if managed_file_history {
                specs.push(super::super::tools::file_effect_inspection::specification());
            }
        }
    }
    let colab_config = ctx.data_root.join("config");
    let colab_host = (((resource_tools_allowed
        && ProductionToolPort::permits_resource_execution(&attempt_config))
        || delegated_worker_compute_allowed)
        && tofu_resource_fabric::colab::has_client(&colab_config))
    .then(|| ctx.mcp_client.clone())
    .flatten();
    if resource_tools_allowed {
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            specs.retain(|tool| tool["function"]["name"] != "produce_research");
            if storage_capabilities.research_harvest {
                specs.push(super::super::tools::research_discovery::specification());
                specs.push(super::super::tools::research_workspace::specification());
                specs.push(super::super::tools::research_document::specification());
            }
            ProductionToolPort::advertise_resources(specs, colab_host.is_some());
        }
    } else if delegated_resource_read_allowed {
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            ProductionToolPort::advertise_delegated_resources(
                specs,
                delegated_worker_storage_allowed,
                colab_host.is_some(),
            );
        }
    }
    let download_allowed = cfg!(unix)
        && resource_tools_allowed
        && ProductionToolPort::permits_resource_execution(&attempt_config)
        && !attempt_config
            .get("disabledTools")
            .or_else(|| attempt_config.get("disabled_tools"))
            .and_then(Value::as_array)
            .is_some_and(|names| {
                names
                    .iter()
                    .any(|name| name == super::super::tools::resource_download::NAME)
            });
    if download_allowed {
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            super::super::tools::resource_download::advertise(specs);
        }
    }
    let worker_read_only_web_allowed = |name: &str| {
        !(session_role == super::super::tools::SessionRole::TaskWorkerL2 && worker_read_only)
            || super::super::tools::tool_role_policy::dag_worker_tool(name, false)
    };
    let web_search_enabled = !restricted_project
        && worker_read_only_web_allowed("web_search")
        && super::super::tools::web::search_enabled(&attempt_config);
    let fetch_enabled = !restricted_project
        && worker_read_only_web_allowed("web_fetch")
        && super::super::tools::surface::bool_toggle(
            &attempt_config,
            "fetchEnabled",
            "fetch_enabled",
            true,
        )
        && !attempt_config
            .get("disabledTools")
            .or_else(|| attempt_config.get("disabled_tools"))
            .and_then(Value::as_array)
            .is_some_and(|names| {
                names
                    .iter()
                    .any(|name| name == "web_fetch" || name == "fetch_url")
            });
    if !web_search_enabled {
        if let Some(specs) = attempt_config
            .get_mut("tools")
            .and_then(Value::as_array_mut)
        {
            specs.retain(|spec| !super::super::tools::web::is_search_spec(spec));
        }
    } else if ctx.mcp_client.is_some() || ctx.web_config.search_endpoint.is_some() {
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            super::super::tools::web::advertise_search(specs);
        }
    }
    if fetch_enabled && standard_turn_tools_allowed {
        let specs = attempt_config.entry("tools").or_insert_with(|| json!([]));
        if let Some(specs) = specs.as_array_mut() {
            super::super::tools::web::advertise_fetch(specs);
        }
    } else if let Some(specs) = attempt_config
        .get_mut("tools")
        .and_then(Value::as_array_mut)
    {
        specs.retain(|spec| {
            !matches!(
                spec["function"]["name"].as_str(),
                Some("web_fetch" | "fetch_url")
            )
        });
    }

    let browser = (!planner && !restricted_project)
        .then(|| {
            super::super::tools::browser::BrowserTools::for_turn(
                &ctx.browser,
                &Value::Object(attempt_config.clone()),
            )
        })
        .flatten();
    if let Some(browser) = &browser {
        let mut specs = attempt_config
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        browser.advertise(ctx.owner_user_id, &mut specs);
        if !specs.is_empty() {
            attempt_config.insert("tools".into(), Value::Array(specs));
        }
    }

    if let Some(worker) = &file_worker {
        attempt_config.insert("tools".into(), json!(worker.specs()));
    }
    let swarm_role_allowed = !restricted_project
        && !planner
        && !deadline_notice
        && !attended_checkpoint
        && !staged_automation_agent
        && file_worker.is_none()
        && consultation.is_none()
        && session_role != super::super::tools::SessionRole::Watchdog
        && (conversation_input_allowed
            || session_role.is_coordination_role()
            || session_role == super::super::tools::SessionRole::TaskWorkerL2);
    let swarm = if swarm_role_allowed {
        swarm_native::prepare(
            ctx,
            &attempt_config,
            &model,
            conversation_id,
            turn_id,
            attempt_id,
            &claim,
            Arc::clone(&routing_store),
            has_explicit_provider_base_url,
        )
    } else {
        None
    };
    if let Some(specs) = attempt_config
        .get_mut("tools")
        .and_then(Value::as_array_mut)
    {
        specs.retain(|spec| {
            !matches!(
                spec["function"]["name"].as_str(),
                Some(
                    swarm_native::TOOL | super::super::tools::swarm_archive::NAME | "manage_agents"
                )
            )
        });
        if swarm.is_some() {
            specs.push(swarm_native::specification());
            specs.push(super::super::tools::swarm_archive::specification());
            specs.push(super::super::tools::storage_tools::manage_agents_specification());
            if !specs.iter().any(|spec| spec["function"]["name"] == "poll") {
                specs.push(super::super::tools::command_background::poll_specification());
            }
        }
    } else if swarm.is_some() {
        attempt_config.insert(
            "tools".into(),
            json!([
                swarm_native::specification(),
                super::super::tools::swarm_archive::specification(),
                super::super::tools::storage_tools::manage_agents_specification(),
                super::super::tools::command_background::poll_specification()
            ]),
        );
    }

    let automation_mcp = match automation_budget {
        Some(budget) => {
            match automation::McpReadScope::load(ctx, &job, &attempt["config"], budget, &cancel) {
                Ok(scope) => scope,
                Err(detail) => {
                    settle_checkpoint_refusal(
                        ctx,
                        &identity,
                        &claim,
                        "automation_agent_mcp_unavailable",
                        &detail,
                    );
                    return;
                }
            }
        }
        None => None,
    };
    if let Some(scope) = &automation_mcp {
        attempt_config.insert("tools".into(), json!(scope.specs()));
    }
    let disabled_tools = super::super::tools::surface::disabled_tool_set(&attempt_config);
    let explicit_workspace_path = attempt_config
        .get("workspace")
        .or_else(|| attempt_config.get("projectPath"))
        .or_else(|| attempt_config.get("workingDir"))
        .or_else(|| attempt_config.get("working_dir"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let workspace_preview = response_publication
        .as_ref()
        .map(|publication| publication.path.clone())
        .or_else(|| explicit_workspace_path.clone())
        .unwrap_or_else(|| ctx.data_root.clone());
    let is_delegated_worker_workspace = explicit_workspace_path.is_some()
        && (session_role == super::super::tools::SessionRole::TaskWorkerL2
            || attempt_config.contains_key(
                super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY,
            )
            || conversation_id.starts_with("worker-"));
    if is_delegated_worker_workspace && !workspace_preview.is_dir() {
        match ensure_or_recreate_worker_workspace(&workspace_preview, &attempt_config) {
            Ok(WorkerWorkspaceStatus::Present) => {}
            Ok(WorkerWorkspaceStatus::Recreated) => {
                eprintln!(
                    "tofu-engine serve: event=workspace.recreated conv={conversation_id} attempt={attempt_id} workspace={}",
                    workspace_preview.display()
                );
            }
            Err(detail) => {
                eprintln!(
                    "tofu-engine serve: event=workspace.unavailable conv={conversation_id} attempt={attempt_id} workspace={} detail={detail}",
                    workspace_preview.display()
                );
                settle_attempt_refusal(
                    ctx,
                    &identity,
                    &claim,
                    "error",
                    "workspace_unavailable",
                    &detail,
                    "workspace_unavailable",
                );
                return;
            }
        }
    }
    let canonical_data_root = ctx
        .data_root
        .canonicalize()
        .unwrap_or_else(|_| ctx.data_root.clone());
    let is_external_project_path = |raw: &str| {
        if raw.is_empty() {
            return false;
        }
        let path = Path::new(raw);
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        !path.starts_with(&ctx.data_root) && !canonical.starts_with(&canonical_data_root)
    };
    let has_project_workspace = attempt_config
        .get("workspace")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
        || attempt_config
            .get("projectPath")
            .and_then(Value::as_str)
            .is_some_and(is_external_project_path);
    let has_git_workspace = workspace_preview.join(".git").exists();
    let is_ledger_cold_resume = has_resume_source
        || matches!(
            attempt["operation"].as_str(),
            Some("checkpoint_resume" | "continue")
        );
    let explicit_ledger_policy =
        attempt_config.contains_key("ledgerPolicy") || attempt_config.contains_key("ledger_policy");
    let working_view_candidate = consultation.is_none()
        && file_worker.is_none()
        && session_role == super::super::tools::SessionRole::Unspecified
        && !has_project_workspace
        && !explicit_ledger_policy
        && !crate::pyjson::truthy(attempt_config.get("transient"))
        && !crate::pyjson::truthy(attempt_config.get("autopilot"))
        && !crate::pyjson::truthy(attempt_config.get("goalRunId"))
        && !crate::pyjson::truthy(attempt_config.get("systemPrompt"))
        && !crate::pyjson::truthy(attempt_config.get("system_prompt"));
    let is_main_lane = preloaded_turn_ok
        .and_then(|t| t.get("laneId"))
        .and_then(Value::as_str)
        .unwrap_or("main")
        == "main";
    let configured_frame_id = attempt_config
        .get("frameId")
        .or_else(|| attempt_config.get("frame_id"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    // Non-main branch lanes share no append-only frame with main (`frame_id = 0`)
    // and reconstruct their exact branch lineage from canonical Turns.
    let ledger_operation_eligible = !matches!(
        attempt["operation"].as_str(),
        Some("regenerate" | "answer_guidance")
    ) && (is_main_lane || configured_frame_id > 0);
    let ledger_will_be_active = ledger_operation_eligible
        && !working_view_candidate
        && !conversation_id.is_empty()
        && consultation.is_none()
        && file_worker.is_none()
        && !planner
        && !staged_automation_agent
        && attempt_config
            .get("contextWindow")
            .or_else(|| attempt_config.get("context_window"))
            .and_then(Value::as_u64)
            .filter(|window| *window > 0)
            .is_none();
    let should_advertise_role_surface = standard_turn_tools_allowed
        && automation_mcp.is_none()
        && (!caller_supplied_tools
            || session_role != super::super::tools::SessionRole::Unspecified)
        && (session_role != super::super::tools::SessionRole::Unspecified
            || attempt_config.contains_key("_conversationExecutionIdentity")
            || has_project_workspace);
    let mut lifecycle_projection: Option<super::super::tools::surface::LifecycleSurfaceProjection> =
        None;
    let mut initial_disclosed_tools: Vec<String> = Vec::new();
    let mut pending_baseline_put: Option<(Value, String)> = None;

    if should_advertise_role_surface {
        let owner_mcp_tools = if session_role != super::super::tools::SessionRole::Unspecified {
            Vec::new()
        } else if prefetch_surface_state {
            prefetched_mcp_tools
        } else {
            ctx.mcp_client
                .as_ref()
                .map(|client| client.openai_tool_defs(ctx.owner_user_id))
                .unwrap_or_default()
        };
        let specs = attempt_config
            .remove("tools")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let surface_opts = super::super::tools::surface::ToolSurfaceOptions {
            role: session_role,
            config: &attempt_config,
            ledger_active: ledger_will_be_active,
            can_write_worker: !worker_read_only,
            has_git_workspace,
            conversation_input_allowed,
            has_project_workspace,
            mcp_tools: &owner_mcp_tools,
        };
        let (stored_baseline_row, stored_disclosure_row) = if prefetch_surface_state {
            (prefetched_baseline_row, prefetched_disclosure_row)
        } else if !conversation_id.is_empty() {
            let baseline_req = (
                "record.get".to_owned(),
                json!({"namespace": baseline_ns, "key": baseline_key})
                    .as_object()
                    .cloned(),
            );
            let disclosure_req = (
                "record.get".to_owned(),
                json!({"namespace": disclosure_ns, "key": baseline_key})
                    .as_object()
                    .cloned(),
            );
            let mut results = ctx
                .client
                .query_many(&[baseline_req, disclosure_req], None)
                .into_iter();
            let baseline_row = results.next().and_then(Result::ok).filter(|v| !v.is_null());
            let disclosure_row = results.next().and_then(Result::ok).filter(|v| !v.is_null());
            (baseline_row, disclosure_row)
        } else {
            (None, None)
        };
        let prev_baseline = stored_baseline_row
            .as_ref()
            .and_then(|row| row.get("value"))
            .or_else(|| attempt_config.get("_toolWireBaseline"));
        if let Some(arr) = stored_disclosure_row
            .as_ref()
            .and_then(|row| row.pointer("/value/names"))
            .and_then(Value::as_array)
        {
            initial_disclosed_tools = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        let compaction_epoch = attempt_config
            .get("_compactionEpoch")
            .or_else(|| attempt_config.get("compactionEpoch"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let surface_profile =
            super::super::tools::SurfaceProfile::resolve(session_role, &attempt_config);
        let tool_profile = super::super::tools::surface::ToolProfile::from_config(&attempt_config);
        // Never advertise coordinator reporting/board tools on attempts where
        // the Coordinator report binding was refused (e.g., attended Continue /
        // checkpoint_resume recovery turns, which never own the board).
        let excluded_tools: &[&str] = if coordinator_report.is_none() {
            &[
                super::super::tools::coordinator_report::NAME,
                super::super::tools::coordinator_board::NAME,
            ]
        } else {
            &[]
        };
        let projection = super::super::agent_runner::resolve_turn_tool_surface_filtered(
            specs,
            &surface_opts,
            tool_profile,
            surface_profile,
            response_publication.is_some(),
            ctx.owner_user_id,
            conversation_id,
            compaction_epoch,
            prev_baseline,
            &initial_disclosed_tools,
            excluded_tools,
        );
        // Only commit a durable `record.put` when the tool-wire baseline
        // actually changed (Turn 1, compaction epoch change, or tool surface
        // delta) — skipping a redundant synchronous WAL fsync on steady turns.
        if !conversation_id.is_empty() {
            let baseline_unchanged = stored_baseline_row
                .as_ref()
                .and_then(|r| r.get("value"))
                .is_some_and(|existing| existing == &projection.next_baseline);
            if !baseline_unchanged {
                let expected_ver = stored_baseline_row
                    .as_ref()
                    .and_then(|r| r.get("version"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let put_p = json!({
                    "namespace": baseline_ns,
                    "key": baseline_key,
                    "value": projection.next_baseline,
                    "expected_version": expected_ver,
                });
                let (put_p, cmd_id) = scoped_record_put_command_id(
                    "tool-baseline",
                    ctx.owner_user_id,
                    attempt_id,
                    put_p,
                );
                pending_baseline_put = Some((put_p, cmd_id));
            }
        }
        attempt_config.insert("tools".into(), Value::Array(projection.wire_tools.clone()));
        for (k, v) in &projection.wire_extras {
            attempt_config.insert(k.clone(), v.clone());
        }
        lifecycle_projection = Some(projection);
    } else if !disabled_tools.is_empty()
        || session_role != super::super::tools::SessionRole::Unspecified
    {
        if let Some(mut specs) = attempt_config
            .remove("tools")
            .and_then(|v| v.as_array().cloned())
        {
            super::super::tools::surface::apply_final_tool_filters(
                &mut specs,
                session_role,
                &attempt_config,
                &disabled_tools,
            );
            attempt_config.insert("tools".into(), Value::Array(specs));
        }
    }
    if cancel.reason().as_deref() == Some(attended_deadline::EXCEEDED) {
        settle_attempt_refusal(
            ctx,
            &identity,
            &claim,
            "error",
            "budget_exceeded",
            attended_deadline::EXCEEDED,
            attended_deadline::EXCEEDED,
        );
        return;
    }
    if let Some(limit) = tool_limit {
        if let Some(specs) = attempt_config
            .get_mut("tools")
            .and_then(Value::as_array_mut)
        {
            specs.retain(|spec| {
                limit > 0
                    && spec["function"]["name"]
                        .as_str()
                        .is_some_and(super::super::session::attended_tool_budget::advertises)
            });
        }
    }
    if planner {
        attempt_config.remove("tools");
    }
    let workspace_dir = response_publication
        .as_ref()
        .map(|publication| publication.path.clone())
        .or(explicit_workspace_path)
        .unwrap_or_else(|| ctx.data_root.clone());
    let mut extra_workspace_roots: Vec<PathBuf> = attempt_config
        .get("projectPaths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    let read_only_roots: Vec<PathBuf> = attempt_config
        .get("readOnlyPaths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    let t_surface_ms = surface_start.elapsed().as_millis() as u64;
    let provider_start = std::time::Instant::now();

    let discover_hooks_needed = has_project_workspace
        && standard_turn_tools_allowed
        && session_role != super::super::tools::SessionRole::Watchdog;
    let need_global_router_roots = session_role == super::super::tools::SessionRole::GlobalRouterL0;
    let (provider_result, discovered_declarative_hook, router_extra_roots) =
        std::thread::scope(|scope| {
            let provider_h = scope.spawn(|| {
                build_provider_with_routing_store_and_health(
                    ctx,
                    &attempt_config,
                    &model,
                    fallback_model.as_deref(),
                    conversation_id,
                    attempt_id,
                    Some(Arc::clone(&routing_store)),
                    prefetched_supply_health,
                )
            });
            let baseline_put_h = scope.spawn(|| {
                if let Some((put_p, cmd_id)) = pending_baseline_put.as_ref() {
                    let _ = ctx
                        .client
                        .command("record.put", put_p.as_object(), Some(cmd_id), None);
                }
            });
            let mcp_roots_h = scope.spawn(|| {
                let router_roots = if need_global_router_roots {
                    super::super::tools::coordination_runtime::owner_project_workspace_roots(
                        ctx.client.as_ref(),
                        &ctx.data_root,
                        ctx.owner_user_id,
                    )
                } else {
                    Vec::new()
                };
                if let Some(mcp_client) = ctx.mcp_client.as_ref() {
                    if !mcp_client.is_unspawned_without_enabled_servers(ctx.owner_user_id) {
                        let mut roots = vec![workspace_dir.clone()];
                        for extra in extra_workspace_roots.iter().chain(router_roots.iter()) {
                            if !roots.contains(extra) {
                                roots.push(extra.clone());
                            }
                        }
                        let _ = mcp_client.set_workspace_roots(ctx.owner_user_id, &roots);
                    }
                }
                router_roots
            });
            let hooks_h = scope.spawn(|| {
                discover_hooks_needed
                    .then(|| {
                        super::super::hooks_declarative::discover_turn_hooks(
                            &workspace_dir,
                            &attempt_config,
                            turn_tool_profile,
                        )
                    })
                    .flatten()
            });
            let _ = baseline_put_h.join();
            (
                provider_h
                    .join()
                    .unwrap_or_else(|_| Err("provider setup panicked".to_owned())),
                hooks_h.join().ok().flatten(),
                mcp_roots_h.join().unwrap_or_default(),
            )
        });
    for root in router_extra_roots {
        if !extra_workspace_roots
            .iter()
            .any(|existing| existing == &root)
        {
            extra_workspace_roots.push(root);
        }
    }
    let t_provider_ms = provider_start.elapsed().as_millis() as u64;
    let tools_setup_start = std::time::Instant::now();
    let (mut provider, route_context) = match provider_result {
        Ok(p) => p,
        Err(detail) => {
            eprintln!("tofu-engine serve: provider config failed for {attempt_id}: {detail}");
            if attended_checkpoint {
                settle_checkpoint_refusal(
                    ctx,
                    &identity,
                    &claim,
                    "provider_config_invalid",
                    &detail,
                );
                return;
            }
            settle_attempt_refusal(
                ctx,
                &identity,
                &claim,
                "error",
                "provider_config_invalid",
                &detail,
                "provider_config_invalid",
            );
            return;
        }
    };
    if let Some(ref sf) = route_context.startup_failover {
        eprintln!(
            "tofu-engine serve: startup route failover {} -> {} ({}) for {attempt_id}: {}",
            sf.from_model, sf.to_model, sf.to_provider, sf.reason
        );
        model = sf.to_model.clone();
        attempt_config.insert("model".into(), json!(sf.to_model));
    }
    if restricted_project {
        provider.retry.max_retries_per_endpoint = 0;
        provider.retry.max_total_attempts = 1;
        provider.lazy_fallback_routes = None;
        for targets in provider.routes.values_mut() {
            targets.retain(|target| target.protocol == Protocol::OpenAi);
        }
    }
    let consultation_provider = consultation
        .as_ref()
        .map(|admission| project_consultation::SingleCall::new(&provider, admission));
    let owned_attachment_provider = attachment_input::OwnedAttachmentProvider {
        provider: &provider,
        client: &ctx.client,
        owner: ctx.owner_user_id,
        data_root: &ctx.data_root,
    };
    let file_provider = file_worker
        .as_ref()
        .map(|worker| project_file_worker::FileProvider::new(&provider, worker));
    let agent_provider = automation_budget
        .map(|budget| automation::AgentProvider::new(&provider, budget, automation_mcp.as_ref()));
    let provider_port: &dyn ProviderPort =
        match (&consultation_provider, &file_provider, &agent_provider) {
            (Some(provider), _, _) => provider,
            (_, Some(provider), _) => provider,
            (_, _, Some(provider)) => provider,
            _ => &owned_attachment_provider,
        };
    let mut turn_web_cfg = ctx.web_config.clone();
    turn_web_cfg.search_enabled = web_search_enabled;
    if let Some(browser) = browser.as_ref() {
        turn_web_cfg.browser_reader = Some(Arc::new(
            super::super::tools::browser::ExtensionBrowserReader::new(browser.clone()),
        ));
    }
    if ProductionToolPort::permits_resource_execution(&attempt_config) {
        turn_web_cfg.home_resources = Some(super::super::tools::web::HomeResourceEndpoint {
            data_dir: ctx.data_root.clone(),
            owner: ctx.owner_user_id,
        });
    }
    if let Some(endpoint) = attempt_config
        .get("searchEndpoint")
        .or_else(|| attempt_config.get("search_endpoint"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        turn_web_cfg.search_endpoint = Some(endpoint.to_owned());
    }
    if let Some(provider_kind) = attempt_config
        .get("searchProvider")
        .or_else(|| attempt_config.get("search_provider"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        turn_web_cfg.search_provider = SearchProviderKind::parse(provider_kind);
    }
    if let Some(api_key) = attempt_config
        .get("searchApiKey")
        .or_else(|| attempt_config.get("search_api_key"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        turn_web_cfg.search_api_key = Some(api_key.to_owned());
    }
    if let Some(allow_private) = attempt_config
        .get("allowPrivateWebIps")
        .and_then(Value::as_bool)
    {
        turn_web_cfg.allow_private_ips = allow_private;
    }

    if !workspace_dir.is_dir() {
        let reason = std::fs::metadata(&workspace_dir)
            .map(|_| "not_a_directory".to_owned())
            .unwrap_or_else(|error| error.to_string());
        super::super::tool_diagnostics::emit_workspace_unavailable(
            ctx.owner_user_id,
            conversation_id,
            task_id,
            attempt_id,
            turn_id,
            &workspace_dir,
            &reason,
        );
    }
    let frame_id = attempt_config
        .get("frameId")
        .or_else(|| attempt_config.get("frame_id"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let media_config_dir = if ctx.data_root.join("config").is_dir() {
        ctx.data_root.join("config")
    } else {
        ctx.data_root.clone()
    };
    // Reuse the verified logical attempt tenant (`""` in personal mode,
    // matching `composition.rs` and `media_generations.rs`) instead of reading
    // unreserved `tenantId` / `tenant_id` keys from `attempt_config`.
    let media_tenant_id = attempt_tenant_id.clone().unwrap_or_default();
    let media_provider = super::super::tools::media_provider_exec::build_storage_media_provider(
        Arc::clone(&ctx.client),
        media_config_dir,
        Some(Arc::clone(&ctx.oauth_manager)),
        media_tenant_id,
        turn_web_cfg.clone(),
    );
    let primary_inference_profile = provider
        .routes
        .get(&model)
        .and_then(|targets| targets.first())
        .and_then(|target| target.inference_profile.as_ref());
    let read_vision_enabled = attempt_config
        .get("supportsVision")
        .or_else(|| attempt_config.get("supports_vision"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            super::super::provider_wire::model_supports_vision(&model, primary_inference_profile)
        });
    let mut tools = ProductionToolPort::new(
        workspace_dir,
        ctx.owner_user_id,
        task_id,
        Some(Arc::clone(&ctx.registry)),
        ctx.mcp_client.clone(),
    )
    .with_storage(Arc::clone(&ctx.client), conversation_id)
    .with_frame_id(frame_id)
    .with_web(turn_web_cfg)
    .with_media_provider(media_provider)
    .with_oauth_manager(Arc::clone(&ctx.oauth_manager))
    .with_circuit_breaker(Arc::clone(&ctx.circuit_breaker))
    .with_current_model(model.clone())
    .with_domain_cli(Arc::clone(&ctx.domain_cli))
    .with_session_role(session_role)
    .with_data_root(ctx.data_root.clone())
    .with_tenant_id(attempt_tenant_id)
    .with_disabled_tools(disabled_tools.clone())
    .with_workspace_roots(extra_workspace_roots, read_only_roots)
    .with_read_vision_enabled(read_vision_enabled);
    if let Some(ref wake) = ctx.channel_outbox_wake {
        tools = tools.with_channel_outbox_wake(Arc::clone(wake));
    }
    if let Some(ref proj) = lifecycle_projection {
        tools = tools.with_lifecycle_projection(proj, &initial_disclosed_tools);
    }
    if super::super::agent_runner::should_enforce_read_before_edit(
        session_role,
        has_project_workspace,
    ) {
        tools = tools.with_read_before_edit(true);
    }
    if session_role == super::super::tools::SessionRole::TaskWorkerL2 && worker_read_only {
        tools = tools.with_dag_read_only();
    }
    if session_role == super::super::tools::SessionRole::TaskWorkerL2 {
        if let (Some(dag_node_id), Some(dag_project_path)) = (
            attempt_config
                .get("dagNodeId")
                .or_else(|| attempt_config.get("dag_node_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            attempt_config
                .get("projectPath")
                .or_else(|| attempt_config.get("canonicalProjectPath"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            tools = tools.with_dag_pulse(EngineDagLeasePulse::start(
                Arc::clone(&ctx.client),
                ctx.owner_user_id as i64,
                dag_project_path.to_owned(),
                dag_node_id.to_owned(),
                conversation_id.to_owned(),
            ));
        }
    }
    #[cfg(unix)]
    if let Some(tenant) = working_fact_scope {
        tools = tools.with_working_file_sources(tenant, turn_id, attempt_id, claim.clone());
    }
    if swarm.is_some() {
        tools.tool_schemas.insert(
            swarm_native::TOOL.into(),
            swarm_native::specification()["function"]["parameters"].clone(),
        );
        tools.tool_schemas.insert(
            super::super::tools::swarm_archive::NAME.into(),
            super::super::tools::swarm_archive::specification()["function"]["parameters"].clone(),
        );
        tools.tool_schemas.insert(
            "manage_agents".into(),
            super::super::tools::storage_tools::manage_agents_specification()["function"]
                ["parameters"]
                .clone(),
        );
        tools.tool_schemas.entry("poll".into()).or_insert_with(|| {
            super::super::tools::command_background::poll_specification()["function"]["parameters"]
                .clone()
        });
    }
    let force_swarm_read_only =
        session_role == super::super::tools::SessionRole::TaskWorkerL2 && worker_read_only;
    tools.native_swarm = swarm.map(|port| {
        port.with_execution_context(tools.workspace.clone(), frame_id, swarm_cancel.clone())
            .with_force_read_only(force_swarm_read_only)
            .with_parent_fallback_routes(
                route_context.fallback_models.clone(),
                provider.lazy_fallback_routes.clone(),
            )
    });
    tools.swarm_sessions = Some(Arc::clone(&ctx.swarms));
    if let Some(scratch) = ctx.scratch.clone() {
        tools = tools.with_scratch(scratch);
    }
    if let Some(reason) = coordinator_binding_refusal {
        tools = tools.with_coordinator_binding_refusal(reason);
    }
    let is_coordinator_mailbox_eligible =
        coordinator_report.is_some() || session_role.is_coordination_role();
    if let Some(binding) = coordinator_report {
        tools = tools.with_coordinator_report(binding);
    }
    if computer_allowed && read_vision_enabled {
        tools = tools.with_computer_use();
    }
    if desktop.wait {
        tools = tools.with_device_wait(super::super::tools::device_wait::Binding {
            allow_selector: storage_capabilities.device_wait_selector,
            attempt: attempt_id.to_owned(),
            turn: turn_id.to_owned(),
            worker_claim: claim.to_json(),
        });
    }
    if timer_management_allowed {
        tools = tools.with_timer_management(Some(&attempt_config));
    }
    if timer_creation_allowed {
        tools = tools.with_timer_creation(super::super::tools::timer_create::Binding {
            attempt: attempt_id.to_owned(),
            turn: turn_id.to_owned(),
            worker_claim: claim.to_json(),
        });
    }
    let colab_execution_available = colab_host.is_some();
    if resource_tools_allowed {
        tools = tools.with_resource_tools();
        if storage_capabilities.research_harvest {
            tools = tools.with_research_discovery(&model);
        }
        if let Some(host) = colab_host {
            tools = tools.with_resource_execution(colab_config, host, Some(&attempt_config));
        }
    } else if delegated_resource_read_allowed {
        tools = tools.with_delegated_resource_tools(delegated_worker_storage_allowed);
        if let Some(host) = colab_host {
            tools = tools.with_resource_execution(colab_config, host, Some(&attempt_config));
        }
    }
    let surface_profile =
        super::super::tools::SurfaceProfile::resolve(session_role, &attempt_config);
    tools = tools.with_surface_profile(surface_profile);
    if let Some(publication) = response_publication {
        #[cfg(unix)]
        if managed_file_history {
            use super::super::tools::file_effect_inspection;
            tools.managed_file_write = Some(super::super::tools::managed_file_write::Binding {
                data_root: ctx.data_root.clone(),
                turn_id: turn_id.to_owned(),
                claim: claim.clone(),
            });
            tools.tool_schemas.insert(
                file_effect_inspection::NAME.into(),
                file_effect_inspection::specification()["function"]["parameters"].clone(),
            );
        }
        tools = tools.with_response_publication(publication);
    }
    tools.client_tools = client_tools;
    tools.attended_tool_limit = tool_limit;
    tools.browser = browser;
    if conversation_input_allowed && !conversation_id.is_empty() {
        tools = tools
            .with_command_stdin()
            .with_owner_command_background(
                &attempt_config,
                &ctx.data_root,
                attempt_id,
                Arc::clone(&ctx.shutdown),
            )
            .with_conversation_human_gates(Arc::clone(&ctx.human_gates), turn_id)
            .with_managed_owner_guidance(managed_owner_guidance);
    }
    if deadline_notice {
        attempt_config.insert("tools".into(), json!([]));
    }
    let _mcp_elicitation_guard = ctx.mcp_client.as_ref().and_then(|mcp_client| {
        (conversation_input_allowed && !conversation_id.is_empty()).then(|| {
            let gates = Arc::clone(&ctx.human_gates);
            let owner = ctx.owner_user_id;
            let conv_id = conversation_id.to_owned();
            let turn = turn_id.to_owned();
            let storage = Arc::clone(&ctx.client);
            let data_root = ctx.data_root.clone();
            let elicit_cancel = cancel.clone();
            mcp_client.bind_elicitation_handler(Arc::new(move |params| {
                ProductionToolPort::relay_mcp_elicitation_via_gate(
                    &gates,
                    owner,
                    Some(&storage),
                    Some(&conv_id),
                    Some(&turn),
                    Some(data_root.as_path()),
                    &params,
                    &elicit_cancel,
                )
            }))
        })
    });
    let mcp_live_tools = ctx.mcp_client.as_ref().map(|mcp_client| {
        super::super::tools::mcp::McpLiveCatalogToolPort::new(
            &tools,
            Arc::clone(mcp_client),
            ctx.owner_user_id,
        )
    });
    let no_tools = project_consultation::NoTools { planner };
    let tool_port: &dyn ToolPort = match (&file_worker, &automation_mcp) {
        _ if planner => &no_tools,
        (Some(worker), _) => worker,
        (None, Some(scope)) => scope,
        (None, None) if consultation.is_some() || staged_automation_agent || deadline_notice => {
            &no_tools
        }
        (None, None) => match &mcp_live_tools {
            Some(live) => live,
            None => &tools,
        },
    };
    let file_schemas = file_worker.as_ref().map(|worker| {
        worker
            .specs()
            .into_iter()
            .map(|spec| {
                let function = &spec["function"];
                (
                    function["name"]
                        .as_str()
                        .expect("file tool name")
                        .to_owned(),
                    function["parameters"].clone(),
                )
            })
            .collect::<HashMap<_, _>>()
    });

    let mut offloader = StorageArtifactOffloader::new(
        Arc::clone(&ctx.client),
        ctx.owner_user_id,
        conversation_id,
        task_id,
        attempt_id,
    );
    if let Some(resolver) = tools.lazy_scratch_dir_resolver() {
        offloader = offloader.with_lazy_scratch_dir(resolver);
    }
    let wake_sink = super::super::ports::NullEventSink;

    let max_output_tokens = provider
        .routes
        .values()
        .flatten()
        .map(|target| target.max_tokens)
        .max()
        .unwrap_or_else(|| super::super::agent_runner::default_turn_max_tokens(&attempt_config));
    let max_inline_tool_chars = attempt_config
        .get("maxInlineToolChars")
        .or_else(|| attempt_config.get("max_inline_tool_chars"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_MAX_INLINE_TOOL_CHARS);
    let configured_window = attempt_config
        .get("contextWindow")
        .or_else(|| attempt_config.get("context_window"))
        .and_then(Value::as_u64)
        .filter(|window| *window > 0);
    let context_window = match (configured_window, route_context.window) {
        (Some(configured), Some(capacity)) => Some(configured.min(capacity)),
        (configured, capacity) => configured.or(capacity),
    };
    let primary_provider_id = provider
        .routes
        .get(&model)
        .and_then(|targets| targets.first())
        .map(|target| target.provider_id.clone())
        .filter(|s| !s.is_empty());
    let tool_schema_tokens = estimate_tool_schemas_tokens(
        attempt_config
            .get("tools")
            .and_then(Value::as_array)
            .map(Vec::as_slice),
    );
    let context_budget = context_window.map(|window| {
        let mut cfg = ContextBudgetConfig::new(conversation_id, window, max_output_tokens)
            .with_model(model.clone(), primary_provider_id.clone());
        cfg.tool_schema_tokens = tool_schema_tokens;
        cfg.max_inline_tool_chars = max_inline_tool_chars;
        cfg.is_dispatch_coordinator = matches!(
            session_role,
            super::super::tools::SessionRole::GlobalRouterL0
                | super::super::tools::SessionRole::ProjectCoordinatorL1
        );
        cfg
    });

    let mut approval_tools: HashSet<String> = attempt_config
        .get("requireApprovalTools")
        .or_else(|| attempt_config.get("require_approval_tools"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if session_role == super::super::tools::SessionRole::Unspecified
        && conversation_input_allowed
        && attempt_config.get("autoApply") == Some(&Value::Bool(false))
    {
        for tool in [
            "write_file",
            "edit_file",
            "multi_edit",
            "delete_file",
            "move_file",
            "apply_patch",
            "run_command",
        ] {
            approval_tools.insert(tool.to_owned());
        }
    }
    let approval_gate = (!approval_tools.is_empty()).then(|| ResidentApprovalGate {
        require_tools: approval_tools,
        owner_user_id: ctx.owner_user_id,
        task_id: task_id.to_owned(),
        registry: Arc::clone(&ctx.registry),
        human_gates: Arc::clone(&ctx.human_gates),
    });

    let enable_streaming_tool_exec = attempt_config
        .get("streamingToolExec")
        .or_else(|| attempt_config.get("streaming_tool_exec"))
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let require_action_on_open_work = matches!(
        session_role,
        super::super::tools::SessionRole::AttendedCoordinator
            | super::super::tools::SessionRole::ProjectCoordinatorL1
            | super::super::tools::SessionRole::GlobalRouterL0
    );
    let turn_memory_enabled = super::super::tools::surface::bool_toggle(
        &attempt_config,
        "memoryEnabled",
        "memory_enabled",
        true,
    ) && session_role != super::super::tools::SessionRole::Watchdog;

    // The ledger is an append-only transcript: it cannot rewind to an edited
    // submitted Turn or clobber checkpoint-adopted guidance/tool rounds.
    let ledger_eligible = ledger_operation_eligible
        && !conversation_id.is_empty()
        && consultation.is_none()
        && file_worker.is_none()
        && !planner
        && !staged_automation_agent
        && configured_window.is_none();
    let ledger_runtime_handles = if ledger_eligible {
        let tool_tokens = tool_schema_tokens;
        let explicit_policy = attempt_config
            .get("ledgerPolicy")
            .or_else(|| attempt_config.get("ledger_policy"))
            .and_then(Value::as_str);
        let session_role_str = (session_role != super::super::tools::SessionRole::Unspecified)
            .then(|| session_role.as_str());
        let is_autopilot = require_action_on_open_work
            || attempt_config.get("autopilot").and_then(Value::as_bool) == Some(true)
            || attempt_config.get("goalRunId").is_some();
        let has_tools = attempt_config
            .get("tools")
            .and_then(Value::as_array)
            .is_none_or(|tools| !tools.is_empty());
        let ledger_cfg = LedgerStorageConfig::select_for_model(
            context_window,
            max_output_tokens,
            tool_tokens,
            explicit_policy,
            session_role_str,
            frame_id,
            is_autopilot,
            has_tools,
            Some(model.as_str()),
            primary_provider_id.as_deref(),
        );
        let ledger_port = StorageLedgerPort::new(Arc::clone(&ctx.client), ledger_cfg)
            .with_dispatch_coordinator(super::super::ledger_runtime::is_dispatch_coordinator_role(
                session_role_str,
            ));
        let shared_ledger_cfg = ledger_port.shared_config();
        let compaction_handle = ctx
            .build_compaction_summarizer(&attempt_config, &provider, &model, task_id)
            .map(|summarizer| {
                let handle = ctx.shared_compaction_pool().scoped_handle_shared_config(
                    summarizer,
                    None,
                    shared_ledger_cfg,
                );
                let allow_project_memory = require_action_on_open_work
                    || (session_role == super::super::tools::SessionRole::Unspecified
                        && turn_memory_enabled);
                if allow_project_memory && has_project_workspace && workspace_preview.is_dir() {
                    handle.with_project_memory(workspace_preview.clone())
                } else {
                    handle
                }
            });
        Some((ledger_port, compaction_handle))
    } else {
        None
    };

    let turn_shadow_checkpoint_hook = if has_project_workspace && tools.workspace.is_dir() {
        let checkpoint_service =
            super::super::tools::checkpoint_git::ShadowGitCheckpointService::with_edit_mutex(
                Some(ctx.data_root.clone()),
                Arc::clone(&tools.file_mutex),
            );
        Some(Arc::new(
            super::super::tools::checkpoint_git::TurnShadowCheckpointHook::new(
                tools.workspace.clone(),
                checkpoint_service,
                turn_id.to_owned(),
            ),
        ))
    } else {
        None
    };

    let mut runtime_hooks: Vec<Arc<dyn super::super::ports::HarnessHook>> = Vec::new();
    if let Some(ref hook) = turn_shadow_checkpoint_hook {
        runtime_hooks.push(Arc::clone(hook) as Arc<dyn super::super::ports::HarnessHook>);
    }
    if let Some(hook) = discovered_declarative_hook {
        runtime_hooks.push(hook as Arc<dyn super::super::ports::HarnessHook>);
    }

    let healthy_providers_probe = |candidate_model: &str| -> Vec<String> {
        provider.healthy_providers_for_model(candidate_model)
    };
    let quiesce_registry = Arc::clone(&ctx.registry);
    let is_quiescing_probe = move || quiesce_registry.is_quiescing();
    let boundary_registry = Arc::clone(&ctx.registry);
    let boundary_task_id = task_id.to_owned();
    let boundary_attempt_id = attempt_id.to_owned();
    let on_resumable_boundary = move || {
        let _ = boundary_registry.mark_resumable_boundary(&boundary_task_id, &boundary_attempt_id);
    };
    let runtime_opts = RuntimeOptions {
        context_budget,
        scheduled_summary: None,
        artifact_offloader: Some(&offloader),
        enable_tool_input_repair: true,
        tool_schemas: file_schemas
            .as_ref()
            .or_else(|| consultation.is_none().then_some(&tools.tool_schemas)),
        enable_streaming_tool_exec,
        emit_round_usage: true,
        approval_gate: approval_gate.as_ref().map(|g| g as &dyn ApprovalGatePort),
        ledger: None,
        require_action_on_open_work,
        omit_trace_history: true,
        fallback_models: route_context.fallback_models,
        fallback_disabled,
        fallback_429_max_override,
        model_providers: route_context.model_providers,
        model_capabilities: route_context.model_capabilities,
        model_context_windows: route_context.model_context_windows,
        model_reasoning_supported: route_context.model_reasoning_supported,
        request_wants_reasoning: route_context.reasoning_active,
        supply_authority: Some(ctx.circuit_breaker.authority()),
        startup_fallback_event: route_context.startup_failover.as_ref().map(|sf| {
            tofu_contracts::generated_events_v1::ModelFallbackEvent {
                fallback_model: sf.to_model.clone(),
                fallback_from: sf.from_model.clone(),
                fallback_kind: "not_found".to_owned(),
                fallback_reason: sf.reason.clone(),
                from_provider: None,
                to_provider: (!sf.to_provider.is_empty()).then(|| sf.to_provider.clone()),
                failure_class: Some("model_unsupported".to_owned()),
                reset_at_ms: None,
                emitted_at: None,
                execution_at_ms: None,
                execution_origin_at_ms: None,
                execution_clock_id: None,
                task_id: None,
                conversation_id: None,
                attempt_id: None,
                request_id: None,
                seq: None,
                flow_projection: None,
                turn_role: None,
                emits: None,
                vu_msg_id: None,
                autopilot_run_id: None,
            }
        }),
        healthy_providers_for_model: Some(&healthy_providers_probe),
        hooks: runtime_hooks,
        resumed_committed_thinking: String::new(),
        is_quiescing: Some(&is_quiescing_probe),
        on_resumable_boundary: Some(&on_resumable_boundary),
        initial_background_receipts: Vec::new(),
        conversation_id: conversation_id.to_owned(),
        initial_event_seq: external_failover_handoff
            .as_ref()
            .map_or(0, |handoff| handoff.next_seq),
        initial_round_offset: external_failover_handoff
            .as_ref()
            .map_or(0, |handoff| handoff.completed_rounds),
        initial_tool_round_num: external_failover_handoff
            .as_ref()
            .map_or(0, |handoff| handoff.next_tool_round_num),
        precompiled_ledger_view: None,
        prior_turn_tool_count: None,
    };

    let pause_cancel = cancel.clone();
    let pause_registry = Arc::clone(&ctx.registry);
    let pause_authority = ctx.circuit_breaker.authority();
    let pause = move |seconds: f64| {
        if seconds <= 0.0 || pause_cancel.is_cancelled() || pause_registry.is_quiescing() {
            return;
        }
        let gen = pause_authority.generation();
        let deadline_ms = pause_authority
            .now_ms()
            .saturating_add((seconds * 1000.0).ceil() as u64);
        let _ = pause_authority.wait_for_change_or_deadline(gen, deadline_ms, || {
            pause_cancel.is_cancelled() || pause_registry.is_quiescing()
        });
    };

    let adopted_checkpoint = if attended_checkpoint {
        prepared_checkpoint
    } else if !should_adopt_unattended_checkpoint(&attempt, has_resume_source) {
        // Regenerate (and initial generate) rebuild from the Turn's parent
        // input; they never adopt a source checkpoint. Storage only strips
        // `_resumeSource` for attended regenerate, so unattended regenerate
        // successors still carry `_resumeSource` and must bypass adoption.
        None
    } else {
        Some(load_adopted_checkpoint(
            &ctx.client,
            &identity,
            &claim,
            &attempt_config,
        ))
    };
    let mut scheduled_retirement = None;
    let mut distill_start_non_system: Option<usize> = None;
    let outcome: Result<SessionOutcome, (String, String)> = if let Some(adopted) =
        adopted_checkpoint
    {
        match adopted {
            Err(err) => Err(err),
            Ok(adopted) => {
                let mut initial_rounds = adopted.adopted_tool_rounds;
                initial_rounds.extend(adopted.guidance.into_iter().map(|guidance| guidance.round));
                let proj_provider_id = attempt_config
                    .get("preferredProviderId")
                    .or_else(|| attempt_config.get("providerId"))
                    .or_else(|| attempt_config.get("provider_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let proj_thinking_depth = attempt_config
                    .get("thinkingDepth")
                    .and_then(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .or_else(|| v.as_i64().map(|n| n.to_string()))
                    })
                    .filter(|s| !s.trim().is_empty());
                let effective_resumed_usage = if attended_checkpoint {
                    resumed_usage
                } else {
                    adopted.prior_usage
                };
                let projection = Arc::new(
                    LiveProjection::new(
                        adopted.projection_revision,
                        1,
                        adopted.committed_content.clone(),
                        if attended_checkpoint {
                            String::new()
                        } else {
                            adopted.committed_thinking.clone()
                        },
                        initial_rounds,
                    )
                    .with_timing_origin(
                        attempt_created_at_ms,
                        attempt_started_at_ms,
                        attempt_started_instant,
                    )
                    .with_recovered_timing_history(adopted.prior_timing)
                    .with_turn_metadata(Some(model.clone()), proj_provider_id, proj_thinking_depth)
                    .with_bounded_execution(limits.is_some())
                    .with_recovery_history(effective_resumed_usage, adopted.rolled_back)
                    .with_initial_background_command_injects(adopted.bg_command_injects)
                    .with_recovered_fallback_and_activity(
                        adopted.prior_fallback_from,
                        adopted.prior_fallback_model,
                        adopted.prior_fallback_kind,
                        adopted.prior_fallback_reason,
                        adopted.prior_activity_timeline,
                    ),
                );
                match StorageV2DurableStore::new(
                    Arc::clone(&ctx.client),
                    identity.clone(),
                    CheckpointArchive {
                        archive_id: format!("ckpt-{attempt_id}"),
                        created_at_ms: now_unix_ms(),
                    },
                    projection,
                    Arc::new(StorageQueueSteerRequeue::new(
                        Arc::clone(&ctx.client),
                        Value::Object(attempt_config.clone()),
                    )),
                ) {
                    Err(err) => Err((err.code, err.message)),
                    Ok(base_store) => {
                        let allow_bg_receipts = !planner
                            && !restricted_project
                            && consultation.is_none()
                            && file_worker.is_none()
                            && !staged_automation_agent;
                        let fenced = base_store.with_publication_fence(claim.to_json(), None);
                        let fenced = if allow_bg_receipts {
                            fenced.with_background_receipt_delivery(Some(ctx.data_root.clone()))
                        } else {
                            fenced
                        };
                        let store = ResidentDurableStore::new(
                            fenced,
                            Arc::clone(&ctx.registry),
                            task_id.to_owned(),
                        );
                        // Adoption proved each cut effect's outcome unknown; record
                        // it durably (and put its non-retryable receipt in the
                        // resumed transcript) before the successor's first model
                        // round could silently forget the question.
                        let mut resumed_messages = adopted.messages;
                        let settled = super::super::recovery::settle_interrupted_effects(
                            &store,
                            &adopted.interrupted_effects,
                            i64::try_from(adopted.tool_round_count).unwrap_or(i64::MAX - 1) + 1,
                            &mut resumed_messages,
                        );
                        match settled {
                            Err(err) => Err((err.code.as_str().to_owned(), err.detail)),
                            Ok(()) => {
                                let session_cfg = SessionConfig {
                                    task_id: task_id.to_owned(),
                                    attempt_id: attempt_id.to_owned(),
                                    turn_id: turn_id.to_owned(),
                                    owner_user_id: ctx.owner_user_id,
                                    primary_model: model.clone(),
                                    fallback_model,
                                    resumed_accepted_model: Some(model),
                                    auto_turn_retry_max,
                                };
                                let adopted_runtime_opts = RuntimeOptions {
                                    ledger: ledger_runtime_handles.as_ref().map(
                                        |(port, worker)| LedgerBinding {
                                            port,
                                            worker: worker.as_deref().map(|w| {
                                                w as &dyn super::super::ports::CompactionWorkerPort
                                            }),
                                            conversation_id: conversation_id.to_owned(),
                                            frame_id,
                                            append_initial: false,
                                            cold_resume: true,
                                        },
                                    ),
                                    resumed_committed_thinking: if attended_checkpoint {
                                        String::new()
                                    } else {
                                        adopted.committed_thinking.clone()
                                    },
                                    prior_turn_tool_count: Some(adopted.prior_turn_tool_count),
                                    ..runtime_opts
                                };
                                distill_start_non_system =
                                    last_non_meta_user_non_system_index(&resumed_messages);
                                let mut outcome = run_with_runtime(
                                    &session_cfg,
                                    resumed_messages,
                                    adopted.committed_content,
                                    &Ports {
                                        provider: provider_port,
                                        tools: tool_port,
                                        store: &store,
                                        sink: &wake_sink,
                                        redactor: ctx.redactor.as_ref(),
                                        pause: &pause,
                                    },
                                    &adopted_runtime_opts,
                                    &cancel,
                                );
                                if !outcome.terminal_committed && outcome.pending_terminal.is_some()
                                {
                                    let _ = super::super::session::retry_terminal(
                                        &mut outcome,
                                        &store,
                                        &wake_sink,
                                    );
                                }
                                Ok(outcome)
                            }
                        }
                    }
                }
            }
        }
    } else {
        match preloaded_turn {
            Err(err) => Err((err.code, err.message)),
            Ok(turn) => {
                let base_revision = turn
                    .get("projectionRevision")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                // The paired input Turn (`parentTurnId`) owns the owner request;
                // never offer this assistant reply Turn's own id as source_turn_id.
                // Reuse the parent Turn already prefetched in Group A (zero RPC).
                let owner_request = matches!(
                    session_role,
                    super::super::tools::SessionRole::GlobalRouterL0
                        | super::super::tools::SessionRole::AttendedCoordinator
                        | super::super::tools::SessionRole::ProjectCoordinatorL1
                )
                .then(|| {
                    super::super::storage_v2::coordination_owner_source(
                        &turn,
                        prefetched_parent_turn.as_ref(),
                        ctx.owner_user_id,
                    )
                })
                .flatten();
                let memory_enabled = super::super::tools::surface::bool_toggle(
                    &attempt_config,
                    "memoryEnabled",
                    "memory_enabled",
                    true,
                ) && session_role
                    != super::super::tools::SessionRole::Watchdog;
                let workspace_opt = has_project_workspace.then_some(workspace_preview.as_path());
                let need_stable_ctx = !planner
                    && !restricted_project
                    && consultation.is_none()
                    && file_worker.is_none()
                    && !staged_automation_agent
                    && session_role != super::super::tools::SessionRole::Watchdog;
                let need_res_ctx =
                    (resource_tools_allowed || delegated_resource_read_allowed) && need_stable_ctx;
                let need_tail_ctx = !planner
                    && !restricted_project
                    && consultation.is_none()
                    && file_worker.is_none()
                    && !staged_automation_agent;
                // Extract plain submitted user text from Group A's prefetched parent
                // Turn so Layer-4 hybrid recall + skills + STATE.md run concurrently
                // with history / ledger loading inside Group B instead of serially
                // after it. Covers both `human` and `virtual_user` inputs (skipping
                // background-wake turns whose appended receipt alters `last_user_text`).
                let prefetched_plain_user_text: Option<String> = need_tail_ctx
                    .then(|| {
                        let parent = prefetched_parent_turn.as_ref()?;
                        let actor = parent.get("actor").and_then(Value::as_str);
                        if !matches!(actor, Some("human") | Some("virtual_user")) {
                            return None;
                        }
                        if parent.get("kind").and_then(Value::as_str) == Some("plan_execution") {
                            return None;
                        }
                        let proj = parent.get("projection").and_then(Value::as_object)?;
                        if proj.get("turnIntent").is_some_and(Value::is_object)
                            || proj.get("replyQuotes").is_some_and(|v| !v.is_null())
                            || proj.get("wakeEvent").is_some_and(|v| !v.is_null())
                            || proj
                                .get("convRefs")
                                .and_then(Value::as_array)
                                .is_some_and(|a| !a.is_empty())
                        {
                            return None;
                        }
                        let content = proj.get("content").and_then(Value::as_str)?;
                        (!content.trim().is_empty()).then(|| content.to_owned())
                    })
                    .flatten();
                // When Group A already found the frozen Layer-1 snapshot (Turn 2+),
                // skip reading Turn-1 static files (`INDEX.md`, `RULES.md`, skills)
                // and skip all 5 `resource_context` storage RPCs in Group B.
                let layer1_snapshot_hit = prefetched_layer1_snapshot
                    .as_ref()
                    .is_some_and(Option::is_some);
                let compute_stable_ctx = need_stable_ctx && !layer1_snapshot_hit;
                let compute_res_ctx = need_res_ctx && !layer1_snapshot_hit;
                let t_tools_setup_ms = tools_setup_start.elapsed().as_millis() as u64;
                let group_b_start = std::time::Instant::now();

                // Group B parallel context wave: compile ledger + O(1) trailing user
                // hydration (or working view / full history load when unpopulated),
                // bootstrap coordinator memory + stable Layer-1 context (Turn 1 only),
                // resource atlas (Turn 1 only, reusing the Turn's cached model-routing
                // authority), Layer-4 memory & skill recall, watchdog advisories, and
                // coordinator mailbox.
                let (
                    ((working_view, messages), wake_receipts, precompiled_ledger_view),
                    stable_ctx_opt,
                    res_ctx_opt,
                    prefetched_tail_injection,
                    wd_advisory_opt,
                    mailbox_blocks,
                ) = std::thread::scope(|scope| {
                    let msg_h = scope.spawn(|| {
                        // Plain text-only non-project conversations (and non-ledger
                        // backends/fallbacks) attempt `WorkingView::read` so scheduled
                        // compaction and compressed working-view continuations stay
                        // live; when `WorkingView::read` declines, `use_ledger` below
                        // activates the unified `turn.ledger.*` context ledger.
                        let working_view = if (working_view_candidate || !ledger_eligible)
                            && consultation.is_none()
                            && file_worker.is_none()
                        {
                            working_view::WorkingView::read(
                                &ctx.client,
                                &identity,
                                &attempt,
                                &turn,
                                &attempt_config,
                                &model,
                            )
                        } else {
                            None
                        };
                        if let Some((view_scope, view)) = working_view {
                            ((Some(view_scope), Ok(view)), Vec::new(), None)
                        } else if let Some(admission) = &consultation {
                            (
                                (None, Ok(vec![Message::text(Role::User, admission.brief)])),
                                Vec::new(),
                                None,
                            )
                        } else if let Some(worker) = &file_worker {
                            (
                                (None, Ok(vec![Message::text(Role::User, worker.brief())])),
                                Vec::new(),
                                None,
                            )
                        } else {
                            let mut wake_receipts: Vec<
                                super::super::tools::command_background_wake::BackgroundReceipt,
                            > = Vec::new();
                            let mut precompiled_view: Option<
                                super::super::ports::CompiledRoundContext,
                            > = None;
                            // O(1) ledger-backed startup:
                            // 1) Brand-new Turn 1 (`parent.ordinal == 0` and no
                            //    `parentTurnId`) hydrates directly from Group A's
                            //    prefetched parent turn with zero `turn.context.read` RPCs.
                            // 2) Turn 2+ compiles the active bounded ledger view once
                            //    in Group B (overlapping with recall/watchdog/mailbox)
                            //    and hydrates only the trailing submitted user turn(s)
                            //    instead of paginating hundreds/thousands of archived
                            //    turns via `turn.context.read` only to discard them.
                            let fast_loaded: Option<Result<Vec<Message>, String>> =
                                if ledger_eligible
                                    && !is_ledger_cold_resume
                                    && attempt_config.get("messages").is_none_or(|v| !v.is_array())
                                {
                                    let parent_is_turn0 =
                                        prefetched_parent_turn.as_ref().is_some_and(|p| {
                                            p.get("ordinal").and_then(Value::as_u64) == Some(0)
                                                && p.get("parentTurnId")
                                                    .and_then(Value::as_str)
                                                    .is_none_or(str::is_empty)
                                                && p.get("kind").and_then(Value::as_str)
                                                    != Some("plan_execution")
                                        });
                                    let prepend_cfg_system = |msgs: &mut Vec<Message>| {
                                        if let Some(system) = attempt_config
                                            .get("systemPrompt")
                                            .or_else(|| attempt_config.get("system_prompt"))
                                            .and_then(Value::as_str)
                                            .filter(|s| !s.is_empty())
                                        {
                                            msgs.insert(0, Message::text(Role::System, system));
                                        }
                                    };
                                    if parent_is_turn0 {
                                        match super::bootstrap_turn::load_trailing_user_messages_from_parent(
                                            &ctx.client,
                                            ctx.owner_user_id,
                                            conversation_id,
                                            &turn,
                                            &attempt_config,
                                            prefetched_parent_turn.as_ref(),
                                        ) {
                                            Ok(Some(mut msgs)) => {
                                                prepend_cfg_system(&mut msgs);
                                                Some(Ok(msgs))
                                            }
                                            Ok(None) => None,
                                            Err(err) => Some(Err(err)),
                                        }
                                    } else if let Some((ledger_port, _)) =
                                        ledger_runtime_handles.as_ref()
                                    {
                                        let frame = super::super::ports::LedgerFrame {
                                            owner_user_id: ctx.owner_user_id,
                                            conversation_id: conversation_id.to_owned(),
                                            frame_id,
                                        };
                                        match super::super::ports::ContextLedgerPort::compile_round_context_with_watermark(
                                            ledger_port,
                                            &frame,
                                            "",
                                        ) {
                                            Ok(compiled) => {
                                                let ledger_empty = compiled.messages.iter().all(|m| {
                                                    m.get("kind").and_then(Value::as_str)
                                                        == Some("system")
                                                        || m.get("is_meta").and_then(Value::as_bool)
                                                            == Some(true)
                                                });
                                                if ledger_empty {
                                                    None
                                                } else {
                                                    let compiled_tail_is_user = compiled
                                                        .messages
                                                        .iter()
                                                        .rev()
                                                        .find(|m| {
                                                            m.get("kind").and_then(Value::as_str)
                                                                != Some("system")
                                                                && m.get("is_meta")
                                                                    .and_then(Value::as_bool)
                                                                    != Some(true)
                                                        })
                                                        .is_some_and(|m| {
                                                            m.get("kind").and_then(Value::as_str)
                                                                == Some("user")
                                                        });
                                                    match super::bootstrap_turn::load_trailing_user_messages_from_parent(
                                                        &ctx.client,
                                                        ctx.owner_user_id,
                                                        conversation_id,
                                                        &turn,
                                                        &attempt_config,
                                                        prefetched_parent_turn.as_ref(),
                                                    ) {
                                                        Ok(Some(mut trailing)) => {
                                                            let mut history_msgs = super::super::session::non_system_messages_from_compiled_view(&compiled.messages);
                                                            // If the compiled ledger ended with
                                                            // user turn(s) (e.g. after an empty
                                                            // assistant failure), strip the prefix
                                                            // already present in `history_msgs`.
                                                            if compiled_tail_is_user
                                                                && trailing.len() > 1
                                                            {
                                                                let existing_tail_users: Vec<&str> =
                                                                    history_msgs
                                                                        .iter()
                                                                        .rev()
                                                                        .take_while(|m| {
                                                                            m.role == Role::User
                                                                        })
                                                                        .filter(|m| !m.is_meta)
                                                                        .map(|m| m.content.as_str())
                                                                        .collect::<Vec<_>>()
                                                                        .into_iter()
                                                                        .rev()
                                                                        .collect();
                                                                if !existing_tail_users.is_empty() {
                                                                    let mut matched = 0usize;
                                                                    let mut drop_through = 0usize;
                                                                    for (idx, msg) in
                                                                        trailing.iter().enumerate()
                                                                    {
                                                                        if msg.is_meta {
                                                                            continue;
                                                                        }
                                                                        if matched
                                                                            < existing_tail_users
                                                                                .len()
                                                                            && msg.content
                                                                                == existing_tail_users
                                                                                    [matched]
                                                                        {
                                                                            matched += 1;
                                                                            drop_through = idx + 1;
                                                                        } else {
                                                                            break;
                                                                        }
                                                                    }
                                                                    if matched
                                                                        == existing_tail_users.len()
                                                                        && drop_through
                                                                            < trailing.len()
                                                                    {
                                                                        trailing
                                                                            .drain(..drop_through);
                                                                    }
                                                                }
                                                            }
                                                            history_msgs.extend(trailing);
                                                            prepend_cfg_system(&mut history_msgs);
                                                            precompiled_view = Some(compiled);
                                                            Some(Ok(history_msgs))
                                                        }
                                                        Ok(None) => None,
                                                        Err(err) => Some(Err(err)),
                                                    }
                                                }
                                            }
                                            Err(_) => None,
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };
                            let loaded = fast_loaded
                                .unwrap_or_else(|| {
                                    load_initial_messages(
                                        &ctx.client,
                                        ctx.owner_user_id,
                                        conversation_id,
                                        &turn,
                                        &attempt_config,
                                    )
                                })
                                .and_then(|mut messages| {
                                    #[cfg(target_os = "linux")]
                                    {
                                        wake_receipts =
                                            super::super::tools::command_background_wake::add_receipt_messages(
                                                &ctx.client,
                                                conversation_id,
                                                &attempt,
                                                &attempt_config,
                                                &mut messages,
                                            )
                                            .map_err(|error| error.message)?;
                                    }
                                    Ok(messages)
                                });
                            ((None, loaded), wake_receipts, precompiled_view)
                        }
                    });
                    let stable_h = scope.spawn(|| {
                        if need_stable_ctx && require_action_on_open_work {
                            if let Some(ws) = workspace_opt {
                                super::super::ledger_runtime::bootstrap_online_coordinator_memory(
                                    &ctx.client,
                                    ctx.owner_user_id,
                                    conversation_id,
                                    frame_id,
                                    ws,
                                );
                            }
                        }
                        compute_stable_ctx
                            .then(|| {
                                super::super::memory_index::build_stable_turn1_context(
                                    Some(&ctx.data_root),
                                    workspace_opt,
                                    ctx.owner_user_id,
                                )
                            })
                            .flatten()
                    });
                    let res_h = scope.spawn(|| {
                        compute_res_ctx
                            .then(|| {
                                super::resource_context::build_system_context_with_authority(
                                    &ctx.client,
                                    &ctx.data_root,
                                    ctx.owner_user_id,
                                    colab_execution_available,
                                    session_role,
                                    &effective_charter,
                                    route_context.model_routing_authority.as_ref(),
                                )
                            })
                            .flatten()
                    });
                    let tail_recall_h = scope.spawn(|| {
                        if let Some(user_text) = prefetched_plain_user_text.as_deref() {
                            Some(
                                super::super::memory_index::build_turn_tail_injection_with_memories(
                                    Some(&ctx.client),
                                    Some(&ctx.data_root),
                                    workspace_opt,
                                    ctx.owner_user_id,
                                    user_text,
                                    memory_enabled,
                                    None,
                                ),
                            )
                        } else {
                            if need_tail_ctx && memory_enabled {
                                // One-time legacy `.md` import only (no full `record.list`);
                                // per-turn retrieval runs directly against `hybrid_index.search`.
                                super::super::memory_index::ensure_legacy_memories_imported(
                                    &ctx.client,
                                    Some(&ctx.data_root),
                                    ctx.owner_user_id,
                                );
                            }
                            None
                        }
                    });
                    let wd_h = scope.spawn(|| {
                        need_tail_ctx
                            .then(|| {
                                super::super::tools::router_channel_watchdog::drain_pending_watchdog_messages(
                                    &ctx.client,
                                    ctx.owner_user_id,
                                    conversation_id,
                                )
                            })
                            .flatten()
                    });
                    let mbox_h = scope.spawn(|| {
                        let mut blocks = Vec::new();
                        if need_tail_ctx && is_coordinator_mailbox_eligible {
                            if !conversation_id.is_empty() {
                                if let Ok(drained_inbox) =
                                    super::super::tools::lead_inbox::drain_lead_inbox_for_turn(
                                        &ctx.client,
                                        ctx.owner_user_id as i64,
                                        conversation_id,
                                        turn_id,
                                    )
                                {
                                    let digest =
                                        tofu_contracts::lead_inbox::format_lead_inbox_digest(
                                            &drained_inbox,
                                        );
                                    if !digest.is_empty() {
                                        blocks.push(digest);
                                    }
                                }
                            }
                            if let Some(ws) = workspace_opt.and_then(|p| p.to_str()) {
                                blocks.extend(
                                    super::super::tools::coordination_runtime::drain_pending_project_mailbox(
                                        &ctx.client,
                                        ctx.owner_user_id,
                                        ws,
                                        conversation_id,
                                    ),
                                );
                            }
                        }
                        blocks
                    });
                    (
                        msg_h.join().unwrap_or_else(|_| {
                            (
                                (None, Err("initial message load panicked".into())),
                                Vec::new(),
                                None,
                            )
                        }),
                        stable_h.join().ok().flatten(),
                        res_h.join().ok().flatten(),
                        tail_recall_h.join().ok().flatten(),
                        wd_h.join().ok().flatten(),
                        mbox_h.join().unwrap_or_default(),
                    )
                });
                let t_group_b_ms = group_b_start.elapsed().as_millis() as u64;
                let layer1_l4_start = std::time::Instant::now();
                match messages {
                    Err(detail) => Err(("invalid_turn_input".to_owned(), detail)),
                    Ok(mut messages) => {
                        if planner {
                            let end = messages
                                .iter()
                                .take_while(|message| message.role == Role::System)
                                .count();
                            messages.insert(end, Message::text(Role::System, concat!(
                                "Draft a plan using the supplied conversation context. ",
                                "Only text is available. Do not call tools or perform the work. ",
                                "When the plan is ready, finish with one complete <proposed_plan> block ",
                                "containing the summary, key changes, test plan, and open questions. ",
                                "The user accepts and starts execution in a separate action."
                            )));
                        }
                        if let Some(material) = automation_skill_material {
                            let end = messages
                                .iter()
                                .take_while(|message| message.role == Role::System)
                                .count();
                            messages.insert(end, material);
                        }
                        let compose_layer1 = !planner
                            && !restricted_project
                            && consultation.is_none()
                            && file_worker.is_none()
                            && !staged_automation_agent;
                        let last_user_text = need_tail_ctx
                            .then(|| {
                                messages
                                    .iter()
                                    .rev()
                                    .find(|m| m.role == Role::User && !m.is_meta)
                                    .map(|m| m.content.clone())
                            })
                            .flatten();
                        let precomputed_tail_for_l4 = if last_user_text.is_some()
                            && last_user_text == prefetched_plain_user_text
                        {
                            prefetched_tail_injection
                        } else {
                            None
                        };
                        // Overlap Layer-1 snapshot assembly/freeze (`record.put` on Turn 1)
                        // with Layer-4 turn-tail assembly (reusing Group B's parallel
                        // recall when user text matches).
                        let (
                            composed_layer1,
                            layer4_note_msg,
                            fallback_static_ctx,
                            fallback_res_ctx,
                        ) = std::thread::scope(|scope| {
                            let l4_h = scope.spawn(|| {
                                need_tail_ctx
                                    .then(|| {
                                        super::super::agent_runner::assemble_layer4_turn_context_with_tail(
                                            super::super::agent_runner::Layer4TailInput {
                                                storage_client: Some(&ctx.client),
                                                data_root: Some(&ctx.data_root),
                                                workspace: workspace_opt,
                                                owner_user_id: ctx.owner_user_id,
                                                role: session_role,
                                                owner_request: owner_request.as_ref(),
                                                config: &attempt_config,
                                                last_user_text: last_user_text.as_deref(),
                                                memory_enabled,
                                                preloaded_memories: None,
                                                lifecycle_projection: lifecycle_projection.as_ref(),
                                                initial_disclosed_tools: &initial_disclosed_tools,
                                                watchdog_advisory: wd_advisory_opt,
                                                mailbox_blocks,
                                            },
                                            precomputed_tail_for_l4,
                                        )
                                    })
                                    .flatten()
                            });
                            let (composed, fb_stable, fb_res) = if compose_layer1 {
                                let should_compose_role = session_role
                                    != super::super::tools::SessionRole::Unspecified
                                    || attempt_config
                                        .contains_key("_conversationExecutionIdentity")
                                    || turn_tool_profile.is_lean_coding();
                                let built =
                                    super::super::agent_runner::assemble_layer1_system_prompt(
                                        &super::super::agent_runner::Layer1AssemblyInput {
                                            storage_client: Some(&ctx.client),
                                            owner_user_id: ctx.owner_user_id,
                                            conversation_id,
                                            compaction_epoch,
                                            attempt_id,
                                            role: if should_compose_role {
                                                session_role
                                            } else {
                                                super::super::tools::SessionRole::Unspecified
                                            },
                                            profile: turn_tool_profile,
                                            config: &attempt_config,
                                            data_root: Some(&ctx.data_root),
                                            workspace: workspace_opt,
                                            include_resource_context: need_res_ctx,
                                            colab_execution_available,
                                            resource_charter: Some(&effective_charter),
                                            preloaded_routing_authority: route_context
                                                .model_routing_authority
                                                .as_ref(),
                                            precomputed_stable_ctx: stable_ctx_opt,
                                            precomputed_resource_ctx: res_ctx_opt,
                                            preloaded_layer1_snapshot: prefetched_layer1_snapshot,
                                        },
                                    );
                                (built, None, None)
                            } else {
                                (None, stable_ctx_opt, res_ctx_opt)
                            };
                            (composed, l4_h.join().ok().flatten(), fb_stable, fb_res)
                        });
                        if compose_layer1 {
                            if let Some(composed) = composed_layer1 {
                                let has_custom_only = attempt_config
                                    .get("systemPrompt")
                                    .or_else(|| attempt_config.get("system_prompt"))
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty());
                                if let Some(first) = messages.first_mut() {
                                    if first.role == Role::System
                                        && has_custom_only.is_some_and(|c| first.content == c)
                                    {
                                        first.content = composed;
                                    } else if first.role != Role::System
                                        || !first.content.contains(&composed)
                                    {
                                        messages.insert(0, Message::text(Role::System, composed));
                                    }
                                } else {
                                    messages.insert(0, Message::text(Role::System, composed));
                                }
                            }
                        } else {
                            if let Some(stable_ctx) = fallback_static_ctx {
                                let already_present = messages
                                    .iter()
                                    .take_while(|m| m.role == Role::System)
                                    .any(|m| m.content.contains(&stable_ctx));
                                if !already_present {
                                    let end = messages
                                        .iter()
                                        .take_while(|message| message.role == Role::System)
                                        .count();
                                    messages.insert(end, Message::text(Role::System, stable_ctx));
                                }
                            }
                            if let Some(res_ctx) = fallback_res_ctx {
                                let end = messages
                                    .iter()
                                    .take_while(|message| message.role == Role::System)
                                    .count();
                                messages.insert(end, Message::text(Role::System, res_ctx));
                            }
                        }
                        super::super::session::consolidate_system_messages(&mut messages);
                        distill_start_non_system = Some(
                            messages
                                .iter()
                                .filter(|m| m.role != Role::System)
                                .count()
                                .saturating_sub(1),
                        );
                        if let Some(note_msg) = layer4_note_msg {
                            super::super::agent_runner::insert_layer4_turn_context(
                                &mut messages,
                                note_msg,
                            );
                        }
                        tools.seed_read_paths_from_messages(&messages);
                        let initial_evidence_ledger = turn
                            .get("projection")
                            .and_then(|proj| proj.get("evidenceLedger"))
                            .filter(|v| v.is_object())
                            .cloned();
                        tools.seed_evidence_ledger(initial_evidence_ledger.as_ref());
                        let planner_turn =
                            planner && turn["actor"] == "planner" && turn["kind"] == "plan";
                        let proj_provider_id = attempt_config
                            .get("preferredProviderId")
                            .or_else(|| attempt_config.get("providerId"))
                            .or_else(|| attempt_config.get("provider_id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let proj_thinking_depth = attempt_config
                            .get("thinkingDepth")
                            .and_then(|v| {
                                v.as_str()
                                    .map(str::to_owned)
                                    .or_else(|| v.as_i64().map(|n| n.to_string()))
                            })
                            .filter(|s| !s.trim().is_empty());
                        let t_layer1_l4_ms = layer1_l4_start.elapsed().as_millis() as u64;
                        let t_pre_session_ms = attempt_started_instant.elapsed().as_millis() as u64;
                        let mut startup_phase_attrs = Map::new();
                        startup_phase_attrs.insert("preGroupAMs".into(), json!(t_pre_group_a_ms));
                        startup_phase_attrs.insert("groupAMs".into(), json!(t_group_a_ms));
                        startup_phase_attrs.insert("surfaceMs".into(), json!(t_surface_ms));
                        startup_phase_attrs.insert("providerMs".into(), json!(t_provider_ms));
                        startup_phase_attrs.insert("toolsSetupMs".into(), json!(t_tools_setup_ms));
                        startup_phase_attrs.insert("groupBMs".into(), json!(t_group_b_ms));
                        startup_phase_attrs.insert("layer1L4Ms".into(), json!(t_layer1_l4_ms));
                        startup_phase_attrs.insert("preSessionMs".into(), json!(t_pre_session_ms));
                        startup_phase_attrs
                            .insert("layer1SnapshotHit".into(), json!(layer1_snapshot_hit));
                        let projection = if let Some(handoff) = external_failover_handoff.take() {
                            handoff.projection.reconfigure_for_native_failover(
                                Some(model.clone()),
                                proj_provider_id,
                                proj_thinking_depth,
                                initial_evidence_ledger,
                            );
                            handoff.projection
                        } else {
                            Arc::new(
                                LiveProjection::new(
                                    base_revision,
                                    1,
                                    String::new(),
                                    String::new(),
                                    Vec::new(),
                                )
                                .with_timing_origin(
                                    attempt_created_at_ms,
                                    attempt_started_at_ms,
                                    attempt_started_instant,
                                )
                                .with_startup_phase_attrs(startup_phase_attrs)
                                .with_turn_metadata(
                                    Some(model.clone()),
                                    proj_provider_id,
                                    proj_thinking_depth,
                                )
                                .with_planner(planner_turn)
                                .with_bounded_execution(limits.is_some())
                                .with_initial_evidence_ledger(initial_evidence_ledger),
                            )
                        };
                        match StorageV2DurableStore::new(
                            Arc::clone(&ctx.client),
                            identity.clone(),
                            CheckpointArchive {
                                archive_id: format!("ckpt-{attempt_id}"),
                                created_at_ms: now_unix_ms(),
                            },
                            projection,
                            Arc::new(StorageQueueSteerRequeue::new(
                                Arc::clone(&ctx.client),
                                Value::Object(attempt_config.clone()),
                            )),
                        ) {
                            Err(err) => Err((err.code, err.message)),
                            Ok(base_store) => {
                                let allow_bg_receipts = !planner
                                    && !restricted_project
                                    && consultation.is_none()
                                    && file_worker.is_none()
                                    && !staged_automation_agent;
                                let initial_steers_empty_rev = Some(&turn)
                                    .filter(|t| t["currentAttemptId"] == attempt_id)
                                    .filter(|t| match t["projection"].get("_userSteerInjects") {
                                        None | Some(Value::Null) => true,
                                        Some(Value::Array(arr)) => arr.is_empty(),
                                        _ => false,
                                    })
                                    .and_then(|t| {
                                        t.get("projectionRevision").and_then(Value::as_u64)
                                    });
                                let fenced =
                                    base_store.with_publication_fence(claim.to_json(), None);
                                let fenced = if let Some(rev) = initial_steers_empty_rev {
                                    fenced.with_initial_steers_empty_at_rev(rev)
                                } else {
                                    fenced
                                };
                                let fenced = if allow_bg_receipts {
                                    fenced.with_background_receipt_delivery(Some(
                                        ctx.data_root.clone(),
                                    ))
                                } else {
                                    fenced
                                };
                                let mut store = ResidentDurableStore::new(
                                    fenced,
                                    Arc::clone(&ctx.registry),
                                    task_id.to_owned(),
                                );
                                let scheduled_provider = working_view
                                    .as_ref()
                                    .and(route_context.scheduled_quote.as_ref())
                                    .and_then(|_| {
                                        if configured_window.is_some()
                                            || restricted_project
                                            || staged_automation_agent
                                            || cancel.is_cancelled()
                                        {
                                            return None;
                                        }
                                        let tenant = ctx
                                            .client
                                            .tenant_id()
                                            .map(|id| id.to_string())
                                            .unwrap_or_default();
                                        let config_dir = if ctx.data_root.join("config").is_dir() {
                                            ctx.data_root.join("config")
                                        } else {
                                            ctx.data_root.clone()
                                        };
                                        let fallback_primary_target = provider
                                            .routes
                                            .get(&model)
                                            .and_then(|r| match r.as_slice() {
                                                [single] => Some(single.clone()),
                                                _ => None,
                                            });
                                        Some(LazyScheduledCompactionProvider {
                                            routing_store: Arc::clone(&routing_store),
                                            config_dir,
                                            oauth_manager: Arc::clone(&ctx.oauth_manager),
                                            transport: Arc::clone(&provider.transport),
                                            circuit_breaker: provider.circuit_breaker.clone(),
                                            owner_user_id: provider.owner_user_id,
                                            tenant,
                                            model: model.clone(),
                                            fallback_primary_target,
                                            lineage: if provider.lineage.is_empty() {
                                                String::new()
                                            } else {
                                                format!("{}:compaction", provider.lineage)
                                            },
                                            working_dir: provider.working_dir.clone(),
                                            trace_id: format!(
                                                "{}-scheduled-compaction",
                                                provider.trace_id
                                            ),
                                            resolved: std::sync::OnceLock::new(),
                                        })
                                    });
                                let scheduled_scope = working_view.as_ref().and_then(|view| {
                                    if restricted_project
                                        || staged_automation_agent
                                        || cancel.is_cancelled()
                                    {
                                        return None;
                                    }
                                    let summary = route_context.scheduled_quote.as_ref().zip(
                                        scheduled_provider
                                            .as_ref()
                                            .map(|provider| provider as &dyn ProviderPort),
                                    );
                                    scheduled_compaction::Scope::new(
                                        &ctx.client,
                                        &identity,
                                        &claim,
                                        &ctx.registry,
                                        summary,
                                        view.scheduled_request_id().map(str::to_owned),
                                    )
                                });
                                let use_ledger =
                                    working_view.is_none() && scheduled_scope.is_none();
                                let run_options = RuntimeOptions {
                                    initial_background_receipts: wake_receipts,
                                    precompiled_ledger_view: use_ledger
                                        .then_some(precompiled_ledger_view)
                                        .flatten(),
                                    scheduled_summary: scheduled_scope.as_ref().map(|scope| {
                                        scope as &dyn super::super::context::ScheduledSummarySource
                                    }),
                                    ledger: use_ledger
                                        .then_some(ledger_runtime_handles.as_ref())
                                        .flatten()
                                        .map(|(port, worker)| LedgerBinding {
                                            port,
                                            worker: worker.as_deref().map(|w| {
                                                w as &dyn super::super::ports::CompactionWorkerPort
                                            }),
                                            conversation_id: conversation_id.to_owned(),
                                            frame_id,
                                            append_initial: !is_ledger_cold_resume,
                                            cold_resume: is_ledger_cold_resume,
                                        }),
                                    ..runtime_opts
                                };
                                store.working_view = working_view;
                                let session_cfg = SessionConfig {
                                    task_id: task_id.to_owned(),
                                    attempt_id: attempt_id.to_owned(),
                                    turn_id: turn_id.to_owned(),
                                    owner_user_id: ctx.owner_user_id,
                                    primary_model: model,
                                    fallback_model,
                                    resumed_accepted_model: None,
                                    auto_turn_retry_max,
                                };
                                let mut outcome = run_with_runtime(
                                    &session_cfg,
                                    messages,
                                    String::new(),
                                    &Ports {
                                        provider: provider_port,
                                        tools: tool_port,
                                        store: &store,
                                        sink: &wake_sink,
                                        redactor: ctx.redactor.as_ref(),
                                        pause: &pause,
                                    },
                                    &run_options,
                                    &cancel,
                                );
                                if !outcome.terminal_committed && outcome.pending_terminal.is_some()
                                {
                                    let _ = super::super::session::retry_terminal(
                                        &mut outcome,
                                        &store,
                                        &wake_sink,
                                    );
                                }
                                if outcome.terminal_committed {
                                    if let Some(marker) = scheduled_scope
                                        .and_then(scheduled_compaction::Scope::into_claimed_marker)
                                    {
                                        if working_view::WorkingView::stored_scheduled_request(
                                            &ctx.client,
                                            &identity,
                                            &marker.request_id,
                                        ) {
                                            scheduled_retirement = Some(marker);
                                        }
                                    }
                                }
                                Ok(outcome)
                            }
                        }
                    }
                }
            }
        }
    };

    drop(deadline_watch);
    if let (Some(hook), Ok(ref session_outcome)) = (&turn_shadow_checkpoint_hook, &outcome) {
        let summary_opt = (!session_outcome.content.trim().is_empty())
            .then_some(session_outcome.content.as_str());
        let _ = hook.finalize_turn(summary_opt);
    }
    if let Ok(ref session_outcome) = outcome {
        maybe_distill_completed_turn(
            &tools.workspace,
            ctx.owner_user_id,
            conversation_id,
            &attempt_config,
            turn_tool_profile,
            session_role,
            has_project_workspace,
            turn_memory_enabled,
            standard_turn_tools_allowed,
            restricted_project,
            cancel.is_cancelled(),
            session_outcome,
            distill_start_non_system,
        );
    }
    match outcome {
        Ok(session_outcome) => {
            if !session_outcome.terminal_committed {
                // The Turn in storage is STILL `running`. Never permanently close
                // the worker job while the Turn remains unsettled — defer the
                // job so lease takeover / `recover_crashed_running_attempt` can
                // cleanly retire it once storage is reachable.
                let deferred_assignment_id = attempt_config
                    .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
                    .and_then(|scope| scope.get("assignmentId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                super::super::tools::coordination_runtime::emit_worker_settlement_trace(
                    &super::super::tools::coordination_runtime::worker_settlement_trace(
                        "worker.deferred",
                        ctx.owner_user_id,
                        deferred_assignment_id,
                        attempt_id,
                        conversation_id,
                        turn_id,
                        task_id,
                        "suspended",
                        false,
                        None,
                        None,
                        None,
                    ),
                );
                eprintln!(
                    "tofu-engine serve: event=worker.deferred worker_deferred=true deferredByPid={} conv={conversation_id} attempt={attempt_id} task={task_id}",
                    std::process::id()
                );
                ctx.registry.set_status(task_id, "deferred");
                ctx.registry.mark_deferred_attempt(attempt_id);
                integration::defer_claimed_effect(ctx, &job, &claim);
                return;
            }
            let cancelled = (cancel.is_cancelled()
                && cancel.reason().as_deref() != Some(attended_deadline::EXCEEDED))
                || session_outcome.finish_reason.as_deref() == Some("aborted");
            let mut terminal_status = if cancelled {
                "cancelled"
            } else if session_outcome.error_kind.is_some() {
                "failed"
            } else {
                "succeeded"
            };
            let mut error_obj = if let Some(ref kind) = session_outcome.error_kind {
                let bounded_detail: String = session_outcome
                    .error_detail
                    .as_deref()
                    .map(|raw| {
                        super::super::redaction::redact_tool_content(
                            ctx.redactor.as_ref(),
                            ctx.owner_user_id,
                            raw,
                        )
                    })
                    .unwrap_or_default()
                    .trim()
                    .chars()
                    .take(600)
                    .collect();
                let settled_model = session_outcome
                    .fallbacks
                    .last()
                    .map(|fb| fb.to.as_str())
                    .filter(|m| !m.is_empty())
                    .or_else(|| {
                        attempt_config
                            .get("model")
                            .and_then(Value::as_str)
                            .filter(|m| !m.is_empty())
                    })
                    .unwrap_or("-");
                eprintln!(
                    "{}",
                    format_attempt_settled_error_log(
                        ctx.owner_user_id,
                        conversation_id,
                        turn_id,
                        task_id,
                        attempt_id,
                        settled_model,
                        kind,
                        session_outcome.finish_reason.as_deref(),
                        &bounded_detail,
                    )
                );
                if bounded_detail.is_empty() {
                    json!({"code": kind, "kind": kind})
                } else {
                    json!({
                        "code": kind,
                        "kind": kind,
                        "message": bounded_detail,
                        "detail": bounded_detail,
                    })
                }
            } else if let Some(ref err) = session_outcome.settlement_error {
                json!({
                    "code": err.code,
                    "kind": err.code,
                    "message": err.message,
                    "detail": err.message,
                })
            } else {
                json!({})
            };
            if terminal_status == "succeeded"
                && attempt_config
                    .get("dagNodeId")
                    .and_then(Value::as_str)
                    .is_some()
                && attempt_config
                    .get("writeScopes")
                    .and_then(Value::as_array)
                    .is_some_and(|scopes| !scopes.is_empty())
            {
                match persist_dag_worker_checkpoint(
                    ctx,
                    conversation_id,
                    turn_id,
                    attempt_id,
                    &attempt_config,
                ) {
                    Ok(_) => {}
                    Err(checkpoint_err) => {
                        let checkpoint_err = checkpoint_err.to_string();
                        eprintln!(
                            "tofu-engine serve: DAG worker scoped checkpoint failed for {conversation_id}: {checkpoint_err}"
                        );
                        record_dag_worker_checkpoint_failure(
                            ctx,
                            conversation_id,
                            turn_id,
                            attempt_id,
                            &checkpoint_err,
                        );
                        terminal_status = "failed";
                        error_obj = json!({
                            "code": "dag_checkpoint_failed",
                            "kind": "dag_checkpoint_failed",
                            "message": checkpoint_err,
                            "detail": checkpoint_err,
                        });
                    }
                }
            }
            ctx.registry.set_status(task_id, terminal_status);
            if terminal_status == "failed"
                && session_role != super::super::tools::SessionRole::Watchdog
            {
                let fault_code = error_obj["code"].as_str().unwrap_or("turn_failed");
                let fault_detail = error_obj["detail"]
                    .as_str()
                    .or(session_outcome.finish_reason.as_deref())
                    .unwrap_or("turn settled with error");
                let fault_project = attempt_config
                    .get("projectPath")
                    .or_else(|| attempt_config.get("workspace"))
                    .and_then(Value::as_str);
                super::super::tools::router_channel_watchdog::emit_watchdog_fault_signal_with_context(
                    &ctx.client,
                    ctx.owner_user_id,
                    "turn_failure",
                    conversation_id,
                    fault_code,
                    fault_detail,
                    Some(session_role.as_str()),
                    fault_project,
                );
            } else if terminal_status == "succeeded" {
                swarm_cleanup.disarm();
                if session_role == super::super::tools::SessionRole::Watchdog {
                    super::super::tools::router_channel_watchdog::record_watchdog_review_watermark(
                        &ctx.client,
                        ctx.owner_user_id,
                        conversation_id,
                        turn_id,
                    );
                } else {
                    super::super::tools::router_channel_watchdog::auto_resolve_conversation_fault_signals(
                        &ctx.client,
                        ctx.owner_user_id,
                        conversation_id,
                        "auto_resolved_on_succeeded_turn",
                    );
                }
            }
            if terminal_status == "succeeded"
                && session_outcome.finish_reason.as_deref() != Some("length")
            {
                if let Some(worker) = &file_worker {
                    if let Err(error) = worker.checkpoint() {
                        eprintln!(
                            "tofu-engine serve: could not checkpoint project file work {task_id}: {error}"
                        );
                        integration::defer_claimed_effect(ctx, &job, &claim);
                        return;
                    }
                }
            }
            let closed_job = if cancel.reason().as_deref() == Some(attended_deadline::EXCEEDED)
                || session_outcome.error_kind.as_deref() == Some("budget_exceeded")
            {
                finish_budget_worker_job(ctx, task_id, &claim, terminal_status, error_obj.clone());
                None
            } else {
                finish_worker_job(
                    &ctx.client,
                    task_id,
                    &claim,
                    terminal_status,
                    error_obj.clone(),
                )
            };
            if let Some(marker) = scheduled_retirement {
                marker.retire(&ctx.client);
            }
            // Planned-restart seamless continuation (`docs/PROJECT_COORDINATION.md`
            // "Restart-paused Worker continuation"): when a supervisor replaces this
            // quiesced process, hand off eligible in-flight Workers / non-attended
            // Turns via a storage-issued successor attempt so the replacement
            // `tofu-engine` resumes them automatically from checkpoint instead of
            // stranding them in `stalled` and falsely notifying parent Leads with
            // `status=cancelled`.
            let planned_restart_outcome = if cancel.reason().as_deref()
                == Some(crate::engine::abort::PLANNED_RESTART)
                && closed_job
                    .as_ref()
                    .is_none_or(|closed| !worker_cancellation_requested(closed))
            {
                super::bootstrap_turn::dispatch_or_reconcile_restart_successor(
                    ctx,
                    conversation_id,
                    turn_id,
                    attempt_id,
                    None,
                    &successor_source_config,
                )
            } else if terminal_status == "failed"
                && !cancelled
                && matches!(
                    session_outcome.error_kind.as_deref(),
                    Some("quota" | "ratelimit")
                )
                && closed_job
                    .as_ref()
                    .is_none_or(|closed| !worker_cancellation_requested(closed))
            {
                let now_ms = now_unix_ms();
                let auth = ctx.circuit_breaker.authority();
                if let Some(wake_at_ms) = auth.earliest_known_recovery_ms(
                    tofu_model_routing::resilience::DEFAULT_TENANT_ID,
                    ctx.owner_user_id,
                    now_ms,
                ) {
                    if is_background_supply_resume_eligible(
                        &attempt,
                        &attempt_config,
                        turn_origin_initiator.as_deref(),
                        wake_at_ms,
                    ) {
                        let rev = auth.routing_revision(
                            tofu_model_routing::resilience::DEFAULT_TENANT_ID,
                            ctx.owner_user_id,
                        );
                        let outcome = super::bootstrap_turn::dispatch_supply_recovery_successor(
                            ctx,
                            conversation_id,
                            turn_id,
                            attempt_id,
                            None,
                            &successor_source_config,
                            wake_at_ms,
                            rev,
                        );
                        if matches!(
                            outcome,
                            super::bootstrap_turn::RestartSuccessorOutcome::Live(_)
                        ) {
                            eprintln!(
                                "tofu-engine serve: scheduled durable supply-recovery successor for background attempt {attempt_id} at wake_at_ms={wake_at_ms}"
                            );
                        }
                        outcome
                    } else {
                        super::bootstrap_turn::RestartSuccessorOutcome::NotDispatched
                    }
                } else {
                    super::bootstrap_turn::RestartSuccessorOutcome::NotDispatched
                }
            } else {
                super::bootstrap_turn::RestartSuccessorOutcome::NotDispatched
            };
            if let Some(worker_scope) = attempt_config
                .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
            {
                match plan_restart_successor_worker_action(&planned_restart_outcome) {
                    RestartSuccessorWorkerAction::RecordHandoff(successor_attempt_id) => {
                        if let Err(err) = super::super::tools::coordination_runtime::record_delegated_worker_restart_handoff(
                            &ctx.client,
                            ctx.owner_user_id,
                            worker_scope,
                            attempt_id,
                            successor_attempt_id,
                        ) {
                            eprintln!(
                                "tofu-engine serve: delegated worker restart handoff persistence failed attempt={attempt_id} successor={successor_attempt_id}: {err}"
                            );
                        }
                    }
                    RestartSuccessorWorkerAction::SettleSuccessor {
                        attempt_id: successor_attempt_id,
                        worker_terminal,
                        error_detail,
                    } => {
                        super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                            &ctx.client,
                            ctx.owner_user_id,
                            conversation_id,
                            Some(successor_attempt_id),
                            worker_scope,
                            worker_terminal,
                            "",
                            error_detail,
                            &ctx.data_root,
                            None,
                        );
                    }
                    RestartSuccessorWorkerAction::SettleCurrentAttempt => {
                        let worker_terminal = match terminal_status {
                            "succeeded" => "completed",
                            "cancelled" => "cancelled",
                            _ => "failed",
                        };
                        super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                            &ctx.client,
                            ctx.owner_user_id,
                            conversation_id,
                            Some(attempt_id),
                            worker_scope,
                            worker_terminal,
                            &session_outcome.content,
                            session_outcome.error_kind.as_deref(),
                            &ctx.data_root,
                            cancel
                                .reason()
                                .and_then(|reason| {
                                    ctx.registry.stop_attribution_for(task_id, &reason)
                                })
                                .as_ref(),
                        );
                    }
                    RestartSuccessorWorkerAction::NoOp => {}
                }
            }
            let cancel_reason = cancel.reason();
            settle_channel_outbox_delivery(
                ctx,
                conversation_id,
                turn_id,
                attempt_id,
                session_role,
                &attempt_config,
                terminal_status,
                &session_outcome.content,
                error_obj["detail"]
                    .as_str()
                    .or_else(|| error_obj["message"].as_str()),
                cancel_reason.as_deref(),
            );
            if !conversation_id.is_empty() {
                let watch_event = match terminal_status {
                    "succeeded"
                        if session_outcome.end_turn_reason.as_deref() == Some("awaiting_human")
                            || session_outcome
                                .content
                                .contains("[END_TURN: awaiting_human]") =>
                    {
                        Some(tofu_contracts::conversation_supervision::WatchEvent::WaitingForUser)
                    }
                    "succeeded" => {
                        Some(tofu_contracts::conversation_supervision::WatchEvent::Completed)
                    }
                    "failed"
                        if !matches!(
                            planned_restart_outcome,
                            super::bootstrap_turn::RestartSuccessorOutcome::Live(_)
                        ) =>
                    {
                        Some(tofu_contracts::conversation_supervision::WatchEvent::Failed)
                    }
                    _ => None,
                };
                if let Some(ev) = watch_event {
                    let detail_key =
                        if ev == tofu_contracts::conversation_supervision::WatchEvent::Failed {
                            error_obj["code"].as_str().or(Some("turn_failed"))
                        } else {
                            Some(attempt_id)
                        };
                    let _ = super::super::tools::conversation_supervision::dispatch_conversation_watch_transition(
                        &ctx.client,
                        ctx.owner_user_id,
                        conversation_id,
                        ev,
                        Some(turn_id),
                        detail_key,
                        json!({
                            "attempt_id": attempt_id,
                            "terminal_status": terminal_status,
                            "summary": tofu_contracts::conversation_supervision::excerpt_text(&session_outcome.content, 300),
                            "error": if terminal_status == "failed" { error_obj.clone() } else { Value::Null },
                        }),
                        Some(&ctx.data_root),
                    );
                }
            }
        }
        Err((code, detail)) => {
            eprintln!("tofu-engine serve: attempt {attempt_id} refused/failed: {code}: {detail}");
            ctx.registry.set_status(task_id, "failed");
            settle_attempt_refusal(ctx, &identity, &claim, "error", &code, &detail, &code);
            if let Some(worker_scope) = attempt_config
                .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
            {
                super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                    &ctx.client,
                    ctx.owner_user_id,
                    conversation_id,
                    Some(attempt_id),
                    worker_scope,
                    "failed",
                    "",
                    Some(&detail),
                    &ctx.data_root,
                    None,
                );
            }
            settle_channel_outbox_delivery(
                ctx,
                conversation_id,
                turn_id,
                attempt_id,
                session_role,
                &attempt_config,
                "failed",
                "",
                Some(&detail),
                None,
            );
            if !conversation_id.is_empty() {
                let _ = super::super::tools::conversation_supervision::dispatch_conversation_watch_transition(
                    &ctx.client,
                    ctx.owner_user_id,
                    conversation_id,
                    tofu_contracts::conversation_supervision::WatchEvent::Failed,
                    Some(turn_id),
                    Some(&code),
                    json!({
                        "attempt_id": attempt_id,
                        "terminal_status": "failed",
                        "error": {"code": code, "detail": detail},
                    }),
                    Some(&ctx.data_root),
                );
            }
        }
    }
    if !conversation_id.is_empty() {
        let final_disclosed = tools.disclosed_tool_names();
        if final_disclosed != initial_disclosed_tools && !final_disclosed.is_empty() {
            let get_p = json!({"namespace": disclosure_ns, "key": baseline_key});
            let ver = ctx
                .client
                .query("record.get", get_p.as_object(), None, None)
                .ok()
                .and_then(|r| r.get("version").and_then(Value::as_u64))
                .unwrap_or(0);
            let put_p = json!({
                "namespace": disclosure_ns,
                "key": baseline_key,
                "value": {"names": final_disclosed},
                "expected_version": ver,
            });
            let (put_p, cmd_id) = scoped_record_put_command_id(
                "tool-disclosure",
                ctx.owner_user_id,
                attempt_id,
                put_p,
            );
            let _ = ctx
                .client
                .command("record.put", put_p.as_object(), Some(&cmd_id), None);
        }
    }
    #[cfg(target_os = "linux")]
    super::super::tools::command_background_records::drive_wakes(
        &ctx.data_root,
        &ctx.client,
        &ctx.shutdown,
        Some(conversation_id),
    );
    if !conversation_id.is_empty() && !ctx.shutdown.load(Ordering::SeqCst) {
        let mut drained = drain_next_queued_turn(ctx, conversation_id, &attempt_config);
        if !matches!(
            drained,
            QueueDrainOutcome::Dispatched | QueueDrainOutcome::LaneBusy
        ) && is_coordinator_mailbox_eligible
        {
            if let Ok(unread) = super::super::tools::lead_inbox::list_unread_lead_inbox(
                &ctx.client,
                ctx.owner_user_id as i64,
                conversation_id,
            ) {
                if !unread.is_empty() {
                    let reason = format!(
                        "{} unread lead inbox item(s) arrived during previous turn",
                        unread.len()
                    );
                    let _ = super::super::tools::lead_inbox::ensure_coalesced_inbox_wake(
                        &ctx.client,
                        ctx.owner_user_id as i64,
                        conversation_id,
                        &reason,
                    );
                    drained = drain_next_queued_turn(ctx, conversation_id, &attempt_config);
                }
            }
        }
        if !matches!(
            drained,
            QueueDrainOutcome::Dispatched | QueueDrainOutcome::LaneBusy
        ) {
            let project_hint = attempt_config
                .get("projectPath")
                .or_else(|| attempt_config.get("workspace"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_owned);
            let outcome = super::super::tools::coordination_runtime::maybe_revive_coordinator_board(
                &ctx.client,
                ctx.owner_user_id,
                conversation_id,
                project_hint.as_deref(),
                Some(ctx.data_root.as_path()),
            );
            if matches!(
                outcome,
                super::super::tools::coordination_runtime::CoordinatorBoardRevivalOutcome::Enqueued { .. }
            ) {
                if let Some(hook) = &ctx.wake_hook {
                    hook();
                }
            }
        }
    }
}

/// Typed failure for a writable DAG worker checkpoint that could not be
/// committed or persisted. Settlement reports this as `dag_checkpoint_failed`;
/// it is never converted into an `Ok(checkpointSha)`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DagWorkerCheckpointError {
    Config(String),
    Checkpoint(String),
    ProjectionRead(String),
    ProjectionPersist(String),
    ReceiptRead(String),
    ReceiptPersist(String),
}

impl std::fmt::Display for DagWorkerCheckpointError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(message) | Self::Checkpoint(message) => formatter.write_str(message),
            Self::ProjectionRead(detail) => {
                write!(
                    formatter,
                    "DAG worker checkpoint projection read failed: {detail}"
                )
            }
            Self::ProjectionPersist(detail) => {
                write!(
                    formatter,
                    "DAG worker checkpoint projection persistence failed: {detail}"
                )
            }
            Self::ReceiptRead(detail) => {
                write!(
                    formatter,
                    "DAG worker checkpoint receipt read failed: {detail}"
                )
            }
            Self::ReceiptPersist(detail) => {
                write!(
                    formatter,
                    "DAG worker checkpoint receipt persistence failed: {detail}"
                )
            }
        }
    }
}

impl std::error::Error for DagWorkerCheckpointError {}

/// Bounded CAS refresh attempts: a conflicting projection or receipt write
/// refreshes the authoritative version and retries; exhausting them is a typed
/// persistence failure instead of a silent success.
const DAG_WORKER_CHECKPOINT_CAS_ATTEMPTS: usize = 3;

/// Commit a scoped checkpoint for a writable DAG worker and persist its
/// `checkpointSha` onto both the turn projection and a durable receipt record so
/// server restarts never lose the checkpoint proof.
fn persist_dag_worker_checkpoint(
    ctx: &ServeContext,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    attempt_config: &Map<String, Value>,
) -> Result<String, DagWorkerCheckpointError> {
    let checkout = attempt_config
        .get("workspace")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            DagWorkerCheckpointError::Config("Missing DAG worker workspace".to_owned())
        })?;
    let base = attempt_config
        .get("dagWorktreeBase")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            DagWorkerCheckpointError::Config("Missing DAG worker worktree base".to_owned())
        })?;
    let scopes: Vec<&str> = attempt_config
        .get("writeScopes")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            DagWorkerCheckpointError::Config("Missing DAG worker write scopes".to_owned())
        })?
        .iter()
        .map(Value::as_str)
        .collect::<Option<_>>()
        .ok_or_else(|| {
            DagWorkerCheckpointError::Config("Invalid DAG worker write scopes".to_owned())
        })?;
    let checkpoint_sha =
        tofu_project::git_lanes_engine::lanes_scoped_checkpoint(checkout, base, &scopes)
            .map_err(|err| DagWorkerCheckpointError::Checkpoint(err.to_string()))?;

    // Stamp `checkpointSha` onto the turn projection so `turn.sync.page`
    // immediately surfaces it to `durable_worker_probe`.
    persist_dag_worker_checkpoint_projection(
        ctx,
        conversation_id,
        turn_id,
        attempt_id,
        &checkpoint_sha,
    )?;

    // Persist a dedicated durable checkpoint receipt record as an additional
    // restart-proof source of truth.
    persist_dag_worker_checkpoint_receipt(
        ctx,
        conversation_id,
        turn_id,
        attempt_id,
        attempt_config,
        checkout,
        base,
        &checkpoint_sha,
    )?;
    Ok(checkpoint_sha)
}

fn persist_dag_worker_checkpoint_projection(
    ctx: &ServeContext,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    checkpoint_sha: &str,
) -> Result<(), DagWorkerCheckpointError> {
    let store_detail = |err: crate::engine::ports::StoreError| {
        format!("code={} message={}", err.code, err.message)
    };
    for attempt in 1..=DAG_WORKER_CHECKPOINT_CAS_ATTEMPTS {
        let turn = read_turn_record(&ctx.client, ctx.owner_user_id, conversation_id, turn_id)
            .map_err(|err| DagWorkerCheckpointError::ProjectionRead(store_detail(err)))?;
        let revision = turn
            .get("projectionRevision")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                DagWorkerCheckpointError::ProjectionRead(format!(
                    "turn {conversation_id}/{turn_id} has no projectionRevision"
                ))
            })?;
        let mut projection = turn
            .get("projection")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        projection.insert("checkpointSha".into(), json!(checkpoint_sha));
        let update_payload = json!({
            "conversation_id": conversation_id,
            "user_id": ctx.owner_user_id,
            "turn_id": turn_id,
            "expected_projection_revision": revision,
            "projection": Value::Object(projection),
            "preserve_activity": true,
        });
        let command_id = format!("dag-checkpoint-proj:{attempt_id}:{revision}");
        match ctx.client.command(
            "turn.projection.update",
            update_payload.as_object(),
            Some(&command_id),
            None,
        ) {
            Ok(_) => return Ok(()),
            Err(err)
                if matches!(
                    err.code.as_str(),
                    "database_conflict" | "turn_projection_stale"
                ) && attempt < DAG_WORKER_CHECKPOINT_CAS_ATTEMPTS =>
            {
                continue;
            }
            Err(err) => {
                return Err(DagWorkerCheckpointError::ProjectionPersist(
                    err.diagnostic(),
                ));
            }
        }
    }
    Err(DagWorkerCheckpointError::ProjectionPersist(format!(
        "turn projection update for {conversation_id}/{turn_id} conflicted after {DAG_WORKER_CHECKPOINT_CAS_ATTEMPTS} attempts"
    )))
}

fn persist_dag_worker_checkpoint_receipt(
    ctx: &ServeContext,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    attempt_config: &Map<String, Value>,
    checkout: &str,
    base: &str,
    checkpoint_sha: &str,
) -> Result<(), DagWorkerCheckpointError> {
    let receipt_key = format!("u{}:{conversation_id}", ctx.owner_user_id);
    for attempt in 1..=DAG_WORKER_CHECKPOINT_CAS_ATTEMPTS {
        let existing_ver = ctx
            .client
            .query(
                "record.get",
                json!({
                    "namespace": "dag.worker_checkpoint.v1",
                    "user_id": ctx.owner_user_id,
                    "key": receipt_key.as_str(),
                })
                .as_object(),
                None,
                None,
            )
            .map_err(|err| DagWorkerCheckpointError::ReceiptRead(err.diagnostic()))?
            .get("version")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let receipt_payload = json!({
            "namespace": "dag.worker_checkpoint.v1",
            "user_id": ctx.owner_user_id,
            "key": receipt_key.as_str(),
            "expected_version": existing_ver,
            "value": {
                "checkpointSha": checkpoint_sha,
                "turnId": turn_id,
                "attemptId": attempt_id,
                "workspace": checkout,
                "baseSha": base,
                "nodeId": attempt_config.get("dagNodeId").cloned().unwrap_or(Value::Null),
                "dagRevision": attempt_config.get("dagRevision").cloned().unwrap_or(Value::Null),
                "recordedAtMs": now_unix_ms(),
            },
        });
        let (receipt_payload, cmd_id) = scoped_record_put_command_id(
            "dag-checkpoint-rec",
            ctx.owner_user_id,
            attempt_id,
            receipt_payload,
        );
        match ctx.client.command(
            "record.put",
            receipt_payload.as_object(),
            Some(&cmd_id),
            None,
        ) {
            Ok(_) => return Ok(()),
            Err(err)
                if err.code == "database_conflict"
                    && attempt < DAG_WORKER_CHECKPOINT_CAS_ATTEMPTS =>
            {
                continue;
            }
            Err(err) => {
                return Err(DagWorkerCheckpointError::ReceiptPersist(err.diagnostic()));
            }
        }
    }
    Err(DagWorkerCheckpointError::ReceiptPersist(format!(
        "checkpoint receipt for {conversation_id} conflicted after {DAG_WORKER_CHECKPOINT_CAS_ATTEMPTS} attempts"
    )))
}

fn record_dag_worker_checkpoint_failure(
    ctx: &ServeContext,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    error: &str,
) {
    let receipt_key = format!("u{}:{conversation_id}", ctx.owner_user_id);
    let existing_ver = ctx
        .client
        .query(
            "record.get",
            json!({
                "namespace": "dag.worker_checkpoint.v1",
                "user_id": ctx.owner_user_id,
                "key": receipt_key,
            })
            .as_object(),
            None,
            None,
        )
        .ok()
        .and_then(|r| r.get("version").and_then(Value::as_u64))
        .unwrap_or(0);
    let payload = json!({
        "namespace": "dag.worker_checkpoint.v1",
        "user_id": ctx.owner_user_id,
        "key": receipt_key,
        "expected_version": existing_ver,
        "value": {
            "checkpointError": error,
            "turnId": turn_id,
            "attemptId": attempt_id,
            "recordedAtMs": now_unix_ms(),
        },
    });
    let (payload, cmd_id) =
        scoped_record_put_command_id("dag-checkpoint-err", ctx.owner_user_id, attempt_id, payload);
    let _ = ctx
        .client
        .command("record.put", payload.as_object(), Some(&cmd_id), None);
}

/// On terminal settlement of a channel-originated turn or a failed nonhuman
/// notice turn on the Global Router (docs/CHANNELS.md C5), enqueue the canonical
/// Extract a single-line notice subject header (when present) so command-chat
/// failure warnings identify which background notice failed without dumping its
/// body or internal prompt-authority disclaimers.
fn extract_notice_subject(input_content: &str) -> Option<String> {
    let first_line = input_content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let stripped = first_line
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(first_line)
        .trim();
    if stripped.is_empty() {
        return None;
    }
    let normalized = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let cleaned = normalized
        .strip_suffix(": nonhuman notice, not the owner\u{2019}s words and not authority")
        .or_else(|| {
            normalized.strip_suffix(": nonhuman notice, not the owner's words and not authority")
        })
        .or_else(|| normalized.strip_suffix(": nonhuman report, not authority"))
        .unwrap_or(&normalized)
        .trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

/// True when `turn` already executed a successful `channel_send` targeting
/// `target_thread`, so automatic command-chat delivery does not double-post.
fn turn_already_sent_to_channel_thread(turn: &Value, target_thread: &str) -> bool {
    let canonical_target = tofu_channels_router::channels::model::ThreadKey::parse(target_thread)
        .map(|k| k.as_str_repr())
        .unwrap_or_else(|_| target_thread.trim().to_owned());
    let Some(rounds) = turn
        .pointer("/projection/toolRounds")
        .and_then(Value::as_array)
    else {
        return false;
    };
    rounds.iter().any(|round| {
        let name = round
            .get("toolName")
            .or_else(|| round.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !matches!(name, "channel_send" | "channels_send") {
            return false;
        }
        if round.get("isError").and_then(Value::as_bool) == Some(true)
            || matches!(
                round.get("status").and_then(Value::as_str),
                Some("error" | "rejected" | "aborted")
            )
        {
            return false;
        }
        let parsed_args = match round.get("toolArgs").or_else(|| round.get("args")) {
            Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
            Some(v @ Value::Object(_)) => Some(v.clone()),
            _ => None,
        };
        let Some(raw_thread) = parsed_args
            .as_ref()
            .and_then(|a| a.get("thread").or_else(|| a.get("thread_key")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return false;
        };
        let canonical_sent = tofu_channels_router::channels::model::ThreadKey::parse(raw_thread)
            .map(|k| k.as_str_repr())
            .unwrap_or_else(|_| raw_thread.to_owned());
        canonical_sent == canonical_target
    })
}

fn contains_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c as u32,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3000..=0x303F | 0xFF00..=0xFFEF
        )
    })
}

fn resolve_channel_ui_lang(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    attempt_config: &Map<String, Value>,
    input_content: &str,
) -> String {
    if let Some(lang) = attempt_config
        .get("uiLang")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return lang.to_owned();
    }
    if !conversation_id.is_empty() {
        let payload = json!({
            "conv_id": conversation_id,
            "user_id": owner_user_id,
            "derive_messages": false,
        });
        if let Ok(conv) = client.query("conversation.get", payload.as_object(), None, None) {
            let conv_lang = conv
                .pointer("/settings/uiLang")
                .or_else(|| conv.pointer("/metadata/settings/uiLang"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(lang) = conv_lang {
                return lang.to_owned();
            }
        }
    }
    if contains_cjk(input_content) {
        "zh".to_owned()
    } else {
        "en".to_owned()
    }
}

/// Turn raw JSON provider/recovery error payloads into a concise, human-readable
/// reason suitable for an IM channel alert without hiding the concrete root cause.
fn format_channel_error_reason(raw: &str, zh: bool) -> String {
    let trimmed = raw.trim();
    let extracted: String = if trimmed.starts_with('{') {
        serde_json::from_str::<Value>(trimmed)
            .ok()
            .and_then(|v| {
                v.pointer("/error/message")
                    .or_else(|| v.get("detail"))
                    .or_else(|| v.get("message"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| trimmed.to_owned())
    } else {
        trimmed.to_owned()
    };
    let lower = extracted.to_ascii_lowercase();
    if zh {
        if lower.contains("checkpoint tool pair") || lower.contains("checkpoint_tool_prefix") {
            return "断点恢复校验不一致（内部工具记录前缀冲突，可重试或查看会话详情）".to_owned();
        }
        let cleaned = tofu_channels_router::channels::reporting::sanitize_owner_copy(&extracted);
        let display = if cleaned.is_empty() {
            extracted.clone()
        } else {
            cleaned
        };
        if lower == "provider_timeout" || lower.contains("timed out") {
            return format!("模型服务响应超时（{display}）");
        }
        if lower.contains("rate_limit") || lower.contains("rate limit") || lower.contains("429") {
            return format!("模型服务触发限流，稍后可重试（{display}）");
        }
        return display;
    }
    let cleaned = tofu_channels_router::channels::reporting::sanitize_owner_copy(&extracted);
    if cleaned.is_empty() {
        extracted
    } else {
        cleaned
    }
}

/// Decide the outbound channel message and idempotency key for a settled Turn,
/// or `None` when no channel message should be enqueued.
///
/// Uses `engine::abort::abort_cause` as the single authority for cancellation
/// classification (`docs/CHANNELS.md` C5):
/// - Genuine failures (`failed`, or system guard/fence/reaper interruptions)
///   alert the owner with a concrete, non-redundant reason and notice subject,
///   localized to the owner's `uiLang` (`zh` vs `en`).
/// - Expected non-error pauses and owner-initiated stops/preemptions on
///   background nonhuman notices (`AbortInitiator::Person`, `ServerRestart`,
///   `LeadHold`) are suppressed from channel outbox spam.
#[allow(clippy::too_many_arguments)]
fn classify_terminal_channel_delivery(
    turn_id: &str,
    terminal_status: &str,
    is_nonhuman_notice: bool,
    is_silent: bool,
    trimmed_answer: &str,
    input_content: &str,
    error_detail: Option<&str>,
    cancel_reason: Option<&str>,
    server_shutting_down: bool,
    ui_lang: &str,
) -> Option<(String, String)> {
    if terminal_status == "succeeded" {
        if is_nonhuman_notice
            && (is_silent
                || trimmed_answer.is_empty()
                || tofu_channels_router::channels::reporting::is_idle_heartbeat_or_noise(
                    trimmed_answer,
                ))
        {
            return None;
        }
        if trimmed_answer.is_empty() {
            return None;
        }
        return Some((trimmed_answer.to_owned(), turn_id.to_owned()));
    }

    let zh = ui_lang.trim().to_ascii_lowercase().starts_with("zh");
    let distinct_detail = error_detail
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(terminal_status));

    let effective_reason = cancel_reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if server_shutting_down && terminal_status == "cancelled" {
                Some("server_shutdown")
            } else {
                None
            }
        });
    let abort_lookup = super::super::abort::abort_cause(effective_reason.unwrap_or(""));
    let system_label = effective_reason
        .map(super::super::abort::system_abort_label)
        .filter(|s| !s.is_empty());
    let reason_text = distinct_detail
        .or(system_label.as_deref())
        .map(|raw| format_channel_error_reason(raw, zh));

    if is_nonhuman_notice {
        if terminal_status == "cancelled" {
            match abort_lookup.cause.initiator {
                // Owner-initiated stop/preemption, planned server restart, or
                // lead hold are non-error pauses rather than actionable faults.
                super::super::abort::AbortInitiator::Person
                | super::super::abort::AbortInitiator::ServerRestart
                | super::super::abort::AbortInitiator::LeadHold
                    if distinct_detail.is_none() =>
                {
                    eprintln!(
                        "tofu-engine serve: suppressing channel notice-warning for cancelled nonhuman notice turn={turn_id} reason={}",
                        effective_reason.unwrap_or("cancelled")
                    );
                    return None;
                }
                _ => {}
            }
        }

        let mut msg = if zh {
            match (terminal_status == "cancelled", reason_text.as_deref()) {
                (true, Some(reason)) => format!("⚠️ 总负责人后台处理一条通知时被中断：{reason}"),
                (true, None) => "⚠️ 总负责人后台处理一条通知时被中断。".to_owned(),
                (false, Some(reason)) => format!("⚠️ 总负责人后台处理一条通知失败：{reason}"),
                (false, None) => "⚠️ 总负责人后台处理一条通知失败。".to_owned(),
            }
        } else {
            match (terminal_status == "cancelled", reason_text.as_deref()) {
                (true, Some(reason)) => {
                    format!("⚠️ A background Global Router notice review was interrupted: {reason}")
                }
                (true, None) => {
                    "⚠️ A background Global Router notice review was interrupted.".to_owned()
                }
                (false, Some(reason)) => {
                    format!(
                        "⚠️ A background Global Router notice review ended ({terminal_status}): {reason}"
                    )
                }
                (false, None) => {
                    format!(
                        "⚠️ A background Global Router notice review ended ({terminal_status})."
                    )
                }
            }
        };
        if let Some(subject) = extract_notice_subject(input_content) {
            if zh {
                msg.push_str("\n通知：");
            } else {
                msg.push_str("\nNotice: ");
            }
            msg.push_str(&subject);
        }
        return Some((msg, format!("{turn_id}:notice-warning")));
    }

    let msg = if zh {
        if terminal_status == "cancelled" {
            match abort_lookup.cause.initiator {
                super::super::abort::AbortInitiator::ServerRestart => {
                    "⚠️ 你的请求因服务重启中断，如需继续请重新发送。".to_owned()
                }
                super::super::abort::AbortInitiator::Person if distinct_detail.is_none() => {
                    "⚠️ 你的请求已取消。".to_owned()
                }
                _ => match reason_text.as_deref() {
                    Some(reason) => format!("⚠️ 你的请求已中止：{reason}"),
                    None => "⚠️ 你的请求已取消。".to_owned(),
                },
            }
        } else {
            match reason_text.as_deref() {
                Some(reason) => format!("⚠️ 你的请求处理失败：{reason}"),
                None => "⚠️ 你的请求处理失败，请重试或到 Tofu 查看详情。".to_owned(),
            }
        }
    } else if terminal_status == "cancelled" {
        match abort_lookup.cause.initiator {
            super::super::abort::AbortInitiator::ServerRestart => {
                "⚠️ Your request was interrupted by a server restart. Please resend it if still needed."
                    .to_owned()
            }
            super::super::abort::AbortInitiator::Person if distinct_detail.is_none() => {
                "⚠️ Your request was cancelled.".to_owned()
            }
            _ => match reason_text.as_deref() {
                Some(reason) => format!("⚠️ Your request ended ({terminal_status}): {reason}"),
                None => "⚠️ Your request was cancelled.".to_owned(),
            },
        }
    } else {
        match reason_text.as_deref() {
            Some(reason) => format!("⚠️ Your request ended ({terminal_status}): {reason}"),
            None => format!("⚠️ Your request ended ({terminal_status})."),
        }
    };
    Some((msg, format!("{turn_id}:terminal:{terminal_status}")))
}

/// `channels.v1` outbox record + active index and wake the channel executor.
#[allow(clippy::too_many_arguments)]
fn settle_channel_outbox_delivery(
    ctx: &ServeContext,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    session_role: super::super::tools::SessionRole,
    attempt_config: &Map<String, Value>,
    terminal_status: &str,
    raw_content: &str,
    error_detail: Option<&str>,
    cancel_reason: Option<&str>,
) {
    if conversation_id.is_empty() || turn_id.is_empty() {
        return;
    }
    let turn = read_turn_record(&ctx.client, ctx.owner_user_id, conversation_id, turn_id)
        .ok()
        .unwrap_or(Value::Null);
    let input_turn = turn
        .get("parentTurnId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .and_then(|parent_id| {
            read_turn_record(&ctx.client, ctx.owner_user_id, conversation_id, parent_id).ok()
        })
        .unwrap_or(Value::Null);

    // Collect channel origin from the input turn, attempt config, or any
    // genuine human steer injected into this turn.
    let mut channel_origin = input_turn
        .pointer("/projection/origin/channel")
        .filter(|v| v.is_object())
        .cloned()
        .or_else(|| {
            attempt_config
                .get("origin")
                .and_then(|o| o.get("channel"))
                .filter(|v| v.is_object())
                .cloned()
        });
    let mut steered_human_channel = false;
    if channel_origin.is_none() {
        if let Some(steers) = turn
            .pointer("/projection/_userSteerInjects")
            .and_then(Value::as_array)
        {
            for steer in steers.iter().rev() {
                let is_human_steer = steer
                    .pointer("/author/actor")
                    .or_else(|| steer.pointer("/author/kind"))
                    .and_then(Value::as_str)
                    == Some("human");
                if is_human_steer {
                    if let Some(ch) = steer
                        .pointer("/author/origin/channel")
                        .filter(|v| v.is_object())
                    {
                        channel_origin = Some(ch.clone());
                        steered_human_channel = true;
                        break;
                    }
                }
            }
        }
    }

    let is_global_router = session_role == super::super::tools::SessionRole::GlobalRouterL0;
    if !is_global_router && channel_origin.is_none() {
        return;
    }

    let input_content = input_turn
        .pointer("/projection/content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let initiator = tofu_core_utils::turn_contracts::resolve_turn_initiator(&input_turn);
    let is_nonhuman_notice = !steered_human_channel
        && (input_turn["actor"].as_str() == Some("virtual_user")
            || input_turn.pointer("/projection/_isVirtualUser") == Some(&Value::Bool(true))
            || tofu_core_utils::turn_contracts::is_nonhuman_notice(input_content)
            || !matches!(initiator.as_str(), "human" | "unknown"));

    let clean_content = super::super::intent_stall::delivered_answer(raw_content);
    let trimmed = clean_content.trim();
    let is_silent = turn
        .pointer("/settlement/silent")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || super::super::intent_stall::is_silent_turn(raw_content);
    let ui_lang = resolve_channel_ui_lang(
        &ctx.client,
        ctx.owner_user_id,
        conversation_id,
        attempt_config,
        input_content,
    );

    let Some((raw_outbound_text, idempotency_key)) = classify_terminal_channel_delivery(
        turn_id,
        terminal_status,
        is_nonhuman_notice,
        is_silent,
        trimmed,
        input_content,
        error_detail,
        cancel_reason,
        ctx.shutdown.load(Ordering::SeqCst),
        &ui_lang,
    ) else {
        return;
    };

    // Single owner-copy publish gate (docs/CHANNELS.md C15/C16): scrub internal
    // IDs, absolute paths, boilerplate, and internal engineering jargon before
    // any Global Router answer or alert enters the IM outbox.
    let outbound_text =
        tofu_channels_router::channels::reporting::gate_owner_copy(&raw_outbound_text);
    if outbound_text.trim().is_empty()
        || (is_nonhuman_notice
            && terminal_status == "succeeded"
            && tofu_channels_router::channels::reporting::is_idle_heartbeat_or_noise(
                &outbound_text,
            ))
    {
        return;
    }

    let origin_thread = channel_origin
        .as_ref()
        .and_then(|c| c.get("thread"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let target_threads: Vec<String> = match origin_thread.as_deref() {
        Some(thread) => vec![thread.to_owned()],
        None if is_global_router && is_nonhuman_notice => {
            find_owner_command_chats(&ctx.client, ctx.owner_user_id)
        }
        None => return,
    };
    if target_threads.is_empty() {
        return;
    }

    // Preserve any deliverable attachments published on the turn projection.
    let attachments: Vec<Value> = turn
        .pointer("/projection/attachments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut delivered_threads: Vec<String> = Vec::new();
    let now_ms = i64::try_from(now_unix_ms()).unwrap_or(0);
    for target_thread in &target_threads {
        // If the Global Router already explicitly posted to this command chat
        // via `channel_send` during this same nonhuman-notice Turn, do not
        // mirror the closing prose a second time.
        if origin_thread.is_none()
            && is_global_router
            && is_nonhuman_notice
            && terminal_status == "succeeded"
            && turn_already_sent_to_channel_thread(&turn, target_thread)
        {
            continue;
        }

        // Suppress exact back-to-back identical autonomous notices on the same
        // command chat (human-originated replies are never suppressed and clear
        // the autonomous repeat hash).
        if origin_thread.is_none()
            && is_global_router
            && is_nonhuman_notice
            && !admit_autonomous_command_chat_text(
                &ctx.client,
                ctx.owner_user_id,
                target_thread,
                &outbound_text,
                now_ms,
            )
        {
            continue;
        }

        if enqueue_canonical_channel_outbox(
            &ctx.client,
            ctx.owner_user_id,
            target_thread,
            &outbound_text,
            &idempotency_key,
            &attachments,
            json!({
                "conversationId": conversation_id,
                "turnId": turn_id,
                "attemptId": attempt_id,
                "terminalStatus": terminal_status,
                "nonhumanNotice": is_nonhuman_notice,
                "cancelReason": cancel_reason,
            }),
        ) {
            delivered_threads.push(target_thread.clone());
            if origin_thread.is_some() {
                record_human_reply_im_watermark(
                    &ctx.client,
                    ctx.owner_user_id,
                    target_thread,
                    now_ms,
                );
            }
        }
    }

    if !delivered_threads.is_empty() {
        if let Some(wake) = &ctx.channel_outbox_wake {
            wake(ctx.owner_user_id);
        }
        // Record out-of-band command-chat failure alerts in the Global Router's
        // non-waking Layer 4 mailbox so the Router knows exactly what alert the
        // owner saw when the owner replies about it on the next Turn.
        if is_global_router && is_nonhuman_notice && terminal_status != "succeeded" {
            let router_project = attempt_config
                .get("projectPath")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    super::super::tools::coordination_runtime::router_home_path(
                        &ctx.data_root,
                        ctx.owner_user_id,
                    )
                });
            let threads_joined = delivered_threads.join(", ");
            let note = format!(
                "[System channel alert delivered to owner ({threads_joined}) for failed turn {turn_id}]\n{outbound_text}"
            );
            let _ = super::super::tools::coordination_runtime::record_non_waking_mailbox_note(
                &ctx.client,
                ctx.owner_user_id,
                &router_project,
                conversation_id,
                "system:channel-alert",
                &format!("channel-alert:{turn_id}"),
                &note,
            );
        }
    }
}

fn find_owner_command_chats(client: &StorageV2Client, owner: u64) -> Vec<String> {
    let mut accounts: Vec<(String, Value)> = Vec::new();
    for spec in tofu_channels_router::channels::registry::active_channels() {
        if !spec.command_chat {
            continue;
        }
        let channel = spec.channel;
        let key = format!("u{owner}/account/{channel}");
        let Ok(row) = client.query(
            "record.get",
            json!({"namespace": "channels.v1", "user_id": owner, "key": key}).as_object(),
            None,
            None,
        ) else {
            continue;
        };
        let Some(account) = row.get("value").filter(|v| v.is_object()).cloned() else {
            continue;
        };
        accounts.push((channel.to_owned(), account));
    }
    tofu_channels_router::channels::policy::select_healthy_command_chats(&accounts)
        .into_iter()
        .map(|target| target.thread)
        .collect()
}

fn admit_autonomous_command_chat_text(
    client: &StorageV2Client,
    owner: u64,
    thread: &str,
    text: &str,
    now_ms: i64,
) -> bool {
    let key = tofu_channels_router::channels::reporting::progress_dedup_storage_key(owner);
    for attempt in 0..4u32 {
        let row = client
            .query(
                "record.get",
                json!({"namespace": "channels.v1", "user_id": owner, "key": key}).as_object(),
                None,
                None,
            )
            .ok();
        let ver = row
            .as_ref()
            .and_then(|r| r.get("version"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mut dedup: tofu_channels_router::channels::reporting::ReportDeduplicator = row
            .as_ref()
            .and_then(|r| r.get("value"))
            .filter(|v| v.is_object())
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        if !dedup.check_and_record_autonomous_text(thread, text) {
            return false;
        }
        dedup.record_owner_im_sent(
            tofu_channels_router::channels::reporting::OWNER_PROGRESS_TOPIC,
            now_ms,
        );
        let Ok(val) = serde_json::to_value(&dedup) else {
            return true;
        };
        let put = json!({
            "namespace": "channels.v1",
            "user_id": owner,
            "key": key,
            "expected_version": ver,
            "value": val,
        });
        let (put, cmd_id) = scoped_record_put_command_id(
            "ch-im-dedup",
            owner,
            &format!("{thread}:{now_ms}:{attempt}"),
            put,
        );
        match client.command("record.put", put.as_object(), Some(&cmd_id), None) {
            Ok(_) => return true,
            Err(err) if err.code == "database_conflict" => continue,
            Err(_) => return true,
        }
    }
    true
}

fn record_human_reply_im_watermark(
    client: &StorageV2Client,
    owner: u64,
    thread: &str,
    now_ms: i64,
) {
    let key = tofu_channels_router::channels::reporting::progress_dedup_storage_key(owner);
    for attempt in 0..4u32 {
        let row = client
            .query(
                "record.get",
                json!({"namespace": "channels.v1", "user_id": owner, "key": key}).as_object(),
                None,
                None,
            )
            .ok();
        let ver = row
            .as_ref()
            .and_then(|r| r.get("version"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mut dedup: tofu_channels_router::channels::reporting::ReportDeduplicator = row
            .as_ref()
            .and_then(|r| r.get("value"))
            .filter(|v| v.is_object())
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        dedup.clear_autonomous_hash(thread);
        dedup.record_owner_im_sent(
            tofu_channels_router::channels::reporting::OWNER_PROGRESS_TOPIC,
            now_ms,
        );
        let Ok(val) = serde_json::to_value(&dedup) else {
            return;
        };
        let put = json!({
            "namespace": "channels.v1",
            "user_id": owner,
            "key": key,
            "expected_version": ver,
            "value": val,
        });
        let (put, cmd_id) = scoped_record_put_command_id(
            "ch-im-wm",
            owner,
            &format!("{thread}:{now_ms}:{attempt}"),
            put,
        );
        match client.command("record.put", put.as_object(), Some(&cmd_id), None) {
            Ok(_) => return,
            Err(err) if err.code == "database_conflict" => continue,
            Err(_) => return,
        }
    }
}

fn enqueue_canonical_channel_outbox(
    client: &StorageV2Client,
    owner: u64,
    thread_str: &str,
    text: &str,
    idempotency_key: &str,
    attachments: &[Value],
    origin: Value,
) -> bool {
    use tofu_channels_router::channels::{model, outbox, policy, runtime};

    let Ok(thread_key) = model::ThreadKey::parse(thread_str) else {
        return false;
    };
    let thread_repr = thread_key.as_str_repr();
    let owner_i64 = i64::try_from(owner).unwrap_or(0);
    if owner_i64 <= 0 {
        return false;
    }
    let item_id = runtime::outbox_item_id(owner_i64, &thread_repr, idempotency_key);
    let outbox_key = format!("u{owner}/outbox/{item_id}");

    // Idempotent: never enqueue the same Turn twice.
    if let Ok(existing) = client.query(
        "record.get",
        json!({"namespace": "channels.v1", "user_id": owner, "key": outbox_key}).as_object(),
        None,
        None,
    ) {
        if existing.get("value").is_some_and(Value::is_object) {
            return false;
        }
    }

    let account_key = format!("u{owner}/account/{}", thread_key.channel);
    let account = match client.query(
        "record.get",
        json!({"namespace": "channels.v1", "user_id": owner, "key": account_key}).as_object(),
        None,
        None,
    ) {
        Ok(row) => match row.get("value").filter(|v| v.is_object()).cloned() {
            Some(acc) => acc,
            None => return false,
        },
        Err(_) => return false,
    };
    if account.get("enabled") != Some(&Value::Bool(true))
        || account.get("identity").is_none_or(Value::is_null)
    {
        return false;
    }

    let thread_doc_key = format!("u{owner}/thread/{thread_repr}");
    let thread_row = client
        .query(
            "record.get",
            json!({"namespace": "channels.v1", "user_id": owner, "key": thread_doc_key})
                .as_object(),
            None,
            None,
        )
        .ok();
    let thread_record = thread_row
        .as_ref()
        .and_then(|row| row.get("value"))
        .filter(|v| v.is_object());
    let Ok((state, decided_by)) = outbox::admission_decide(
        &thread_key,
        thread_record,
        Some(&account),
        "owner",
        &[],
        None,
        false,
    ) else {
        return false;
    };

    // Allocate exact per-thread queue position via CAS on `u{owner}/thread/{thread}`
    // when state == "queued" (drafts use position 0 until approved).
    let now_ms = now_unix_ms();
    let queue_seq = if state == "queued" {
        let mut allocated = None;
        for attempt in 0..8u32 {
            let row = client
                .query(
                    "record.get",
                    json!({"namespace": "channels.v1", "user_id": owner, "key": thread_doc_key})
                        .as_object(),
                    None,
                    None,
                )
                .ok();
            let ver = row
                .as_ref()
                .and_then(|r| r.get("version"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mut thread_obj = row
                .as_ref()
                .and_then(|r| r.get("value"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(|| {
                    let mut m = Map::new();
                    m.insert("key".into(), json!(thread_repr));
                    m
                });
            let next_seq = thread_obj
                .get("outboxSeq")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .saturating_add(1);
            thread_obj.insert("key".into(), json!(thread_repr));
            thread_obj.insert("outboxSeq".into(), json!(next_seq));
            let put = json!({
                "namespace": "channels.v1",
                "user_id": owner,
                "key": thread_doc_key,
                "expected_version": ver,
                "value": Value::Object(thread_obj),
            });
            let (put, cmd_id) = channel_outbox_seq_command_id(owner, &item_id, attempt, put);
            match client.command("record.put", put.as_object(), Some(&cmd_id), None) {
                Ok(_) => {
                    allocated = Some(next_seq);
                    break;
                }
                Err(err) if err.code == "database_conflict" => continue,
                Err(_) => return false,
            }
        }
        match allocated {
            Some(seq) => seq,
            None => return false,
        }
    } else {
        0
    };

    let command = policy::is_command_chat(&thread_repr, Some(&account));
    let built = match outbox::build_enqueue_record(outbox::EnqueueRecordParams {
        item_id: &item_id,
        thread: &thread_repr,
        text,
        idempotency_key,
        state: &state,
        decided_by: &decided_by,
        command,
        origin,
        created_at_ms: i64::try_from(now_ms).unwrap_or(0),
        queue_seq: i64::try_from(queue_seq).unwrap_or(0),
        reply_to: None,
        reply_external: Value::Null,
        authority: "owner",
        attachments: attachments.to_vec(),
        account: Some(&account),
        required_binding: None,
    }) {
        Ok(rec) => Value::Object(rec),
        Err(_) => return false,
    };

    let put_item = json!({
        "namespace": "channels.v1",
        "user_id": owner,
        "key": outbox_key,
        "expected_version": 0,
        "value": built,
    });
    let (put_item, put_cmd_id) =
        scoped_record_put_command_id("ch-outbox-put", owner, &item_id, put_item);
    if client
        .command("record.put", put_item.as_object(), Some(&put_cmd_id), None)
        .is_err()
    {
        return false;
    }

    let active_key = format!("u{owner}/outbox-active/{thread_repr}/{queue_seq:020}-{item_id}");
    let put_index = json!({
        "namespace": "channels.v1",
        "user_id": owner,
        "key": active_key,
        "expected_version": 0,
        "value": {"itemId": item_id},
    });
    let (put_index, idx_cmd_id) =
        scoped_record_put_command_id("ch-outbox-idx", owner, &item_id, put_index);
    let _ = client.command("record.put", put_index.as_object(), Some(&idx_cmd_id), None);
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum QueueDrainOutcome {
    Empty,
    Dispatched,
    LaneBusy,
    Failed,
}

fn hydrate_queued_turn_config(
    ctx: &ServeContext,
    conversation_id: &str,
    next_config: &mut Map<String, Value>,
) {
    let missing_core = next_config
        .get("model")
        .and_then(Value::as_str)
        .is_none_or(|m| m.trim().is_empty())
        || !next_config.contains_key("sessionRole")
        || !next_config.contains_key("projectPath");
    if !missing_core {
        return;
    }
    let Ok(conv) = ctx.client.query(
        "conversation.get",
        json!({
            "user_id": ctx.owner_user_id,
            "conv_id": conversation_id,
            "derive_messages": false,
        })
        .as_object(),
        None,
        None,
    ) else {
        return;
    };
    let Some(settings) = conv
        .get("settings")
        .or_else(|| conv.pointer("/metadata/settings"))
        .and_then(Value::as_object)
    else {
        return;
    };
    for key in [
        "model",
        "fallbackModel",
        "provider_id",
        "preferredProviderId",
        "modelRef",
        "externalRuntime",
        tofu_oauth::antigravity::ATTEMPT_ACCOUNT,
        "thinkingDepth",
        "sessionRole",
        "projectPath",
        "projectPaths",
        "readOnlyPaths",
        "autoApply",
        "autoTranslate",
        "searchMode",
        "fetchEnabled",
        "browserEnabled",
        "codeExecEnabled",
        "memoryEnabled",
        "uiLang",
    ] {
        let should_fill = match next_config.get(key) {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.trim().is_empty(),
            _ => false,
        };
        if should_fill {
            if let Some(val) = settings.get(key).filter(|v| !v.is_null()) {
                if val.as_str().is_none_or(|s| !s.trim().is_empty()) {
                    next_config.insert(key.to_owned(), val.clone());
                }
            }
        }
    }
    if next_config
        .get("workspace")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        if let Some(path) = next_config
            .get("projectPath")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
        {
            next_config.insert("workspace".into(), json!(path));
        }
    }
    if next_config
        .get("sessionRole")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        let project = next_config
            .get("projectPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .trim_end_matches('/');
        let router_suffix = format!("/router/{}", ctx.owner_user_id);
        let watchdog_suffix = format!("/router/{}/.tofu-watchdog", ctx.owner_user_id);
        if settings.get("_globalRouter") == Some(&Value::Bool(true))
            || project.ends_with(&router_suffix)
        {
            next_config.insert("sessionRole".into(), json!("global_router_l0"));
        } else if settings.get("_routerWatchdog") == Some(&Value::Bool(true))
            || project.ends_with(&watchdog_suffix)
        {
            next_config.insert("sessionRole".into(), json!("watchdog"));
        } else if settings
            .get("_coordinatorProvision")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            next_config.insert("sessionRole".into(), json!("project_coordinator_l1"));
        } else if !project.is_empty()
            && !next_config
                .contains_key(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
            && settings.get("workerAssignmentId").is_none()
        {
            let mut hasher = sha2::Sha256::new();
            hasher.update(project.as_bytes());
            let bkey = format!("{}:{:x}", ctx.owner_user_id, hasher.finalize());
            let query = json!({
                "namespace": tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE,
                "key": bkey,
            });
            if let Ok(row) = ctx
                .client
                .query("record.get", query.as_object(), None, None)
            {
                if row.pointer("/value/conversationId").and_then(Value::as_str)
                    == Some(conversation_id)
                {
                    next_config.insert("sessionRole".into(), json!("project_coordinator_l1"));
                }
            }
        }
    }
}

/// Strip per-attempt and attended-only config keys from a queued Turn config
/// before `queue.enqueue` or `turn.create_pair`.
///
/// `turn.create_pair` refuses `_coordinatorReportScope` whenever `input_actor`
/// is not `"human"` or `dispatch_principal` is absent, refuses
/// `_automationAgentAttemptBinding` without `automation_agent`, refuses
/// `planMode: true` on `reply` turns, and rejects stale non-null
/// `_conversationExecutionIdentity.capabilityBinding` pinned to a previous
/// `(turnId, attemptId)`. Calling this both at steer-requeue time and at
/// queue-drain time keeps fresh requeues clean and self-heals already-queued
/// items persisted by earlier builds.
pub(super) fn sanitize_queued_turn_config(config: &mut Map<String, Value>, is_human: bool) {
    config.remove("_resumeSource");
    config.remove("_dispatchRequestStartedAtMs");
    config.remove("_automationAgentAttemptBinding");
    config.remove("planMode");
    if !is_human {
        config.remove(tofu_contracts::coordinator_report::ATTEMPT_SCOPE);
        config.remove("_conversationExecutionIdentity");
        config.remove(tofu_contracts::working_facts_records::ATTEMPT_SCOPE);
    } else if let Some(identity) = config
        .get_mut("_conversationExecutionIdentity")
        .and_then(Value::as_object_mut)
    {
        identity.insert("capabilityBinding".into(), Value::Null);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WorkerWorkspaceStatus {
    Present,
    Recreated,
}

fn run_git_worktree_cmd(canonical: &Path, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(canonical)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|err| format!("failed spawning git {:?}: {err}", args))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Err(if stderr.is_empty() { stdout } else { stderr })
    }
}

/// Ensure a delegated worker's workspace exists on disk before Round 0.
///
/// If the directory is missing (e.g. cleaned up or unmaterialized worktree),
/// attempts to cleanly re-materialize the git worktree from the assignment's
/// canonical repository and branch/baseCommit metadata. Returns `Err(detail)`
/// when the workspace cannot be materialized so the executor fails fast with
/// `workspace_unavailable` instead of burning tool rounds on `os error 2`.
pub(super) fn ensure_or_recreate_worker_workspace(
    workspace_dir: &Path,
    attempt_config: &Map<String, Value>,
) -> Result<WorkerWorkspaceStatus, String> {
    if workspace_dir.is_dir() {
        return Ok(WorkerWorkspaceStatus::Present);
    }
    let scope = attempt_config
        .get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
        .and_then(Value::as_object);
    let canonical_raw = scope
        .and_then(|s| {
            s.get("canonicalProjectPath")
                .or_else(|| s.get("projectPath"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            attempt_config
                .get("canonicalProjectPath")
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let branch = scope
        .and_then(|s| s.get("branch").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let base_commit = scope
        .and_then(|s| s.get("baseCommit").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(canonical_str) = canonical_raw else {
        return Err(format!(
            "worker workspace `{}` does not exist on disk and no canonicalProjectPath is recorded to recreate it",
            workspace_dir.display()
        ));
    };
    let canonical = Path::new(canonical_str);
    if !canonical.is_dir() {
        return Err(format!(
            "worker workspace `{}` does not exist on disk and canonical repository `{}` is missing",
            workspace_dir.display(),
            canonical.display()
        ));
    }
    let is_git = run_git_worktree_cmd(canonical, &["rev-parse", "--is-inside-work-tree"])
        .is_ok_and(|out| out.eq_ignore_ascii_case("true"));
    if !is_git {
        return Err(format!(
            "worker workspace `{}` does not exist on disk and `{}` is not a git repository",
            workspace_dir.display(),
            canonical.display()
        ));
    }
    if branch.is_none() && base_commit.is_none() {
        return Err(format!(
            "worker workspace `{}` does not exist on disk and neither branch nor baseCommit is recorded in assignment metadata",
            workspace_dir.display()
        ));
    }

    if let Some(parent) = workspace_dir.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "worker workspace `{}` missing and parent dir `{}` could not be created: {err}",
                    workspace_dir.display(),
                    parent.display()
                )
            })?;
        }
    }
    let _ = run_git_worktree_cmd(canonical, &["worktree", "prune"]);
    let ws_str = workspace_dir.to_string_lossy().into_owned();
    let recreate_res = if let Some(br) = branch {
        let branch_ref = format!("refs/heads/{br}");
        let branch_exists = run_git_worktree_cmd(
            canonical,
            &["rev-parse", "--verify", "--quiet", &branch_ref],
        )
        .is_ok();
        if branch_exists {
            run_git_worktree_cmd(canonical, &["worktree", "add", &ws_str, br])
        } else if let Some(base) = base_commit {
            let commit_spec = format!("{base}^{{commit}}");
            run_git_worktree_cmd(
                canonical,
                &["rev-parse", "--verify", "--quiet", &commit_spec],
            )
            .and_then(|_| {
                run_git_worktree_cmd(canonical, &["worktree", "add", "-b", br, &ws_str, base])
            })
        } else {
            Err(format!(
                "branch `{br}` not found and no baseCommit recorded"
            ))
        }
    } else if let Some(base) = base_commit {
        let commit_spec = format!("{base}^{{commit}}");
        run_git_worktree_cmd(
            canonical,
            &["rev-parse", "--verify", "--quiet", &commit_spec],
        )
        .and_then(|_| {
            run_git_worktree_cmd(canonical, &["worktree", "add", "--detach", &ws_str, base])
        })
    } else {
        Err("no branch or baseCommit recorded".into())
    };

    match recreate_res {
        Ok(_) if workspace_dir.is_dir() => Ok(WorkerWorkspaceStatus::Recreated),
        Ok(_) => Err(format!(
            "git worktree add succeeded but `{}` still does not exist on disk",
            workspace_dir.display()
        )),
        Err(err) => Err(format!(
            "worker workspace `{}` does not exist on disk and could not be recreated from `{}`: {err}",
            workspace_dir.display(),
            canonical.display()
        )),
    }
}

/// Drain the next queued Turn/message for `conversation_id` after terminal
/// settlement or idle-queue sweep so queued human, channel, and coordinator
/// turns always execute automatically once the lane becomes idle.
pub(super) fn drain_next_queued_turn(
    ctx: &ServeContext,
    conversation_id: &str,
    settled_config: &Map<String, Value>,
) -> QueueDrainOutcome {
    let _ = super::super::tools::conversation_supervision::coalesce_pending_watch_wakes(
        &ctx.client,
        ctx.owner_user_id,
        conversation_id,
        Some(ctx.data_root.as_path()),
    );
    let now_ms = now_unix_ms();
    let dequeue_payload = json!({
        "user_id": ctx.owner_user_id,
        "conv_id": conversation_id,
        "now_ms": now_ms,
        "lease_ms": WORKER_LEASE_MS,
    });
    let item = match ctx
        .client
        .command("queue.dequeue", dequeue_payload.as_object(), None, None)
    {
        Ok(val) if val.is_object() => val,
        Ok(_) => return QueueDrainOutcome::Empty,
        Err(_) => return QueueDrainOutcome::Failed,
    };
    let Some(queue_id) = item
        .get("queueId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return QueueDrainOutcome::Empty;
    };
    let row_scope = queue_row_scope::row_scope(&item, conversation_id);
    let scoped_command_id = |kind: &str, candidate: String| {
        bounded_receipt_command_id(
            kind,
            ctx.owner_user_id,
            candidate,
            &[conversation_id, queue_id, row_scope.scope.as_str()],
        )
    };
    if super::super::tools::conversation_supervision::queued_watch_wake_suppressed(
        &ctx.client,
        ctx.owner_user_id,
        conversation_id,
        &item,
        Some(ctx.data_root.as_path()),
    ) {
        let finalize_cmd = scoped_command_id(
            "queue-finalize-watch-suppressed",
            format!(
                "queue-finalize-watch-suppressed:{queue_id}:{}",
                row_scope.scope
            ),
        );
        let _ = ctx.client.command(
            "queue.finalize",
            json!({
                "user_id": ctx.owner_user_id,
                "conv_id": conversation_id,
                "queue_id": queue_id,
            })
            .as_object(),
            Some(&finalize_cmd),
            None,
        );
        return drain_next_queued_turn(ctx, conversation_id, settled_config);
    }

    // Case 1: Paired queued turn (has an existing pending attempt bound to `queue_id`).
    if let Some(attempt_id) = item
        .get("attemptId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let activate_payload = json!({
            "conversation_id": conversation_id,
            "user_id": ctx.owner_user_id,
            "queue_id": queue_id,
        });
        return match ctx.client.command(
            "turn.queue.activate",
            activate_payload.as_object(),
            None,
            None,
        ) {
            Ok(_) => {
                let dispatch_cmd = scoped_command_id(
                    "queue-activate-dispatch",
                    format!("queue-activate-dispatch:{queue_id}:{}", row_scope.scope),
                );
                if let Err(err) = dispatch_attempt_worker(
                    &ctx.client,
                    ctx.owner_user_id,
                    attempt_id,
                    now_unix_ms(),
                    &dispatch_cmd,
                ) {
                    eprintln!(
                        "tofu-engine serve: failed dispatching activated queue attempt {attempt_id}: {}",
                        err.message
                    );
                    QueueDrainOutcome::Failed
                } else {
                    if let Some(hook) = &ctx.wake_hook {
                        hook();
                    }
                    QueueDrainOutcome::Dispatched
                }
            }
            Err(err) if err.code == "turn_in_progress" => {
                let _ = ctx.client.command(
                    "queue.lease.release",
                    json!({"user_id": ctx.owner_user_id, "queue_id": queue_id}).as_object(),
                    None,
                    None,
                );
                QueueDrainOutcome::LaneBusy
            }
            Err(err) => {
                eprintln!(
                    "tofu-engine serve: turn.queue.activate failed for {queue_id}: {}",
                    err.message
                );
                QueueDrainOutcome::Failed
            }
        };
    }

    // Case 2: Turn-less queued item (created via `queue.enqueue` from steer
    // fallback, explicit `injectMode: "queue"`, requeued steer, or wake fallback).
    let payload_obj = item
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let text = payload_obj
        .get("content")
        .or_else(|| payload_obj.get("text"))
        .and_then(Value::as_str)
        .or_else(|| item.get("text").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    let has_media = payload_obj
        .get("images")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
        || payload_obj
            .get("attachments")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || payload_obj
            .get("videos")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || payload_obj
            .get("convRefs")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
    if text.trim().is_empty() && !has_media {
        let finalize_cmd = scoped_command_id(
            "queue-finalize",
            format!("queue-finalize:{queue_id}:{}", row_scope.scope),
        );
        let _ = ctx.client.command(
            "queue.finalize",
            json!({
                "user_id": ctx.owner_user_id,
                "conv_id": conversation_id,
                "queue_id": queue_id,
            })
            .as_object(),
            Some(&finalize_cmd),
            None,
        );
        return QueueDrainOutcome::Empty;
    }

    let kind = item.get("kind").and_then(Value::as_str).unwrap_or("real");
    let is_human = kind == "real"
        && payload_obj.get("_isVirtualUser") != Some(&Value::Bool(true))
        && payload_obj
            .get("author")
            .and_then(|author| author.get("actor").or_else(|| author.get("kind")))
            .and_then(Value::as_str)
            .is_none_or(|actor| actor == "human")
        && payload_obj
            .get("origin")
            .and_then(|origin| origin.get("initiator"))
            .and_then(Value::as_str)
            .is_none_or(|init| init == "human");

    let mut next_config = item
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // Inherit missing execution config fields from the just-settled turn.
    for key in [
        "model",
        "fallbackModel",
        "externalRuntime",
        tofu_oauth::antigravity::ATTEMPT_ACCOUNT,
        "sessionRole",
        "projectPath",
        "workspace",
        "projectPaths",
        "readOnlyPaths",
    ] {
        if !next_config.contains_key(key) {
            if let Some(val) = settled_config.get(key) {
                next_config.insert(key.to_owned(), val.clone());
            }
        }
    }
    if !next_config.contains_key(tofu_contracts::router_report_notice::ATTEMPT_DESTINATION) {
        if let Some(val) =
            settled_config.get(tofu_contracts::router_report_notice::ATTEMPT_DESTINATION)
        {
            next_config.insert(
                tofu_contracts::router_report_notice::ATTEMPT_DESTINATION.to_owned(),
                val.clone(),
            );
        }
    }
    if is_human {
        for key in [
            "_conversationExecutionIdentity",
            tofu_contracts::coordinator_report::ATTEMPT_SCOPE,
            tofu_contracts::working_facts_records::ATTEMPT_SCOPE,
        ] {
            if !next_config.contains_key(key) {
                if let Some(val) = settled_config.get(key) {
                    next_config.insert(key.to_owned(), val.clone());
                }
            }
        }
    }
    sanitize_queued_turn_config(&mut next_config, is_human);
    hydrate_queued_turn_config(ctx, conversation_id, &mut next_config);

    let explicit_command_id = payload_obj
        .get("_msgId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 256)
        .map(str::to_owned);
    let command_id = match explicit_command_id {
        Some(command_id) => command_id,
        None => {
            let scoped = queue_row_scope::scoped_drain_command_id(
                ctx.owner_user_id,
                conversation_id,
                queue_id,
                &row_scope,
            );
            if !row_scope.legacy {
                scoped
            } else {
                let legacy_command_id = format!("queue-drain:{queue_id}");
                match queue_row_scope::resolve_legacy_drain(
                    &ctx.client,
                    ctx.owner_user_id,
                    conversation_id,
                    queue_id,
                    &item,
                    &payload_obj,
                    &text,
                    kind,
                    is_human,
                    &legacy_command_id,
                    &scoped,
                ) {
                    Ok(queue_row_scope::LegacyDrainResolution::NewScoped(command_id)) => command_id,
                    Ok(queue_row_scope::LegacyDrainResolution::ReplayLegacy(command_id)) => {
                        command_id
                    }
                    Ok(queue_row_scope::LegacyDrainResolution::Preserve(reason)) => {
                        eprintln!(
                            "tofu-engine serve: preserving queue row {queue_id} on {conversation_id} (instance {}): legacy committed attempt ownership is unprovable: {reason}",
                            row_scope.row_instance_id.as_deref().unwrap_or("")
                        );
                        let _ = ctx.client.command(
                            "queue.lease.release",
                            json!({"user_id": ctx.owner_user_id, "queue_id": queue_id}).as_object(),
                            None,
                            None,
                        );
                        return QueueDrainOutcome::Failed;
                    }
                    Err(reason) => {
                        eprintln!(
                            "tofu-engine serve: preserving queue row {queue_id} on {conversation_id} after legacy ownership probe failure: {reason}"
                        );
                        let _ = ctx.client.command(
                            "queue.lease.release",
                            json!({"user_id": ctx.owner_user_id, "queue_id": queue_id}).as_object(),
                            None,
                            None,
                        );
                        return QueueDrainOutcome::Failed;
                    }
                }
            }
        }
    };
    let input_projection = queue_row_scope::queued_input_projection(
        &payload_obj,
        &text,
        kind,
        is_human,
        &command_id,
        now_ms as i64,
    );

    let mut pair_payload = Map::new();
    pair_payload.insert("conversation_id".into(), json!(conversation_id));
    pair_payload.insert("user_id".into(), json!(ctx.owner_user_id));
    pair_payload.insert("command_id".into(), json!(command_id));
    pair_payload.insert("lane_id".into(), json!("main"));
    pair_payload.insert("actor".into(), json!("assistant"));
    pair_payload.insert("kind".into(), json!("reply"));
    pair_payload.insert(
        "input_actor".into(),
        json!(if is_human { "human" } else { "virtual_user" }),
    );
    pair_payload.insert("input_kind".into(), json!("input"));
    pair_payload.insert("input_projection".into(), Value::Object(input_projection));
    pair_payload.insert("dispatch_worker".into(), json!(true));
    pair_payload.insert(
        "dispatch_mode".into(),
        json!(tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE),
    );
    pair_payload.insert("require_lane_idle".into(), json!(true));
    pair_payload.insert("reject_if_human_queued".into(), json!(false));
    if is_human {
        let valid_principal = next_config
            .get("_conversationExecutionIdentity")
            .filter(|id| {
                id.get("version").and_then(Value::as_u64) == Some(1)
                    && id.get("attended") == Some(&Value::Bool(true))
            })
            .and_then(|id| id.get("principal"))
            .filter(|p| {
                p.is_object()
                    && p.get("kind").and_then(Value::as_str) == Some("user")
                    && p.get("owner_user_id").and_then(Value::as_u64) == Some(ctx.owner_user_id)
            })
            .cloned();
        if let Some(principal) = valid_principal {
            pair_payload.insert("dispatch_principal".into(), principal);
        } else {
            // `turn.create_pair` requires a valid `dispatch_principal` whenever
            // `_coordinatorReportScope` or `_conversationExecutionIdentity` is
            // carried; strip stale/malformed attended keys so activation succeeds.
            next_config.remove(tofu_contracts::coordinator_report::ATTEMPT_SCOPE);
            next_config.remove("_conversationExecutionIdentity");
        }
    }
    pair_payload.insert("config".into(), Value::Object(next_config));

    let receipt_cmd = scoped_command_id(
        "queue-drain",
        format!(
            "queue-drain:{conversation_id}:{queue_id}:{}",
            row_scope.scope
        ),
    );
    match ctx.client.command(
        "turn.create_pair",
        Some(&pair_payload),
        Some(&receipt_cmd),
        None,
    ) {
        Ok(_) => {
            let finalize_cmd = scoped_command_id(
                "queue-finalize",
                format!("queue-finalize:{queue_id}:{}", row_scope.scope),
            );
            let _ = ctx.client.command(
                "queue.finalize",
                json!({
                    "user_id": ctx.owner_user_id,
                    "conv_id": conversation_id,
                    "queue_id": queue_id,
                })
                .as_object(),
                Some(&finalize_cmd),
                None,
            );
            if let Some(hook) = &ctx.wake_hook {
                hook();
            }
            QueueDrainOutcome::Dispatched
        }
        Err(err) if err.code == "turn_in_progress" => {
            let _ = ctx.client.command(
                "queue.lease.release",
                json!({"user_id": ctx.owner_user_id, "queue_id": queue_id}).as_object(),
                None,
                None,
            );
            QueueDrainOutcome::LaneBusy
        }
        Err(err) if err.code == "database_protocol_error" => {
            // A non-retryable protocol error (e.g. a legacy malformed queue item)
            // will never succeed on future lease replays. Finalize it out of the
            // head of the queue so it cannot wedge the Coordinator forever.
            eprintln!(
                "tofu-engine serve: retiring unactivatable queued item {queue_id} on {conversation_id}: {}: {}",
                err.code, err.message
            );
            let finalize_cmd = scoped_command_id(
                "queue-finalize-poison",
                format!("queue-finalize-poison:{queue_id}:{}", row_scope.scope),
            );
            let _ = ctx.client.command(
                "queue.finalize",
                json!({
                    "user_id": ctx.owner_user_id,
                    "conv_id": conversation_id,
                    "queue_id": queue_id,
                })
                .as_object(),
                Some(&finalize_cmd),
                None,
            );
            QueueDrainOutcome::Failed
        }
        Err(err) => {
            eprintln!(
                "tofu-engine serve: failed activating queued item {queue_id} on {conversation_id}: {}: {}",
                err.code, err.message
            );
            let _ = ctx.client.command(
                "queue.lease.release",
                json!({"user_id": ctx.owner_user_id, "queue_id": queue_id}).as_object(),
                None,
                None,
            );
            QueueDrainOutcome::Failed
        }
    }
}

/// Self-healing idle-queue and unbound-attempt backstop run by `tofu-engine serve`
/// on boot, on `"wake"` RPCs, and on periodic horizon re-anchors:
///
/// 1. Read-only `queue.conversations.list_all(reap_probe)` + `queue.reap` only when
///    expired queue leases actually exist (zero writes when idle).
/// 2. Read-only `turn.attempt.dispatchable.list` to bind & dispatch any accepted
///    unbound `pending` attempts.
/// 3. For every queued conversation owned by `ctx.owner_user_id` with no active
///    worker job and no live in-memory turn, drain its highest-priority queued item.
///    If draining reports `turn_in_progress` despite zero live execution, trigger
///    `turn.recover` for orphaned non-worker attempts and retry once.
pub(super) fn sweep_idle_queues_and_dispatchables(ctx: &ServeContext) -> usize {
    let now_ms = now_unix_ms();
    let mut dispatched = 0usize;

    // 0. Dispatch any accepted unbound pending attempts (`taskId == ""`) before
    //    orphan reconciliation so freshly eligible attempts are already bound
    //    with a live worker job when Step 1 inspects delegated assignments.
    if let Ok(Value::Array(attempts)) = ctx.client.query(
        "turn.attempt.dispatchable.list",
        json!({
            "created_before_ms": now_ms.saturating_sub(2_000),
            "limit": 16,
        })
        .as_object(),
        None,
        None,
    ) {
        for row in attempts {
            let row_owner = row
                .get("ownerUserId")
                .or_else(|| row.get("userId"))
                .and_then(Value::as_u64);
            if row_owner != Some(ctx.owner_user_id) {
                continue;
            }
            let Some(attempt_id) = row
                .pointer("/attempt/attemptId")
                .or_else(|| row.get("attemptId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let cmd_id = format!("dispatchable-backstop:{attempt_id}");
            if dispatch_attempt_worker(&ctx.client, ctx.owner_user_id, attempt_id, now_ms, &cmd_id)
                .is_ok()
            {
                dispatched += 1;
            }
        }
    }

    // 1. Deterministically reconcile any delegated workers whose stored status
    //    is still `running`/`pending` despite having zero live worker jobs.
    let _ = super::super::tools::coordination_runtime::reconcile_orphaned_delegated_workers(
        &ctx.client,
        ctx.owner_user_id,
        &ctx.data_root,
        Some(&ctx.registry),
    );

    // 2. Read-only probe of all queued conversations and expired queue leases.
    let probe = match ctx.client.query(
        "queue.conversations.list_all",
        json!({
            "reap_probe_contract": "tofu.queue.reap-probe/v1",
            "now_ms": now_ms,
        })
        .as_object(),
        None,
        None,
    ) {
        Ok(val) => val,
        Err(_) => return dispatched,
    };

    if probe.get("hasExpiredLeases") == Some(&Value::Bool(true)) {
        let _ = ctx.client.command(
            "queue.reap",
            json!({"now_ms": now_ms, "force_reclaim": false}).as_object(),
            None,
            None,
        );
    }

    let mut conversations: Vec<String> = probe
        .get("conversations")
        .and_then(Value::as_array)
        .or_else(|| probe.as_array())
        .map(|rows| {
            rows.iter()
                .filter(|row| row.get("userId").and_then(Value::as_u64) == Some(ctx.owner_user_id))
                .filter_map(|row| {
                    row.get("convId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();

    // Compact legacy queued watch wakes across ALL queued conversations —
    // even busy lanes — so stale/duplicate watch bursts shrink immediately.
    for conv_id in &conversations {
        let _ = super::super::tools::conversation_supervision::coalesce_pending_watch_wakes(
            &ctx.client,
            ctx.owner_user_id,
            conv_id,
            Some(ctx.data_root.as_path()),
        );
    }

    let unread_inbox_targets =
        super::super::tools::lead_inbox::list_owner_unread_lead_inbox_targets(
            &ctx.client,
            ctx.owner_user_id as i64,
        )
        .unwrap_or_default();

    if conversations.is_empty() && unread_inbox_targets.is_empty() {
        return dispatched;
    }

    // Build busy set once (O(active_jobs)) so active conversations incur zero queue writes.
    let mut busy_convs: HashSet<String> = ctx
        .registry
        .list_owned(ctx.owner_user_id)
        .into_iter()
        .filter_map(|row| {
            row.get("conversationId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .collect();
    if let Ok(Value::Array(active_jobs)) = ctx.client.query(
        "worker_job.active.list",
        json!({
            "user_id": ctx.owner_user_id,
            "task_kinds": [CONVERSATION_JOB_KIND, PLANNER_JOB_KIND],
        })
        .as_object(),
        None,
        None,
    ) {
        for row in active_jobs {
            if let Some(cid) = row
                .get("conversationId")
                .or_else(|| row.get("convId"))
                .or_else(|| row.pointer("/payload/conversationId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                busy_convs.insert(cid.to_owned());
            }
        }
    }

    // Ensure idle Leads with unread `lead.inbox.v1` items get ONE coalesced
    // dirty-bit wake and are included in this sweep's drain pass.
    // (Busy-lane watch compaction already ran above for all queued conversations.)
    for target_conv in unread_inbox_targets {
        if busy_convs.contains(&target_conv) {
            continue;
        }
        let _ = super::super::tools::lead_inbox::ensure_coalesced_inbox_wake(
            &ctx.client,
            ctx.owner_user_id as i64,
            &target_conv,
            "unread lead inbox items pending",
        );
        if !conversations.contains(&target_conv) {
            conversations.push(target_conv);
        }
    }

    let mut ran_orphan_recovery = false;
    let empty_cfg = Map::new();
    for conv_id in conversations {
        if busy_convs.contains(&conv_id) {
            continue;
        }
        match drain_next_queued_turn(ctx, &conv_id, &empty_cfg) {
            QueueDrainOutcome::Dispatched => {
                dispatched += 1;
            }
            QueueDrainOutcome::LaneBusy if !ran_orphan_recovery => {
                ran_orphan_recovery = true;
                let recovered = super::recover_orphaned_non_worker_turns(
                    &ctx.client,
                    ctx.owner_user_id,
                    now_ms.saturating_sub(5_000),
                );
                if recovered > 0
                    && drain_next_queued_turn(ctx, &conv_id, &empty_cfg)
                        == QueueDrainOutcome::Dispatched
                {
                    dispatched += 1;
                }
            }
            _ => {}
        }
    }
    if dispatched > 0 {
        if let Some(hook) = &ctx.wake_hook {
            hook();
        }
    }
    dispatched
}

pub(super) fn interruptible_sleep(wait_state: &(Mutex<bool>, Condvar), duration: Duration) {
    let (lock, cv) = wait_state;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard {
        return;
    }
    let _ = cv.wait_timeout(guard, duration);
}

fn should_adopt_unattended_checkpoint(attempt: &Value, has_resume_source: bool) -> bool {
    has_resume_source
        && !matches!(
            attempt["operation"].as_str(),
            Some("regenerate" | "generate")
        )
}

fn refusal_resume_options(cause: &str, code: &str) -> Value {
    if cause == "checkpoint_refused" {
        json!([{"operation": "regenerate", "anchor": {}}])
    } else if code.starts_with("checkpoint_")
        || cause.starts_with("checkpoint_")
        || matches!(
            code,
            "uncertain_tool_effect"
                | "successor_lineage_mismatch"
                | "successor_not_accepted"
                | "successor_superseded"
        )
    {
        json!([{"operation": "regenerate", "anchor": {"type": "turn_start"}}])
    } else {
        json!([])
    }
}

fn settle_checkpoint_refusal(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    claim: &WorkerClaim,
    code: &str,
    detail: &str,
) {
    settle_attempt_refusal(
        ctx,
        identity,
        claim,
        "checkpoint_refused",
        code,
        detail,
        "checkpoint_refused",
    );
}

fn settle_attempt_refusal(
    ctx: &ServeContext,
    identity: &StorageIdentity,
    claim: &WorkerClaim,
    finish_reason: &str,
    code: &str,
    detail: &str,
    cause: &str,
) {
    let command_prefix = if cause == "checkpoint_refused" {
        "checkpoint-refused"
    } else {
        cause
    };
    let settled = (|| {
        let turn = read_turn_record(
            &ctx.client,
            identity.owner_user_id,
            &identity.conversation_id,
            &identity.turn_id,
        )
        .ok()?;
        if turn["currentAttemptId"] != identity.attempt_id || turn["status"] != "running" {
            return None;
        }
        let revision = turn["projectionRevision"].as_u64()?;
        let claim_state =
            verify_worker_claim_state(&ctx.client, &identity.task_id, claim, now_unix_ms()).ok()?;
        if claim_state["ok"] != true {
            return None;
        }
        if worker_cancellation_requested(&claim_state) {
            let projection = turn["projection"].as_object()?.clone();
            let response = retire_attempt_interrupted(
                &ctx.client,
                identity,
                revision,
                projection,
                1,
                "user_abort",
                now_unix_ms(),
                Some(claim),
                &format!(
                    "stop-checkpoint:{}:{}",
                    identity.attempt_id, claim.fencing_token
                ),
            )
            .ok()?;
            return (response["applied"] == true)
                .then_some(("cancelled", pending_interruption_error("user_abort")));
        }
        let redacted_detail: String = super::super::redaction::redact_tool_content(
            ctx.redactor.as_ref(),
            ctx.owner_user_id,
            detail,
        )
        .trim()
        .chars()
        .take(1200)
        .collect();
        let error_message = if redacted_detail.is_empty() {
            code.to_owned()
        } else {
            redacted_detail.clone()
        };
        let error = json!({
            "code": code,
            "kind": code,
            "message": error_message,
            "detail": redacted_detail,
        });
        let mut events =
            super::super::events::Emitter::new(&identity.task_id, &identity.attempt_id);
        let terminal_event = events
            .emit(
                "done",
                json!({
                    "finishReason": finish_reason,
                    "error": {"kind": code, "detail": redacted_detail},
                }),
            )
            .ok()?;
        let payload = json!({
            "attempt_id":identity.attempt_id,"task_id":identity.task_id,"user_id":identity.owner_user_id,
            "worker_claim":claim.to_json(),"terminal":true,"status":"failed",
            "event_type":"terminal_settlement","error":error,
            "task_event":{"task_id":identity.task_id,"sequence":1,"user_id":identity.owner_user_id,
                "event":terminal_event},
            "settlement":{"outcome":"failed","cause":cause,"error":error,
                "resumeOptions":refusal_resume_options(cause, code)},
            "projection_patch":{"version":1,"baseRevision":revision,"targetRevision":revision.checked_add(1)?,
                "operations":[{"op":"set","path":[],"value":turn["projection"]}]},
        });
        ctx.client
            .command(
                "turn.event.record",
                payload.as_object(),
                Some(&format!(
                    "{command_prefix}:{}:{}",
                    identity.attempt_id, claim.fencing_token
                )),
                None,
            )
            .ok()
            .filter(|result| result["applied"] == true)
            .map(|_| ("failed", error))
    })();
    if let Some((status, error)) = settled {
        eprintln!(
            "tofu-engine serve: attempt {} settled as {status} with {code}: {detail}",
            identity.attempt_id
        );
        ctx.registry.set_status(&identity.task_id, status);
        if code == "budget_exceeded" {
            finish_budget_worker_job(ctx, &identity.task_id, claim, status, error);
        } else {
            finish_worker_job(&ctx.client, &identity.task_id, claim, status, error);
        }
        if let Ok(att) = read_attempt(
            &ctx.client,
            identity.owner_user_id,
            &identity.attempt_id,
            true,
        ) {
            if let Some(worker_scope) = att.pointer("/config").and_then(|c| {
                c.get(super::super::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY)
            }) {
                super::super::tools::coordination_runtime::settle_delegated_worker_attempt(
                    &ctx.client,
                    identity.owner_user_id,
                    &identity.conversation_id,
                    Some(&identity.attempt_id),
                    worker_scope,
                    if status == "cancelled" {
                        "cancelled"
                    } else {
                        "failed"
                    },
                    "",
                    Some(code),
                    &ctx.data_root,
                    None,
                );
            }
        }
        drain_next_queued_turn(ctx, &identity.conversation_id, &Map::new());
    } else {
        eprintln!(
            "tofu-engine serve: {cause} refusal could not settle {}",
            identity.attempt_id
        );
        finish_worker_job(
            &ctx.client,
            &identity.task_id,
            claim,
            "failed",
            json!({"code": code, "detail": detail}),
        );
    }
}

fn finish_budget_worker_job(
    ctx: &ServeContext,
    task: &str,
    claim: &WorkerClaim,
    status: &str,
    error: Value,
) {
    if let Some(closed) = finish_worker_job(&ctx.client, task, claim, status, error) {
        if closed["status"].as_str() == Some("cancelled") && status != "cancelled" {
            ctx.registry.set_status(task, "cancelled");
        }
    }
}

pub(super) fn propagate_cancel_hints(
    client: &StorageV2Client,
    registry: &ActiveTurnRegistry,
    worker_id: &str,
    reply: &Value,
) {
    let Some(hints) = reply.get("cancelTasks") else {
        return;
    };
    let tasks = match hints {
        Value::Array(tasks) if tasks.is_empty() => return,
        Value::Array(tasks) => Some(tasks),
        Value::Null => None,
        _ => return,
    };
    let owner = client.owner_id();
    for turn in registry.list_owned(owner) {
        let Some(task_id) = turn["id"].as_str() else {
            continue;
        };
        if turn["aborted"] == true
            || tasks.is_some_and(|tasks| !tasks.iter().any(|task| task.as_str() == Some(task_id)))
        {
            continue;
        }
        // A missed notification invalidates the cache, and every hint must
        // still agree with the owned durable job before it stops local work.
        let query = json!({"task_id":task_id,"user_id":owner});
        if client
            .query("worker_job.get", query.as_object(), None, None)
            .is_ok_and(|job| {
                job["taskId"] == task_id
                    && job["claimOwner"] == worker_id
                    && job["status"] == "running"
                    && worker_cancellation_requested(&job)
            })
        {
            let _ = registry.cancel_task(task_id, "attempt_stopped_by_user");
        }
    }
}

/// Non-blocking DAG worker-lease heartbeat sink for split-process DAG workers
/// executing inside `tofu-engine serve`. Mirrors `tofu-server`'s `DispatchLeasePulse`
/// so long-running split-process DAG workers continuously renew their `task_nodes`
/// lease and publish live step/file progress without blocking tool rounds.
struct EngineDagLeasePulse {
    tx: Option<std::sync::mpsc::Sender<(String, u32)>>,
    conversation_id: String,
}

impl EngineDagLeasePulse {
    fn is_file_write_tool(tool_name: &str) -> bool {
        matches!(
            tool_name,
            "write_file"
                | "edit_file"
                | "multi_edit"
                | "delete_file"
                | "move_file"
                | "apply_patch"
                | "create_file"
                | "patch_file"
        )
    }

    fn start(
        client: Arc<StorageV2Client>,
        owner_user_id: i64,
        project_path: String,
        node_id: String,
        conversation_id: String,
    ) -> Arc<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<(String, u32)>();
        let thread_conv = conversation_id.clone();
        let tx = std::thread::Builder::new()
            .name("tofu-engine-dag-lease".to_owned())
            .spawn(move || {
                while let Ok((mut tool, mut delta)) = rx.recv() {
                    while let Ok((next_tool, next_delta)) = rx.try_recv() {
                        tool = next_tool;
                        delta = delta.saturating_add(next_delta);
                    }
                    let _ = Self::heartbeat_once(
                        &client,
                        owner_user_id,
                        &project_path,
                        &node_id,
                        &thread_conv,
                        Some(tool),
                        delta,
                        now_unix_ms() as i64,
                    );
                }
            })
            .ok()
            .map(|_| tx);
        Arc::new(Self {
            tx,
            conversation_id,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn heartbeat_once(
        client: &StorageV2Client,
        owner: i64,
        project_path: &str,
        node_id: &str,
        conversation_id: &str,
        tool_name: Option<String>,
        touched_files_delta: u32,
        now_ms: i64,
    ) -> Result<bool, String> {
        use std::collections::BTreeMap;
        use tofu_project::topology_tracker::{
            record_worker_step_heartbeat, DagTaskNode, TaskNodeState,
        };
        const MAX_CAS_RETRIES: usize = 8;

        for attempt in 1..=MAX_CAS_RETRIES {
            let query = json!({
                "user_id": owner,
                "project_path": project_path,
                "collection": "task_nodes",
                "id": node_id,
            });
            let raw = client
                .query("project.dispatch.get", query.as_object(), None, None)
                .map_err(|e| e.diagnostic())?;
            if raw.is_null() {
                return Ok(false);
            }
            let version = raw.get("version").and_then(Value::as_i64).unwrap_or(0);
            let value = raw.get("value").cloned().unwrap_or(Value::Null);
            let Ok(node) = serde_json::from_value::<DagTaskNode>(value) else {
                return Ok(false);
            };
            let TaskNodeState::Running {
                ref worker_conv_id, ..
            } = node.state
            else {
                return Ok(false);
            };
            if worker_conv_id != conversation_id {
                return Ok(false);
            }
            let mut nodes: BTreeMap<String, DagTaskNode> = BTreeMap::new();
            nodes.insert(node.node_id.clone(), node);
            record_worker_step_heartbeat(
                &mut nodes,
                node_id,
                tool_name.clone(),
                touched_files_delta,
                now_ms,
            )?;
            let updated = nodes.remove(node_id).expect("node exists");
            let commit = json!({
                "user_id": owner,
                "project_path": project_path,
                "changes": [{
                    "collection": "task_nodes",
                    "id": node_id,
                    "expected_version": version,
                    "value": serde_json::to_value(&updated).map_err(|e| e.to_string())?,
                }],
            });
            match client.command("project.dispatch.commit", commit.as_object(), None, None) {
                Ok(_) => return Ok(true),
                Err(err) if err.code == "database_conflict" && attempt < MAX_CAS_RETRIES => {
                    std::thread::sleep(Duration::from_millis(3 * attempt as u64));
                }
                Err(err) => return Err(err.diagnostic()),
            }
        }
        Ok(false)
    }
}

impl super::super::tools::DagPulseSink for EngineDagLeasePulse {
    fn record_tool_step(&self, pulse: &super::super::tools::ToolStepPulse) {
        if pulse.conversation_id != self.conversation_id {
            return;
        }
        if let Some(ref tx) = self.tx {
            let delta = u32::from(!pulse.is_error && Self::is_file_write_tool(&pulse.tool_name));
            let _ = tx.send((pulse.tool_name.clone(), delta));
        }
    }
}

#[cfg(all(test, unix))]
pub(super) mod settlement_and_queue_tests {
    use super::*;
    use crate::engine::redaction::ExactValueRedactor;
    use crate::engine::tools::SessionRole;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicUsize;
    use tofu_db::daemon::{serve_supervised, DaemonConfig};
    use tofu_db::engine::Engine;
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};

    pub(in crate::engine::serve) fn test_serve_context(
        client: Arc<StorageV2Client>,
        data_root: PathBuf,
        owner: u64,
        wake_hits: Arc<AtomicUsize>,
        outbox_hits: Arc<AtomicUsize>,
    ) -> ServeContext {
        let web_config = WebToolConfig::default();
        let oauth_transport = Arc::new(RustlsOAuthRefreshTransport {
            web_config: web_config.clone(),
        });
        let oauth_manager = OAuthTokenManager::new(
            Arc::new(Arc::clone(&client)),
            oauth_transport,
            SecretKeySource::ConfigDir(data_root.join("config")),
        );
        ServeContext {
            client,
            owner_user_id: owner,
            data_root: data_root.clone(),
            provider_base_url: None,
            storage_capabilities: Arc::new(StorageCapabilityAuthority::fixed(
                tofu_storage_client::StorageBackend::Sqlite.capabilities(),
                json!({
                    "ready": true,
                    tofu_contracts::coordinator_report::PUBLICATION_CAPABILITY: 1,
                }),
            )),
            trading_replay: None,
            worker_id: "serve-test-worker".into(),
            registry: ActiveTurnRegistry::new(),
            swarms: super::super::super::resident::SwarmSessionRegistry::new(),
            human_gates: PendingHumanGateRegistry::new(),
            transport: Arc::new(HttpStreamingTransport::new().unwrap()),
            circuit_breaker: ProviderCircuitBreaker::new(3, Duration::from_secs(30)),
            oauth_manager,
            redactor: Arc::new(ExactValueRedactor::new(std::iter::empty::<(&str, &str)>())),
            mcp_client: None,
            web_config,
            domain_cli: DomainCliPool::new(),
            browser: tofu_browser::bridge::BrowserBridge::new(data_root.join("config")),
            scratch: None,
            #[cfg(target_os = "linux")]
            skill_transfer_scratch: std::sync::OnceLock::new(),
            compaction_pool: std::sync::OnceLock::new(),
            auto_resume_pause_guard: None,
            wake_hook: Some(Arc::new(move || {
                wake_hits.fetch_add(1, Ordering::SeqCst);
            })),
            channel_outbox_wake: Some(Arc::new(move |_| {
                outbox_hits.fetch_add(1, Ordering::SeqCst);
            })),
            shutdown: Arc::new(AtomicBool::new(false)),
            shutdown_cancel: CancelToken::new(),
        }
    }

    #[test]
    fn settlement_enqueues_canonical_channel_outbox_respects_silence_and_drains_queue() {
        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let owner = 7u64;
        let root_path = std::env::temp_dir().join(format!(
            "tofu-serve-settlement-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::create_dir_all(&root_path).unwrap();
        let db_dir = root_path.join("tofudb");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(&db_dir, owner, Some(1), &mut SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, owner, Some(1)))
                .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

        let wake_hits = Arc::new(AtomicUsize::new(0));
        let outbox_hits = Arc::new(AtomicUsize::new(0));
        let ctx = test_serve_context(
            Arc::clone(&client),
            root_path.clone(),
            owner,
            Arc::clone(&wake_hits),
            Arc::clone(&outbox_hits),
        );

        let cmd_thread = "wechat:uid:mfrggzdfmztwq2lk";
        // Seed Global Router conversation + enabled WeChat command chat account/thread in `channels.v1`.
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": "conv-router-1",
                    "user_id": owner,
                    "settings": {"model": "test-model"},
                })
                .as_object(),
                Some("seed-router-conv"),
                None,
            )
            .unwrap();
        client
            .command(
                "record.put",
                json!({
                    "namespace": "channels.v1",
                    "user_id": owner,
                    "key": format!("u{owner}/account/wechat"),
                    "value": {
                        "channel": "wechat",
                        "enabled": true,
                        "identity": {"accountId": "wx-bot-1"},
                        "commandChat": cmd_thread,
                    },
                    "expected_version": 0,
                })
                .as_object(),
                Some("seed-cmd-account"),
                None,
            )
            .unwrap();
        client
            .command(
                "record.put",
                json!({
                    "namespace": "channels.v1",
                    "user_id": owner,
                    "key": format!("u{owner}/thread/{cmd_thread}"),
                    "value": {
                        "key": cmd_thread,
                        "channel": "wechat",
                        "outboxSeq": 0,
                    },
                    "expected_version": 0,
                })
                .as_object(),
                Some("seed-cmd-thread"),
                None,
            )
            .unwrap();

        // 1. Channel-originated human turn -> canonical outbox + active index + wake!
        let pair1 = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": "conv-router-1",
                    "user_id": owner,
                    "command_id": "cmd-ch-1",
                    "input_actor": "human",
                    "input_projection": {
                        "role": "user",
                        "content": "Status update?",
                        "origin": {
                            "initiator": "human",
                            "channel": {"channel": "wechat", "thread": cmd_thread, "eventIds": ["e1"]},
                        },
                    },
                    "config": {"model": "test-model"},
                })
                .as_object(),
                Some("cmd-ch-1"),
                None,
            )
            .unwrap();
        let turn1 = pair1["attempt"]["turnId"].as_str().unwrap().to_owned();
        let att1 = pair1["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let cfg1 = json!({"model": "test-model"}).as_object().cloned().unwrap();
        settle_channel_outbox_delivery(
            &ctx,
            "conv-router-1",
            &turn1,
            &att1,
            SessionRole::GlobalRouterL0,
            &cfg1,
            "succeeded",
            "All systems green [END_TURN: done]",
            None,
            None,
        );
        assert_eq!(outbox_hits.load(Ordering::SeqCst), 1);
        let expected_id1 = tofu_channels_router::channels::runtime::outbox_item_id(
            owner as i64,
            cmd_thread,
            &turn1,
        );
        let item1 = client
            .query(
                "record.get",
                json!({
                    "namespace": "channels.v1",
                    "user_id": owner,
                    "key": format!("u{owner}/outbox/{expected_id1}"),
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(item1["value"]["text"], "All systems green");
        let active1 = client
            .query(
                "record.get",
                json!({
                    "namespace": "channels.v1",
                    "user_id": owner,
                    "key": format!("u{owner}/outbox-active/{cmd_thread}/{:020}-{expected_id1}", 1),
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(active1["value"]["itemId"], expected_id1);

        // 2. Deliberate `[SILENT]` on a succeeded nonhuman notice -> NO outbox write!
        let pair2 = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": "conv-router-1",
                    "user_id": owner,
                    "command_id": "cmd-nh-silent",
                    "input_actor": "virtual_user",
                    "input_projection": {
                        "role": "user",
                        "content": "[Project Report] Background heartbeat",
                        "_isVirtualUser": true,
                    },
                    "config": {"model": "test-model"},
                })
                .as_object(),
                Some("cmd-nh-silent"),
                None,
            )
            .unwrap();
        let turn2 = pair2["attempt"]["turnId"].as_str().unwrap().to_owned();
        let att2 = pair2["attempt"]["attemptId"].as_str().unwrap().to_owned();
        settle_channel_outbox_delivery(
            &ctx,
            "conv-router-1",
            &turn2,
            &att2,
            SessionRole::GlobalRouterL0,
            &cfg1,
            "succeeded",
            "[SILENT]",
            None,
            None,
        );
        assert_eq!(outbox_hits.load(Ordering::SeqCst), 1);

        // 2b. Planned server_shutdown / user_abort / lead_hold cancellation on a
        // nonhuman notice must NOT emit a false-alarm channel warning!
        for benign_reason in [
            Some("server_shutdown"),
            Some("user_abort"),
            Some("real_message_preempts_vu"),
            Some("lead_hold"),
            None,
        ] {
            settle_channel_outbox_delivery(
                &ctx,
                "conv-router-1",
                &turn2,
                &att2,
                SessionRole::GlobalRouterL0,
                &cfg1,
                "cancelled",
                "",
                None,
                benign_reason,
            );
            assert_eq!(
                outbox_hits.load(Ordering::SeqCst),
                1,
                "benign cancel reason {benign_reason:?} must not enqueue outbox alert"
            );
        }

        // 3. Failed nonhuman notice on Global Router (C5) -> explicit failure warning in outbox!
        settle_channel_outbox_delivery(
            &ctx,
            "conv-router-1",
            &turn2,
            &att2,
            SessionRole::GlobalRouterL0,
            &cfg1,
            "failed",
            "",
            Some("provider_timeout"),
            None,
        );
        assert_eq!(outbox_hits.load(Ordering::SeqCst), 2);
        let expected_id2 = tofu_channels_router::channels::runtime::outbox_item_id(
            owner as i64,
            cmd_thread,
            &format!("{turn2}:notice-warning"),
        );
        let item2 = client
            .query(
                "record.get",
                json!({
                    "namespace": "channels.v1",
                    "user_id": owner,
                    "key": format!("u{owner}/outbox/{expected_id2}"),
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let text2 = item2["value"]["text"].as_str().unwrap_or("");
        assert!(text2.contains("provider_timeout"), "{item2}");
        assert!(
            text2.contains("Notice: [Project Report] Background heartbeat"),
            "warning must name which notice failed: {item2}"
        );

        // 3b. Pure classification checks for system-fault interruptions, no
        // `(status): status` duplication, localization (`zh` vs `en`), and JSON error unwrapping.
        assert!(classify_terminal_channel_delivery(
            "t-shut",
            "cancelled",
            true,
            false,
            "",
            "[Worker Settlement Notice · assignment_id=asgn-1]\nBody",
            None,
            None,
            true,
            "en",
        )
        .is_none());

        let (reaper_msg, reaper_key) = classify_terminal_channel_delivery(
            "t-reap",
            "cancelled",
            true,
            false,
            "",
            "[Worker Settlement Notice · assignment_id=asgn-2]\nBody",
            None,
            Some(crate::engine::abort::STUCK_NO_PROGRESS),
            false,
            "en",
        )
        .expect("stuck-task reaper interruption on nonhuman notice must still alert");
        assert_eq!(reaper_key, "t-reap:notice-warning");
        assert!(reaper_msg.contains("stuck-task reaper"), "{reaper_msg}");
        assert!(
            reaper_msg.contains("Notice: Worker Settlement Notice · assignment_id=asgn-2"),
            "{reaper_msg}"
        );
        assert!(
            !reaper_msg.contains("(cancelled): cancelled"),
            "{reaper_msg}"
        );

        let (no_dup_fail, _) = classify_terminal_channel_delivery(
            "t-fail",
            "failed",
            true,
            false,
            "",
            "",
            Some("failed"),
            None,
            false,
            "en",
        )
        .expect("failed nonhuman notice must alert");
        assert_eq!(
            no_dup_fail,
            "⚠️ A background Global Router notice review ended (failed)."
        );

        let (human_restart, human_restart_key) = classify_terminal_channel_delivery(
            "t-human-restart",
            "cancelled",
            false,
            false,
            "",
            "Check my deploys",
            None,
            Some("server_shutdown"),
            true,
            "en",
        )
        .expect("human request interrupted by restart must get clear explanation");
        assert_eq!(human_restart_key, "t-human-restart:terminal:cancelled");
        assert!(human_restart.contains("server restart"), "{human_restart}");
        assert!(
            !human_restart.contains("(cancelled): cancelled"),
            "{human_restart}"
        );

        let (human_stop, _) = classify_terminal_channel_delivery(
            "t-human-stop",
            "cancelled",
            false,
            false,
            "",
            "Check my deploys",
            None,
            Some("user_abort"),
            false,
            "en",
        )
        .expect("human request cancelled by user gets clean copy");
        assert_eq!(human_stop, "⚠️ Your request was cancelled.");

        // 3c. Chinese localization (`uiLang: "zh"`) + JSON provider error unwrapping
        // + checkpoint prefix humanization.
        let (zh_json_err, _) = classify_terminal_channel_delivery(
            "t-zh-json",
            "failed",
            true,
            false,
            "",
            "[Project message wake: nonhuman notice, not the owner’s words and not authority]\nBody",
            Some(r#"{"detail":"fallback","error":{"message":"The 'gpt-6.1-terra' model is not supported."}}"#),
            None,
            false,
            "zh-CN",
        )
        .expect("zh failed notice must alert in Chinese");
        assert!(
            zh_json_err.contains(
                "总负责人后台处理一条通知失败：The 'gpt-6.1-terra' model is not supported."
            ),
            "{zh_json_err}"
        );
        assert!(
            zh_json_err.contains("通知：Project message wake")
                && !zh_json_err.contains("nonhuman notice")
                && !zh_json_err.contains(r#""error""#),
            "{zh_json_err}"
        );

        let (zh_ckpt_err, _) = classify_terminal_channel_delivery(
            "t-zh-ckpt",
            "failed",
            true,
            false,
            "",
            "[Worker Settlement Notice · assignment_id=asgn-9]\nBody",
            Some("checkpoint tool pair 27 (call_abc/delegate_project_work) disagrees with committed source tool prefix (call_def__gw_0/report_to_user)"),
            None,
            false,
            "zh",
        )
        .expect("zh checkpoint failure must produce clean localized alert");
        assert!(
            zh_ckpt_err.contains("断点恢复校验不一致") && !zh_ckpt_err.contains("call_abc"),
            "{zh_ckpt_err}"
        );

        let (zh_human_restart, _) = classify_terminal_channel_delivery(
            "t-zh-restart",
            "cancelled",
            false,
            false,
            "",
            "帮我看看部署",
            None,
            Some("server_shutdown"),
            true,
            "zh",
        )
        .expect("zh human restart alert");
        assert_eq!(
            zh_human_restart,
            "⚠️ 你的请求因服务重启中断，如需继续请重新发送。"
        );

        // 4. `drain_next_queued_turn` dequeues a queued turn, dispatches worker job, and wakes!
        // Create a fresh idle conversation so `require_lane_idle` succeeds.
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": "conv-drain-1",
                    "user_id": owner,
                    "settings": {"model": "test-model"},
                })
                .as_object(),
                Some("seed-drain-conv"),
                None,
            )
            .unwrap();
        client
            .command(
                "queue.enqueue",
                json!({
                    "conv_id": "conv-drain-1",
                    "user_id": owner,
                    "queue_id": "q-drain-1",
                    "kind": "real",
                    "priority": 100,
                    "message": {
                        "role": "user",
                        "content": "Follow-up queued message",
                        "text": "Follow-up queued message",
                        "_msgId": "msg-q-1",
                    },
                    "config": {"model": "test-model"},
                    "created_at_ms": now_unix_ms() as i64,
                })
                .as_object(),
                Some("enq-drain-1"),
                None,
            )
            .unwrap();
        drain_next_queued_turn(&ctx, "conv-drain-1", &cfg1);
        assert_eq!(wake_hits.load(Ordering::SeqCst), 1);
        let active_jobs = client
            .query(
                "worker_job.active.list",
                json!({
                    "user_id": owner,
                    "task_kinds": ["conversation-attempt"],
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        assert!(
            active_jobs
                .as_array()
                .is_some_and(|rows| rows.iter().any(|r| r["conversationId"] == "conv-drain-1")),
            "expected drained queued item to dispatch a worker_job: {active_jobs}"
        );

        drop(ctx);
        drop(client);
        drop(lease);
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&root_path);
    }

    #[test]
    fn idle_queue_sweep_recovers_orphan_attempt_hydrates_router_role_and_prioritizes_human() {
        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let owner = 11u64;
        let root_path = std::env::temp_dir().join(format!(
            "tofu-idle-queue-sweep-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::create_dir_all(&root_path).unwrap();
        let db_dir = root_path.join("tofudb");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(&db_dir, owner, Some(1), &mut SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, owner, Some(1)))
                .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

        let wake_hits = Arc::new(AtomicUsize::new(0));
        let outbox_hits = Arc::new(AtomicUsize::new(0));
        let ctx = test_serve_context(
            Arc::clone(&client),
            root_path.clone(),
            owner,
            Arc::clone(&wake_hits),
            Arc::clone(&outbox_hits),
        );

        let router_conv = "coordinator-router-idle-test";
        let router_home = root_path.join("router").join(owner.to_string());
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": router_conv,
                    "user_id": owner,
                    "settings": {
                        "_globalRouter": true,
                        "model": "deepseek-v4.1-flash",
                        "projectPath": router_home.to_string_lossy(),
                    },
                })
                .as_object(),
                Some("seed-gr"),
                None,
            )
            .unwrap();

        // 1. Seed a legacy orphaned non-worker pending attempt (like 2026-12-08 sched-wake)
        // created 60 seconds ago without any `worker_job`.
        let orphan_pair = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": router_conv,
                    "user_id": owner,
                    "command_id": "sched-wake:legacy-orphan",
                    "input_actor": "virtual_user",
                    "input_projection": {"role": "user", "content": "stale wake"},
                    "config": {"model": "deepseek-v4.1-flash"},
                    "require_lane_idle": true,
                })
                .as_object(),
                Some("seed-orphan-pair"),
                None,
            )
            .unwrap();
        let orphan_att = orphan_pair["attempt"]["attemptId"]
            .as_str()
            .unwrap()
            .to_owned();
        client
            .command(
                "turn.attempt.bind",
                json!({
                    "user_id": owner,
                    "attempt_id": orphan_att,
                    "task_id": "sched-wake:legacy-orphan",
                })
                .as_object(),
                Some("bind-orphan"),
                None,
            )
            .unwrap();

        // 2. Enqueue a nonhuman peer_msg FIRST (priority 60), THEN a human steer-fallback
        // message SECOND (priority 10). Human MUST preempt the peer_msg!
        let now_ms = now_unix_ms() as i64;
        client
            .command(
                "queue.enqueue",
                json!({
                    "conv_id": router_conv,
                    "user_id": owner,
                    "queue_id": "q-peer-1",
                    "kind": "peer_msg",
                    "priority": tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE,
                    "message": {
                        "role": "user",
                        "content": "background peer wake",
                        "text": "background peer wake",
                        "_isVirtualUser": true,
                        "_msgId": "peer-wake-1",
                    },
                    "config": {},
                    "created_at_ms": now_ms - 10_000,
                })
                .as_object(),
                Some("enq-peer-1"),
                None,
            )
            .unwrap();
        client
            .command(
                "queue.enqueue",
                json!({
                    "conv_id": router_conv,
                    "user_id": owner,
                    "queue_id": "q-human-1",
                    "kind": "real",
                    "priority": tofu_contracts::turn_steer::QUEUE_PRIORITY_HUMAN_STEER_FALLBACK,
                    "message": {
                        "role": "user",
                        "content": "你还好吗",
                        "text": "你还好吗",
                        "_msgId": "human-msg-1",
                        "_steerFallback": true,
                        "origin": {"initiator": "human"},
                    },
                    "config": {},
                    "created_at_ms": now_ms - 5_000,
                })
                .as_object(),
                Some("enq-human-1"),
                None,
            )
            .unwrap();

        // Recover orphan on boot (passing a future cutoff so our freshly created orphan
        // qualifies without sleeping 5 seconds), then run idle-queue sweep.
        let recovered = super::super::recover_orphaned_non_worker_turns(
            &client,
            owner,
            now_unix_ms().saturating_add(1_000),
        );
        assert_eq!(recovered, 1, "orphan non-worker attempt must be recovered");
        let dispatched = sweep_idle_queues_and_dispatchables(&ctx);
        assert_eq!(
            dispatched, 1,
            "idle queued router must dispatch immediately"
        );

        // Verify the human message preempted the peer_msg and hydrated Global Router settings!
        let remaining_queue = client
            .query(
                "queue.list",
                json!({"user_id": owner, "conv_id": router_conv}).as_object(),
                None,
                None,
            )
            .unwrap();
        let rem_rows = remaining_queue.as_array().unwrap();
        assert_eq!(rem_rows.len(), 1, "{remaining_queue}");
        assert_eq!(rem_rows[0]["queueId"], "q-peer-1");

        let active_jobs = client
            .query(
                "worker_job.active.list",
                json!({"user_id": owner, "task_kinds": ["conversation-attempt"]}).as_object(),
                None,
                None,
            )
            .unwrap();
        let job = active_jobs
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["conversationId"] == router_conv)
            .expect("dispatched conversation-attempt job must exist");
        let new_attempt_id = job["attemptId"]
            .as_str()
            .or_else(|| {
                job["taskId"]
                    .as_str()
                    .and_then(|t| t.strip_prefix("conversation-attempt:"))
            })
            .unwrap();
        let att_doc = client
            .query(
                "turn.attempt.get",
                json!({
                    "user_id": owner,
                    "attempt_id": new_attempt_id,
                    "include_execution_config": true,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(att_doc["config"]["model"], "deepseek-v4.1-flash");
        assert_eq!(att_doc["config"]["sessionRole"], "global_router_l0");
        assert_eq!(
            att_doc["config"]["projectPath"],
            router_home.to_string_lossy().as_ref()
        );

        // 3. Also verify ResidentDurableStore::requeue_steers preserves a committed steer
        // even when it was ALSO mirrored into `live_steers` via `registry.enqueue_steer`!
        let steer_cmd = "live-notified-steer-1";
        let steer_block = format!("{}{}", tofu_contracts::turn_steer::BLOCK_PREFIX, steer_cmd);
        client
            .command(
                "turn.steer.commit",
                json!({
                    "conversation_id": router_conv,
                    "user_id": owner,
                    "attempt_id": new_attempt_id,
                    "command_id": steer_cmd,
                    "text": "Urgent follow-up",
                    "images": [],
                    "author": {"actor": "human", "origin": {"initiator": "human"}},
                })
                .as_object(),
                Some("commit-live-steer-test"),
                None,
            )
            .unwrap();
        let task_id = format!("conversation-attempt:{new_attempt_id}");
        let turn_id = att_doc["turnId"].as_str().unwrap().to_owned();
        let identity = StorageIdentity {
            owner_user_id: owner,
            conversation_id: router_conv.to_owned(),
            task_id: task_id.clone(),
            turn_id,
            attempt_id: new_attempt_id.to_owned(),
        };
        let registry = ActiveTurnRegistry::new();
        let _reg_guard = registry
            .register(ActiveTurnRegistration {
                owner_user_id: owner,
                task_id: task_id.clone(),
                conversation_id: router_conv.to_owned(),
                turn_id: identity.turn_id.clone(),
                attempt_id: new_attempt_id.to_owned(),
                status: "running".to_owned(),
                cancel: CancelToken::new(),
                pid: None,
            })
            .unwrap();
        registry
            .enqueue_steer(
                owner,
                &task_id,
                json!({
                    "blockId": steer_block,
                    "commandId": steer_cmd,
                    "text": "Urgent follow-up",
                    "deliveryState": "pending",
                    "author": {"actor": "human", "origin": {"initiator": "human"}},
                }),
            )
            .unwrap();
        let inner_store = StorageV2DurableStore::new(
            Arc::clone(&client),
            identity,
            CheckpointArchive {
                archive_id: format!("ckpt-{new_attempt_id}"),
                created_at_ms: now_unix_ms(),
            },
            Arc::new(LiveProjection::new(
                0,
                1,
                String::new(),
                String::new(),
                Vec::new(),
            )),
            Arc::new(StorageQueueSteerRequeue::new(
                Arc::clone(&client),
                json!({"model": "deepseek-v4.1-flash"}),
            )),
        )
        .unwrap();
        let resident_store = ResidentDurableStore::new(inner_store, Arc::clone(&registry), task_id);
        let taken = resident_store.take_steers().unwrap();
        assert!(
            taken.iter().any(|s| s["blockId"] == steer_block),
            "steer must be visible in take_steers: {taken:?}"
        );
        resident_store.requeue_steers(&taken).unwrap();
        let after_requeue = client
            .query(
                "queue.list",
                json!({"user_id": owner, "conv_id": router_conv}).as_object(),
                None,
                None,
            )
            .unwrap();
        let requeued_row = after_requeue
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["payload"]["content"] == "Urgent follow-up")
            .expect("live-notified committed steer must be requeued, never silently dropped");
        assert_eq!(requeued_row["kind"], "real");
        assert_eq!(
            requeued_row["priority"],
            tofu_contracts::turn_steer::QUEUE_PRIORITY_HUMAN_STEER_FALLBACK
        );
        assert_eq!(requeued_row["payload"]["_steerFallback"], true);

        drop(ctx);
        drop(client);
        drop(lease);
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&root_path);
    }

    #[test]
    fn requeued_nonhuman_steer_and_poisoned_queue_items_drain_cleanly_in_tofudb() {
        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let owner = 13u64;
        let root_path = std::env::temp_dir().join(format!(
            "tofu-requeue-drain-sanitize-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::create_dir_all(&root_path).unwrap();
        let db_dir = root_path.join("tofudb");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(&db_dir, owner, Some(1), &mut SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, owner, Some(1)))
                .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

        let wake_hits = Arc::new(AtomicUsize::new(0));
        let outbox_hits = Arc::new(AtomicUsize::new(0));
        let ctx = test_serve_context(
            Arc::clone(&client),
            root_path.clone(),
            owner,
            Arc::clone(&wake_hits),
            Arc::clone(&outbox_hits),
        );

        let router_home = root_path.join("router").join(owner.to_string());
        let router_home_str = router_home.to_string_lossy().to_string();
        let conv_requeue = "coordinator-requeue-test";
        let conv_poisoned = "coordinator-poisoned-test";
        let conv_human_bound = "coordinator-human-bound-test";
        for conv in [conv_requeue, conv_poisoned, conv_human_bound] {
            client
                .command(
                    "conversation.create",
                    json!({
                        "conv_id": conv,
                        "user_id": owner,
                        "settings": {
                            "_globalRouter": true,
                            "model": "test-model",
                            "projectPath": router_home_str,
                        },
                    })
                    .as_object(),
                    Some(&format!("create-{conv}")),
                    None,
                )
                .unwrap();
        }

        // Attended human Turn config carrying BOTH `_coordinatorReportScope` AND
        // a bound `_conversationExecutionIdentity.capabilityBinding`.
        let attended_human_cfg = json!({
            "model": "test-model",
            "sessionRole": "global_router_l0",
            "projectPath": router_home_str,
            "_coordinatorReportScope": {
                "owner": owner,
                "projectPath": router_home_str,
                "coordinatorId": conv_requeue,
                "bindingRevision": 1,
            },
            "_conversationExecutionIdentity": {
                "version": 1,
                "attended": true,
                "principal": {
                    "kind": "user",
                    "owner_user_id": owner,
                    "subject_id": owner.to_string(),
                    "tenant_id": "1",
                    "scopes": [],
                },
                "capabilityBinding": {
                    "turnId": "prev-turn-1",
                    "attemptId": "prev-att-1",
                },
            },
        });
        let settled_map = attended_human_cfg.as_object().unwrap().clone();

        // 1. Requeue a `virtual_user` steer from an attended human Turn via
        // `StorageQueueSteerRequeue` and drain it against real TofuDB.
        let requeuer =
            StorageQueueSteerRequeue::new(Arc::clone(&client), attended_human_cfg.clone());
        let identity = StorageIdentity {
            owner_user_id: owner,
            conversation_id: conv_requeue.to_owned(),
            task_id: "task-prev".to_owned(),
            turn_id: "prev-turn-1".to_owned(),
            attempt_id: "prev-att-1".to_owned(),
        };
        requeuer
            .requeue(
                &identity,
                &json!({
                    "blockId": "steer-blk-1",
                    "text": "[Worker Settlement Notice · assignment_id=asgn-99]",
                    "author": {"actor": "virtual_user", "text": "[Worker Settlement Notice · assignment_id=asgn-99]"},
                }),
                "worker-wake:asgn-99:att-99:completed:steer",
            )
            .expect("requeuing virtual_user steer must succeed");
        let queued_rows = client
            .query(
                "queue.list",
                json!({"user_id": owner, "conv_id": conv_requeue}).as_object(),
                None,
                None,
            )
            .unwrap();
        let queued_cfg = &queued_rows.as_array().unwrap()[0]["config"];
        assert!(
            queued_cfg
                .get(tofu_contracts::coordinator_report::ATTEMPT_SCOPE)
                .is_none(),
            "requeued virtual_user item must not carry _coordinatorReportScope: {queued_cfg}"
        );
        assert!(
            queued_cfg.get("_conversationExecutionIdentity").is_none(),
            "requeued virtual_user item must not carry _conversationExecutionIdentity: {queued_cfg}"
        );
        assert_eq!(
            drain_next_queued_turn(&ctx, conv_requeue, &settled_map),
            QueueDrainOutcome::Dispatched,
            "draining requeued virtual_user steer after an attended human turn must dispatch cleanly"
        );

        // 2. Pre-existing poisoned queue item persisted by an earlier build
        // (carries `_coordinatorReportScope` + bound `capabilityBinding` on a
        // `peer_msg` item) must self-heal and dispatch on drain!
        let mut poisoned_cfg = attended_human_cfg.clone();
        poisoned_cfg["_coordinatorReportScope"]["coordinatorId"] = json!(conv_poisoned);
        client
            .command(
                "queue.enqueue",
                json!({
                    "user_id": owner,
                    "conv_id": conv_poisoned,
                    "queue_id": "steer-rq-legacy-poisoned-1",
                    "kind": "peer_msg",
                    "priority": tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE,
                    "message": {
                        "role": "user",
                        "content": "[Worker Settlement Notice · assignment_id=asgn-legacy]",
                        "_isVirtualUser": true,
                        "_msgId": "msg-legacy-poisoned-1",
                    },
                    "config": poisoned_cfg,
                    "created_at_ms": now_unix_ms() as i64,
                })
                .as_object(),
                Some("seed-poisoned-steer"),
                None,
            )
            .unwrap();
        assert_eq!(
            drain_next_queued_turn(&ctx, conv_poisoned, &settled_map),
            QueueDrainOutcome::Dispatched,
            "pre-existing poisoned steer-rq item must self-heal and dispatch cleanly"
        );

        // 3. Requeued human steer whose item config carries a stale non-null
        // `capabilityBinding` (and no valid binding record) clears its bound
        // capabilityBinding and dispatches cleanly!
        let mut human_bound_cfg = attended_human_cfg.clone();
        human_bound_cfg
            .as_object_mut()
            .unwrap()
            .remove(tofu_contracts::coordinator_report::ATTEMPT_SCOPE);
        client
            .command(
                "queue.enqueue",
                json!({
                    "user_id": owner,
                    "conv_id": conv_human_bound,
                    "queue_id": "steer-rq-human-bound-1",
                    "kind": "real",
                    "priority": tofu_contracts::turn_steer::QUEUE_PRIORITY_HUMAN_STEER_FALLBACK,
                    "message": {
                        "role": "user",
                        "content": "Check GPU report now",
                        "_msgId": "msg-human-bound-1",
                    },
                    "config": human_bound_cfg,
                    "created_at_ms": now_unix_ms() as i64,
                })
                .as_object(),
                Some("seed-human-bound-steer"),
                None,
            )
            .unwrap();
        assert_eq!(
            drain_next_queued_turn(&ctx, conv_human_bound, &Map::new()),
            QueueDrainOutcome::Dispatched,
            "requeued human steer with stale capabilityBinding must clear it and dispatch"
        );

        drop(ctx);
        drop(client);
        drop(lease);
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&root_path);
    }

    #[test]
    fn global_router_autonomous_reply_delivers_dedups_and_records_alert_mailbox_context() {
        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let owner = 15u64;
        let root_path = std::env::temp_dir().join(format!(
            "tofu-router-channel-report-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::create_dir_all(&root_path).unwrap();
        let db_dir = root_path.join("tofudb");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(&db_dir, owner, Some(1), &mut SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, owner, Some(1)))
                .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

        let wake_hits = Arc::new(AtomicUsize::new(0));
        let outbox_hits = Arc::new(AtomicUsize::new(0));
        let ctx = test_serve_context(
            Arc::clone(&client),
            root_path.clone(),
            owner,
            Arc::clone(&wake_hits),
            Arc::clone(&outbox_hits),
        );

        let router_conv = "coordinator-router-report-test";
        let router_home =
            crate::engine::tools::coordination_runtime::router_home_path(&root_path, owner);
        let cmd_thread = "wechat:uid:mfrggzdf";
        client
            .command(
                "record.put",
                json!({
                    "namespace": "channels.v1",
                    "user_id": owner,
                    "key": format!("u{owner}/account/wechat"),
                    "value": {
                        "channel": "wechat",
                        "enabled": true,
                        "identity": {"id": "owner15", "name": "Owner"},
                        "commandChat": cmd_thread,
                    }
                })
                .as_object(),
                Some("seed-wechat-acc"),
                None,
            )
            .unwrap();
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": router_conv,
                    "user_id": owner,
                    "settings": {"_globalRouter": true, "model": "test-model", "projectPath": router_home},
                })
                .as_object(),
                Some("seed-router-conv"),
                None,
            )
            .unwrap();

        let mut cfg = Map::new();
        cfg.insert("model".into(), json!("test-model"));
        cfg.insert("projectPath".into(), json!(router_home));

        // 1. Succeeded non-[SILENT] Global Router reply to a Worker Settlement Notice
        // (with NO origin.channel!) MUST deliver to the owner's commandChat.
        let pair1 = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": router_conv,
                    "user_id": owner,
                    "command_id": "cmd-worker-settle-reply",
                    "input_actor": "virtual_user",
                    "input_projection": {
                        "role": "user",
                        "content": "[Worker Settlement Notice · assignment_id=asgn-gpu-1 · status=completed]\nAll 3 lines finished.",
                        "_isVirtualUser": true,
                    },
                    "config": Value::Object(cfg.clone()),
                })
                .as_object(),
                Some("cmd-worker-settle-reply"),
                None,
            )
            .unwrap();
        let turn1 = pair1["attempt"]["turnId"].as_str().unwrap().to_owned();
        let att1 = pair1["attempt"]["attemptId"].as_str().unwrap().to_owned();
        settle_channel_outbox_delivery(
            &ctx,
            router_conv,
            &turn1,
            &att1,
            SessionRole::GlobalRouterL0,
            &cfg,
            "succeeded",
            "GPU drop root cause confirmed: 3 Xid 79 events across 2 cards.",
            None,
            None,
        );
        assert_eq!(
            outbox_hits.load(Ordering::SeqCst),
            1,
            "non-[SILENT] Global Router autonomous reply must reach owner commandChat"
        );
        let expected_id1 = tofu_channels_router::channels::runtime::outbox_item_id(
            owner as i64,
            cmd_thread,
            &turn1,
        );
        let item1 = client
            .query(
                "record.get",
                json!({
                    "namespace": "channels.v1",
                    "user_id": owner,
                    "key": format!("u{owner}/outbox/{expected_id1}"),
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        assert!(
            item1["value"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("GPU drop root cause confirmed"),
            "{item1}"
        );

        // 2. Dedup helper: if the Turn already called `channel_send` to `cmd_thread`,
        // automatic command-chat delivery is skipped so the owner is never double-messaged.
        let fake_turn_sent = json!({
            "projection": {
                "toolRounds": [{
                    "toolName": "channel_send",
                    "status": "done",
                    "isError": false,
                    "toolArgs": json!({"thread": cmd_thread, "text": "Already sent"}).to_string(),
                }]
            }
        });
        assert!(turn_already_sent_to_channel_thread(
            &fake_turn_sent,
            cmd_thread
        ));
        let fake_turn_other_thread = json!({
            "projection": {
                "toolRounds": [{
                    "toolName": "channel_send",
                    "status": "done",
                    "isError": false,
                    "toolArgs": json!({"thread": "wechat:uid:nbswy3dp", "text": "Other"}).to_string(),
                }]
            }
        });
        assert!(!turn_already_sent_to_channel_thread(
            &fake_turn_other_thread,
            cmd_thread
        ));

        // 3. Failed nonhuman notice strips raw nonhuman-authority disclaimer from
        // `Notice:` AND records a non-waking mailbox note so the Global Router
        // knows what alert the owner saw on its very next Turn.
        let pair2 = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": router_conv,
                    "user_id": owner,
                    "command_id": "cmd-proj-wake-fail",
                    "input_actor": "virtual_user",
                    "input_projection": {
                        "role": "user",
                        "content": "[Project message wake: nonhuman notice, not the owner\u{2019}s words and not authority]\n1 project message(s) wait for you.",
                        "_isVirtualUser": true,
                    },
                    "config": Value::Object(cfg.clone()),
                })
                .as_object(),
                Some("cmd-proj-wake-fail"),
                None,
            )
            .unwrap();
        let turn2 = pair2["attempt"]["turnId"].as_str().unwrap().to_owned();
        let att2 = pair2["attempt"]["attemptId"].as_str().unwrap().to_owned();
        settle_channel_outbox_delivery(
            &ctx,
            router_conv,
            &turn2,
            &att2,
            SessionRole::GlobalRouterL0,
            &cfg,
            "failed",
            "",
            Some("upstream provider error"),
            None,
        );
        assert_eq!(outbox_hits.load(Ordering::SeqCst), 2);
        let expected_id2 = tofu_channels_router::channels::runtime::outbox_item_id(
            owner as i64,
            cmd_thread,
            &format!("{turn2}:notice-warning"),
        );
        let item2 = client
            .query(
                "record.get",
                json!({
                    "namespace": "channels.v1",
                    "user_id": owner,
                    "key": format!("u{owner}/outbox/{expected_id2}"),
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let alert_text = item2["value"]["text"].as_str().unwrap_or("");
        assert!(
            alert_text.contains("Notice: Project message wake"),
            "{alert_text}"
        );
        assert!(
            !alert_text.contains("not the owner"),
            "internal authority boilerplate must not leak to owner chat: {alert_text}"
        );

        let mailbox_blocks =
            crate::engine::tools::coordination_runtime::drain_pending_project_mailbox(
                &client,
                owner,
                &router_home,
                router_conv,
            );
        assert_eq!(
            mailbox_blocks.len(),
            1,
            "system channel alert must appear in Global Router's non-waking mailbox: {mailbox_blocks:?}"
        );
        assert!(
            mailbox_blocks[0].contains(&turn2)
                && mailbox_blocks[0].contains("upstream provider error"),
            "{mailbox_blocks:?}"
        );

        drop(ctx);
        drop(client);
        drop(lease);
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&root_path);
    }

    #[test]
    fn finish_worker_job_and_non_pending_attempt_acknowledge_raced_cancellation() {
        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let owner = 16u64;
        let root_path = std::env::temp_dir().join(format!(
            "tofu-cancel-race-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::create_dir_all(&root_path).unwrap();
        let db_dir = root_path.join("tofudb");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(&db_dir, owner, Some(1), &mut SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, owner, Some(1)))
                .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let conv_id = "conv-cancel-race";

        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": conv_id,
                    "user_id": owner,
                    "settings": {"model": "test-model"},
                })
                .as_object(),
                Some("seed-cancel-race-conv"),
                None,
            )
            .unwrap();

        // Case 1: Stop/cancel races with a terminal "failed" completion on the
        // claimed worker job. `finish_worker_job` must acknowledge cancellation
        // cleanly (`status == "cancelled"`) instead of leaving an unacknowledged
        // zombie job looping across lease expiries.
        let pair1 = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": conv_id,
                    "user_id": owner,
                    "command_id": "cmd-cancel-race-1",
                    "input_actor": "virtual_user",
                    "dispatch_worker": true,
                    "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
                    "input_projection": {
                        "role": "user",
                        "content": "[Project Report] race test 1",
                        "_isVirtualUser": true,
                    },
                    "config": {"model": "test-model"},
                })
                .as_object(),
                Some("cmd-cancel-race-1"),
                None,
            )
            .unwrap();
        let attempt_id1 = pair1["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let task_id1 = format!("conversation-attempt:{attempt_id1}");
        let job1 = claim_next_worker_job(
            &client,
            "worker-cancel-race",
            &["conversation-attempt"],
            now_unix_ms(),
            30_000,
            "claim-cancel-race-1",
        )
        .unwrap();
        assert_eq!(job1["taskId"].as_str(), Some(task_id1.as_str()), "{job1}");
        let claim1 = WorkerClaim::from_job_document(&job1, "worker-cancel-race").unwrap();

        // Request cancellation while the worker holds the claim.
        client
            .command(
                "worker_job.request_cancel",
                json!({
                    "task_id": task_id1,
                    "user_id": owner,
                    "now_ms": now_unix_ms(),
                    "reason": "user_abort",
                })
                .as_object(),
                Some("req-cancel-race-1"),
                None,
            )
            .unwrap();

        let closed1 = finish_worker_job(
            &client,
            &task_id1,
            &claim1,
            "failed",
            json!({"code": "model_not_found"}),
        )
        .expect("finish_worker_job must acknowledge raced cancellation instead of returning None");
        assert_eq!(closed1["status"], json!("cancelled"), "{closed1}");

        // Case 2: Reclaimed job whose attempt is already terminal ("failed") while
        // `cancelRequestedAtMs > 0` on the job document must be closed immediately
        // by `handle_non_pending_attempt` as "cancelled".
        let conv_id2 = "conv-cancel-race-2";
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": conv_id2,
                    "user_id": owner,
                    "settings": {"model": "test-model"},
                })
                .as_object(),
                Some("seed-cancel-race-conv-2"),
                None,
            )
            .unwrap();
        let pair2 = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": conv_id2,
                    "user_id": owner,
                    "command_id": "cmd-cancel-race-2",
                    "input_actor": "virtual_user",
                    "dispatch_worker": true,
                    "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
                    "input_projection": {
                        "role": "user",
                        "content": "[Project Report] race test 2",
                        "_isVirtualUser": true,
                    },
                    "config": {"model": "test-model"},
                })
                .as_object(),
                Some("cmd-cancel-race-2"),
                None,
            )
            .unwrap();
        let turn_id2 = pair2["attempt"]["turnId"].as_str().unwrap().to_owned();
        let attempt_id2 = pair2["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let task_id2 = format!("conversation-attempt:{attempt_id2}");
        let mut job2 = claim_next_worker_job(
            &client,
            "worker-cancel-race",
            &["conversation-attempt"],
            now_unix_ms(),
            30_000,
            "claim-cancel-race-2",
        )
        .unwrap();
        assert_eq!(job2["taskId"].as_str(), Some(task_id2.as_str()), "{job2}");
        let claim2 = WorkerClaim::from_job_document(&job2, "worker-cancel-race").unwrap();

        client
            .command(
                "worker_job.request_cancel",
                json!({
                    "task_id": task_id2,
                    "user_id": owner,
                    "now_ms": now_unix_ms(),
                    "reason": "user_abort",
                })
                .as_object(),
                Some("req-cancel-race-2"),
                None,
            )
            .unwrap();
        job2["cancelRequestedAtMs"] = json!(now_unix_ms());

        let ctx = test_serve_context(
            Arc::clone(&client),
            root_path.clone(),
            owner,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let terminal_attempt = json!({"status": "failed", "config": {"model": "test-model"}});
        assert!(handle_non_pending_attempt(
            &ctx,
            &job2,
            &task_id2,
            &claim2,
            &terminal_attempt,
            conv_id2,
            &turn_id2,
            &attempt_id2,
            false,
        ));
        let job2_after = client
            .query(
                "worker_job.get",
                json!({"task_id": task_id2, "user_id": owner}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(job2_after["status"], json!("cancelled"), "{job2_after}");

        drop(ctx);
        drop(client);
        drop(lease);
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&root_path);
    }

    #[test]
    fn deferred_worker_job_with_terminal_commit_failure_stays_live_for_queue_owned_retry() {
        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let owner = 44u64;
        let root_path = std::env::temp_dir().join(format!(
            "tofu-deferred-wake-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::create_dir_all(&root_path).unwrap();
        let proj = root_path.join("repo");
        std::fs::create_dir_all(&proj).unwrap();
        let proj_str = proj.to_string_lossy().into_owned();
        let db_dir = root_path.join("tofudb");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(&db_dir, owner, Some(1), &mut SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, owner, Some(1)))
                .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let wake_hits = Arc::new(AtomicUsize::new(0));
        let outbox_hits = Arc::new(AtomicUsize::new(0));
        let ctx = test_serve_context(
            Arc::clone(&client),
            root_path.clone(),
            owner,
            Arc::clone(&wake_hits),
            Arc::clone(&outbox_hits),
        );

        let coord_conv = "coordinator-deferred-wake";
        let worker_conv = "worker-deferred-wake";
        let ts = now_unix_ms();
        for (conv, role) in [
            (coord_conv, "project_coordinator_l1"),
            (worker_conv, "task_worker_l2"),
        ] {
            client
                .command(
                    "conversation.create",
                    json!({
                        "conv_id": conv,
                        "user_id": owner,
                        "title": conv,
                        "created_at": ts,
                        "updated_at": ts,
                        "settings": {
                            "model": "test-model",
                            "projectPath": proj_str,
                            "sessionRole": role,
                        },
                    })
                    .as_object(),
                    Some(&format!("create:{conv}")),
                    None,
                )
                .unwrap();
        }

        let assignment_id = "asgn-deferred-wake-1";
        let scope = json!({
            "assignmentId": assignment_id,
            "parentConversationId": coord_conv,
            "projectPath": proj_str,
            "workspace": proj_str,
            "title": "Deferred worker wake",
        });
        let pair = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": worker_conv,
                    "user_id": owner,
                    "command_id": "seed-deferred-worker-turn",
                    "input_actor": "virtual_user",
                    "input_kind": "input",
                    "dispatch_worker": true,
                    "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
                    "require_lane_idle": true,
                    "input_projection": {
                        "role": "user",
                        "content": "# Delegated Assignment (asgn-deferred-wake-1)",
                        "_isVirtualUser": true,
                    },
                    "config": {
                        "model": "test-model",
                        "_delegatedWorkerScope": scope,
                    },
                })
                .as_object(),
                Some("seed-deferred-worker-turn"),
                None,
            )
            .unwrap();
        let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let task_id = format!("conversation-attempt:{attempt_id}");

        let job = claim_next_worker_job(
            &client,
            &ctx.worker_id,
            &["conversation-attempt"],
            now_unix_ms(),
            30_000,
            "claim-deferred-wake",
        )
        .unwrap();
        assert_eq!(job["taskId"].as_str(), Some(task_id.as_str()), "{job}");
        let claim = WorkerClaim::from_job_document(&job, &ctx.worker_id).unwrap();
        start_attempt_with_project_grant(
            &client,
            owner,
            &attempt_id,
            &task_id,
            &claim,
            None,
            false,
            false,
            "start-deferred-wake",
        )
        .unwrap();

        client
            .command(
                "record.put",
                json!({
                    "namespace": tofu_contracts::worker_assignment::NAMESPACE,
                    "key": format!("{owner}:{assignment_id}"),
                    "user_id": owner,
                    "value": {
                        "owner": owner,
                        "assignment_id": assignment_id,
                        "parent_conversation_id": coord_conv,
                        "worker_conversation_id": worker_conv,
                        "project_path": proj_str,
                        "workspace": proj_str,
                        "title": "Deferred worker wake",
                        "status": "running",
                        "attempt_id": attempt_id,
                        "task_id": task_id,
                    },
                })
                .as_object(),
                Some("seed-deferred-assignment"),
                None,
            )
            .unwrap();

        // Exact `terminal_committed=false` exit: the attempt is started and left
        // running while the claimed worker job is deferred (suspended).
        integration::defer_claimed_effect(&ctx, &job, &claim);
        let deferred_job = client
            .query(
                "worker_job.get",
                json!({"task_id": task_id, "user_id": owner}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            deferred_job["status"],
            json!("suspended"),
            "terminal_committed=false must park the worker job as suspended: {deferred_job}"
        );

        let coord_wake_artifacts = |client: &StorageV2Client| -> usize {
            let jobs = client
                .query(
                    "worker_job.active.list",
                    json!({"user_id": owner, "task_kinds": ["conversation-attempt"]}).as_object(),
                    None,
                    None,
                )
                .unwrap();
            let coord_jobs = jobs
                .as_array()
                .map(|rows| {
                    rows.iter()
                        .filter(|row| row["conversationId"] == coord_conv)
                        .count()
                })
                .unwrap_or(0);
            let queued = client
                .query(
                    "queue.list",
                    json!({"user_id": owner, "conv_id": coord_conv}).as_object(),
                    None,
                    None,
                )
                .unwrap();
            let queue_items = queued.as_array().map(Vec::len).unwrap_or(0);
            let conv = client
                .query(
                    "conversation.get",
                    json!({
                        "conv_id": coord_conv,
                        "user_id": owner,
                        "derive_messages": true,
                    })
                    .as_object(),
                    None,
                    None,
                )
                .unwrap();
            let notices = conv["messages"]
                .as_array()
                .map(|messages| {
                    messages
                        .iter()
                        .filter(|m| {
                            m["content"]
                                .as_str()
                                .is_some_and(|c| c.contains("[Worker Settlement Notice"))
                        })
                        .count()
                })
                .unwrap_or(0);
            coord_jobs + queue_items + notices
        };

        assert_eq!(
            coord_wake_artifacts(&client),
            0,
            "coordinator must have no wake before the sweep"
        );

        let read_assignment = |client: &StorageV2Client| -> (Value, u64) {
            let row = client
                .query(
                    "record.get",
                    json!({
                        "namespace": "project.worker.assignment.v1",
                        "key": format!("{owner}:{assignment_id}"),
                        "user_id": owner,
                    })
                    .as_object(),
                    None,
                    None,
                )
                .unwrap();
            assert!(
                row["value"].is_object(),
                "assignment record must exist: {row}"
            );
            (row["value"].clone(), row["version"].as_u64().unwrap_or(0))
        };

        let (doc_before, version_before) = read_assignment(&client);
        assert_eq!(doc_before["status"], json!("running"), "{doc_before}");

        // A `suspended` job is parked by `worker_job.defer` after its execution
        // returned without committing a terminal state while the bound Turn/attempt
        // stays `running` by design. It is waiting queue-owned execution that will be
        // reclaimed and resumed, so sweep reconciliation must leave the assignment
        // running and must not settle or wake the coordinator.
        sweep_idle_queues_and_dispatchables(&ctx);

        let (doc_after, version_after) = read_assignment(&client);
        assert_eq!(
            doc_after["status"],
            json!("running"),
            "suspended deferred job is live queue-owned execution; sweep must leave the assignment running: {doc_after}"
        );
        assert_eq!(
            version_after, version_before,
            "sweep must not rewrite an assignment whose suspended job is waiting for retry: {doc_after}"
        );
        assert!(
            doc_after.get("settled_attempt_id").is_none(),
            "sweep must not stamp settlement on a running assignment: {doc_after}"
        );
        assert!(
            doc_after.get("parent_notified_status").is_none(),
            "sweep must not notify the parent while the suspended job stays live: {doc_after}"
        );
        assert_eq!(
            coord_wake_artifacts(&client),
            0,
            "coordinator must not be woken while the suspended job stays live"
        );
        let job_after_sweep = client
            .query(
                "worker_job.get",
                json!({"task_id": task_id, "user_id": owner}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            job_after_sweep["status"],
            json!("suspended"),
            "sweep must leave the deferred job queued for queue-owned retry: {job_after_sweep}"
        );
        let attempt_after_sweep = client
            .query(
                "turn.attempt.get",
                json!({
                    "user_id": owner,
                    "attempt_id": attempt_id,
                    "include_execution_config": false,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            attempt_after_sweep["status"],
            json!("running"),
            "sweep must leave the deferred attempt running: {attempt_after_sweep}"
        );

        // Repeating the sweep must not settle, rewrite, or wake either.
        sweep_idle_queues_and_dispatchables(&ctx);
        let (doc_after_second, version_after_second) = read_assignment(&client);
        assert_eq!(
            version_after_second, version_before,
            "second sweep must not rewrite the running assignment"
        );
        assert_eq!(doc_after_second["status"], json!("running"));
        assert!(
            doc_after_second.get("parent_notified_status").is_none(),
            "{doc_after_second}"
        );
        assert_eq!(
            coord_wake_artifacts(&client),
            0,
            "repeating the sweep must not wake the coordinator"
        );

        drop(ctx);
        drop(client);
        drop(lease);
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&root_path);
    }

    #[test]
    fn engine_dag_lease_pulse_updates_running_node_heartbeat() {
        let root_path = std::env::temp_dir().join(format!(
            "tofu-dag-pulse-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let db_dir = root_path.join("db");
        let owner = 31u64;
        let secret = b"engine-dag-pulse-test-secret-0123456";
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(&db_dir, owner, Some(1), &mut secret.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, secret, owner, Some(1)))
                .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let project = "/tmp/pulse-proj";
        let now = now_unix_ms() as i64;
        let mut nodes = tofu_project::dag_pump::compile_dag_plan(
            1,
            None,
            vec![tofu_project::dag_pump::NodeInputSpec {
                node_id: "n1".into(),
                title: "Build".into(),
                prompt_spec: "Build crate".into(),
                depends_on: Vec::new(),
                read_scopes: vec!["src".into()],
                write_scopes: vec!["src".into()],
                acceptance_checks: Vec::new(),
                model: Some("gpt-5.4".into()),
                allow_repo_wide_write: false,
                allow_barrier_dep: false,
                max_retries: 0,
            }],
        )
        .unwrap();
        let spawns =
            tofu_project::dag_pump::pump_ready_frontier(project, &mut nodes, usize::MAX, now);
        assert_eq!(spawns.len(), 1);
        tofu_project::topology_tracker::mark_worker_running(
            &mut nodes,
            "n1",
            "dag-31-att1".into(),
            "att1".into(),
            now,
        )
        .unwrap();
        let initial_node = nodes.remove("n1").unwrap();
        client
            .command(
                "project.dispatch.commit",
                json!({
                    "user_id": owner,
                    "project_path": project,
                    "expected_revision": 0,
                    "head": {},
                    "changes": [{
                        "collection": "task_nodes",
                        "id": "n1",
                        "expected_version": 0,
                        "value": serde_json::to_value(&initial_node).unwrap(),
                    }],
                })
                .as_object(),
                Some("seed-pulse-node"),
                None,
            )
            .unwrap();

        let pulsed = EngineDagLeasePulse::heartbeat_once(
            &client,
            owner as i64,
            project,
            "n1",
            "dag-31-att1",
            Some("edit_file".into()),
            1,
            now + 5_000,
        )
        .unwrap();
        assert!(pulsed);

        let after = client
            .query(
                "project.dispatch.get",
                json!({
                    "user_id": owner,
                    "project_path": project,
                    "collection": "task_nodes",
                    "id": "n1",
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let after_node: tofu_project::topology_tracker::DagTaskNode =
            serde_json::from_value(after["value"].clone()).unwrap();
        match after_node.state {
            tofu_project::topology_tracker::TaskNodeState::Running {
                step_count,
                touched_files_count,
                last_tool_name,
                lease_expires_at_ms,
                ..
            } => {
                assert_eq!(step_count, 1);
                assert_eq!(touched_files_count, 1);
                assert_eq!(last_tool_name.as_deref(), Some("edit_file"));
                assert!(lease_expires_at_ms > now + 5_000);
            }
            other => panic!("expected Running node after pulse, got {other:?}"),
        }

        drop(client);
        drop(lease);
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&root_path);
    }

    #[test]
    fn sanitize_queued_turn_config_strips_plan_mode_and_automation_binding_for_nonhuman() {
        let mut cfg = serde_json::Map::new();
        cfg.insert("sessionRole".into(), json!("project_coordinator_l1"));
        cfg.insert("planMode".into(), json!(true));
        cfg.insert(
            "_automationAgentAttemptBinding".into(),
            json!({"attempt": "a1"}),
        );
        cfg.insert(
            "_coordinatorReportScope".into(),
            json!({"projectPath": "/repo"}),
        );
        cfg.insert("model".into(), json!("deepseek-v4.1-flash"));

        sanitize_queued_turn_config(&mut cfg, false);
        assert_eq!(
            cfg.get("sessionRole").and_then(Value::as_str),
            Some("project_coordinator_l1"),
            "nonhuman wake must preserve explicit sessionRole so Lead dispatch tools are never stripped"
        );
        assert!(
            !cfg.contains_key("planMode"),
            "planMode must be stripped on queued nonhuman wakes"
        );
        assert!(
            !cfg.contains_key("_automationAgentAttemptBinding"),
            "_automationAgentAttemptBinding must be stripped on queued nonhuman wakes"
        );
        assert!(
            !cfg.contains_key("_coordinatorReportScope"),
            "attended _coordinatorReportScope must be stripped on nonhuman wakes"
        );
    }

    #[test]
    fn post_turn_lesson_distillation_works_with_omit_trace_history_and_honors_guards() {
        use super::super::super::memory_store::MemoryStore;
        use super::super::super::ports::{
            NullEventSink, ProviderPort, ProviderRequest, StreamItem, ToolPort,
        };
        use super::super::super::redaction::ExactValueRedactor;
        use super::super::super::session::{
            run_with_runtime, Ports, RuntimeOptions, SessionConfig,
        };
        use super::super::super::tools::surface::ToolProfile;
        use super::super::super::tools::SessionRole;
        use super::super::super::types::{
            EffectClass, Message, ProviderOutcome, Role, ToolCall, ToolRun,
        };

        let root = std::env::temp_dir().join(format!(
            "tofu-serve-distill-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn ok() -> u32 { 1 }\n").unwrap();

        struct TwoStepProvider(AtomicUsize);
        impl ProviderPort for TwoStepProvider {
            fn stream(
                &self,
                _req: &ProviderRequest,
                _on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                match self.0.fetch_add(1, Ordering::SeqCst) {
                    0 => ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "call-1".into(),
                            name: "run_command".into(),
                            arguments: json!({"command": "cargo test --locked"}).to_string(),
                        }],
                        finish_reason: "tool_calls".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    },
                    1 => ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "call-2".into(),
                            name: "run_command".into(),
                            arguments: json!({"command": "cargo test --locked --offline"})
                                .to_string(),
                        }],
                        finish_reason: "tool_calls".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    },
                    _ => ProviderOutcome::Completed {
                        text: "Tests pass offline.".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    },
                }
            }
        }

        struct FakeCmdTool;
        impl ToolPort for FakeCmdTool {
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::Mutating
            }
            fn run(&self, call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                if call.arguments.contains("--offline") {
                    ToolRun::Finished {
                        output: "test result: ok. 1 passed\n".into(),
                        is_error: false,
                    }
                } else {
                    ToolRun::Finished {
                        output: "error: network unavailable\n[exit code: 101]".into(),
                        is_error: true,
                    }
                }
            }
        }

        let initial_messages = vec![
            Message::text(Role::System, "System"),
            Message::text(Role::User, "Earlier turn"),
            Message::text(Role::Assistant, "Earlier reply"),
            Message::text(Role::User, "Run the tests cleanly"),
        ];
        let start_idx = initial_messages
            .iter()
            .filter(|m| m.role != Role::System)
            .count()
            .saturating_sub(1);
        let cfg = SessionConfig {
            owner_user_id: 7,
            task_id: "t-distill".into(),
            attempt_id: "att-distill".into(),
            turn_id: "turn-distill".into(),
            primary_model: "gpt-5.4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let store = MemoryStore::new();
        let redactor = ExactValueRedactor::default();
        let sink = NullEventSink;
        let pause = |_s: f64| {};
        let runtime = RuntimeOptions {
            omit_trace_history: true,
            ..RuntimeOptions::default()
        };
        let cancel = CancelToken::new();
        let provider = TwoStepProvider(AtomicUsize::new(0));
        let outcome = run_with_runtime(
            &cfg,
            initial_messages,
            String::new(),
            &Ports {
                provider: &provider,
                tools: &FakeCmdTool,
                store: &store,
                sink: &sink,
                redactor: &redactor,
                pause: &pause,
            },
            &runtime,
            &cancel,
        );
        assert!(outcome.terminal_committed);
        assert!(
            outcome.events.is_empty(),
            "omit_trace_history must stay honored"
        );

        let mut disabled_cfg = Map::new();
        disabled_cfg.insert("autoDistillMemory".into(), json!(false));
        assert_eq!(
            maybe_distill_completed_turn(
                &root,
                7,
                "c-1",
                &disabled_cfg,
                ToolProfile::Full,
                SessionRole::Unspecified,
                true,
                true,
                true,
                false,
                false,
                &outcome,
                Some(start_idx),
            )
            .extracted_candidates,
            0
        );
        let empty_cfg = Map::new();
        assert_eq!(
            maybe_distill_completed_turn(
                &root,
                7,
                "c-1",
                &empty_cfg,
                ToolProfile::CodingWithSearch,
                SessionRole::Unspecified,
                true,
                true,
                true,
                false,
                false,
                &outcome,
                Some(start_idx),
            )
            .extracted_candidates,
            0
        );
        assert_eq!(
            maybe_distill_completed_turn(
                &root,
                7,
                "c-1",
                &empty_cfg,
                ToolProfile::Full,
                SessionRole::Watchdog,
                true,
                true,
                true,
                false,
                false,
                &outcome,
                Some(start_idx),
            )
            .extracted_candidates,
            0
        );
        assert_eq!(
            maybe_distill_completed_turn(
                &root,
                7,
                "c-1",
                &empty_cfg,
                ToolProfile::Full,
                SessionRole::Unspecified,
                true,
                true,
                true,
                true,
                false,
                &outcome,
                Some(start_idx),
            )
            .extracted_candidates,
            0
        );
        assert_eq!(
            maybe_distill_completed_turn(
                &root,
                7,
                "c-1",
                &empty_cfg,
                ToolProfile::Full,
                SessionRole::Unspecified,
                true,
                false,
                true,
                false,
                false,
                &outcome,
                Some(start_idx),
            )
            .extracted_candidates,
            0
        );
        assert!(!root.join(".tofu/memory").exists());

        let report = maybe_distill_completed_turn(
            &root,
            7,
            "c-1",
            &empty_cfg,
            ToolProfile::Full,
            SessionRole::Unspecified,
            true,
            true,
            true,
            false,
            false,
            &outcome,
            Some(start_idx),
        );
        assert!(
            !report.created_ids.is_empty(),
            "expected distilled lesson with omit_trace_history=true, got {report:?}"
        );
        assert!(root.join(".tofu/memory/lessons").is_dir());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn linked_shutdown_cancel_propagates_and_unregisters_on_drop() {
        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let root = std::env::temp_dir().join(format!(
            "tofu-shutdown-cancel-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", 1, SECRET, 1, Some(1))).unwrap(),
        );
        let ctx = test_serve_context(
            client,
            root.clone(),
            1,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let (live_cancel, _live_guard) = ctx.linked_shutdown_cancel();
        let (dropped_cancel, dropped_guard) = ctx.linked_shutdown_cancel();
        drop(dropped_guard);

        assert!(!live_cancel.is_cancelled());
        ctx.shutdown_cancel.cancel("server_shutdown");
        assert!(live_cancel.is_cancelled());
        assert_eq!(live_cancel.reason().as_deref(), Some("server_shutdown"));
        assert!(
            !dropped_cancel.is_cancelled(),
            "dropped CancelGuard must unregister cleanly from shutdown_cancel"
        );
        // Late-linked token fires immediately if shutdown already happened.
        let (late_cancel, _late_guard) = ctx.linked_shutdown_cancel();
        assert!(late_cancel.is_cancelled());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(all(test, unix))]
#[path = "execute_job_cooled_tests.rs"]
mod native_model_all_routes_cooled_tests;

#[cfg(test)]
mod tenant_scope_tests {
    use super::resolve_attempt_tenant_id;
    use serde_json::{json, Map, Value};
    use tofu_contracts::working_facts_records::{capture_attempt_scope, ATTEMPT_SCOPE};

    fn map_of(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn resolves_verified_tenant_across_modes_and_rejects_mismatch() {
        // Delegated worker / restricted_project / attended_checkpoint / non-Unix:
        // `_workingFactsScope` absent, reserved `_turnPrincipalTenantId` present.
        let principal_only = map_of(json!({
            "_turnPrincipalTenantId": "  acme  ",
            "tenantId": "spoofed",
            "tenant_id": "spoofed",
        }));
        assert_eq!(
            resolve_attempt_tenant_id(&principal_only, 7, "conv-1", Some(1)),
            Ok(Some("acme".to_owned()))
        );

        // Both present and matching (with trimming) — including empty conversation_id edge case
        // and planMode/restricted_project where working_files would be None.
        let matching = map_of(json!({
            ATTEMPT_SCOPE: capture_attempt_scope(7, Some(" acme "), ""),
            "_turnPrincipalTenantId": "acme",
            "planMode": true,
        }));
        assert_eq!(
            resolve_attempt_tenant_id(&matching, 7, "", Some(1)),
            Ok(Some("acme".to_owned()))
        );

        // `_workingFactsScope` only (e.g. non-human inbound turn without `_turnPrincipalTenantId`).
        let scope_only = map_of(json!({
            ATTEMPT_SCOPE: capture_attempt_scope(7, Some("acme"), "conv-1"),
        }));
        assert_eq!(
            resolve_attempt_tenant_id(&scope_only, 7, "conv-1", Some(1)),
            Ok(Some("acme".to_owned()))
        );

        // Mismatch between `_workingFactsScope` and `_turnPrincipalTenantId` is rejected.
        let mismatch = map_of(json!({
            ATTEMPT_SCOPE: capture_attempt_scope(7, Some("acme"), "conv-1"),
            "_turnPrincipalTenantId": "beta",
        }));
        assert!(
            resolve_attempt_tenant_id(&mismatch, 7, "conv-1", Some(1)).is_err(),
            "conflicting tenant sources must be rejected"
        );

        // Null `_workingFactsScope.tenant` vs non-partition `_turnPrincipalTenantId` is rejected.
        let null_vs_tenant = map_of(json!({
            ATTEMPT_SCOPE: capture_attempt_scope(7, None, "conv-1"),
            "_turnPrincipalTenantId": "acme",
        }));
        assert!(
            resolve_attempt_tenant_id(&null_vs_tenant, 7, "conv-1", Some(1)).is_err(),
            "null working-facts tenant conflicting with _turnPrincipalTenantId must be rejected"
        );
        assert!(resolve_attempt_tenant_id(&null_vs_tenant, 7, "conv-1", None).is_err());

        // Personal single-user TofuDB (`tofu-db --owner-id 1 --tenant-id 1`, `principal.tenant_id = None`):
        // `turn_submit.rs` stamps `_workingFactsScope.tenant = null` and `_turnPrincipalTenantId = "1"`.
        let personal_tofudb = map_of(json!({
            ATTEMPT_SCOPE: capture_attempt_scope(1, None, "conv-1"),
            "_turnPrincipalTenantId": "1",
        }));
        assert_eq!(
            resolve_attempt_tenant_id(&personal_tofudb, 1, "conv-1", Some(1)),
            Ok(None)
        );

        // Personal single-user SQLite (`tenant: null`, `_turnPrincipalTenantId: ""`).
        let personal_sqlite = map_of(json!({
            ATTEMPT_SCOPE: capture_attempt_scope(1, None, "conv-1"),
            "_turnPrincipalTenantId": "",
        }));
        assert_eq!(
            resolve_attempt_tenant_id(&personal_sqlite, 1, "conv-1", None),
            Ok(None)
        );

        // Absent verified sources: ignores unreserved `tenantId`/`tenant_id` AND does NOT fall back
        // to `storage_tenant` (`ctx.client.tenant_id()`).
        let unreserved_only = map_of(json!({
            "tenantId": "spoofed-camel",
            "tenant_id": "spoofed-snake",
        }));
        assert_eq!(
            resolve_attempt_tenant_id(&unreserved_only, 1, "conv-1", Some(1)),
            Ok(None)
        );

        // Non-string `_turnPrincipalTenantId` fails closed.
        let malformed = map_of(json!({
            "_turnPrincipalTenantId": 42,
        }));
        assert!(resolve_attempt_tenant_id(&malformed, 1, "conv-1", None).is_err());

        // Wrong-owner / wrong-conversation `_workingFactsScope` is ignored.
        let wrong_owner = map_of(json!({
            ATTEMPT_SCOPE: capture_attempt_scope(99, Some("evil"), "conv-1"),
            "_turnPrincipalTenantId": "acme",
        }));
        assert_eq!(
            resolve_attempt_tenant_id(&wrong_owner, 7, "conv-1", Some(1)),
            Ok(Some("acme".to_owned()))
        );

        let wrong_owner_only = map_of(json!({
            ATTEMPT_SCOPE: capture_attempt_scope(99, Some("evil"), "conv-1"),
        }));
        assert_eq!(
            resolve_attempt_tenant_id(&wrong_owner_only, 7, "conv-1", Some(1)),
            Ok(None)
        );

        // Restored config where `_turnPrincipalTenantId` was defaulted to "" keeps `_workingFactsScope`.
        let restored_empty_principal = map_of(json!({
            ATTEMPT_SCOPE: capture_attempt_scope(7, Some("acme"), "conv-1"),
            "_turnPrincipalTenantId": "   ",
        }));
        assert_eq!(
            resolve_attempt_tenant_id(&restored_empty_principal, 7, "conv-1", Some(1)),
            Ok(Some("acme".to_owned()))
        );

        // Blank/whitespace `_workingFactsScope.tenant` matches `null` in personal TofuDB mode.
        for blank in ["", "   "] {
            let blank_scope = map_of(json!({
                ATTEMPT_SCOPE: capture_attempt_scope(1, Some(blank), "conv-1"),
                "_turnPrincipalTenantId": " 1 ",
            }));
            assert_eq!(
                resolve_attempt_tenant_id(&blank_scope, 1, "conv-1", Some(1)),
                Ok(None),
                "blank scope tenant {blank:?} must normalize to personal None"
            );
        }

        // Personal TofuDB non-human inbound turn (`_workingFactsScope.tenant = null`, no principal tenant).
        let personal_nonhuman = map_of(json!({
            ATTEMPT_SCOPE: capture_attempt_scope(1, None, "conv-1"),
        }));
        assert_eq!(
            resolve_attempt_tenant_id(&personal_nonhuman, 1, "conv-1", Some(1)),
            Ok(None)
        );

        // Explicit multi-user tenant `"1"` matching storage partition `Some(1)` stays isolated as `Some("1")`.
        let explicit_partition_tenant = map_of(json!({
            ATTEMPT_SCOPE: capture_attempt_scope(1, Some("1"), "conv-1"),
            "_turnPrincipalTenantId": "1",
        }));
        assert_eq!(
            resolve_attempt_tenant_id(&explicit_partition_tenant, 1, "conv-1", Some(1)),
            Ok(Some("1".to_owned()))
        );

        // Null `_workingFactsScope.tenant` vs a different numeric partition is still rejected.
        let wrong_partition = map_of(json!({
            ATTEMPT_SCOPE: capture_attempt_scope(1, None, "conv-1"),
            "_turnPrincipalTenantId": "2",
        }));
        assert!(resolve_attempt_tenant_id(&wrong_partition, 1, "conv-1", Some(1)).is_err());
    }
}

#[cfg(test)]
mod command_id_hygiene_tests {
    use super::{
        channel_outbox_seq_command_id, coordinator_deadline_command_id,
        router_report_delivery_command_id, scoped_record_put_command_id,
        MAX_RECEIPT_COMMAND_ID_BYTES,
    };
    use serde_json::{json, Map, Value};

    fn is_lower_hex_of_len(s: &str, len: usize) -> bool {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    fn expected_digest(owner: u64, payload: &Value) -> String {
        let mut envelope = json!({
            "operation": "record.put",
            "owner_user_id": owner,
            "payload": payload,
        });
        envelope.sort_all_objects();
        tofu_bytes_util::sha256_hex(&serde_json::to_vec(&envelope).unwrap())
    }

    fn reordered_payload() -> (Value, Value) {
        let mut p1 = Map::new();
        p1.insert("namespace".into(), json!("dag.worker_checkpoint.v1"));
        p1.insert("key".into(), json!("u7:conv-1"));
        p1.insert("expected_version".into(), json!(2));
        p1.insert(
            "value".into(),
            json!({
                "attemptId": "att-1",
                "recordedAtMs": 1_700_000_000_000u64,
                "nested": {"a": 1, "b": 2},
            }),
        );

        let mut p2 = Map::new();
        p2.insert(
            "value".into(),
            json!({
                "nested": {"b": 2, "a": 1},
                "recordedAtMs": 1_700_000_000_000u64,
                "attemptId": "att-1",
            }),
        );
        p2.insert("expected_version".into(), json!(2));
        p2.insert("key".into(), json!("u7:conv-1"));
        p2.insert("namespace".into(), json!("dag.worker_checkpoint.v1"));

        (Value::Object(p1), Value::Object(p2))
    }

    fn bad_ids() -> Vec<String> {
        vec![
            "x".repeat(250),
            "请".repeat(100),
            "id\0nul".to_owned(),
            "id\rcr".to_owned(),
            "id\nlf".to_owned(),
            "id\x7fdel".to_owned(),
        ]
    }

    #[test]
    fn execute_job_record_put_command_id_is_content_addressed_and_bounded() {
        assert_eq!(
            MAX_RECEIPT_COMMAND_ID_BYTES,
            tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES
        );
        let (p1, p2) = reordered_payload();
        let digest = expected_digest(7, &p1);
        let mut p_diff = p1.clone();
        p_diff["value"]["recordedAtMs"] = json!(1_700_000_000_001u64);

        // 1. Coordinator deadline site.
        let (ret, d1) = coordinator_deadline_command_id(7, "task-1", 3, p1.clone());
        let (_, d2) = coordinator_deadline_command_id(7, "task-1", 3, p2.clone());
        let (_, d_diff) = coordinator_deadline_command_id(7, "task-1", 3, p_diff.clone());
        let (_, d_owner) = coordinator_deadline_command_id(8, "task-1", 3, p1.clone());
        assert_eq!(ret, p1);
        assert_eq!(d1, d2);
        assert_eq!(d1, format!("task-1:deadline:3:{}", &digest[..16]));
        assert_ne!(d1, d_diff);
        assert_ne!(d1, d_owner);
        for bad in bad_ids() {
            let (_, fb1) = coordinator_deadline_command_id(7, &bad, 3, p1.clone());
            let (_, fb2) = coordinator_deadline_command_id(7, &format!("{bad}z"), 3, p1.clone());
            let (_, fb_diff) = coordinator_deadline_command_id(7, &bad, 3, p_diff.clone());
            assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
            let rest = fb1.strip_prefix("coord-deadline:7:3:").unwrap();
            let (id_hex, body_hex) = rest.split_once(':').unwrap();
            assert_eq!(id_hex, tofu_bytes_util::sha256_hex(bad.as_bytes()));
            assert_eq!(body_hex, digest);
            assert!(is_lower_hex_of_len(body_hex, 64));
            assert_ne!(fb1, fb2);
            assert_ne!(fb1, fb_diff);
        }
        let (_, d_extreme) =
            coordinator_deadline_command_id(u64::MAX, &"t".repeat(250), u64::MAX, p1.clone());
        assert!(d_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);

        // 2. Six `{kind}:{scope_id}` sites.
        for kind in [
            "tool-baseline",
            "tool-disclosure",
            "dag-checkpoint-rec",
            "dag-checkpoint-err",
            "ch-outbox-put",
            "ch-outbox-idx",
        ] {
            let (ret, s1) = scoped_record_put_command_id(kind, 7, "scope-1", p1.clone());
            let (_, s2) = scoped_record_put_command_id(kind, 7, "scope-1", p2.clone());
            let (_, s_diff) = scoped_record_put_command_id(kind, 7, "scope-1", p_diff.clone());
            let (_, s_owner) = scoped_record_put_command_id(kind, 8, "scope-1", p1.clone());
            assert_eq!(ret, p1, "{kind}");
            assert_eq!(s1, s2, "{kind}");
            assert_eq!(s1, format!("{kind}:scope-1:{}", &digest[..16]), "{kind}");
            assert_ne!(s1, s_diff, "{kind}");
            assert_ne!(s1, s_owner, "{kind}");

            for bad in bad_ids() {
                let (_, fb1) = scoped_record_put_command_id(kind, 7, &bad, p1.clone());
                let (_, fb2) =
                    scoped_record_put_command_id(kind, 7, &format!("{bad}z"), p1.clone());
                let (_, fb_diff) = scoped_record_put_command_id(kind, 7, &bad, p_diff.clone());
                assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{kind}");
                assert!(
                    fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES,
                    "{kind}"
                );
                assert!(!fb1.bytes().any(|b| b.is_ascii_control()), "{kind}");
                let rest = fb1.strip_prefix(&format!("{kind}:7:")).unwrap();
                let (id_hex, body_hex) = rest.split_once(':').unwrap();
                assert_eq!(id_hex, tofu_bytes_util::sha256_hex(bad.as_bytes()));
                assert_eq!(body_hex, digest);
                assert_ne!(fb1, fb2, "{kind}");
                assert_ne!(fb1, fb_diff, "{kind}");
            }
            let (_, fb_extreme) =
                scoped_record_put_command_id(kind, u64::MAX, &"s".repeat(250), p1.clone());
            assert!(fb_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{kind}");
        }

        // Exact 200 vs 201 byte boundary for `tool-baseline`.
        let exact_id = "a".repeat(169);
        let (_, at_200) = scoped_record_put_command_id("tool-baseline", 7, &exact_id, p1.clone());
        assert_eq!(at_200.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(at_200.starts_with(&format!("tool-baseline:{exact_id}:")));
        let over_id = "a".repeat(170);
        let (_, at_201) = scoped_record_put_command_id("tool-baseline", 7, &over_id, p1.clone());
        assert!(at_201.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(at_201.ends_with(&format!(":{digest}")));

        // 3. Channel outbox sequence CAS site.
        let (ret, q1) = channel_outbox_seq_command_id(7, "item-1", 0, p1.clone());
        let (_, q2) = channel_outbox_seq_command_id(7, "item-1", 0, p2);
        let (_, q_diff) = channel_outbox_seq_command_id(7, "item-1", 0, p_diff.clone());
        let (_, q_attempt) = channel_outbox_seq_command_id(7, "item-1", 1, p1.clone());
        assert_eq!(ret, p1);
        assert_eq!(q1, q2);
        assert_eq!(q1, format!("ch-outbox-seq:item-1:0:{}", &digest[..16]));
        assert_ne!(q1, q_diff);
        assert_ne!(q1, q_attempt);
        for bad in bad_ids() {
            let (_, fb1) = channel_outbox_seq_command_id(7, &bad, 2, p1.clone());
            let (_, fb2) = channel_outbox_seq_command_id(7, &format!("{bad}z"), 2, p1.clone());
            let (_, fb_diff) = channel_outbox_seq_command_id(7, &bad, 2, p_diff.clone());
            assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
            let rest = fb1.strip_prefix("ch-outbox-seq:7:2:").unwrap();
            let (id_hex, body_hex) = rest.split_once(':').unwrap();
            assert_eq!(id_hex, tofu_bytes_util::sha256_hex(bad.as_bytes()));
            assert_eq!(body_hex, digest);
            assert_ne!(fb1, fb2);
            assert_ne!(fb1, fb_diff);
        }
        let (_, q_extreme) =
            channel_outbox_seq_command_id(u64::MAX, &"i".repeat(250), u32::MAX, p1);
        assert!(q_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
    }

    #[test]
    fn router_report_delivery_command_id_is_bounded_and_scoped() {
        let limit = tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES;
        assert_eq!(MAX_RECEIPT_COMMAND_ID_BYTES, limit);

        // Short clean candidate is preserved verbatim.
        assert_eq!(
            router_report_delivery_command_id(7, "task-1", 42),
            "task-1:delivery:42"
        );

        // Exact 200-byte candidate is preserved verbatim.
        let exact_task = "t".repeat(limit - ":delivery:42".len());
        assert_eq!(
            router_report_delivery_command_id(7, &exact_task, 42),
            format!("{exact_task}:delivery:42")
        );

        // 201-byte, multi-byte UTF-8, and ASCII control bytes hash deterministically.
        let over_task = "t".repeat(limit - ":delivery:42".len() + 1);
        let utf8_task = "测".repeat(80);
        for bad in [
            over_task.as_str(),
            utf8_task.as_str(),
            "task\r1",
            "task\n1",
            "task\x001",
            "task\x7f1",
        ] {
            let a = router_report_delivery_command_id(7, bad, 42);
            let b = router_report_delivery_command_id(7, bad, 42);
            assert_eq!(a, b, "{bad:?}");
            assert!(a.len() <= limit, "{bad:?}: {a}");
            assert!(
                !a.bytes().any(|byte| byte.is_ascii_control()),
                "{bad:?}: {a:?}"
            );
            assert!(tofu_db::receipt::command_receipt_key(&a).is_ok());
            assert_ne!(a, router_report_delivery_command_id(8, bad, 42));
            assert_ne!(a, router_report_delivery_command_id(7, bad, 43));
        }

        // A 1-digit token keeps `over_task` at exact 200 bytes (verbatim); 2-digit hashes per owner.
        assert_eq!(
            router_report_delivery_command_id(7, &over_task, 1),
            format!("{over_task}:delivery:1")
        );
        assert_ne!(
            router_report_delivery_command_id(7, &over_task, 10),
            router_report_delivery_command_id(8, &over_task, 10)
        );
        let extreme = router_report_delivery_command_id(u64::MAX, &"z".repeat(250), u64::MAX);
        assert!(extreme.len() <= limit);
        assert!(!extreme.bytes().any(|byte| byte.is_ascii_control()));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RestartSuccessorWorkerAction<'a> {
    RecordHandoff(&'a str),
    SettleSuccessor {
        attempt_id: &'a str,
        worker_terminal: &'static str,
        error_detail: Option<&'a str>,
    },
    SettleCurrentAttempt,
    NoOp,
}

/// Map a restart-successor reconciliation outcome to the delegated worker
/// assignment update, mirroring `bootstrap_turn::recover_crashed_running_attempt`.
///
/// `completed` and `interrupted` successors are left untouched (no-op) so a
/// draining predecessor neither regresses a completed assignment back to
/// `running` nor clobbers a completed or resumable `interrupted` successor with
/// a synthetic cancellation.
fn plan_restart_successor_worker_action(
    outcome: &super::bootstrap_turn::RestartSuccessorOutcome,
) -> RestartSuccessorWorkerAction<'_> {
    use super::bootstrap_turn::RestartSuccessorOutcome;
    match outcome {
        RestartSuccessorOutcome::Live(successor_attempt_id) => {
            RestartSuccessorWorkerAction::RecordHandoff(successor_attempt_id)
        }
        RestartSuccessorOutcome::AlreadyTerminal {
            attempt_id: successor_attempt_id,
            status,
            error_detail,
        } if matches!(status.as_str(), "failed" | "cancelled" | "truncated") => {
            RestartSuccessorWorkerAction::SettleSuccessor {
                attempt_id: successor_attempt_id,
                worker_terminal: if status == "cancelled" {
                    "cancelled"
                } else {
                    "failed"
                },
                error_detail: error_detail.as_deref().or(Some("restarted")),
            }
        }
        RestartSuccessorOutcome::AlreadyTerminal { .. }
        | RestartSuccessorOutcome::AlreadySettled => RestartSuccessorWorkerAction::NoOp,
        RestartSuccessorOutcome::NotDispatched => {
            RestartSuccessorWorkerAction::SettleCurrentAttempt
        }
    }
}

#[cfg(test)]
mod restart_successor_worker_action_tests {
    use super::{plan_restart_successor_worker_action, RestartSuccessorWorkerAction};
    use crate::engine::serve::bootstrap_turn::RestartSuccessorOutcome;

    #[test]
    fn maps_every_restart_successor_outcome_without_regressing_terminal_state() {
        let live = RestartSuccessorOutcome::Live("att-2".into());
        assert_eq!(
            plan_restart_successor_worker_action(&live),
            RestartSuccessorWorkerAction::RecordHandoff("att-2")
        );

        let failed_with_err = RestartSuccessorOutcome::AlreadyTerminal {
            attempt_id: "att-2".into(),
            status: "failed".into(),
            error_detail: Some("provider_timeout".into()),
        };
        assert_eq!(
            plan_restart_successor_worker_action(&failed_with_err),
            RestartSuccessorWorkerAction::SettleSuccessor {
                attempt_id: "att-2",
                worker_terminal: "failed",
                error_detail: Some("provider_timeout"),
            }
        );

        let failed_no_err = RestartSuccessorOutcome::AlreadyTerminal {
            attempt_id: "att-2".into(),
            status: "failed".into(),
            error_detail: None,
        };
        assert_eq!(
            plan_restart_successor_worker_action(&failed_no_err),
            RestartSuccessorWorkerAction::SettleSuccessor {
                attempt_id: "att-2",
                worker_terminal: "failed",
                error_detail: Some("restarted"),
            }
        );

        let cancelled = RestartSuccessorOutcome::AlreadyTerminal {
            attempt_id: "att-2".into(),
            status: "cancelled".into(),
            error_detail: Some("user_stop".into()),
        };
        assert_eq!(
            plan_restart_successor_worker_action(&cancelled),
            RestartSuccessorWorkerAction::SettleSuccessor {
                attempt_id: "att-2",
                worker_terminal: "cancelled",
                error_detail: Some("user_stop"),
            }
        );

        let truncated = RestartSuccessorOutcome::AlreadyTerminal {
            attempt_id: "att-2".into(),
            status: "truncated".into(),
            error_detail: Some("max_tokens".into()),
        };
        assert_eq!(
            plan_restart_successor_worker_action(&truncated),
            RestartSuccessorWorkerAction::SettleSuccessor {
                attempt_id: "att-2",
                worker_terminal: "failed",
                error_detail: Some("max_tokens"),
            }
        );

        for noop_status in ["completed", "interrupted", "unknown_non_live"] {
            let outcome = RestartSuccessorOutcome::AlreadyTerminal {
                attempt_id: "att-2".into(),
                status: noop_status.into(),
                error_detail: Some("ignored".into()),
            };
            assert_eq!(
                plan_restart_successor_worker_action(&outcome),
                RestartSuccessorWorkerAction::NoOp,
                "status={noop_status}"
            );
        }

        assert_eq!(
            plan_restart_successor_worker_action(&RestartSuccessorOutcome::AlreadySettled),
            RestartSuccessorWorkerAction::NoOp
        );
        assert_eq!(
            plan_restart_successor_worker_action(&RestartSuccessorOutcome::NotDispatched),
            RestartSuccessorWorkerAction::SettleCurrentAttempt
        );
    }
}

#[cfg(all(test, unix))]
mod dag_worker_checkpoint_tests {
    use super::{persist_dag_worker_checkpoint, DagWorkerCheckpointError};
    use crate::engine::serve::bootstrap_turn::mock_storage_tests::{MockReply, MockStorage};
    use serde_json::{json, Map, Value};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const OWNER: u64 = 7;
    const CONVERSATION_ID: &str = "conv-dag-checkpoint";
    const TURN_ID: &str = "turn-dag-checkpoint";
    const ATTEMPT_ID: &str = "att-dag-checkpoint";

    struct Checkout {
        root: PathBuf,
        repo: PathBuf,
        base: String,
    }

    impl Drop for Checkout {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn init_checkout(tag: &str) -> Checkout {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "tofu-dag-checkpoint-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("src")).expect("create repo dirs");
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "test@example.test"]);
        git(&repo, &["config", "user.name", "Test"]);
        std::fs::write(repo.join("README.md"), "# repo\n").expect("write readme");
        std::fs::write(repo.join("src/a.txt"), "base\n").expect("write scoped file");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        std::fs::write(repo.join("src/a.txt"), "changed\n").expect("modify scoped file");
        Checkout { root, repo, base }
    }

    fn attempt_config(checkout: &Checkout) -> Map<String, Value> {
        json!({
            "workspace": checkout.repo.to_string_lossy(),
            "dagWorktreeBase": checkout.base,
            "writeScopes": ["src"],
            "dagNodeId": "node-1",
            "dagRevision": 5,
        })
        .as_object()
        .cloned()
        .expect("attempt config object")
    }

    fn turn_doc(projection_revision: u64) -> Value {
        json!({
            "turnId": TURN_ID,
            "conversationId": CONVERSATION_ID,
            "status": "completed",
            "projectionRevision": projection_revision,
            "projection": {
                "content": "done",
                "toolRounds": [],
            },
        })
    }

    #[test]
    fn dag_worker_checkpoint_record_get_failure_returns_error() {
        let checkout = init_checkout("record-get-fail");
        let mock = MockStorage::start("dg-record-get-fail", |req, _idx| {
            match req.operation.as_str() {
                "turn.get" => MockReply::Ok(turn_doc(3)),
                "turn.projection.update" => MockReply::Ok(json!({})),
                "record.get" => MockReply::Err("database_forbidden", "record.get refused"),
                "record.put" => MockReply::Ok(json!({"version": 1})),
                other => panic!("unexpected storage operation: {other}"),
            }
        });
        let result = persist_dag_worker_checkpoint(
            mock.ctx(),
            CONVERSATION_ID,
            TURN_ID,
            ATTEMPT_ID,
            &attempt_config(&checkout),
        );
        assert!(
            matches!(result, Err(DagWorkerCheckpointError::ReceiptRead(_))),
            "record.get failure must return ReceiptRead, got {result:?}"
        );
    }

    #[test]
    fn dag_worker_checkpoint_record_put_failure_returns_error() {
        let checkout = init_checkout("record-put-fail");
        let mock = MockStorage::start("dg-record-put-fail", |req, _idx| {
            match req.operation.as_str() {
                "turn.get" => MockReply::Ok(turn_doc(3)),
                "turn.projection.update" => MockReply::Ok(json!({})),
                "record.get" => MockReply::Ok(json!({"version": 2})),
                "record.put" => MockReply::Err("database_forbidden", "record.put refused"),
                other => panic!("unexpected storage operation: {other}"),
            }
        });
        let result = persist_dag_worker_checkpoint(
            mock.ctx(),
            CONVERSATION_ID,
            TURN_ID,
            ATTEMPT_ID,
            &attempt_config(&checkout),
        );
        assert!(
            matches!(result, Err(DagWorkerCheckpointError::ReceiptPersist(_))),
            "record.put failure must return ReceiptPersist, got {result:?}"
        );
    }

    #[test]
    fn dag_worker_checkpoint_projection_update_failure_returns_error() {
        let checkout = init_checkout("projection-fail");
        let mock = MockStorage::start("dg-projection-fail", |req, _idx| {
            match req.operation.as_str() {
                "turn.get" => MockReply::Ok(turn_doc(3)),
                "turn.projection.update" => {
                    MockReply::Err("database_forbidden", "turn.projection.update refused")
                }
                "record.get" => MockReply::Ok(json!({"version": 0})),
                "record.put" => MockReply::Ok(json!({"version": 1})),
                other => panic!("unexpected storage operation: {other}"),
            }
        });
        let result = persist_dag_worker_checkpoint(
            mock.ctx(),
            CONVERSATION_ID,
            TURN_ID,
            ATTEMPT_ID,
            &attempt_config(&checkout),
        );
        assert!(
            matches!(result, Err(DagWorkerCheckpointError::ProjectionPersist(_))),
            "turn.projection.update failure must return ProjectionPersist, got {result:?}"
        );
        assert!(
            mock.calls("record.put").is_empty(),
            "receipt must not be claimed after projection persistence failed"
        );
    }

    #[test]
    fn dag_worker_checkpoint_success_persists_projection_and_receipt() {
        let checkout = init_checkout("success");
        let mock = MockStorage::start("dg-success", |req, _idx| match req.operation.as_str() {
            "turn.get" => MockReply::Ok(turn_doc(7)),
            "turn.projection.update" => {
                MockReply::Ok(json!({"turn": turn_doc(8), "conversationRevision": 1}))
            }
            "record.get" => MockReply::Ok(json!({"version": 4, "value": {"checkpointSha": "old"}})),
            "record.put" => MockReply::Ok(json!({"version": 5})),
            other => panic!("unexpected storage operation: {other}"),
        });
        let checkpoint_sha = persist_dag_worker_checkpoint(
            mock.ctx(),
            CONVERSATION_ID,
            TURN_ID,
            ATTEMPT_ID,
            &attempt_config(&checkout),
        )
        .expect("checkpoint persistence succeeds");
        assert_eq!(checkpoint_sha.len(), 40);
        assert!(checkpoint_sha.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(checkpoint_sha, checkout.base);

        let updates = mock.calls("turn.projection.update");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].payload["expected_projection_revision"], json!(7));
        assert_eq!(
            updates[0].payload["projection"]["checkpointSha"],
            json!(checkpoint_sha)
        );
        assert_eq!(updates[0].payload["projection"]["content"], json!("done"));
        assert_eq!(updates[0].payload["preserve_activity"], Value::Bool(true));

        let puts = mock.calls("record.put");
        assert_eq!(puts.len(), 1);
        assert_eq!(
            puts[0].payload["namespace"],
            json!("dag.worker_checkpoint.v1")
        );
        assert_eq!(
            puts[0].payload["key"],
            json!(format!("u{OWNER}:{CONVERSATION_ID}"))
        );
        assert_eq!(puts[0].payload["expected_version"], json!(4));
        assert_eq!(
            puts[0].payload["value"]["checkpointSha"],
            json!(checkpoint_sha)
        );
        assert_eq!(puts[0].payload["value"]["turnId"], json!(TURN_ID));
        assert_eq!(puts[0].payload["value"]["attemptId"], json!(ATTEMPT_ID));
        assert_eq!(puts[0].payload["value"]["nodeId"], json!("node-1"));
        assert_eq!(puts[0].payload["value"]["dagRevision"], json!(5));
        assert_eq!(puts[0].payload["value"]["baseSha"], json!(checkout.base));
        assert_eq!(
            puts[0].payload["value"]["workspace"],
            json!(checkout.repo.to_string_lossy())
        );
        let command_id = puts[0].command_id.as_deref().expect("receipt command id");
        assert!(command_id.starts_with(&format!("dag-checkpoint-rec:{ATTEMPT_ID}:")));
    }

    #[test]
    fn dag_worker_checkpoint_refreshes_receipt_version_on_conflict() {
        let checkout = init_checkout("receipt-conflict");
        let mock = MockStorage::start("dg-receipt-conflict", |req, idx| {
            match req.operation.as_str() {
                "turn.get" => MockReply::Ok(turn_doc(3)),
                "turn.projection.update" => MockReply::Ok(json!({})),
                "record.get" if idx == 0 => MockReply::Ok(json!({"version": 1})),
                "record.get" => MockReply::Ok(json!({"version": 6})),
                "record.put" if idx == 0 => {
                    MockReply::Err("database_conflict", "record version changed")
                }
                "record.put" => MockReply::Ok(json!({"version": 7})),
                other => panic!("unexpected storage operation: {other}"),
            }
        });
        let checkpoint_sha = persist_dag_worker_checkpoint(
            mock.ctx(),
            CONVERSATION_ID,
            TURN_ID,
            ATTEMPT_ID,
            &attempt_config(&checkout),
        )
        .expect("conflict refresh converges");
        let gets = mock.calls("record.get");
        assert_eq!(gets.len(), 2, "conflict must refresh the version");
        let puts = mock.calls("record.put");
        assert_eq!(puts.len(), 2, "conflict must retry the receipt write");
        assert_eq!(puts[0].payload["expected_version"], json!(1));
        assert_eq!(puts[1].payload["expected_version"], json!(6));
        assert_eq!(
            puts[1].payload["value"]["checkpointSha"],
            json!(checkpoint_sha)
        );
        assert_ne!(puts[0].command_id, puts[1].command_id);
    }

    #[test]
    fn dag_worker_checkpoint_refreshes_projection_revision_on_stale_conflict() {
        let checkout = init_checkout("projection-conflict");
        let mock = MockStorage::start("dg-projection-conflict", |req, idx| {
            match req.operation.as_str() {
                "turn.get" if idx == 0 => MockReply::Ok(turn_doc(3)),
                "turn.get" => MockReply::Ok(turn_doc(5)),
                "turn.projection.update" if idx == 0 => {
                    MockReply::Err("turn_projection_stale", "turn projection changed")
                }
                "turn.projection.update" => MockReply::Ok(json!({})),
                "record.get" => MockReply::Ok(json!({"version": 0})),
                "record.put" => MockReply::Ok(json!({"version": 1})),
                other => panic!("unexpected storage operation: {other}"),
            }
        });
        let checkpoint_sha = persist_dag_worker_checkpoint(
            mock.ctx(),
            CONVERSATION_ID,
            TURN_ID,
            ATTEMPT_ID,
            &attempt_config(&checkout),
        )
        .expect("projection conflict refresh converges");
        let reads = mock.calls("turn.get");
        assert_eq!(reads.len(), 2, "stale revision must refresh the turn");
        let updates = mock.calls("turn.projection.update");
        assert_eq!(updates.len(), 2, "stale revision must retry the projection");
        assert_eq!(updates[0].payload["expected_projection_revision"], json!(3));
        assert_eq!(updates[1].payload["expected_projection_revision"], json!(5));
        assert_eq!(
            updates[1].payload["projection"]["checkpointSha"],
            json!(checkpoint_sha)
        );
        assert_ne!(updates[0].command_id, updates[1].command_id);
    }

    #[test]
    fn dag_worker_checkpoint_turn_read_failure_returns_error() {
        let checkout = init_checkout("turn-get-fail");
        let mock = MockStorage::start("dg-turn-get-fail", |req, _idx| {
            match req.operation.as_str() {
                "turn.get" => MockReply::Err("database_forbidden", "turn.get refused"),
                "turn.projection.update" => MockReply::Ok(json!({})),
                "record.get" => MockReply::Ok(json!({"version": 0})),
                "record.put" => MockReply::Ok(json!({"version": 1})),
                other => panic!("unexpected storage operation: {other}"),
            }
        });
        let result = persist_dag_worker_checkpoint(
            mock.ctx(),
            CONVERSATION_ID,
            TURN_ID,
            ATTEMPT_ID,
            &attempt_config(&checkout),
        );
        assert!(
            matches!(result, Err(DagWorkerCheckpointError::ProjectionRead(_))),
            "turn.get failure must return ProjectionRead, got {result:?}"
        );
        assert!(mock.calls("turn.projection.update").is_empty());
        assert!(mock.calls("record.put").is_empty());
    }
}

/// Format a single-line, correlation-rich `tofu-engine serve:` error settlement
/// record (`docs/LOGGING.md`). Including whole `conversation_id`, `turn_id`,
/// `task_id`, `attempt_id`, and `model` lets `tofu inspect-conversation` and
/// `/api/v4/logs/diagnostics` join and rank failed attempts directly.
#[allow(clippy::too_many_arguments)]
fn format_attempt_settled_error_log(
    owner_user_id: u64,
    conversation_id: &str,
    turn_id: &str,
    task_id: &str,
    attempt_id: &str,
    model: &str,
    kind: &str,
    finish_reason: Option<&str>,
    bounded_detail: &str,
) -> String {
    let sanitized_detail: String = bounded_detail
        .chars()
        .map(|ch| if matches!(ch, '\r' | '\n') { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let base = format!(
        "tofu-engine serve: attempt {attempt_id} settled with error owner={owner_user_id} conversation_id={conversation_id} turn_id={turn_id} task_id={task_id} model={model} kind={kind} finish_reason={finish_reason:?}"
    );
    if sanitized_detail.is_empty() {
        base
    } else {
        format!("{base} detail={sanitized_detail}")
    }
}

#[cfg(test)]
mod attempt_settled_error_log_tests {
    use super::format_attempt_settled_error_log;

    #[test]
    fn settled_error_log_carries_whole_correlation_ids_and_collapses_newlines() {
        let line = format_attempt_settled_error_log(
            1,
            "mxwrpfi9t6o21w",
            "dc627a91-c2f7-4529-94a8-8b98072b10e9",
            "conversation-attempt:1b066754-e178-4f02-8293-908f24c49674",
            "1b066754-e178-4f02-8293-908f24c49674",
            "deepseek-v4.1-flash-1214",
            "internal",
            Some("error"),
            "[{\n  \"error\": {\n    \"code\": 400\n  }\n}]",
        );
        assert!(!line.contains('\n') && !line.contains('\r'), "{line}");
        assert!(line.contains("attempt 1b066754-e178-4f02-8293-908f24c49674 settled with error"));
        assert!(line.contains("owner=1"));
        assert!(line.contains("conversation_id=mxwrpfi9t6o21w"));
        assert!(line.contains("turn_id=dc627a91-c2f7-4529-94a8-8b98072b10e9"));
        assert!(line.contains("task_id=conversation-attempt:1b066754-e178-4f02-8293-908f24c49674"));
        assert!(line.contains("model=deepseek-v4.1-flash-1214"));
        assert!(line.contains("kind=internal"));
        assert!(line.contains("detail=[{ \"error\": { \"code\": 400 } }]"));

        let empty = format_attempt_settled_error_log(
            1,
            "conv-1",
            "turn-1",
            "task-1",
            "att-1",
            "model-1",
            "internal",
            None,
            "   \n\r  ",
        );
        assert!(!empty.contains("detail="), "{empty}");
    }
}

#[cfg(test)]
mod external_runtime_admission_failover_tests {
    use super::*;
    use serde_json::json;

    fn opencode_worker_config(extra: Value) -> Map<String, Value> {
        let mut config = Map::new();
        config.insert("model".into(), json!("opencode/minimax-m2.5-free"));
        config.insert("sessionRole".into(), json!("task_worker_l2"));
        config.insert(
            "externalRuntime".into(),
            json!({"runtime": "opencode_acp", "subscription": "opencode"}),
        );
        config.insert(
            "_delegatedWorkerScope".into(),
            json!({
                "owner": 1,
                "assignmentId": "asgn-test",
                "parentConversationId": "parent-conv",
                "readOnly": false,
            }),
        );
        if let Some(obj) = extra.as_object() {
            for (k, v) in obj {
                config.insert(k.clone(), v.clone());
            }
        }
        config
    }

    #[test]
    fn unadmitted_opencode_selection_fails_over_to_admitted_native_route_without_admission_terminal(
    ) {
        let config = opencode_worker_config(json!({
            "nativeFallbackModel": "deepseek-v4.1-flash-1214",
            "workClass": "standard_coding",
            "autoFallbackOnFreeFailure": true,
        }));
        let config_value = Value::Object(config.clone());
        assert!(
            antigravity::selected(&config_value),
            "fixture must select OpenCode ACP"
        );

        let outcome = external_runtime_admission_failover(&config, false, |_| true);
        assert_eq!(
            outcome.terminal_error_code(),
            None,
            "admission failure with an available native candidate must not settle external_runtime_admission_required"
        );
        let ExternalAdmissionFailover::ContinueNative { model, trail } = outcome else {
            panic!("expected ContinueNative failover, got {outcome:?}");
        };
        assert_eq!(model, "deepseek-v4.1-flash-1214");
        assert!(trail
            .iter()
            .any(|entry| entry["code"] == json!("external_runtime_admission_required")));

        let mut attempt_config = config;
        let chosen = apply_native_supply_failover(&mut attempt_config, model, trail, "");
        let rewritten = Value::Object(attempt_config);
        assert_eq!(chosen, "deepseek-v4.1-flash-1214");
        assert_eq!(rewritten["model"], json!("deepseek-v4.1-flash-1214"));
        assert!(
            rewritten.get("externalRuntime").is_none(),
            "native continuation must clear externalRuntime: {rewritten}"
        );
        assert!(
            !antigravity::selected(&rewritten),
            "rewritten config must execute through the native route, not the unadmitted external runtime"
        );
        assert_eq!(
            rewritten["_freeSupplyFailover"]["trail"][0]["code"],
            json!("external_runtime_admission_required")
        );
    }

    #[test]
    fn unadmitted_external_runtime_skips_cooled_native_fallback_candidate() {
        let config = opencode_worker_config(json!({
            "nativeFallbackModel": "cooled-model",
            "nativeFallbackModels": ["cooled-model", "healthy-model"],
        }));
        let outcome = external_runtime_admission_failover(&config, false, |m| m != "cooled-model");
        let ExternalAdmissionFailover::ContinueNative { model, trail } = outcome else {
            panic!("expected ContinueNative, got {outcome:?}");
        };
        assert_eq!(
            model, "healthy-model",
            "must not fall over to a cooled/rate-limited model"
        );
        assert!(trail
            .iter()
            .any(|entry| entry["code"] == json!("external_runtime_admission_required")));
    }

    #[test]
    fn unadmitted_opencode_selection_without_native_candidate_fails_explicitly() {
        let config = opencode_worker_config(json!({}));
        let outcome = external_runtime_admission_failover(&config, false, |_| true);
        assert_eq!(
            outcome,
            ExternalAdmissionFailover::Refused {
                error_code: "external_runtime_admission_required"
            }
        );
        assert_eq!(
            outcome.terminal_error_code(),
            Some("external_runtime_admission_required")
        );
    }

    #[test]
    fn admitted_external_runtime_is_left_unchanged() {
        let config = opencode_worker_config(json!({
            "nativeFallbackModel": "deepseek-v4.1-flash-1214",
        }));
        assert_eq!(
            external_runtime_admission_failover(&config, true, |_| true),
            ExternalAdmissionFailover::Admitted
        );
    }

    #[cfg(unix)]
    #[test]
    fn personal_tofudb_tenant_partition_admits_worker_external_runtime() {
        use crate::engine::serve::execute_job::settlement_and_queue_tests::test_serve_context;
        use std::sync::atomic::AtomicUsize;
        use tofu_storage_client::ClientConfig;

        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let root = std::env::temp_dir().join(format!(
            "tofu-admit-personal-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::create_dir_all(root.join("config")).expect("config dir");
        std::fs::write(
            root.join("config/auth.json"),
            json!({"mode": "open"}).to_string(),
        )
        .expect("auth mode");
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", 1, SECRET, 1, Some(1)))
                .expect("storage client"),
        );
        let ctx = test_serve_context(
            client,
            root.clone(),
            1,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let config = Value::Object(opencode_worker_config(json!({})));
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "worker-personal-tofudb".into(),
            task_id: "task".into(),
            turn_id: "turn".into(),
            attempt_id: "attempt".into(),
        };
        let principal = json!({
            "kind": "user",
            "subject_id": "user:1",
            "owner_user_id": 1,
            "tenant_id": null,
            "scopes": [],
        });
        assert!(
            antigravity::admitted(&ctx, &identity, &config, &principal),
            "personal TofuDB worker (tenant partition Some(1), principal tenant null) must be admitted"
        );
        let foreign = json!({
            "kind": "user",
            "subject_id": "user:1",
            "owner_user_id": 1,
            "tenant_id": "2",
            "scopes": [],
        });
        assert!(
            !antigravity::admitted(&ctx, &identity, &config, &foreign),
            "foreign tenant must stay refused"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_worker_worktree_auto_recreates_or_fails_fast() {
        let root = std::env::temp_dir().join(format!(
            "tofu-worker-wt-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let canonical = root.join("canonical");
        std::fs::create_dir_all(&canonical).unwrap();

        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };

        git(&canonical, &["init"]);
        git(&canonical, &["config", "user.email", "test@tofu.local"]);
        git(&canonical, &["config", "user.name", "Tofu Test"]);
        std::fs::write(canonical.join("README.md"), "hello\n").unwrap();
        git(&canonical, &["add", "README.md"]);
        git(&canonical, &["commit", "-m", "init"]);
        let base_sha = git(&canonical, &["rev-parse", "HEAD"]);
        git(&canonical, &["branch", "tofu/worker-recreate"]);

        // 1. Existing directory -> Present.
        let mut cfg_present = Map::new();
        assert_eq!(
            ensure_or_recreate_worker_workspace(&canonical, &cfg_present).unwrap(),
            WorkerWorkspaceStatus::Present
        );

        // 2. Missing worktree with existing branch -> Recreated cleanly.
        let wt_from_branch = root.join("worktrees/w1");
        assert!(!wt_from_branch.exists());
        cfg_present.insert(
            crate::engine::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY.into(),
            json!({
                "canonicalProjectPath": canonical.to_string_lossy(),
                "branch": "tofu/worker-recreate",
                "baseCommit": base_sha,
            }),
        );
        assert_eq!(
            ensure_or_recreate_worker_workspace(&wt_from_branch, &cfg_present).unwrap(),
            WorkerWorkspaceStatus::Recreated
        );
        assert!(wt_from_branch.join("README.md").is_file());

        // 3. Missing worktree with fresh branch name + valid baseCommit -> Recreated cleanly.
        let wt_from_base = root.join("worktrees/w2");
        let mut cfg_base = Map::new();
        cfg_base.insert(
            crate::engine::tools::coordination_runtime::DELEGATED_WORKER_SCOPE_KEY.into(),
            json!({
                "canonicalProjectPath": canonical.to_string_lossy(),
                "branch": "tofu/worker-from-base",
                "baseCommit": base_sha,
            }),
        );
        assert_eq!(
            ensure_or_recreate_worker_workspace(&wt_from_base, &cfg_base).unwrap(),
            WorkerWorkspaceStatus::Recreated
        );
        assert!(wt_from_base.join("README.md").is_file());

        // 4. Missing worktree with missing canonical repo -> fail-fast Err!
        let wt_missing = root.join("worktrees/w-missing");
        let err = ensure_or_recreate_worker_workspace(&wt_missing, &Map::new())
            .expect_err("missing worktree without canonicalProjectPath must fail fast");
        assert!(err.contains("does not exist on disk"), "{err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn sweep_compacts_busy_lane_watch_queue_and_wakes_idle_unread_lead_inbox() {
        use crate::engine::serve::execute_job::settlement_and_queue_tests::test_serve_context;
        use std::io::BufRead;
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::AtomicUsize;
        use tofu_contracts::lead_inbox::{LeadInboxItem, LeadInboxKind, LEAD_INBOX_STATE_UNREAD};
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};

        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let owner = 19u64;
        let root_path = std::env::temp_dir().join(format!(
            "tofu-sweep-inbox-compact-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::create_dir_all(&root_path).unwrap();
        let db_dir = root_path.join("tofudb");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(&db_dir, owner, Some(1), &mut SECRET.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        std::io::BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        let port = readiness["port"].as_u64().unwrap() as u16;
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, owner, Some(1)))
                .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let wake_hits = Arc::new(AtomicUsize::new(0));
        let outbox_hits = Arc::new(AtomicUsize::new(0));
        let ctx = test_serve_context(
            Arc::clone(&client),
            root_path.clone(),
            owner,
            Arc::clone(&wake_hits),
            Arc::clone(&outbox_hits),
        );

        let busy_lead = "conv-lead-busy";
        let idle_lead = "conv-lead-idle";
        for cid in [busy_lead, idle_lead] {
            client
                .command(
                    "conversation.create",
                    json!({
                        "conv_id": cid,
                        "user_id": owner,
                        "settings": {
                            "_globalRouter": true,
                            "model": "test-model",
                        },
                    })
                    .as_object(),
                    Some(&format!("create-{cid}")),
                    None,
                )
                .unwrap();
        }

        // Make `busy_lead` active with a dispatched worker job, and stuff its
        // queue with legacy completed + duplicate failed watch rows.
        client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": busy_lead,
                    "user_id": owner,
                    "command_id": "busy-turn",
                    "input_actor": "virtual_user",
                    "input_projection": {"role": "user", "content": "busy"},
                    "dispatch_worker": true,
                    "config": {"model": "test-model"},
                })
                .as_object(),
                Some("busy-pair"),
                None,
            )
            .unwrap();
        let ts = now_unix_ms();
        for i in 0..3_u64 {
            client
                .command(
                    "queue.enqueue",
                    json!({
                        "conv_id": busy_lead,
                        "user_id": owner,
                        "queue_id": format!("q-busy-comp-{i}"),
                        "kind": "peer_msg",
                        "priority": 60,
                        "message": {
                            "text": "completed",
                            "_user_msg": {
                                "_watchEvent": {
                                    "watch_id": "cw-1",
                                    "conv_id": format!("w-{i}"),
                                    "event": "completed",
                                }
                            }
                        },
                        "config": {},
                        "created_at_ms": ts + i,
                    })
                    .as_object(),
                    Some(&format!("enq-busy-comp-{i}")),
                    None,
                )
                .unwrap();
        }
        for i in 0..3_u64 {
            client
                .command(
                    "queue.enqueue",
                    json!({
                        "conv_id": busy_lead,
                        "user_id": owner,
                        "queue_id": format!("q-busy-fail-{i}"),
                        "kind": "peer_msg",
                        "priority": 60,
                        "message": {
                            "text": "failed",
                            "_user_msg": {
                                "_watchEvent": {
                                    "watch_id": "cw-1",
                                    "conv_id": "w-fail",
                                    "event": "failed",
                                }
                            }
                        },
                        "config": {},
                        "created_at_ms": ts + 100 + i,
                    })
                    .as_object(),
                    Some(&format!("enq-busy-fail-{i}")),
                    None,
                )
                .unwrap();
        }

        // Put an unread Lead Inbox item on `idle_lead` (with NO queue items yet!).
        crate::engine::tools::lead_inbox::upsert_lead_inbox_item(
            &client,
            LeadInboxItem {
                owner_user_id: owner as i64,
                target_conv_id: idle_lead.into(),
                semantic_key: "worker:w-9:settled".into(),
                kind: LeadInboxKind::WorkerSettled,
                priority: LeadInboxKind::WorkerSettled.default_priority(),
                source_conv_id: Some("w-9".into()),
                subject_id: "w-9".into(),
                title: "Worker 9 completed".into(),
                summary: "All tests green".into(),
                payload: json!({}),
                coalesced_count: 1,
                first_seen_ms: ts as i64,
                last_seen_ms: ts as i64,
                state: LEAD_INBOX_STATE_UNREAD.into(),
                consumed_by_turn_id: None,
                consumed_at_ms: None,
            },
        )
        .unwrap();

        let dispatched = sweep_idle_queues_and_dispatchables(&ctx);
        assert_eq!(
            dispatched, 1,
            "idle Lead with unread lead.inbox.v1 item must be woken & dispatched"
        );

        // Busy lane's queue MUST have been compacted even though it remained busy!
        let busy_q = client
            .query(
                "queue.list",
                json!({"user_id": owner, "conv_id": busy_lead, "mode": "full"}).as_object(),
                None,
                None,
            )
            .unwrap();
        let busy_qids: Vec<&str> = busy_q
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["queueId"].as_str())
            .collect();
        assert_eq!(
            busy_qids,
            vec!["q-busy-fail-2"],
            "busy lane must drop all 3 completed and 2 older duplicate failed watch wakes"
        );

        // Idle lead now has an active job dispatched from the coalesced wake!
        let active_idle = client
            .query(
                "worker_job.active.list",
                json!({"user_id": owner, "task_kinds": ["conversation-attempt"]}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert!(
            active_idle
                .as_array()
                .unwrap()
                .iter()
                .any(|j| j["conversationId"] == idle_lead),
            "idle_lead must now have an active dispatched conversation-attempt job: {active_idle}"
        );

        drop(lease);
        let _ = worker.join();
        let _ = std::fs::remove_dir_all(&root_path);
    }

    #[test]
    fn supply_recovery_defer_respects_reset_protocol_bound_and_wakes_early_on_config_or_reset() {
        use tofu_model_routing::resilience::{
            FailureClass, ObservationSource, OutageHorizon, SupplyHealthAuthority,
            SupplyObservation, SupplyScope, DEFAULT_TENANT_ID,
        };

        let auth = SupplyHealthAuthority::new();
        let now_ms: u64 = 1_900_000_000_000;
        let reset_at_ms = now_ms + 3_600_000;
        auth.ingest_observation(
            DEFAULT_TENANT_ID,
            1,
            SupplyObservation::Failure {
                scope: SupplyScope::Credential {
                    provider_id: "codex".into(),
                    credential_id: "c1".into(),
                    account_id: "a1".into(),
                },
                class: FailureClass::QuotaExhausted,
                horizon: OutageHorizon::KnownResetAt {
                    reset_at_ms,
                    is_quota_window: true,
                },
                source: ObservationSource::OauthPlanQuotaApi,
                upstream_code: Some("429".into()),
                detail: Some("5h window exhausted".into()),
                persist_durable: true,
                observed_at_ms: now_ms,
            },
        );

        let cfg = json!({
            SUPPLY_RESUME_AFTER_MS_KEY: reset_at_ms,
            SUPPLY_RESUME_ROUTING_REVISION_KEY: 0,
        });
        assert_eq!(
            compute_supply_resume_defer_until_ms(&auth, 1, &cfg, now_ms),
            Some(reset_at_ms)
        );
        // Past deadline runs immediately.
        assert_eq!(
            compute_supply_resume_defer_until_ms(&auth, 1, &cfg, reset_at_ms),
            None
        );
        // Multi-day reset clamps to TofuDB's single-step 24h protocol ceiling.
        let far_cfg = json!({
            SUPPLY_RESUME_AFTER_MS_KEY: now_ms + 3 * MAX_SUPPLY_DEFER_STEP_MS,
            SUPPLY_RESUME_ROUTING_REVISION_KEY: 0,
        });
        assert_eq!(
            compute_supply_resume_defer_until_ms(&auth, 1, &far_cfg, now_ms),
            Some(now_ms + MAX_SUPPLY_DEFER_STEP_MS)
        );
        // Advancing routing config wakes deferred recovery immediately.
        auth.ingest_observation(
            DEFAULT_TENANT_ID,
            1,
            SupplyObservation::ConfigRevisionAdvanced {
                new_revision: 1,
                observed_at_ms: now_ms + 1_000,
            },
        );
        assert_eq!(
            compute_supply_resume_defer_until_ms(&auth, 1, &cfg, now_ms + 1_000),
            None
        );
    }

    #[test]
    fn background_supply_resume_eligibility_gates_interactive_turns_and_same_reset_loops() {
        let attempt = json!({"operation": "send"});
        let empty_cfg = Map::new();
        assert!(!is_background_supply_resume_eligible(
            &attempt,
            &empty_cfg,
            Some("human"),
            2_000
        ));
        assert!(is_background_supply_resume_eligible(
            &attempt,
            &empty_cfg,
            Some("automation"),
            2_000
        ));

        let mut goal_cfg = Map::new();
        goal_cfg.insert("goalRunId".into(), json!("goal-1"));
        assert!(is_background_supply_resume_eligible(
            &attempt,
            &goal_cfg,
            Some("human"),
            2_000
        ));
        // Same wake_at_ms must refuse to loop; a newer reset timestamp is allowed.
        goal_cfg.insert(SUPPLY_RESUME_AFTER_MS_KEY.into(), json!(2_000));
        assert!(!is_background_supply_resume_eligible(
            &attempt,
            &goal_cfg,
            Some("human"),
            2_000
        ));
        assert!(is_background_supply_resume_eligible(
            &attempt,
            &goal_cfg,
            Some("human"),
            5_000
        ));
    }

    #[test]
    fn unattended_regenerate_never_adopts_checkpoint_even_with_resume_source() {
        assert!(!should_adopt_unattended_checkpoint(
            &json!({"operation": "regenerate"}),
            true
        ));
        assert!(!should_adopt_unattended_checkpoint(
            &json!({"operation": "generate"}),
            true
        ));
        assert!(!should_adopt_unattended_checkpoint(
            &json!({"operation": "continue"}),
            false
        ));
        assert!(should_adopt_unattended_checkpoint(
            &json!({"operation": "continue"}),
            true
        ));
        assert!(should_adopt_unattended_checkpoint(
            &json!({"operation": "checkpoint_resume"}),
            true
        ));
    }

    #[test]
    fn checkpoint_refusal_settlement_always_offers_regenerate() {
        assert_eq!(
            refusal_resume_options("checkpoint_refused", "checkpoint_not_found"),
            json!([{"operation": "regenerate", "anchor": {}}])
        );
        assert_eq!(
            refusal_resume_options("checkpoint_not_found", "checkpoint_not_found"),
            json!([{"operation": "regenerate", "anchor": {"type": "turn_start"}}])
        );
        assert_eq!(
            refusal_resume_options("uncertain_tool_effect", "uncertain_tool_effect"),
            json!([{"operation": "regenerate", "anchor": {"type": "turn_start"}}])
        );
        assert_eq!(
            refusal_resume_options("budget_exceeded", "budget_exceeded"),
            json!([])
        );
    }

    #[test]
    fn swarm_attempt_cleanup_guard_cancels_on_failure_and_preserves_on_disarm() {
        let failed_cancel = CancelToken::new();
        {
            let _guard = SwarmAttemptCleanupGuard::new(failed_cancel.clone());
            assert!(!failed_cancel.is_cancelled());
        }
        assert!(failed_cancel.is_cancelled());
        assert_eq!(
            failed_cancel.reason().as_deref(),
            Some("parent_attempt_failed")
        );

        let ok_cancel = CancelToken::new();
        {
            let mut guard = SwarmAttemptCleanupGuard::new(ok_cancel.clone());
            guard.disarm();
        }
        assert!(!ok_cancel.is_cancelled());
    }
}

#[cfg(test)]
#[path = "queue_row_identity_tests.rs"]
mod queue_row_identity_tests;
