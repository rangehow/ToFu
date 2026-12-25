use super::super::{
    canonical_json, command_effects, command_effects_with_outbox, optional_nonnegative_integer,
    payload_object, positive_identity, python_truthy, required_text, SemanticExecutionError,
};
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;

pub(in super::super) fn compile_orchestration(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let owner_user_id = if admitted.operation.name == "orchestration.run.retire_interrupted_all" {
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
        steps: vec![TransactionIrStep::Orchestration {
            request: crate::orchestration::Request {
                operation: admitted.operation.name.to_owned(),
                payload,
                now_ms: now_unix_ms,
            },
            slot: 0,
        }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(in super::super) fn compile_integration_workspace(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    if let Some(queue) = payload.get("queue_request_id") {
        if !matches!(
            admitted.operation.name,
            "integration.workspace.submit" | "integration.workspace.retry"
        ) || queue.as_str() != admitted.request.command_id.as_deref()
            || !queue.is_string()
        {
            return Err(SemanticExecutionError::InvalidPayload);
        }
    }
    let internal = matches!(
        admitted.operation.name,
        "integration.workspace.claim_next"
            | "integration.workspace.peek_ready"
            | "integration.workspace.delivery_page"
            | "integration.workspace.delivery_action_page"
            | "integration.workspace.get_integrating"
            | "integration.workspace.quarantine"
            | "integration.workspace.requeue"
            | "integration.workspace.mark_merged"
            | "integration.workspace.mark_failed"
    );
    let owner_user_id = if internal {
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
        steps: vec![TransactionIrStep::IntegrationWorkspace {
            request: crate::integration_workspace::Request {
                operation: admitted.operation.name.to_owned(),
                payload,
                now_ms: now_unix_ms,
            },
            slot: 0,
        }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(in super::super) fn compile_swarm(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    // Exact-run lifecycle variants (save_mode, run_id, task_id) are executed by
    // the swarm authority's lifecycle module; legacy shapes without those
    // selectors keep their existing handlers.
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let command_effects = admitted
        .operation
        .kind
        .mutates_state()
        .then(|| {
            if matches!(
                admitted.operation.name,
                "swarm.agent.save" | "swarm.session.save"
            ) {
                // Full content remains in its blob document and request digest.
                // The outbox carries a compact invalidation, never another copy
                // of the resumable history inside the inline literal budget.
                let mut summary = Map::new();
                for field in [
                    "user_id",
                    "swarm_key",
                    "agent_id",
                    "status",
                    "rounds_used",
                    "delivered",
                    "now_ms",
                ] {
                    if let Some(value) = payload.get(field) {
                        summary.insert(field.to_owned(), value.clone());
                    }
                }
                let outbox = canonical_json(
                    &json!({"operation":admitted.operation.name,"payload":summary}),
                )?;
                command_effects_with_outbox(admitted, &payload, now_unix_ms, outbox)
            } else {
                command_effects(admitted, &payload, now_unix_ms)
            }
        })
        .transpose()?;
    Ok(TransactionIr {
        tenant_id,
        owner_user_id: admitted.request.owner_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::Swarm {
            request: crate::swarm::Request {
                operation: admitted.operation.name.to_owned(),
                payload,
                now_ms: now_unix_ms,
            },
            slot: 0,
        }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(in super::super) fn compile_queue(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let internal = matches!(
        admitted.operation.name,
        "queue.autopilot.list_all" | "queue.conversations.list_all" | "queue.reap"
    );
    let owner_user_id = if internal {
        admitted.request.owner_id
    } else {
        let requested = positive_identity(&payload, "user_id")?;
        if requested != admitted.request.owner_id {
            return Err(SemanticExecutionError::AuthorityScopeMismatch);
        }
        requested
    };
    let conversation_id = || {
        required_text(
            &payload,
            "conv_id",
            crate::generated_tofudb_ir::MAX_QUEUE_CONVERSATION_ID_CHARACTERS,
        )
        .map(str::to_owned)
    };
    let queue_id = || {
        required_text(
            &payload,
            "queue_id",
            crate::generated_tofudb_ir::MAX_QUEUE_ID_CHARACTERS,
        )
        .map(str::to_owned)
    };
    let queue_kind = |default: bool| {
        let kind = match payload.get("kind") {
            None if default => "real",
            Some(Value::String(value)) => value.as_str(),
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        if ![
            "real",
            "goal_continuation",
            "peer_msg",
            "workflow_step",
            "autopilot",
            "background_receipt",
        ]
        .contains(&kind)
        {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        Ok(kind.to_owned())
    };
    let object = |field: &str| {
        payload
            .get(field)
            .cloned()
            .unwrap_or_else(|| json!({}))
            .as_object()
            .cloned()
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let nonnegative = |field: &str| optional_nonnegative_integer(&payload, field, 0);
    let request = match admitted.operation.name {
        "queue.autopilot.arm" => crate::queue::Request::AutopilotArm {
            conversation_id: conversation_id()?,
            queue_id: queue_id()?,
            config: object("config")?,
            created_at_ms: now_unix_ms,
        },
        "queue.autopilot.clear" => crate::queue::Request::AutopilotClear {
            conversation_id: conversation_id()?,
        },
        "queue.autopilot.get" => crate::queue::Request::AutopilotGet {
            conversation_id: conversation_id()?,
        },
        "queue.autopilot.list_all" => crate::queue::Request::AutopilotListAll,
        "queue.enqueue" => crate::queue::Request::Enqueue {
            conversation_id: conversation_id()?,
            queue_id: queue_id()?,
            kind: queue_kind(true)?,
            priority: {
                let value = optional_nonnegative_integer(&payload, "priority", 100)?;
                (value <= 1000)
                    .then_some(value)
                    .ok_or(SemanticExecutionError::InvalidPayload)?
            },
            message: object("message")?,
            config: object("config")?,
            created_at_ms: match payload.get("created_at_ms") {
                None => now_unix_ms,
                Some(_) => nonnegative("created_at_ms")?,
            },
        },
        "queue.list" => crate::queue::Request::List {
            conversation_id: conversation_id()?,
            mode: match payload.get("mode") {
                None => "full".to_owned(),
                Some(Value::String(value))
                    if matches!(
                        value.as_str(),
                        "full"
                            | "preview"
                            | "dispatchable"
                            | "background_pending"
                            | "background_page"
                    ) =>
                {
                    value.clone()
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            },
            page_size: match payload.get("page_size") {
                None => 32,
                Some(value) => value
                    .as_u64()
                    .filter(|value| *value > 0)
                    .and_then(|value| usize::try_from(value).ok())
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
            },
            max_bytes: match payload.get("max_bytes") {
                None => crate::generated_tofudb_ir::DEFAULT_QUEUE_PAGE_BYTES,
                Some(value) => value
                    .as_u64()
                    .filter(|value| *value > 0)
                    .and_then(|value| usize::try_from(value).ok())
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
            },
            cursor: match payload.get("cursor") {
                None | Some(Value::Null) => None,
                Some(value) => Some((
                    value
                        .get("priority")
                        .and_then(Value::as_u64)
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                    value
                        .get("createdAt")
                        .and_then(Value::as_u64)
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                    value
                        .get("queueId")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty() && id.len() <= 256)
                        .ok_or(SemanticExecutionError::InvalidPayload)?
                        .to_owned(),
                )),
            },
        },
        "queue.remove" => crate::queue::Request::Remove {
            conversation_id: conversation_id()?,
            queue_id: queue_id()?,
            expected_row_instance_id: match payload.get("expected_row_instance_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) if !value.is_empty() && value.chars().count() <= 512 => {
                    Some(value.clone())
                }
                Some(_) => return Err(SemanticExecutionError::InvalidPayload),
            },
        },
        "queue.clear" => crate::queue::Request::Clear {
            conversation_id: conversation_id()?,
        },
        "queue.injection.ack" => {
            let mut queue_ids = match payload.get("queue_ids") {
                Some(Value::Array(values)) => values
                    .iter()
                    .map(|value| match value {
                        Value::String(text) if !text.is_empty() && text.chars().count() <= 256 => {
                            Ok(text.clone())
                        }
                        _ => Err(SemanticExecutionError::InvalidPayload),
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            queue_ids.sort();
            queue_ids.dedup();
            crate::queue::Request::InjectionAck {
                conversation_id: conversation_id()?,
                queue_ids,
                occurred_at_ms: now_unix_ms,
            }
        }
        "queue.kind.clear" => crate::queue::Request::KindClear {
            conversation_id: conversation_id()?,
            kind: queue_kind(true)?,
        },
        "queue.dequeue" => crate::queue::Request::Dequeue {
            conversation_id: conversation_id()?,
            now_ms: nonnegative("now_ms")?,
            lease_ms: {
                let value = optional_nonnegative_integer(&payload, "lease_ms", 0)?;
                (1..=3_600_000)
                    .contains(&value)
                    .then_some(value)
                    .ok_or(SemanticExecutionError::InvalidPayload)?
            },
        },
        "queue.lease.bind" => crate::queue::Request::LeaseBind {
            queue_id: queue_id()?,
            task_id: required_text(&payload, "task_id", 256)?.to_owned(),
            now_ms: nonnegative("now_ms")?,
            lease_ms: {
                let value = optional_nonnegative_integer(&payload, "lease_ms", 0)?;
                (1..=3_600_000)
                    .contains(&value)
                    .then_some(value)
                    .ok_or(SemanticExecutionError::InvalidPayload)?
            },
        },
        "queue.lease.release" => crate::queue::Request::LeaseRelease {
            queue_id: queue_id()?,
        },
        "queue.finalize" => crate::queue::Request::Finalize {
            conversation_id: conversation_id()?,
            queue_id: queue_id()?,
        },
        "queue.depth" => crate::queue::Request::Depth {
            conversation_id: conversation_id()?,
        },
        "queue.conversations.list_all" => {
            let probe = payload.get("reap_probe_contract");
            if probe.is_some_and(|value| value.as_str() != Some("tofu.queue.reap-probe/v1"))
                || (probe.is_some() && payload.contains_key("kind"))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            crate::queue::Request::ConversationsListAll {
                kind: payload.get("kind").map(|_| queue_kind(false)).transpose()?,
                reap_probe: probe.is_some(),
                now_ms: probe.map(|_| nonnegative("now_ms")).transpose()?,
            }
        }
        "queue.reap" => crate::queue::Request::Reap {
            now_ms: nonnegative("now_ms")?,
            force: python_truthy(payload.get("force_reclaim")),
        },
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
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
        steps: vec![TransactionIrStep::Queue { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(in super::super) fn compile_coordinator_report(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let report: tofu_contracts::coordinator_report::Publication =
        serde_json::from_value(Value::Object(payload.clone()))
            .map_err(|_| SemanticExecutionError::InvalidPayload)?;
    if !report.valid() {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    if report.scope.owner != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    Ok(TransactionIr {
        tenant_id: admitted
            .request
            .tenant_id
            .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
        owner_user_id: report.scope.owner,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::CoordinatorReport {
            report,
            updated_at_ms: now_unix_ms.max(1),
            slot: 0,
        }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
    })
}

pub(in super::super) fn compile_router_report_notice(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let delivery: tofu_contracts::router_report_notice::Delivery =
        serde_json::from_value(Value::Object(payload.clone()))
            .map_err(|_| SemanticExecutionError::InvalidPayload)?;
    if !delivery.valid() {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    if delivery.user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    Ok(TransactionIr {
        tenant_id: admitted
            .request
            .tenant_id
            .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
        owner_user_id: delivery.user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::RouterReportNotice {
            delivery,
            updated_at_ms: now_unix_ms.max(1),
            slot: 0,
        }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
    })
}
