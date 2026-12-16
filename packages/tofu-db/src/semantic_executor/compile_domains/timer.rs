use super::super::{
    command_effects, is_python_falsy_json, optional_nonnegative_integer, payload_object,
    positive_identity, required_text, SemanticExecutionError,
};
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;

use super::scheduler::{scheduler_integer, scheduler_optional_text, scheduler_truncated_text};

const TIMER_TEXT_FIELDS: &[&str] = &[
    "conv_id",
    "source_task_id",
    "check_instruction",
    "check_command",
    "continuation_message",
    "status",
    "created_at",
    "updated_at",
    "triggered_at",
    "cancelled_at",
    "execution_task_id",
    "last_poll_at",
    "last_poll_decision",
    "last_poll_reason",
    "condition_kind",
    "condition_command",
    "condition_regex",
    "promoted_at",
    "origin",
];

pub(in super::super) fn timer_id(
    payload: &Map<String, Value>,
) -> Result<String, SemanticExecutionError> {
    required_text(
        payload,
        "timer_id",
        crate::generated_tofudb_ir::MAX_TIMER_ID_CHARACTERS,
    )
    .map(str::to_owned)
}

fn timer_create_document(
    payload: &Map<String, Value>,
    timer_id: &str,
    owner_user_id: u64,
) -> Result<Map<String, Value>, SemanticExecutionError> {
    required_text(payload, "conv_id", 256)?;
    let instruction = scheduler_optional_text(payload, "check_instruction", 20_000)?;
    if instruction.trim().is_empty()
        && required_text(payload, "condition_command", 20_000)?
            .trim()
            .is_empty()
    {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    required_text(payload, "continuation_message", 20_000)?;
    let tools_config = payload
        .get("tools_config")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !tools_config.is_object() {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    let mut document = Map::new();
    document.insert("id".to_owned(), json!(timer_id));
    document.insert("user_id".to_owned(), json!(owner_user_id));
    for field in TIMER_TEXT_FIELDS {
        let maximum = match *field {
            "conv_id" => 256,
            "condition_kind" => 64,
            _ => 20_000,
        };
        let value = if *field == "status" {
            "active".to_owned()
        } else {
            scheduler_optional_text(payload, field, maximum)?
        };
        document.insert((*field).to_owned(), json!(value));
    }
    for (field, default, minimum) in [
        ("poll_interval", 60_i64, 10_i64),
        ("max_polls", 120, 0),
        ("poll_count", 0, i64::MIN),
        ("promotion_streak", 0, i64::MIN),
        ("fallback_streak", 0, i64::MIN),
    ] {
        let value = match payload.get(field) {
            Some(value) if field == "poll_interval" || field == "max_polls" => value
                .as_i64()
                .ok_or(SemanticExecutionError::InvalidPayload)?,
            None | Some(Value::Null) => default,
            Some(value) if is_python_falsy_json(value) => 0,
            Some(value) => scheduler_integer(value)?,
        };
        if value < minimum {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        document.insert(field.to_owned(), json!(value));
    }
    document.insert("tools_config".to_owned(), tools_config);
    Ok(document)
}

pub(crate) fn timer_poll_document(
    payload: &Map<String, Value>,
) -> Result<Map<String, Value>, SemanticExecutionError> {
    let defaulted = |field: &str, default: &str, maximum: usize| {
        let value = scheduler_truncated_text(payload, field, maximum)?;
        Ok::<String, SemanticExecutionError>(if value.is_empty() {
            default.to_owned()
        } else {
            value
        })
    };
    Ok(json!({
        "poll_time": scheduler_optional_text(payload, "poll_time", 64)?,
        "decision": defaulted("decision", "wait", 128)?,
        "reason": scheduler_truncated_text(payload, "reason", 500)?,
        "check_output": scheduler_truncated_text(payload, "check_output", 5_000)?,
        "tokens_used": match payload.get("tokens_used") {
            None | Some(Value::Null) => 0,
            Some(value) if is_python_falsy_json(value) => 0,
            Some(value) => scheduler_integer(value)?,
        },
        "model": scheduler_truncated_text(payload, "model", 120)?,
        "poll_id": scheduler_truncated_text(payload, "poll_id", 80)?,
        "raw_output": scheduler_truncated_text(payload, "raw_output", 5_000)?,
        "tier": defaulted("tier", "llm", 128)?,
        "predicate_matched": payload.get("predicate_matched").map(scheduler_integer).transpose()?.unwrap_or(-1),
        "llm_agreed": payload.get("llm_agreed").map(scheduler_integer).transpose()?.unwrap_or(-1),
    })
    .as_object()
    .expect("JSON object literal")
    .clone())
}

pub(in super::super) fn compile_timer(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let owner_user_id = if admitted.operation.name == "timer.active.list_all" {
        admitted.request.owner_id
    } else {
        let requested = positive_identity(&payload, "user_id")?;
        if requested != admitted.request.owner_id {
            return Err(SemanticExecutionError::AuthorityScopeMismatch);
        }
        requested
    };
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let request = match admitted.operation.name {
        "timer.create" if payload.contains_key("literal_creation") => {
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "user_id" | "literal_creation"))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let creation: tofu_contracts::timer_management::LiteralTimerCreation =
                serde_json::from_value(payload["literal_creation"].clone())
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if !creation.valid() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let now = tofu_contracts::utc::format_utc_iso8601((now_unix_ms / 1000) as i64);
            let fields = creation.storage_fields(owner_user_id, &now);
            crate::timer::Request::CreateLiteral {
                document: timer_create_document(
                    fields
                        .as_object()
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                    &creation.timer_id,
                    owner_user_id,
                )?,
                creation,
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "timer.create" => {
            let timer_id = timer_id(&payload)?;
            crate::timer::Request::Create {
                document: timer_create_document(&payload, &timer_id, owner_user_id)?,
                timer_id,
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "timer.get" if payload.contains_key("model_transport") => {
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "model_transport"))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let request = serde_json::from_value(payload["model_transport"].clone())
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            crate::timer::Request::ReadModelObservation {
                timer_id: timer_id(&payload)?,
                request,
            }
        }
        "timer.get" => crate::timer::Request::Get {
            timer_id: timer_id(&payload)?,
            creator_evidence: payload.get("creator_evidence").and_then(Value::as_bool)
                == Some(true),
        },
        "timer.list" => {
            let limit = usize::try_from(optional_nonnegative_integer(&payload, "limit", 50)?)
                .ok()
                .filter(|limit| {
                    (1..=crate::generated_tofudb_ir::MAX_TIMER_LIST_ROWS).contains(limit)
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            if payload.get("recovery_page").and_then(Value::as_bool) == Some(true) {
                let before = match payload.get("before") {
                    None => None,
                    Some(value) => {
                        let cursor = value
                            .as_object()
                            .ok_or(SemanticExecutionError::InvalidPayload)?;
                        let created_at = cursor
                            .get("created_at")
                            .and_then(Value::as_str)
                            .ok_or(SemanticExecutionError::InvalidPayload)?;
                        Some((created_at.to_owned(), timer_id(cursor)?))
                    }
                };
                crate::timer::Request::ListActivePage { limit, before }
            } else {
                crate::timer::Request::List { limit }
            }
        }
        "timer.history" => crate::timer::Request::History,
        "timer.active.list_all" => crate::timer::Request::ActiveListAll {
            limit: usize::try_from(optional_nonnegative_integer(&payload, "limit", 200)?)
                .ok()
                .filter(|limit| {
                    (0..=crate::generated_tofudb_ir::MAX_TIMER_GLOBAL_ACTIVE_ROWS).contains(limit)
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?,
        },
        "timer.active.count" => crate::timer::Request::ActiveCount,
        "timer.cancel" => crate::timer::Request::Cancel {
            timer_id: timer_id(&payload)?,
            now: if payload.contains_key("now") {
                scheduler_optional_text(&payload, "now", 64)?
            } else {
                tofu_contracts::utc::format_utc_iso8601((now_unix_ms / 1000) as i64)
            },
            updated_at_ms: now_unix_ms.max(1),
        },
        "timer.update" if payload.contains_key("literal_check") => {
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "literal_check"))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let request: tofu_contracts::timer_management::LiteralCheck =
                serde_json::from_value(payload["literal_check"].clone())
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            crate::timer::Request::LiteralCheck {
                timer_id: timer_id(&payload)?,
                request,
                workspace: None,
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "timer.update" if payload.contains_key("workspace_check") => {
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "workspace_check"))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let workspace: tofu_contracts::timer_management::WorkspaceFileCheck =
                serde_json::from_value(payload["workspace_check"].clone())
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            crate::timer::Request::LiteralCheck {
                timer_id: timer_id(&payload)?,
                request: workspace.check.clone(),
                workspace: Some(workspace),
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "timer.update" if payload.contains_key("paid_recover") => {
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "paid_recover"))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let request = serde_json::from_value(payload["paid_recover"].clone())
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            crate::timer::Request::RecoverPaidCheck {
                timer_id: timer_id(&payload)?,
                request,
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "timer.update" if payload.contains_key("paid_check") => {
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "paid_check"))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let timer_id = timer_id(&payload)?;
            let request: tofu_contracts::timer_management::PaidTimerCheck =
                serde_json::from_value(payload["paid_check"].clone())
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if !request.valid(owner_user_id, &timer_id) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            crate::timer::Request::PaidCheck {
                timer_id,
                request,
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "timer.update" if payload.contains_key("model_transport") => {
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "model_transport"))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let timer_id = timer_id(&payload)?;
            let request: tofu_contracts::timer_management::ModelTransportRequest =
                serde_json::from_value(payload["model_transport"].clone())
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if !request.valid(owner_user_id, &timer_id) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            crate::timer::Request::ModelTransport {
                timer_id,
                request,
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "timer.update" if payload.contains_key("evaluation") => {
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "evaluation"))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let admission: tofu_contracts::timer_management::EvaluationAdmission =
                serde_json::from_value(payload["evaluation"].clone())
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if !admission.valid() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            crate::timer::Request::AdmitEvaluation {
                timer_id: timer_id(&payload)?,
                admission,
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "timer.update" if payload.contains_key("delivery") => {
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "timer_id" | "user_id" | "delivery"))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let delivery = payload["delivery"]
                .as_object()
                .filter(|delivery| {
                    delivery.keys().all(|key| {
                        matches!(
                            key.as_str(),
                            "config" | "now" | "expected_revision" | "only_if_ready"
                        )
                    })
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let config = delivery
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            crate::timer::Request::Deliver {
                timer_id: timer_id(&payload)?,
                config,
                only_if_ready: delivery
                    .get("only_if_ready")
                    .map(|flag| flag.as_bool().ok_or(SemanticExecutionError::InvalidPayload))
                    .transpose()?
                    .unwrap_or(false),
                expected_revision: delivery
                    .get("expected_revision")
                    .map(|revision| {
                        revision
                            .as_u64()
                            .ok_or(SemanticExecutionError::InvalidPayload)
                    })
                    .transpose()?,
                now: required_text(delivery, "now", 64)?.to_owned(),
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "timer.update" => {
            let numeric = ["poll_count", "promotion_streak", "fallback_streak"];
            let allowed = [
                "last_poll_at",
                "last_poll_decision",
                "last_poll_reason",
                "status",
                "updated_at",
                "triggered_at",
                "execution_task_id",
                "cancelled_at",
                "promoted_at",
                "condition_kind",
            ];
            let mut updates = Map::new();
            for field in numeric {
                if let Some(value) = payload.get(field) {
                    updates.insert(field.to_owned(), json!(scheduler_integer(value)?));
                }
            }
            for field in allowed {
                if payload.contains_key(field) {
                    updates.insert(
                        field.to_owned(),
                        json!(scheduler_optional_text(&payload, field, 20_000)?),
                    );
                }
            }
            if updates.is_empty() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            crate::timer::Request::Update {
                timer_id: timer_id(&payload)?,
                updates,
                expected_status: payload
                    .get("expected_status")
                    .map(|_| required_text(&payload, "expected_status", 32).map(str::to_owned))
                    .transpose()?,
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "timer.poll.append" => crate::timer::Request::PollAppend {
            timer_id: timer_id(&payload)?,
            poll: timer_poll_document(&payload)?,
        },
        "timer.poll.commit" => {
            let poll = timer_poll_document(&payload)?;
            if poll["poll_time"].as_str().is_none_or(str::is_empty) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            crate::timer::Request::PollCommit {
                timer_id: timer_id(&payload)?,
                poll,
                evaluation: payload
                    .get("evaluation")
                    .map(|value| {
                        serde_json::from_value(value.clone())
                            .map_err(|_| SemanticExecutionError::InvalidPayload)
                    })
                    .transpose()?,
                settled_model: None,
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "timer.progress" => crate::timer::Request::Progress {
            timer_id: timer_id(&payload)?,
            poll_time: required_text(&payload, "poll_time", 64)?.to_owned(),
            decision: {
                let value = scheduler_truncated_text(&payload, "decision", 128)?;
                if value.is_empty() {
                    "skipped".to_owned()
                } else {
                    value
                }
            },
            reason: scheduler_truncated_text(&payload, "reason", 500)?,
            updated_at_ms: now_unix_ms.max(1),
        },
        "timer.poll.log" => crate::timer::Request::PollLog {
            timer_id: timer_id(&payload)?,
            limit: usize::try_from(optional_nonnegative_integer(&payload, "limit", 30)?)
                .ok()
                .filter(|limit| {
                    (1..=crate::generated_tofudb_ir::MAX_TIMER_POLL_ROWS).contains(limit)
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?,
        },
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    let command_effects = admitted
        .operation
        .kind
        .mutates_state()
        .then(|| command_effects(admitted, &payload, now_unix_ms))
        .transpose()?;
    Ok(TransactionIr {
        tenant_id,
        owner_user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::Timer { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}
