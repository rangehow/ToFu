use super::super::{
    command_effects, is_python_falsy_json, optional_nonnegative_integer, payload_object,
    positive_identity, python_truthy, required_text, SemanticExecutionError,
};
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;

const SCHEDULER_NUMERIC_FIELDS: &[&str] = &[
    "enabled",
    "notify_on_failure",
    "notify_on_success",
    "max_runtime",
    "run_count",
    "fail_count",
    "poll_count",
    "execution_count",
    "max_executions",
    "promotion_streak",
    "fallback_streak",
];

const SCHEDULER_TEXT_FIELDS: &[&str] = &[
    "name",
    "schedule",
    "task_type",
    "command",
    "description",
    "last_run",
    "last_result",
    "last_status",
    "created_at",
    "updated_at",
    "target_conv_id",
    "source_conv_id",
    "last_poll_at",
    "last_poll_decision",
    "last_poll_reason",
    "last_execution_at",
    "last_execution_task_id",
    "last_execution_status",
    "expires_at",
    "condition_kind",
    "condition_command",
    "condition_regex",
    "promoted_at",
];

fn scheduler_task_id(payload: &Map<String, Value>) -> Result<String, SemanticExecutionError> {
    let field = if payload.contains_key("task_id") {
        "task_id"
    } else {
        "id"
    };
    required_text(
        payload,
        field,
        crate::generated_tofudb_ir::MAX_SCHEDULER_TASK_ID_CHARACTERS,
    )
    .map(str::to_owned)
}

pub(super) fn scheduler_integer(value: &Value) -> Result<i64, SemanticExecutionError> {
    match value {
        Value::Bool(value) => Ok(i64::from(*value)),
        Value::Number(value) => value.as_i64().ok_or(SemanticExecutionError::InvalidPayload),
        Value::String(value) => value
            .trim()
            .parse::<i64>()
            .map_err(|_| SemanticExecutionError::InvalidPayload),
        _ => Err(SemanticExecutionError::InvalidPayload),
    }
}

pub(super) fn scheduler_optional_text(
    payload: &Map<String, Value>,
    field: &str,
    maximum: usize,
) -> Result<String, SemanticExecutionError> {
    match payload.get(field) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(value)) if value.chars().count() <= maximum => Ok(value.clone()),
        _ => Err(SemanticExecutionError::InvalidPayload),
    }
}

pub(super) fn scheduler_truncated_text(
    payload: &Map<String, Value>,
    field: &str,
    maximum: usize,
) -> Result<String, SemanticExecutionError> {
    match payload.get(field) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(value)) => Ok(value.chars().take(maximum).collect()),
        _ => Err(SemanticExecutionError::InvalidPayload),
    }
}

pub(crate) fn scheduler_create_document(
    payload: &Map<String, Value>,
    task_id: &str,
    owner_user_id: u64,
) -> Result<Map<String, Value>, SemanticExecutionError> {
    for (field, maximum) in [("name", 512), ("schedule", 512), ("command", 20_000)] {
        required_text(payload, field, maximum)?;
    }
    let tools_config = payload
        .get("tools_config")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !tools_config.is_object() {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    let mut document = Map::new();
    document.insert("id".to_owned(), json!(task_id));
    document.insert("user_id".to_owned(), json!(owner_user_id));
    document.insert("system_key".to_owned(), json!(""));
    for field in SCHEDULER_TEXT_FIELDS {
        let maximum = match *field {
            "name" | "schedule" => 512,
            "command" => 20_000,
            _ => 20_000,
        };
        document.insert(
            (*field).to_owned(),
            json!(scheduler_optional_text(payload, field, maximum)?),
        );
    }
    for field in SCHEDULER_NUMERIC_FIELDS {
        let value = match *field {
            "enabled" => i64::from(python_truthy(
                payload.get(*field).or(Some(&Value::Bool(true))),
            )),
            "notify_on_failure" => i64::from(python_truthy(
                payload.get(*field).or(Some(&Value::Bool(true))),
            )),
            "notify_on_success" => i64::from(python_truthy(payload.get(*field))),
            "max_runtime" => match payload.get(*field) {
                None | Some(Value::Null) => 300,
                Some(value) if is_python_falsy_json(value) => 300,
                Some(value) => scheduler_integer(value)?,
            },
            _ => match payload.get(*field) {
                None | Some(Value::Null) => 0,
                Some(value) if is_python_falsy_json(value) => 0,
                Some(value) => scheduler_integer(value)?,
            },
        };
        document.insert((*field).to_owned(), json!(value));
    }
    document.insert("tools_config".to_owned(), tools_config);
    Ok(document)
}

fn scheduler_updates(
    payload: &Map<String, Value>,
) -> Result<Map<String, Value>, SemanticExecutionError> {
    let mut updates = Map::new();
    for field in SCHEDULER_TEXT_FIELDS {
        if *field == "created_at" {
            continue;
        }
        if let Some(value) = payload.get(*field) {
            if matches!(*field, "last_run" | "last_poll_at") {
                if !value.is_string() {
                    return Err(SemanticExecutionError::InvalidPayloadFence(format!(
                        "scheduler.task.update: field {field} must be a string"
                    )));
                }
            } else if !value.is_string() && !value.is_null() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            updates.insert((*field).to_owned(), value.clone());
        }
    }
    for field in SCHEDULER_NUMERIC_FIELDS {
        if let Some(value) = payload.get(*field) {
            updates.insert((*field).to_owned(), json!(scheduler_integer(value)?));
        }
    }
    if let Some(value) = payload.get("tools_config") {
        if !value.is_object() {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        updates.insert("tools_config".to_owned(), value.clone());
    }
    if updates.is_empty() {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    if !updates.contains_key("updated_at") {
        updates.insert(
            "updated_at".to_owned(),
            json!(scheduler_optional_text(payload, "now", 64)?),
        );
    }
    Ok(updates)
}

pub(in super::super) fn compile_scheduler(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let owner_user_id = if admitted.operation.name == "scheduler.task.list_all" {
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
        "scheduler.task.create" => {
            let task_id = scheduler_task_id(&payload)?;
            crate::scheduler::Request::Create {
                document: scheduler_create_document(&payload, &task_id, owner_user_id)?,
                task_id,
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "scheduler.task.ensure" => {
            let task_id = scheduler_task_id(&payload)?;
            let system_key = required_text(
                &payload,
                "system_key",
                crate::generated_tofudb_ir::MAX_SCHEDULER_SYSTEM_KEY_CHARACTERS,
            )?
            .to_owned();
            let task_type = required_text(&payload, "task_type", 128)?.to_owned();
            let max_runtime = optional_nonnegative_integer(&payload, "max_runtime", 300)?;
            if !(1..=86_400).contains(&max_runtime) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let tools_config = payload
                .get("tools_config")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !tools_config.is_object() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let reconcile_enabled = match payload.get("reconcile_enabled") {
                None => false,
                Some(Value::Bool(value)) => *value,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let condition_kind = scheduler_truncated_text(&payload, "condition_kind", 64)?;
            let condition_kind = if condition_kind.is_empty() {
                "llm".to_owned()
            } else {
                condition_kind
            };
            let mut definition = json!({
                "name": required_text(&payload, "name", 512)?,
                "schedule": required_text(&payload, "schedule", 512)?,
                "task_type": task_type,
                "command": required_text(&payload, "command", 20_000)?,
                "description": scheduler_truncated_text(&payload, "description", 20_000)?,
                "notify_on_failure": i64::from(python_truthy(
                    payload.get("notify_on_failure").or(Some(&Value::Bool(true)))
                )),
                "notify_on_success": i64::from(python_truthy(payload.get("notify_on_success"))),
                "max_runtime": max_runtime,
                "tools_config": tools_config,
                "condition_kind": condition_kind,
                "condition_command": scheduler_truncated_text(&payload, "condition_command", 20_000)?,
                "condition_regex": scheduler_truncated_text(&payload, "condition_regex", 20_000)?,
            })
            .as_object()
            .expect("JSON object literal")
            .clone();
            if reconcile_enabled {
                definition.insert(
                    "enabled".to_owned(),
                    json!(i64::from(python_truthy(
                        payload.get("enabled").or(Some(&Value::Bool(true)))
                    ))),
                );
            }
            let mut create_document = scheduler_create_document(&payload, &task_id, owner_user_id)?;
            create_document.insert("system_key".to_owned(), json!(system_key));
            crate::scheduler::Request::Ensure {
                task_id,
                system_key,
                create_document,
                definition,
                updated_at: scheduler_optional_text(&payload, "updated_at", 20_000)?,
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "scheduler.task.get"
            if payload.contains_key(tofu_contracts::scheduler_run_history::HISTORY_LIMIT) =>
        {
            use tofu_contracts::scheduler_run_history::{HISTORY_LIMIT, MAX_HISTORY_LIMIT};
            let limit = payload[HISTORY_LIMIT]
                .as_i64()
                .filter(|limit| (1..=MAX_HISTORY_LIMIT).contains(limit))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            crate::scheduler::Request::RunHistory {
                task_id: scheduler_task_id(&payload)?,
                limit: limit as usize,
            }
        }
        "scheduler.task.get" => crate::scheduler::Request::Get {
            task_id: scheduler_task_id(&payload)?,
        },
        "scheduler.task.list" => {
            let limit = optional_nonnegative_integer(&payload, "limit", 1_000)?;
            crate::scheduler::Request::List {
                limit: usize::try_from(limit)
                    .ok()
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                enabled_only: match payload.get("enabled_only") {
                    None => false,
                    Some(Value::Bool(value)) => *value,
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                },
            }
        }
        "scheduler.task.list_all" => {
            let limit = optional_nonnegative_integer(&payload, "limit", 1_000)?;
            crate::scheduler::Request::ListAll {
                limit: usize::try_from(limit)
                    .ok()
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                enabled_only: match payload.get("enabled_only") {
                    None => false,
                    Some(Value::Bool(value)) => *value,
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                },
            }
        }
        "scheduler.task.update" if payload.contains_key("manual_delivery") => {
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "task_id" | "user_id" | "manual_delivery"))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let raw = payload["manual_delivery"]
                .as_object()
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            if raw.len() != 6 {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let tools = raw
                .get("tools_config")
                .ok_or(SemanticExecutionError::InvalidPayload)?
                .clone();
            let config = raw
                .get("config")
                .and_then(Value::as_object)
                .ok_or(SemanticExecutionError::InvalidPayload)?
                .clone();
            let conversation_revision = raw
                .get("expected_revision")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            crate::scheduler::Request::ManualDelivery {
                task_id: scheduler_task_id(&payload)?,
                delivery: crate::scheduler::Delivery {
                    target: required_text(raw, "target", 512)?.to_owned(),
                    tools,
                    config,
                    command: required_text(raw, "command_id", 128)?.to_owned(),
                    now: required_text(raw, "now", 64)?.to_owned(),
                    conversation_revision,
                },
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "scheduler.task.update"
            if payload.contains_key(tofu_contracts::scheduler_owner_control::OWNER_CONTROL) =>
        {
            crate::scheduler::Request::OwnerControl {
                task_id: scheduler_task_id(&payload)?,
                control: tofu_contracts::scheduler_owner_control::OwnerControl::parse(&payload)
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "scheduler.task.update" => crate::scheduler::Request::Update {
            task_id: scheduler_task_id(&payload)?,
            updates: scheduler_updates(&payload)?,
            updated_at_ms: now_unix_ms.max(1),
        },
        "scheduler.task.execution_lookup" => crate::scheduler::Request::ExecutionLookup {
            execution_id: required_text(&payload, "execution_task_id", 128)?.to_owned(),
        },
        "scheduler.task.settle_execution" => crate::scheduler::Request::SettleExecution {
            execution_id: required_text(&payload, "execution_task_id", 128)?.to_owned(),
            status: required_text(&payload, "status", 16)?.to_owned(),
            now: required_text(&payload, "now", 64)?.to_owned(),
            updated_at_ms: now_unix_ms.max(1),
        },
        "scheduler.task.record_result" => crate::scheduler::Request::RecordResult {
            task_id: scheduler_task_id(&payload)?,
            now: required_text(&payload, "now", 64)?.to_owned(),
            result: scheduler_truncated_text(&payload, "result", 10_000)?,
            success: python_truthy(payload.get("success")),
            updated_at_ms: now_unix_ms.max(1),
        },
        "scheduler.task.claim_due" => {
            let now = required_text(&payload, "now", 64)?.to_owned();
            let parsed_now = crate::scheduler::parse_timestamp(&now)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let lane = required_text(&payload, "lane", 16)?.to_owned();
            if !matches!(lane.as_str(), "run" | "poll") {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let minimum_interval_seconds =
                optional_nonnegative_integer(&payload, "minimum_interval_seconds", 55)?;
            if !(1..=3_600).contains(&minimum_interval_seconds) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            crate::scheduler::Request::ClaimDue {
                task_id: scheduler_task_id(&payload)?,
                lane,
                now,
                parsed_now,
                minimum_interval_seconds,
                updated_at_ms: now_unix_ms.max(1),
            }
        }
        "scheduler.poll.append" => {
            let defaulted_text = |field: &str, default: &str, maximum: usize| {
                let value = scheduler_truncated_text(&payload, field, maximum)?;
                Ok::<String, SemanticExecutionError>(if value.is_empty() {
                    default.to_owned()
                } else {
                    value
                })
            };
            crate::scheduler::Request::PollAppend {
                task_id: scheduler_task_id(&payload)?,
                poll: json!({
                    "poll_time": scheduler_optional_text(&payload, "poll_time", 64)?,
                    "decision": defaulted_text("decision", "skip", 128)?,
                    "reason": scheduler_truncated_text(&payload, "reason", 500)?,
                    "status_snapshot": scheduler_truncated_text(&payload, "status_snapshot", 5_000)?,
                    "model": scheduler_truncated_text(&payload, "model", 120)?,
                    "tokens_used": match payload.get("tokens_used") {
                        None | Some(Value::Null) => 0,
                        Some(value) if is_python_falsy_json(value) => 0,
                        Some(value) => scheduler_integer(value)?,
                    },
                    "execution_task_id": scheduler_optional_text(&payload, "execution_task_id", 512)?,
                    "tier": defaulted_text("tier", "llm", 128)?,
                    "predicate_matched": match payload.get("predicate_matched") {
                        None => -1,
                        Some(value) => scheduler_integer(value)?,
                    },
                    "llm_agreed": match payload.get("llm_agreed") {
                        None => -1,
                        Some(value) => scheduler_integer(value)?,
                    },
                })
                .as_object()
                .expect("JSON object literal")
                .clone(),
            }
        }
        "scheduler.poll.log" => crate::scheduler::Request::PollLog {
            task_id: scheduler_task_id(&payload)?,
            limit: usize::try_from(optional_nonnegative_integer(&payload, "limit", 30)?)
                .ok()
                .filter(|limit| {
                    (1..=crate::generated_tofudb_ir::MAX_SCHEDULER_POLL_ROWS).contains(limit)
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?,
        },
        "scheduler.task.delete"
            if payload.contains_key(tofu_contracts::scheduler_owner_control::OWNER_DELETE)
                && !tofu_contracts::scheduler_owner_control::valid_owner_delete(&payload) =>
        {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        "scheduler.task.delete" => crate::scheduler::Request::Delete {
            task_id: scheduler_task_id(&payload)?,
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
        steps: vec![TransactionIrStep::Scheduler { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}
