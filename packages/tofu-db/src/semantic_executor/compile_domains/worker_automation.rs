use super::super::{
    canonical_json, command_effects, map_storage_error, optional_nonnegative_integer,
    payload_object, positive_identity, required_text, SemanticExecutionError,
};
use crate::generated_tofudb_ir::MAX_WORKER_JOB_CLAIM_KINDS;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_CLOCK_MILLISECONDS;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_ERROR_BYTES;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_FUTURE_CLOCK_SKEW_MILLISECONDS;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_PAYLOAD_BYTES;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_PRIORITY;
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

fn worker_job_optional_text(
    payload: &Map<String, Value>,
    field: &str,
    maximum: usize,
) -> Result<String, SemanticExecutionError> {
    match payload.get(field) {
        None => Ok(String::new()),
        Some(Value::String(value)) if value.chars().count() <= maximum => Ok(value.clone()),
        _ => Err(SemanticExecutionError::InvalidPayload),
    }
}

pub(in super::super) fn worker_job_now(
    payload: &Map<String, Value>,
    authority_now_ms: u64,
) -> Result<u64, SemanticExecutionError> {
    let now_ms = payload
        .get("now_ms")
        .and_then(Value::as_u64)
        .filter(|value| *value <= MAX_WORKER_JOB_CLOCK_MILLISECONDS)
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    if now_ms.saturating_sub(authority_now_ms) > MAX_WORKER_JOB_FUTURE_CLOCK_SKEW_MILLISECONDS {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    Ok(now_ms)
}

pub(crate) fn worker_job_request_digest(
    tenant_label: &str,
    task_kind: &str,
    payload: &Value,
) -> Result<String, SemanticExecutionError> {
    let digest: [u8; 32] = Sha256::digest(canonical_json(&json!({
        "tenantId": tenant_label,
        "taskKind": task_kind,
        "payload": payload,
    }))?)
    .into();
    let mut encoded = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut encoded, "{byte:02x}").expect("writing to String cannot fail");
    }
    Ok(encoded)
}

pub(in super::super) fn compile_automation_run(
    admitted: AdmittedRequest<'_>,
    authority_now_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    if admitted.operation.name == "automation.skills.source.update" {
        // Nullable fields remain required by the closed wire contract.
        if !payload.contains_key("credential_ref") || !payload.contains_key("credential_seal") {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let request: crate::automation_skill_source::Request =
            serde_json::from_slice(&admitted.request.payload)
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
        request
            .validate(admitted.request.owner_id, authority_now_ms)
            .map_err(map_storage_error)?;
        return Ok(TransactionIr {
            tenant_id: admitted
                .request
                .tenant_id
                .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
            owner_user_id: admitted.request.owner_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::AutomationSkillSourceUpdate { request, slot: 0 }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
            command_effects: Some(command_effects(admitted, &payload, authority_now_ms)?),
        });
    }
    if admitted.operation.name == "automation.project.update" {
        let request: crate::automation_project::Request =
            serde_json::from_slice(&admitted.request.payload)
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
        request
            .validate(admitted.request.owner_id, authority_now_ms)
            .map_err(map_storage_error)?;
        return Ok(TransactionIr {
            tenant_id: admitted
                .request
                .tenant_id
                .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
            owner_user_id: admitted.request.owner_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::AutomationProjectUpdate { request, slot: 0 }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
            command_effects: Some(command_effects(admitted, &payload, authority_now_ms)?),
        });
    }
    if admitted.operation.name == "automation.definition.update" {
        let fields = [
            "user_id",
            "tenant_id",
            "definition_key",
            "expected_version",
            "request_id",
            "actor_subject_id",
            "mode",
            "record",
            "definition_json",
            "actions_json",
            "first_due_ms",
            "now_ms",
        ];
        let companion = payload.get("responsibility");
        let control = payload.get("responsibility_control");
        if payload.len()
            != fields.len() + usize::from(companion.is_some()) + usize::from(control.is_some())
            || companion.is_some_and(|value| !value.is_object())
            || control.is_some_and(|value| !value.is_object())
            || fields.iter().any(|field| !payload.contains_key(*field))
        {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let request: crate::automation_definition::Request =
            serde_json::from_slice(&admitted.request.payload)
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
        request
            .validate(admitted.request.owner_id, authority_now_ms)
            .map_err(map_storage_error)?;
        return Ok(TransactionIr {
            tenant_id: admitted
                .request
                .tenant_id
                .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
            owner_user_id: admitted.request.owner_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::AutomationDefinitionUpdate { request, slot: 0 }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
            command_effects: Some(command_effects(admitted, &payload, authority_now_ms)?),
        });
    }
    if admitted.operation.name == "automation.event.settle" {
        let fields = [
            "user_id",
            "tenant_id",
            "job_id",
            "worker_id",
            "fencing_token",
            "expected_payload",
            "next_delivery",
            "mode",
            "error_kind",
            "now_ms",
        ];
        if payload.len() != fields.len() || fields.iter().any(|field| !payload.contains_key(*field))
        {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let request: crate::automation_events::Request =
            serde_json::from_slice(&admitted.request.payload)
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
        request
            .validate(admitted.request.owner_id, authority_now_ms)
            .map_err(map_storage_error)?;
        return Ok(TransactionIr {
            tenant_id: admitted
                .request
                .tenant_id
                .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
            owner_user_id: admitted.request.owner_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::AutomationEventSettle { request, slot: 0 }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
            command_effects: Some(command_effects(admitted, &payload, authority_now_ms)?),
        });
    }
    let advance = admitted.operation.name == "automation.run.advance";
    if admitted.operation.name == "automation.run.approve" {
        let request: crate::automation_approval::ApproveRequest =
            serde_json::from_value(Value::Object(payload.clone()))
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
        request
            .validate(admitted.request.owner_id, authority_now_ms)
            .map_err(|_| SemanticExecutionError::InvalidPayload)?;
        return Ok(TransactionIr {
            tenant_id: admitted
                .request
                .tenant_id
                .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
            owner_user_id: admitted.request.owner_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::AutomationRunApprove { request, slot: 0 }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
            command_effects: Some(command_effects(admitted, &payload, authority_now_ms)?),
        });
    }
    if admitted.operation.name == "automation.run.cancel" {
        let request: crate::automation_run::CancelRequest =
            serde_json::from_slice(&admitted.request.payload)
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
        request
            .validate(admitted.request.owner_id, authority_now_ms)
            .map_err(map_storage_error)?;
        return Ok(TransactionIr {
            tenant_id: admitted
                .request
                .tenant_id
                .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
            owner_user_id: admitted.request.owner_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::AutomationRunCancel { request, slot: 0 }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
            command_effects: Some(command_effects(admitted, &payload, authority_now_ms)?),
        });
    }
    if !advance && admitted.operation.name != "automation.run.admit" {
        return Err(SemanticExecutionError::UnsupportedOperation);
    }
    let expected_fields = if advance {
        vec![
            "user_id",
            "tenant_id",
            "run_key",
            "run",
            "now_ms",
            "expected_version",
            "worker_id",
            "fencing_token",
        ]
    } else {
        vec![
            "user_id",
            "tenant_id",
            "run_key",
            "run",
            "now_ms",
            "definition_key",
            "definition_revision",
            "definition_digest",
        ]
    };
    if expected_fields.iter().any(|f| !payload.contains_key(*f))
        || payload
            .keys()
            .any(|f| !expected_fields.contains(&f.as_str()) && (advance || f != "producer_fence"))
    {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    let request: crate::automation_run::Request = serde_json::from_slice(&admitted.request.payload)
        .map_err(|_| SemanticExecutionError::InvalidPayload)?;
    request
        .validate(advance, admitted.request.owner_id, authority_now_ms)
        .map_err(map_storage_error)?;
    Ok(TransactionIr {
        tenant_id: admitted
            .request
            .tenant_id
            .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
        owner_user_id: admitted.request.owner_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::AutomationRunMutation {
            request,
            advance,
            slot: 0,
        }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: Vec::new(),
        },
        command_effects: Some(command_effects(admitted, &payload, authority_now_ms)?),
    })
}

/// The explicit, de-duplicated kind filter shared by a claim and its horizon.
fn worker_job_claim_kinds(
    payload: &Map<String, Value>,
) -> Result<Vec<String>, SemanticExecutionError> {
    let raw_kinds = payload
        .get("task_kinds")
        .and_then(Value::as_array)
        .filter(|values| !values.is_empty() && values.len() <= MAX_WORKER_JOB_CLAIM_KINDS)
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    let mut task_kinds: Vec<String> = Vec::with_capacity(raw_kinds.len());
    for value in raw_kinds {
        let kind = value
            .as_str()
            .filter(|kind| !kind.is_empty() && kind.chars().count() <= 128)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        if !task_kinds.iter().any(|existing| existing == kind) {
            task_kinds.push(kind.to_owned());
        }
    }
    Ok(task_kinds)
}

pub(in super::super) fn compile_worker_job(
    admitted: AdmittedRequest<'_>,
    authority_now_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let task_id = || required_text(&payload, "task_id", 256).map(str::to_owned);
    let worker_id = || required_text(&payload, "worker_id", 256).map(str::to_owned);
    let now_ms = || worker_job_now(&payload, authority_now_ms);
    let user_id = || -> Result<u64, SemanticExecutionError> {
        let user_id = positive_identity(&payload, "user_id")?;
        if user_id != admitted.request.owner_id {
            return Err(SemanticExecutionError::AuthorityScopeMismatch);
        }
        Ok(user_id)
    };
    let optional_user_id = || -> Result<Option<u64>, SemanticExecutionError> {
        match payload.get("user_id") {
            None => Ok(None),
            Some(_) => {
                let uid = positive_identity(&payload, "user_id")?;
                if admitted.request.owner_id != 0 && uid != admitted.request.owner_id {
                    return Err(SemanticExecutionError::AuthorityScopeMismatch);
                }
                Ok(Some(uid))
            }
        }
    };
    let (steps, result) = match admitted.operation.name {
        "worker_job.active.list" => {
            let owner = match payload.get("user_id") {
                Some(Value::Null) => {
                    if admitted.request.owner_id != 0 {
                        Some(admitted.request.owner_id)
                    } else {
                        None
                    }
                }
                Some(_) => {
                    let uid = positive_identity(&payload, "user_id").map_err(|_| {
                        SemanticExecutionError::InvalidPayloadFence(
                            "worker_job.active.list: invalid field user_id".to_owned(),
                        )
                    })?;
                    if admitted.request.owner_id != 0 && uid != admitted.request.owner_id {
                        return Err(SemanticExecutionError::AuthorityScopeMismatch);
                    }
                    Some(uid)
                }
                None => {
                    return Err(SemanticExecutionError::InvalidPayloadFence(
                        "worker_job.active.list: missing required field user_id".to_owned(),
                    ))
                }
            };
            let task_kinds = worker_job_claim_kinds(&payload).map_err(|_| {
                SemanticExecutionError::InvalidPayloadFence(
                    "worker_job.active.list: invalid or missing field task_kinds".to_owned(),
                )
            })?;
            (
                vec![TransactionIrStep::WorkerJobActiveList {
                    task_kinds,
                    user_id: owner,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"[]".to_vec(),
                },
            )
        }
        "worker_job.get" => (
            vec![TransactionIrStep::WorkerJobGet {
                task_id: task_id()?,
                user_id: user_id()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "worker_job.enqueue" => {
            let task_id = task_id()?;
            let user_id = user_id()?;
            let tenant_label = worker_job_optional_text(&payload, "tenant_id", 256)?;
            let task_kind = required_text(&payload, "task_kind", 128)?.to_owned();
            if crate::generated_tofudb_ir::AUTOMATION_RESERVED_WORKER_TASK_KINDS
                .contains(&task_kind.as_str())
                || task_kind == tofu_contracts::integration_execution::JOB_KIND
                || task_kind == tofu_contracts::assignment_publication::JOB_KIND
                || task_kind == tofu_contracts::swarm_native_dispatch::WORKER_JOB_KIND
                || task_id.starts_with(tofu_contracts::swarm_native_dispatch::WORKER_TASK_PREFIX)
                || task_kind == tofu_contracts::router_report_notice::JOB_KIND
                || task_id.starts_with(tofu_contracts::router_report_notice::RELAY_PREFIX)
                || task_kind == crate::orchestration::text_role::TASK_KIND
                || crate::orchestration::text_role::is_task_id(&task_id)
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let idempotency_key = required_text(&payload, "idempotency_key", 256)?.to_owned();
            let priority = optional_nonnegative_integer(&payload, "priority", 100)?;
            if priority > MAX_WORKER_JOB_PRIORITY as u64 {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let now_ms = now_ms()?;
            let available_at_ms =
                optional_nonnegative_integer(&payload, "available_at_ms", now_ms)?;
            if available_at_ms > MAX_WORKER_JOB_CLOCK_MILLISECONDS {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let job_payload = match payload.get("payload") {
                None => Value::Object(Map::new()),
                Some(Value::Object(value)) => Value::Object(value.clone()),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let payload_json = canonical_json(&job_payload)?;
            if payload_json.len() > MAX_WORKER_JOB_PAYLOAD_BYTES {
                return Err(SemanticExecutionError::PayloadTooLarge);
            }
            let request_digest =
                worker_job_request_digest(&tenant_label, &task_kind, &job_payload)?;
            (
                vec![TransactionIrStep::WorkerJobEnqueue {
                    task_id,
                    user_id,
                    tenant_label,
                    task_kind,
                    payload_json,
                    idempotency_key,
                    request_digest,
                    priority: priority as u16,
                    available_at_ms,
                    now_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "worker_job.claim_horizon" => (
            vec![TransactionIrStep::WorkerJobClaimHorizon {
                task_kinds: worker_job_claim_kinds(&payload)?,
                user_id: optional_user_id()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "worker_job.claim_next" => {
            let task_kinds = worker_job_claim_kinds(&payload)?;
            let lease_ms = optional_nonnegative_integer(&payload, "lease_ms", 60_000)?;
            if !(10_000..=300_000).contains(&lease_ms) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::WorkerJobClaimNext {
                    worker_id: worker_id()?,
                    now_ms: now_ms()?,
                    lease_ms,
                    task_kinds,
                    user_id: optional_user_id()?,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
        "worker_job.defer" => {
            let fields = [
                "task_id",
                "worker_id",
                "fencing_token",
                "now_ms",
                "available_at_ms",
                "replay_cursor",
                "observed_cancel_sequence",
            ];
            let automation_clock = match payload.get("automation_clock") {
                None => false,
                Some(Value::Bool(true)) => true,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            if payload.len()
                != fields.len()
                    + usize::from(payload.contains_key("observed_wake_sequence"))
                    + usize::from(automation_clock)
                    + usize::from(payload.contains_key("user_id"))
                || fields.iter().any(|f| !payload.contains_key(*f))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let now = now_ms()?;
            let available = payload
                .get("available_at_ms")
                .and_then(Value::as_u64)
                .filter(|v| {
                    *v >= now
                        && *v <= MAX_WORKER_JOB_CLOCK_MILLISECONDS
                        && (automation_clock
                            || v.saturating_sub(now)
                                <= MAX_WORKER_JOB_FUTURE_CLOCK_SKEW_MILLISECONDS)
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::WorkerJobDefer {
                    task_id: task_id()?,
                    worker_id: worker_id()?,
                    fencing_token: positive_identity(&payload, "fencing_token")?,
                    now_ms: now,
                    available_at_ms: available,
                    automation_clock,
                    replay_cursor: payload
                        .get("replay_cursor")
                        .and_then(Value::as_u64)
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                    observed_cancel_sequence: payload
                        .get("observed_cancel_sequence")
                        .and_then(Value::as_u64)
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                    observed_wake_sequence: optional_nonnegative_integer(
                        &payload,
                        "observed_wake_sequence",
                        0,
                    )?,
                    user_id: optional_user_id()?,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "worker_job.heartbeat" => {
            let lease_ms = optional_nonnegative_integer(&payload, "lease_ms", 60_000)?;
            if !(10_000..=300_000).contains(&lease_ms) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::WorkerJobHeartbeat {
                    task_id: task_id()?,
                    worker_id: worker_id()?,
                    fencing_token: positive_identity(&payload, "fencing_token")?,
                    now_ms: now_ms()?,
                    lease_ms,
                    replay_cursor: optional_nonnegative_integer(&payload, "replay_cursor", 0)?,
                    user_id: optional_user_id()?,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "worker_job.claim_state" => (
            vec![TransactionIrStep::WorkerJobClaimState {
                task_id: task_id()?,
                worker_id: worker_id()?,
                fencing_token: positive_identity(&payload, "fencing_token")?,
                now_ms: now_ms()?,
                user_id: optional_user_id()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        "worker_job.request_cancel" => (
            vec![TransactionIrStep::WorkerJobRequestCancel {
                task_id: task_id()?,
                user_id: user_id()?,
                now_ms: now_ms()?,
                reason: worker_job_optional_text(&payload, "reason", 1000)?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "worker_job.complete" => {
            let terminal_status = required_text(&payload, "terminal_status", 32)?.to_owned();
            if !matches!(
                terminal_status.as_str(),
                "succeeded" | "failed" | "cancelled"
            ) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let error = match payload.get("error") {
                None => Value::Object(Map::new()),
                Some(Value::Object(value)) => Value::Object(value.clone()),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let error_json = canonical_json(&error)?;
            if error_json.len() > MAX_WORKER_JOB_ERROR_BYTES {
                return Err(SemanticExecutionError::PayloadTooLarge);
            }
            (
                vec![TransactionIrStep::WorkerJobComplete {
                    task_id: task_id()?,
                    worker_id: worker_id()?,
                    fencing_token: positive_identity(&payload, "fencing_token")?,
                    now_ms: now_ms()?,
                    terminal_status,
                    result_ref: worker_job_optional_text(&payload, "result_ref", 1024)?,
                    replay_cursor: optional_nonnegative_integer(&payload, "replay_cursor", 0)?,
                    error_json,
                    user_id: optional_user_id()?,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    let command_effects = admitted
        .operation
        .kind
        .mutates_state()
        .then(|| command_effects(admitted, &payload, authority_now_ms))
        .transpose()?;
    Ok(TransactionIr {
        tenant_id,
        owner_user_id: admitted.request.owner_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result,
        command_effects,
    })
}
