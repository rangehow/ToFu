use super::super::{
    canonical_json, command_effects, command_effects_with_outbox, compile_event_item,
    optional_nonnegative_integer, payload_object, required_text, SemanticExecutionError,
};
use crate::generated_tofudb_ir::MAX_TASK_RESULT_CACHE_BASELINE_BYTES;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_CACHE_FACT;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_COST_EXPERIMENT_ROWS;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_COST_EXPERIMENT_SCAN_ROWS;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_RECOVERY_ROWS;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_RECOVERY_SCAN_ROWS;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_SUMMARY_ROWS;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_SUMMARY_SCAN_ROWS;
use crate::generated_tofudb_ir::TASK_RESULT_CACHE_SETTINGS_CONTRACT;
use crate::generated_tofudb_ir::TASK_RESULT_CHECKPOINT_GUARD_CONTRACT;
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

pub(in super::super) fn compile_task_result(
    admitted: AdmittedRequest<'_>,
    authority_now_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner = |required: bool| -> Result<u64, SemanticExecutionError> {
        let candidate = payload.get("user_id").and_then(Value::as_u64);
        if required && candidate.is_none() {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        Ok(candidate.unwrap_or(admitted.request.owner_id))
    };
    let bool_field = |name: &str| -> Result<bool, SemanticExecutionError> {
        match payload.get(name) {
            None => Ok(false),
            Some(Value::Bool(value)) => Ok(*value),
            _ => Err(SemanticExecutionError::InvalidPayload),
        }
    };
    let mut compact_checkpoint_outbox = None;
    let mut role_terminal_receipt = false;
    let (steps, result) = match admitted.operation.name {
        "record.get" => (
            vec![TransactionIrStep::TaskResultRecordGet {
                task_id: required_text(&payload, "key", 512)?.to_owned(),
                requested_user_id: owner(false)?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "task_results.checkpoint" => {
            let guarded = match payload.get("guard_contract") {
                None | Some(Value::Null) => false,
                Some(Value::String(value)) if value == TASK_RESULT_CHECKPOINT_GUARD_CONTRACT => {
                    true
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let require_parent = match payload.get("require_parent") {
                None if guarded => false,
                Some(Value::Bool(value)) if guarded => *value,
                None => false,
                Some(_) => return Err(SemanticExecutionError::InvalidPayload),
            };
            let task_id = required_text(&payload, "key", 512)?.to_owned();
            let expected_version = payload
                .get("expected_version")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let value_raw = payload
                .get("value")
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let value = value_raw
                .as_object()
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            if value.get("user_id").and_then(Value::as_u64) != Some(admitted.request.owner_id) {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            if guarded && value.get("task_id").and_then(Value::as_str) != Some(task_id.as_str()) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let role = crate::orchestration::text_role::is_task_id(&task_id);
            let status = value.get("status").and_then(Value::as_str);
            let headless_event = match payload.get("headless_event") {
                None if !role || status == Some("running") => None,
                Some(event)
                    if guarded
                        && !require_parent
                        && role == payload.contains_key("worker_claim") =>
                {
                    let event_type = match (status, expected_version) {
                        (Some("running"), 0) if !role => "start",
                        (Some(status @ ("done" | "error" | "aborted")), 1..) => status,
                        _ => return Err(SemanticExecutionError::InvalidPayload),
                    };
                    if event["type"] != event_type
                        || event["taskId"] != task_id
                        || event["seq"]
                            .as_u64()
                            .is_none_or(|seq| seq == 0 || (seq == 1) != (event_type == "start"))
                    {
                        return Err(SemanticExecutionError::InvalidPayload);
                    }
                    role_terminal_receipt = role;
                    let append = json!({"task_id":task_id, "sequence":event["seq"], "event":event});
                    Some(compile_event_item(
                        append.as_object().expect("appended event"),
                        authority_now_ms,
                    )?)
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let cache_prefix_hwm = value
                .get("cache_prefix_hwm")
                .map(|value| {
                    value
                        .as_u64()
                        .filter(|value| (1..=MAX_TASK_RESULT_CACHE_FACT).contains(value))
                        .ok_or(SemanticExecutionError::InvalidPayload)
                })
                .transpose()?;
            let last_turn_cache_read = value
                .get("last_turn_cache_read")
                .map(|value| {
                    value
                        .as_u64()
                        .filter(|value| *value <= MAX_TASK_RESULT_CACHE_FACT)
                        .ok_or(SemanticExecutionError::InvalidPayload)
                })
                .transpose()?;
            // The comparison baseline is the last read's annex: never alone.
            let cache_baseline = match value.get("cache_baseline") {
                None => None,
                Some(baseline @ Value::Object(_))
                    if last_turn_cache_read.is_some()
                        && canonical_json(baseline)?.len()
                            <= MAX_TASK_RESULT_CACHE_BASELINE_BYTES =>
                {
                    Some(baseline.clone())
                }
                Some(_) => return Err(SemanticExecutionError::InvalidPayload),
            };
            let cache_settings_requested =
                cache_prefix_hwm.is_some() || last_turn_cache_read.is_some();
            match payload.get("cache_settings_contract") {
                Some(Value::String(value))
                    if value == TASK_RESULT_CACHE_SETTINGS_CONTRACT
                        && cache_settings_requested
                        && guarded
                        && require_parent => {}
                None | Some(Value::Null) if !cache_settings_requested => {}
                _ => return Err(SemanticExecutionError::InvalidPayload),
            }
            let value_json = canonical_json(value_raw)?;
            if value_json.len() > MAX_TASK_RESULT_DOCUMENT_BYTES {
                return Err(SemanticExecutionError::PayloadTooLarge);
            }
            let value_digest: [u8; 32] = Sha256::digest(&value_json).into();
            compact_checkpoint_outbox = Some(canonical_json(&json!({
                "operation": admitted.operation.name,
                "key": task_id,
                "expectedVersion": expected_version,
                "valueSha256": value_digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
            }))?);
            (
                vec![TransactionIrStep::TaskResultCheckpoint {
                    tool_effect_intent: match payload.get("tool_effect_intent") {
                        None => None,
                        Some(Value::String(intent))
                            if !intent.is_empty() && guarded && require_parent =>
                        {
                            Some(intent.clone())
                        }
                        _ => return Err(SemanticExecutionError::InvalidPayload),
                    },
                    worker_claim: crate::worker_job::PublicationClaim::parse(
                        payload.get("worker_claim"),
                    )
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?,
                    task_id,
                    headless_event,
                    value_json,
                    expected_version,
                    updated_at_ms: authority_now_ms.max(1),
                    guarded,
                    require_parent,
                    cache_prefix_hwm,
                    last_turn_cache_read,
                    cache_baseline,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        tofu_contracts::headless_client_sqlite::REPLAY_PAGE_OPERATION => {
            let owner = owner(true)?;
            let request: tofu_contracts::headless_client_sqlite::ReplayPage =
                serde_json::from_slice(&admitted.request.payload)
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if !request.valid_for(owner) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::HeadlessTaskReplayPage { request, slot: 0 }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
        "task_results.replay_get" => {
            let requested_user_id = owner(true)?;
            (
                vec![TransactionIrStep::TaskResultReplayGet {
                    task_id: required_text(&payload, "key", 512)?.to_owned(),
                    requested_user_id,
                    include_terminal_payload: bool_field("include_terminal_payload")?,
                    include_metadata: bool_field("include_metadata")?,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
        "task_results.abort_requested" => {
            let requested_user_id = owner(true)?;
            (
                vec![TransactionIrStep::TaskResultAbortRequested {
                    task_id: required_text(&payload, "task_id", 512)?.to_owned(),
                    requested_user_id,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "task_results.abort" => {
            let requested_user_id = owner(true)?;
            (
                vec![TransactionIrStep::TaskResultAbort {
                    task_id: required_text(&payload, "task_id", 512)?.to_owned(),
                    requested_user_id,
                    source: required_text(&payload, "source", 128)?.to_owned(),
                    requested_at_ms: authority_now_ms.max(1),
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "task_results.summary_list" => {
            let requested_user_id = payload
                .contains_key("user_id")
                .then(|| owner(true))
                .transpose()?;
            let completed_before_ms = payload
                .get("completed_before_ms")
                .map(|value| {
                    value
                        .as_u64()
                        .and_then(|value| i64::try_from(value).ok())
                        .ok_or(SemanticExecutionError::InvalidPayload)
                })
                .transpose()?;
            let optional_text = |name: &str, maximum: usize| {
                payload
                    .get(name)
                    .map(|_| required_text(&payload, name, maximum).map(str::to_owned))
                    .transpose()
            };
            (
                vec![TransactionIrStep::TaskResultSummaryList {
                    requested_user_id,
                    status: optional_text("status", 64)?,
                    conversation_id: optional_text("conv_id", 512)?,
                    completed_before_ms,
                    limit: usize::try_from(optional_nonnegative_integer(&payload, "limit", 100)?)
                        .ok()
                        .filter(|value| (1..=MAX_TASK_RESULT_SUMMARY_ROWS).contains(value))
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                    scan_limit: usize::try_from(optional_nonnegative_integer(
                        &payload,
                        "scan_limit",
                        1000,
                    )?)
                    .ok()
                    .filter(|value| (1..=MAX_TASK_RESULT_SUMMARY_SCAN_ROWS).contains(value))
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                    order_by: optional_text("order_by", 32)?
                        .unwrap_or_else(|| "created_at_desc".to_owned()),
                    after_key: optional_text("after_key", 512)?.unwrap_or_default(),
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "task_results.recover_running" => {
            let interrupted_reason = match payload.get("interrupted_reason") {
                None | Some(Value::Null) => "server_restart".to_owned(),
                Some(Value::String(value)) if !value.is_empty() => value.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::TaskResultRecoverRunning {
                    interrupted_reason,
                    maximum_rows: usize::try_from(optional_nonnegative_integer(
                        &payload, "max_rows", 32,
                    )?)
                    .ok()
                    .filter(|value| (1..=MAX_TASK_RESULT_RECOVERY_ROWS).contains(value))
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                    scan_limit: usize::try_from(optional_nonnegative_integer(
                        &payload,
                        "scan_limit",
                        10_000,
                    )?)
                    .ok()
                    .filter(|value| (1..=MAX_TASK_RESULT_RECOVERY_SCAN_ROWS).contains(value))
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                    updated_at_ms: authority_now_ms.max(1),
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "task_results.recovery_pending" => (
            vec![TransactionIrStep::TaskResultRecoveryPending { slot: 0 }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        "task_results.cost_experiment_scan" => {
            let requested_user_id = owner(true)?;
            let completed_at_gte = payload
                .get("completed_at_gte")
                .and_then(Value::as_u64)
                .and_then(|value| i64::try_from(value).ok())
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let after_key = match payload.get("after_key") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(value)) if value.chars().count() <= 1024 => value.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::TaskResultCostExperimentScan {
                    requested_user_id,
                    experiment_id: required_text(&payload, "experiment_id", 128)?.to_owned(),
                    completed_at_gte,
                    limit: usize::try_from(optional_nonnegative_integer(&payload, "limit", 5_000)?)
                        .ok()
                        .filter(|value| (1..=MAX_TASK_RESULT_COST_EXPERIMENT_ROWS).contains(value))
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                    scan_limit: usize::try_from(optional_nonnegative_integer(
                        &payload,
                        "scan_limit",
                        256,
                    )?)
                    .ok()
                    .filter(|value| (1..=MAX_TASK_RESULT_COST_EXPERIMENT_SCAN_ROWS).contains(value))
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                    after_key,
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
    let command_effects = if admitted.operation.kind.mutates_state() {
        let mut effects = if let Some(outbox) = compact_checkpoint_outbox {
            command_effects_with_outbox(admitted, &payload, authority_now_ms, outbox)?
        } else {
            command_effects(admitted, &payload, authority_now_ms)?
        };
        // A completed role is immutable, so a lost terminal ACK must replay
        // the receipt even after its worker lease has expired.
        effects.store_receipt |= role_terminal_receipt;
        Some(effects)
    } else {
        None
    };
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
