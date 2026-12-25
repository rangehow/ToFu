use super::{
    canonical_json, canonical_request_raw, command_effects, command_effects_from_canonical,
    command_effects_with_outbox, compile_event_item, deterministic_attempt_id,
    deterministic_branch_lane_id, is_python_falsy_json, legacy_text_field,
    lossy_nonnegative_integer, normalized_turn_projection, normalized_turn_projection_raw,
    optional_nonnegative_integer, payload_object, positive_identity, required_text,
    search_backfill_global, split_append_settled_payload, worker_job_now, AppendSettledRawFields,
    SemanticExecutionError,
};
use crate::generated_tofudb_ir::MAX_TURN_PRESENTATION_ID_CHARACTERS;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_CLOCK_MILLISECONDS;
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
use std::io;
use uuid::Uuid;

/// Compile one ordinary `turn.event.record` payload. The single command and
/// every `turn.event.record_batch` entry share this exact admission.
fn compile_turn_event_record_request(
    payload: &Map<String, Value>,
    now_unix_ms: u64,
) -> Result<crate::turn::EventRecordRequest, SemanticExecutionError> {
    let attempt_id = required_text(payload, "attempt_id", 128)?.to_owned();
    let terminal = payload
        .get("terminal")
        .is_some_and(|value| !is_python_falsy_json(value));
    let slim = payload
        .get("slim")
        .is_some_and(|value| !is_python_falsy_json(value));
    let status = match payload.get("status") {
        None | Some(Value::Null) => if terminal { "failed" } else { "running" }.to_owned(),
        Some(Value::String(value)) if !value.is_empty() && value.chars().count() <= 128 => {
            value.clone()
        }
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let task_id = match payload.get("task_id") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) if value.chars().count() <= 256 => value.clone(),
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let projection_patch = match payload.get("projection_patch") {
        None | Some(Value::Null) => None,
        Some(Value::Object(value)) => Some(value.clone()),
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let projection_segments_stable = match payload.get("projection_segments_stable") {
        None => false,
        Some(Value::Bool(value)) => *value,
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    if (projection_segments_stable && projection_patch.is_none())
        || (slim && projection_patch.is_some())
    {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    let object_or_empty = |field: &str| match payload.get(field) {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(value)) => Ok(value.clone()),
        Some(value) if is_python_falsy_json(value) => Ok(Map::new()),
        _ => Err(SemanticExecutionError::InvalidPayload),
    };
    let settlement = object_or_empty("settlement")?;
    let error = object_or_empty("error")?;
    let event_payload = object_or_empty("event_payload")?;
    let event_type = match payload.get("event_type") {
        None | Some(Value::Null) => "projection_updated".to_owned(),
        Some(Value::String(value)) if !value.is_empty() && value.chars().count() <= 128 => {
            value.clone()
        }
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let content = match payload.get("content") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let thinking = match payload.get("thinking") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let projection = payload.get("projection").cloned().unwrap_or(Value::Null);
    let logical_now = match payload.get("now") {
        None | Some(Value::Null) => now_unix_ms,
        Some(value) if is_python_falsy_json(value) => now_unix_ms,
        Some(value) => value
            .as_u64()
            .filter(|value| *value > 0)
            .ok_or(SemanticExecutionError::InvalidPayload)?,
    };
    let task_event = payload
        .get("task_event")
        .map(|value| {
            value
                .as_object()
                .ok_or(SemanticExecutionError::InvalidPayload)
                .and_then(|event| compile_event_item(event, logical_now))
        })
        .transpose()?;
    let provider_event = payload
        .get("task_event")
        .and_then(|carrier| carrier.get("event"));
    let steer_delivery = tofu_contracts::turn_steer::Delivery::from_event(
        payload.get("steer_delivery"),
        provider_event.unwrap_or(&Value::Null),
    )
    .map_err(|reason| SemanticExecutionError::InvalidPayloadFence(reason.to_owned()))?;
    let preceding_task_events = match payload
        .get("task_event")
        .and_then(Value::as_object)
        .and_then(|event| event.get("preceding_events"))
    {
        None => Vec::new(),
        Some(Value::Array(events))
            if events.len() < crate::generated_task_event_delivery::PROGRESS_BATCH_MAX_FRAMES =>
        {
            events
                .iter()
                .map(|event| {
                    event
                        .as_object()
                        .ok_or(SemanticExecutionError::InvalidPayload)
                        .and_then(|event| compile_event_item(event, logical_now))
                })
                .collect::<Result<Vec<_>, _>>()?
        }
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    // Flow phase attempts declare their root here; the engine must prove
    // it against the immutable attempt config inside the transaction,
    // exactly like the SQL sidecar fence. Dropping this field used to
    // leave native authority without any flow-root fence.
    let flow_root_attempt_id = match payload.get("flow_root_attempt_id") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) if value.chars().count() <= 128 => value.clone(),
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    Ok(crate::turn::EventRecordRequest {
        worker_claim: crate::worker_job::PublicationClaim::parse(payload.get("worker_claim"))
            .map_err(|_| SemanticExecutionError::InvalidPayload)?,
        steer_delivery,
        model_continuation: payload
            .get("model_continuation")
            .cloned()
            .unwrap_or(Value::Null),
        attempt_id,
        task_id,
        terminal,
        status,
        slim,
        content,
        thinking,
        projection,
        projection_patch,
        projection_segments_stable,
        settlement,
        error,
        event_type,
        event_payload,
        background_command_ack: payload.get("background_command_ack").cloned(),
        task_event,
        preceding_task_events,
        flow_root_attempt_id,
        now_ms: logical_now,
    })
}

/// Compile `turn.event.record_batch` into ordinary records of one task
/// attempt. Terminal, interaction, background-acknowledgement and tool-effect
/// entries keep their own transaction; rows must ascend and stay within the
/// existing storage-event RPC composition bound.
fn compile_turn_event_record_batch(
    payload: &Map<String, Value>,
    user_id: u64,
    now_unix_ms: u64,
) -> Result<Vec<crate::turn::EventRecordRequest>, SemanticExecutionError> {
    use crate::generated_task_event_delivery::{
        STRUCTURAL_BATCH_MAX_EVENTS, STRUCTURAL_BATCH_MAX_WIRE_BYTES,
    };
    use SemanticExecutionError::InvalidPayloadFence as Fence;
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .filter(|entries| !entries.is_empty())
        .ok_or(Fence("turn event batch needs entries".to_owned()))?;
    let mut requests: Vec<crate::turn::EventRecordRequest> = Vec::with_capacity(entries.len());
    let mut previous_sequence = None;
    let (mut rows, mut wire_bytes) = (0_usize, 0_usize);
    for entry in entries {
        let entry = entry
            .as_object()
            .ok_or(Fence("turn event batch entries must be objects".to_owned()))?;
        if positive_identity(entry, "user_id")? != user_id {
            return Err(Fence(
                "turn event batch entries must name the batch owner".to_owned(),
            ));
        }
        let request = compile_turn_event_record_request(entry, now_unix_ms)?;
        let carried_structural = request
            .task_event
            .as_ref()
            .is_some_and(|item| item.event_type != "tool_effect")
            && !request.terminal
            && request
                .background_command_ack
                .as_ref()
                .is_none_or(Value::is_null)
            && request.event_type == "projection_updated"
            && request
                .event_payload
                .get("updateKind")
                .and_then(Value::as_str)
                != Some("tool_effect");
        if !carried_structural {
            return Err(Fence(
                "turn event batch entries must be carried structural events".to_owned(),
            ));
        }
        if requests.first().is_some_and(|first| {
            (
                &first.attempt_id,
                &first.task_id,
                &first.flow_root_attempt_id,
            ) != (
                &request.attempt_id,
                &request.task_id,
                &request.flow_root_attempt_id,
            )
        }) {
            return Err(Fence("turn event batch spans tasks or attempts".to_owned()));
        }
        for item in request
            .preceding_task_events
            .iter()
            .chain(request.task_event.as_ref())
        {
            if item.task_id != request.task_id
                || previous_sequence.is_some_and(|previous| item.application_sequence <= previous)
            {
                return Err(Fence(
                    "turn event batch rows must form one ascending task stream".to_owned(),
                ));
            }
            previous_sequence = Some(item.application_sequence);
            rows += 1;
            wire_bytes = wire_bytes.saturating_add(item.payload_json.len());
        }
        requests.push(request);
    }
    if rows > STRUCTURAL_BATCH_MAX_EVENTS || wire_bytes > STRUCTURAL_BATCH_MAX_WIRE_BYTES {
        return Err(Fence(
            "turn event batch exceeds the storage event RPC bound".to_owned(),
        ));
    }
    Ok(requests)
}

fn validate_conversation_dispatch_principal(
    principal: &Map<String, Value>,
    user_id: u64,
) -> Result<String, SemanticExecutionError> {
    if principal.len() != 5
        || !["kind", "subject_id", "owner_user_id", "tenant_id", "scopes"]
            .into_iter()
            .all(|field| principal.contains_key(field))
    {
        return Err(SemanticExecutionError::InvalidPayloadFence(
            "dispatch_principal needs exactly kind, subject_id, owner_user_id, tenant_id and scopes".to_owned(),
        ));
    }
    let kind = principal
        .get("kind")
        .and_then(Value::as_str)
        .filter(|value| matches!(*value, "user" | "system"))
        .ok_or(SemanticExecutionError::InvalidPayloadFence(
            "dispatch_principal kind must be user or system".to_owned(),
        ))?;
    let subject_id = principal
        .get("subject_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.trim() == *value && value.chars().count() <= 256)
        .ok_or(SemanticExecutionError::InvalidPayloadFence(
            "dispatch_principal subject_id is malformed".to_owned(),
        ))?;
    let principal_owner = principal
        .get("owner_user_id")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or(SemanticExecutionError::InvalidPayloadFence(
            "dispatch_principal owner_user_id must be positive".to_owned(),
        ))?;
    let tenant_label = match principal.get("tenant_id") {
        Some(Value::Null) => String::new(),
        Some(Value::String(value))
            if !value.is_empty() && value.trim() == value && value.chars().count() <= 256 =>
        {
            value.clone()
        }
        _ => {
            return Err(SemanticExecutionError::InvalidPayloadFence(
                "dispatch_principal tenant_id is malformed".to_owned(),
            ))
        }
    };
    let scopes = principal.get("scopes").and_then(Value::as_array).ok_or(
        SemanticExecutionError::InvalidPayloadFence(
            "dispatch_principal scopes must be an array".to_owned(),
        ),
    )?;
    let mut previous_scope: Option<&str> = None;
    for scope in scopes {
        let scope = scope
            .as_str()
            .filter(|value| {
                !value.is_empty() && value.trim() == *value && value.chars().count() <= 128
            })
            .ok_or(SemanticExecutionError::InvalidPayloadFence(
                "dispatch_principal scope is malformed".to_owned(),
            ))?;
        if previous_scope.is_some_and(|previous| previous >= scope) {
            return Err(SemanticExecutionError::InvalidPayloadFence(
                "dispatch_principal scopes must be strictly ascending".to_owned(),
            ));
        }
        previous_scope = Some(scope);
    }
    let _ = (kind, subject_id);
    if principal_owner != user_id {
        return Err(SemanticExecutionError::Conflict);
    }
    Ok(tenant_label)
}

fn validate_attended_dispatch(
    raw: &Value,
    identity: &Value,
    user_id: u64,
    tenant_id: u64,
) -> Result<String, SemanticExecutionError> {
    let principal = raw
        .as_object()
        .ok_or(SemanticExecutionError::InvalidPayloadFence(
            "attended dispatch principal must be an object".to_owned(),
        ))?;
    let tenant_label = validate_conversation_dispatch_principal(principal, user_id)?;
    if principal.get("kind").and_then(Value::as_str) != Some("user")
        || identity["version"] != 1
        || identity["attended"] != true
        || identity["principal"] != *raw
        || tenant_label != tenant_id.to_string()
    {
        return Err(SemanticExecutionError::InvalidPayloadFence(
            "attended dispatch identity does not match the principal".to_owned(),
        ));
    }
    Ok(tenant_label)
}

pub(super) fn compile_turn(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    // turn.append_settled splits its megabyte-class nested documents off as
    // raw values before the typed parse; every other op keeps the shared
    // typed admission. See split_append_settled_payload.
    let mut append_settled_raw = None;
    let payload = if admitted.operation.name == "turn.append_settled" {
        let AppendSettledRawFields { fields, raw } =
            split_append_settled_payload(&admitted.request.payload)?;
        append_settled_raw = Some(raw);
        fields
    } else {
        payload_object(&admitted.request.payload)?
    };
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    // The unified context ledger validates its own eight payloads and runs
    // inside the same authority transaction as any neighboring step.
    if crate::turn::ledger_ops::parse(admitted.operation.name, &payload, admitted.request.owner_id)
        .map_err(|error| match error.kind() {
            io::ErrorKind::PermissionDenied => SemanticExecutionError::AuthorityScopeMismatch,
            _ => SemanticExecutionError::InvalidPayload,
        })?
        .is_some()
    {
        let command = admitted.operation.kind
            == crate::generated_storage_operations::StorageOperationKind::Command;
        let command_effects = if command {
            Some(command_effects(admitted, &payload, now_unix_ms)?)
        } else {
            None
        };
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: admitted.request.owner_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnLedger {
                operation: admitted.operation.name.to_owned(),
                payload,
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects,
        });
    }
    if admitted.operation.name == "turn.attempt.dispatchable.list" {
        let created_before_ms = payload
            .get("created_before_ms")
            .and_then(Value::as_u64)
            .filter(|value| *value <= MAX_WORKER_JOB_CLOCK_MILLISECONDS)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        let limit = usize::try_from(optional_nonnegative_integer(&payload, "limit", 8)?)
            .ok()
            .filter(|limit| {
                (1..=crate::generated_tofudb_ir::MAX_DISPATCHABLE_ATTEMPTS_PER_QUERY)
                    .contains(limit)
            })
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnAttemptDispatchableList {
                created_before_ms,
                limit,
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"[]".to_vec(),
            },
            command_effects: None,
        });
    }
    if admitted.operation.name == "turn.search.backfill" {
        // This command schedules a GLOBAL rebuild by enumerating real
        // tenant/owner authorization scopes; it must never degenerate into
        // an authenticated-owner rebuild, so any payload identity fails
        // closed instead of narrowing or widening the sweep.
        if let Some(value) = payload.get("user_id") {
            if value.as_u64() != Some(admitted.request.owner_id) {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            return Err(SemanticExecutionError::InvalidPayload);
        }
        if let Some(value) = payload.get("tenant_id") {
            if value.as_u64() != Some(tenant_id) {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let cursor = match payload.get("cursor") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::String(value))
                if value.chars().count()
                    <= search_backfill_global::MAX_GLOBAL_BACKFILL_CURSOR_BYTES =>
            {
                value.as_bytes().to_vec()
            }
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        let max_rows = usize::try_from(optional_nonnegative_integer(&payload, "max_rows", 8)?)
            .ok()
            .filter(|limit| {
                (1..=search_backfill_global::MAX_GLOBAL_BACKFILL_CLAIM_ROWS_PER_TRANSACTION)
                    .contains(limit)
            })
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        let max_bytes = usize::try_from(optional_nonnegative_integer(
            &payload,
            "max_bytes",
            2_000_000,
        )?)
        .ok()
        .filter(|limit| {
            (1..=search_backfill_global::MAX_GLOBAL_BACKFILL_SOURCE_BYTES_PER_TRANSACTION)
                .contains(limit)
        })
        .ok_or(SemanticExecutionError::InvalidPayload)?;
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnSearchBackfillGlobal {
                request: search_backfill_global::GlobalBackfillRequest {
                    cursor,
                    max_rows,
                    max_bytes,
                },
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing:
                    br#"{"scanned":0,"indexed":0,"failed":0,"nextCursor":"","remaining":false}"#
                        .to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    let user_id = positive_identity(&payload, "user_id")?;
    if user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    if admitted.operation.name == "turn.cleanup" {
        let retention_ms =
            optional_nonnegative_integer(&payload, "retention_ms", 6 * 60 * 60 * 1_000)?;
        let limit = usize::try_from(optional_nonnegative_integer(&payload, "limit", 64)?)
            .ok()
            .filter(|limit| {
                (1..=crate::generated_tofudb_ir::MAX_CLEANUP_ATTEMPTS_PER_TRANSACTION)
                    .contains(limit)
            })
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnCleanup {
                request: crate::turn::CleanupRequest {
                    retention_ms,
                    limit,
                    now_ms: now_unix_ms,
                },
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if admitted.operation.name == "turn.compact" {
        let conversation_id = required_text(&payload, "conversation_id", 256)?.to_owned();
        let expected_conversation_revision = payload
            .get("expected_conversation_revision")
            .and_then(Value::as_u64)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        let summary_turn_id = required_text(&payload, "summary_turn_id", 128)?.to_owned();
        let mut summary_projection = payload
            .get("summary_projection")
            .and_then(Value::as_object)
            .cloned()
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        if summary_projection
            .get("compaction")
            .and_then(Value::as_object)
            .and_then(|compaction| compaction.get("blockId"))
            .and_then(Value::as_str)
            != Some("compaction")
        {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        if let Some(Value::Object(compaction)) = summary_projection.get_mut("compaction") {
            const COMPACTION_FIELDS: [&str; 12] = [
                "blockId",
                "archiveId",
                "conversationId",
                "trigger",
                "timestamp",
                "tokensBefore",
                "tokensAfter",
                "messagesBefore",
                "messagesAfter",
                "reductionPercent",
                "foldedToolRounds",
                "estimatedPromptTokens",
            ];
            compaction.retain(|field, _| COMPACTION_FIELDS.contains(&field.as_str()));
        }
        let mut delete_turn_ids = Vec::new();
        let mut seen_delete_ids = std::collections::BTreeSet::new();
        match payload.get("delete_turn_ids") {
            None | Some(Value::Null) => {}
            Some(Value::Array(values)) => {
                for value in values {
                    if is_python_falsy_json(value) {
                        continue;
                    }
                    let turn_id = value
                        .as_str()
                        .filter(|value| !value.is_empty() && value.chars().count() <= 128)
                        .ok_or(SemanticExecutionError::InvalidPayload)?;
                    if seen_delete_ids.insert(turn_id.to_owned()) {
                        delete_turn_ids.push(turn_id.to_owned());
                    }
                }
            }
            _ => return Err(SemanticExecutionError::InvalidPayload),
        }
        if delete_turn_ids.len() > 2_000 {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let mut projection_updates = Vec::new();
        let raw_updates = match payload.get("projection_updates") {
            None | Some(Value::Null) => &[][..],
            Some(Value::Array(values)) => values.as_slice(),
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        if raw_updates.len() > crate::generated_tofudb_ir::MAX_TURN_COMPACTION_PROJECTION_UPDATES {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let mut projection_bytes =
            canonical_json(&Value::Object(summary_projection.clone()))?.len();
        for value in raw_updates {
            let update = value
                .as_object()
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let turn_id = required_text(update, "turn_id", 128)?.to_owned();
            let expected_projection_revision = update
                .get("expected_projection_revision")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let projection = update
                .get("projection")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let projection_json = canonical_json(&Value::Object(projection))?;
            projection_bytes = projection_bytes
                .checked_add(projection_json.len())
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            projection_updates.push(crate::turn::CompactProjectionUpdate {
                turn_id,
                expected_projection_revision,
                projection_json,
            });
        }
        let anchor = |field: &str| match payload.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(value) if is_python_falsy_json(value) => Ok(None),
            Some(Value::String(value)) if value.chars().count() <= 128 => Ok(Some(value.clone())),
            _ => Err(SemanticExecutionError::InvalidPayload),
        };
        let insert_after_turn_id = anchor("insert_after_turn_id")?;
        let insert_before_turn_id = anchor("insert_before_turn_id")?;
        if insert_after_turn_id.is_none() && insert_before_turn_id.is_none() {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let mut outbox_payload = payload.clone();
        outbox_payload.remove("summary_projection");
        outbox_payload.remove("projection_updates");
        let manual_archive_json = match outbox_payload.remove("manual_archive") {
            None => None,
            Some(archive @ Value::Object(_)) => {
                let encoded = canonical_json(&archive)?;
                outbox_payload.insert(
                    "manualArchiveSha256".to_owned(),
                    Value::String(format!("{:x}", Sha256::digest(&encoded))),
                );
                Some(encoded)
            }
            Some(_) => return Err(SemanticExecutionError::InvalidPayload),
        };
        outbox_payload.insert(
            "summaryProjectionSha256".to_owned(),
            Value::String(format!(
                "{:x}",
                Sha256::digest(canonical_json(&Value::Object(summary_projection.clone()))?)
            )),
        );
        outbox_payload.insert(
            "projectionUpdateCount".to_owned(),
            Value::from(projection_updates.len()),
        );
        outbox_payload.insert("projectionBytes".to_owned(), Value::from(projection_bytes));
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnCompact {
                request: crate::turn::CompactRequest {
                    conversation_id,
                    expected_conversation_revision,
                    summary_turn_id,
                    summary_projection_json: canonical_json(&Value::Object(summary_projection))?,
                    manual_archive_json,
                    delete_turn_ids,
                    projection_updates,
                    insert_after_turn_id,
                    insert_before_turn_id,
                    now_ms: now_unix_ms,
                },
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: Some(command_effects_with_outbox(
                admitted,
                &payload,
                now_unix_ms,
                canonical_json(&json!({
                    "operation": admitted.operation.name,
                    "payload": outbox_payload,
                    "contentAuthority": "owner-bound-turn-blobs",
                }))?,
            )?),
        });
    }
    if admitted.operation.name == "turn.sync.prune" {
        let created_before_ms = payload
            .get("created_before_ms")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0 && *value <= MAX_WORKER_JOB_CLOCK_MILLISECONDS)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        let max_rows = usize::try_from(optional_nonnegative_integer(&payload, "max_rows", 512)?)
            .ok()
            .filter(|value| (1..=20_000).contains(value))
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnSyncPrune {
                request: crate::turn::SyncPruneRequest {
                    created_before_ms,
                    max_rows,
                },
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: br#"{"deletedRows":0,"remaining":false}"#.to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if admitted.operation.name == "turn.events.prune" {
        let settled_before_ms = payload
            .get("settled_before_ms")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0 && *value <= MAX_WORKER_JOB_CLOCK_MILLISECONDS)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        let max_attempts =
            usize::try_from(optional_nonnegative_integer(&payload, "max_attempts", 16)?)
                .ok()
                .filter(|value| (1..=256).contains(value))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
        let max_rows = usize::try_from(optional_nonnegative_integer(&payload, "max_rows", 4_096)?)
            .ok()
            .filter(|value| {
                (1..=crate::generated_tofudb_ir::MAX_ATTEMPT_EVENT_PRUNE_ROWS_PER_TRANSACTION)
                    .contains(value)
            })
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnEventsPrune {
                request: crate::turn::EventPruneRequest {
                    settled_before_ms,
                    max_attempts,
                    max_rows,
                },
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: br#"{"deleted_rows":0,"deleted_attempts":0,"remaining":0}"#.to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if admitted.operation.name == "turn.recover" {
        let max_rows = usize::try_from(optional_nonnegative_integer(&payload, "max_rows", 8)?)
            .ok()
            .filter(|value| {
                (1..=crate::generated_tofudb_ir::MAX_RECOVERY_ROWS_PER_TRANSACTION).contains(value)
            })
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        let max_bytes = usize::try_from(optional_nonnegative_integer(
            &payload,
            "max_bytes",
            2_000_000,
        )?)
        .ok()
        .filter(|value| {
            (1..=crate::generated_tofudb_ir::MAX_RECOVERY_PROJECTION_BYTES_PER_TRANSACTION)
                .contains(value)
        })
        .ok_or(SemanticExecutionError::InvalidPayload)?;
        let created_before_ms = match payload.get("created_before_ms") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|value| *value <= MAX_WORKER_JOB_CLOCK_MILLISECONDS)
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
            ),
        };
        let mut exclude_task_ids = std::collections::BTreeSet::new();
        if let Some(Value::Array(values)) = payload.get("exclude_task_ids") {
            for value in values {
                if is_python_falsy_json(value) {
                    continue;
                }
                let task_id = value
                    .as_str()
                    .filter(|value| value.chars().count() <= 256)
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                exclude_task_ids.insert(task_id.to_owned());
            }
        }
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnRecover {
                request: crate::turn::RecoverRequest {
                    max_rows,
                    max_bytes,
                    created_before_ms,
                    exclude_task_ids,
                    now_ms: now_unix_ms,
                },
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: br#"{"recovered":0,"remaining":0}"#.to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if admitted.operation.name == "turn.timing_trace.get" {
        let task_id = required_text(&payload, "task_id", 256)?.to_owned();
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnTimingTraceGet { task_id, slot: 0 }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: None,
        });
    }
    if admitted.operation.name == "turn.perception.record" {
        let conversation_id = required_text(&payload, "conversation_id", 256)?.to_owned();
        let turn_id = required_text(&payload, "turn_id", 128)?.to_owned();
        let attempt_id = required_text(&payload, "attempt_id", 128)?.to_owned();
        let observation = payload
            .get("observation")
            .and_then(Value::as_object)
            .cloned()
            .filter(|observation| {
                crate::turn::perception_observation_is_valid(observation, &attempt_id)
            })
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnPerceptionRecord {
                request: crate::turn::PerceptionRecordRequest {
                    conversation_id,
                    turn_id,
                    attempt_id,
                    observation,
                    recorded_at_ms: now_unix_ms,
                },
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: None,
        });
    }
    if admitted.operation.name == "turn.related.announce" {
        let attempt_id = required_text(&payload, "attempt_id", 128)?.to_owned();
        let values = match payload.get("turn_ids") {
            None | Some(Value::Null) => &[][..],
            Some(Value::Array(values)) => values.as_slice(),
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        if values.len() > crate::turn::MAX_RELATED_TURNS_PER_ANNOUNCEMENT {
            return Err(crate::resource_exhaustion::semantic_bound(
                "related Turn announcement exceeds its Turn bound",
            ));
        }
        let mut turn_ids = Vec::with_capacity(values.len());
        for value in values {
            if is_python_falsy_json(value) {
                continue;
            }
            let turn_id = match value {
                Value::String(value) => value.clone(),
                Value::Bool(true) => "True".to_owned(),
                Value::Number(value) => value.to_string(),
                value => serde_json::to_string(value)
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?,
            };
            if turn_id.is_empty() || turn_id.chars().count() > 128 {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            turn_ids.push(turn_id);
        }
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnRelatedAnnounce {
                request: crate::turn::RelatedAnnounceRequest {
                    attempt_id,
                    turn_ids,
                    updated_at_ms: now_unix_ms,
                    committed_at_ms: now_unix_ms,
                },
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"false".to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if admitted.operation.name == "turn.event.record" {
        let request = compile_turn_event_record_request(&payload, now_unix_ms)?;
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnEventRecord { request, slot: 0 }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if admitted.operation.name == "turn.event.record_batch" {
        let requests = compile_turn_event_record_batch(&payload, user_id, now_unix_ms)?;
        let slots = (0..requests.len()).collect();
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: requests
                .into_iter()
                .enumerate()
                .map(|(slot, request)| TransactionIrStep::TurnEventRecord { request, slot })
                .collect(),
            result: TransactionIrResult::SlotArray { slots },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if admitted.operation.name == "turn.attempt.dispatch_worker" {
        let attempt_id = required_text(&payload, "attempt_id", 128)?.to_owned();
        let automation_agent = payload
            .get(tofu_contracts::automation_agent::QUEUE_FIELD)
            .map(|value| {
                serde_json::from_value(value.clone())
                    .map_err(|_| SemanticExecutionError::InvalidPayload)
            })
            .transpose()?;
        let project_assignment = payload
            .get("project_assignment")
            .map(|_| required_text(&payload, "project_assignment", 128).map(str::to_owned))
            .transpose()?;
        let principal = payload
            .get("principal")
            .and_then(Value::as_object)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        let tenant_label = validate_conversation_dispatch_principal(principal, user_id)?;
        let project_scope_change_id = payload
            .get("project_scope_change_id")
            .map(|_| required_text(&payload, "project_scope_change_id", 128).map(str::to_owned))
            .transpose()?;
        let cancel_staged_project_assignment = match payload.get("cancel_staged_project_assignment")
        {
            None => false,
            Some(Value::Bool(true)) if project_assignment.is_some() => true,
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        if usize::from(automation_agent.is_some())
            + usize::from(project_assignment.is_some())
            + usize::from(project_scope_change_id.is_some())
            > 1
        {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let priority = optional_nonnegative_integer(&payload, "priority", 100)?;
        if priority > MAX_WORKER_JOB_PRIORITY as u64 {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let now_ms = if automation_agent.is_some()
            || project_assignment.is_some()
            || project_scope_change_id.is_some()
        {
            if payload.contains_key("now_ms") {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            now_unix_ms
        } else {
            worker_job_now(&payload, now_unix_ms)?
        };
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnAttemptDispatchWorker {
                request: crate::turn::AttemptDispatchWorkerRequest {
                    attempt_id,
                    automation_agent,
                    project_assignment,
                    cancel_staged_project_assignment,
                    project_scope_change_id,
                    user_id,
                    principal: Value::Object(principal.clone()),
                    tenant_label,
                    priority: priority as u16,
                    now_ms,
                },
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if admitted.operation.name == "turn.attempt.create" {
        let conversation_id = required_text(&payload, "conversation_id", 256)?.to_owned();
        let turn_id = required_text(&payload, "turn_id", 128)?.to_owned();
        let command_id = required_text(&payload, "command_id", 256)?.to_owned();
        let operation = required_text(&payload, "operation", 64)?.to_owned();
        if !matches!(
            operation.as_str(),
            "continue" | "checkpoint_resume" | "regenerate" | "answer_guidance"
        ) {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let dispatch_mode = match payload.get("dispatch_mode") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
            Some(Value::String(value)) if value.is_empty() => String::new(),
            Some(Value::String(value)) if value == "conversation_executor" => value.clone(),
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        let expected_projection_revision = payload
            .get("expected_projection_revision")
            .and_then(Value::as_u64)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        let config = match payload.get("config") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => json!({}),
            Some(Value::String(value)) if value.is_empty() => json!({}),
            Some(Value::Array(value)) if value.is_empty() => json!({}),
            Some(Value::Object(value)) if value.is_empty() => json!({}),
            Some(Value::Number(value)) if value.as_f64() == Some(0.0) => json!({}),
            Some(value) => value.clone(),
        };
        let answer = config
            .as_object()
            .and_then(|config| config.get("_humanGuidanceAnswer"));
        if operation == "answer_guidance" {
            let attended = payload.get("dispatch_principal").is_some();
            if answer
                .and_then(|answer| {
                    tofu_contracts::pending_guidance::requested_answer(answer, attended)
                })
                .is_none()
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
        } else if answer.is_some() {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let (target_actor, target_kind) = if operation == "regenerate" {
            let actor = required_text(&payload, "target_actor", 64)?.to_owned();
            let kind = required_text(&payload, "target_kind", 64)?.to_owned();
            if !matches!(actor.as_str(), "assistant" | "planner")
                || !matches!(kind.as_str(), "reply" | "plan" | "flow_node")
                || (actor == "planner") != (kind == "plan")
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (Some(actor), Some(kind))
        } else {
            if payload
                .get("target_actor")
                .is_some_and(|value| !value.is_null())
                || payload
                    .get("target_kind")
                    .is_some_and(|value| !value.is_null())
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (None, None)
        };
        let resume_anchor = match payload.get("resume_anchor") {
            None | Some(Value::Null) => None,
            Some(Value::Object(anchor)) => Some(anchor.clone()),
            Some(_) => return Err(SemanticExecutionError::InvalidPayload),
        };
        let input_update = match payload.get("input_update") {
            None | Some(Value::Null) => None,
            Some(Value::Object(update)) => Some(update.clone()),
            Some(Value::String(content)) => Some(Map::from_iter([(
                "content".to_owned(),
                Value::String(content.clone()),
            )])),
            Some(Value::Bool(content)) => Some(Map::from_iter([(
                "content".to_owned(),
                Value::String(if *content { "True" } else { "False" }.to_owned()),
            )])),
            Some(Value::Number(content)) => Some(Map::from_iter([(
                "content".to_owned(),
                Value::String(content.to_string()),
            )])),
            Some(Value::Array(content)) => Some(Map::from_iter([(
                "content".to_owned(),
                Value::String(
                    serde_json::to_string(content)
                        .map_err(|_| SemanticExecutionError::InvalidPayload)?,
                ),
            )])),
        };
        if let Some(update) = &input_update {
            if operation != "regenerate" {
                // Resume operations (continue/checkpoint_resume/answer_guidance)
                // may carry only a contextSnapshot rebind onto the submitted
                // parent's info rail — a pause → switch-model → continue
                // refreshes display facts while submitted content stays
                // regenerate-only. Mirrors the sidecar's
                // _resume_ctx_rebound_projection contract.
                let valid_resume_rebind = crate::turn::valid_resume_input_update(update);
                if !valid_resume_rebind {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
            }
        }
        let expected_input_projection_revision =
            match payload.get("expected_input_projection_revision") {
                None | Some(Value::Null) => None,
                Some(value) => value.as_u64(),
            };
        let discard_later_turn_ids = match payload.get("discard_later_turn_ids") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => {
                let mut ids = std::collections::BTreeSet::new();
                for item in items {
                    let id = item
                        .as_str()
                        .filter(|id| !id.is_empty() && id.chars().count() <= 128)
                        .ok_or(SemanticExecutionError::InvalidPayload)?;
                    if !ids.insert(id.to_owned()) {
                        return Err(SemanticExecutionError::InvalidPayload);
                    }
                }
                Some(ids)
            }
            Some(_) => return Err(SemanticExecutionError::InvalidPayload),
        };
        let attempt_id =
            deterministic_attempt_id(admitted, &conversation_id, &turn_id, &command_id)?;
        let attended_dispatch = payload
            .get("dispatch_principal")
            .map(|principal| {
                let regenerate = operation == "regenerate";
                if dispatch_mode != "conversation_executor"
                    || (regenerate
                        && (target_actor.as_deref() != Some("assistant")
                            || target_kind.as_deref() != Some("reply")))
                    || (!regenerate
                        && ((operation != "answer_guidance" && resume_anchor.is_none())
                            || discard_later_turn_ids
                                .as_ref()
                                .is_some_and(|ids| !ids.is_empty())))
                    || input_update.as_ref().is_some_and(|update| {
                        expected_input_projection_revision.is_none()
                            || if regenerate {
                                !crate::turn::valid_attended_input_edit(update)
                            } else {
                                !crate::turn::valid_resume_input_update(update)
                            }
                    })
                    || !config["_dispatchRequestStartedAtMs"]
                        .as_u64()
                        .is_some_and(|clock| clock > 0)
                {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                let tenant_label = validate_attended_dispatch(
                    principal,
                    &config["_conversationExecutionIdentity"],
                    user_id,
                    tenant_id,
                )?;
                let conversation_revision = payload
                    .get("expected_conversation_revision")
                    .and_then(Value::as_u64)
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                let reviewed_conversation_revision = payload
                    .get("reviewed_conversation_revision")
                    .filter(|revision| !revision.is_null())
                    .map(|revision| {
                        revision
                            .as_u64()
                            .ok_or(SemanticExecutionError::InvalidPayload)
                    })
                    .transpose()?;
                Ok(crate::turn::AttendedAttemptDispatch {
                    principal: principal.clone(),
                    tenant_label,
                    conversation_revision,
                    reviewed_conversation_revision,
                })
            })
            .transpose()?;
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnAttemptCreate {
                request: crate::turn::AttemptCreateRequest {
                    attended_dispatch,
                    conversation_id,
                    turn_id,
                    attempt_id,
                    command_id,
                    operation,
                    dispatch_mode,
                    expected_projection_revision,
                    resume_anchor,
                    config,
                    input_update,
                    expected_input_projection_revision,
                    target_actor,
                    target_kind,
                    discard_later_turn_ids,
                    created_at_ms: now_unix_ms,
                    committed_at_ms: now_unix_ms,
                },
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if admitted.operation.name == "turn.attempt.bind" {
        let attempt_id = required_text(&payload, "attempt_id", 128)?.to_owned();
        let task_id = required_text(&payload, "task_id", 256)?.to_owned();
        let dispatch_owner_id = match payload.get("dispatch_owner_id") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(value)) if value.is_empty() => String::new(),
            Some(Value::String(value)) if value.chars().count() <= 64 => value.clone(),
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnAttemptBind {
                attempt_id,
                task_id,
                dispatch_owner_id,
                committed_at_ms: now_unix_ms,
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if admitted.operation.name == "turn.attempt.start" {
        let attempt_id = required_text(&payload, "attempt_id", 128)?.to_owned();
        let task_id = required_text(&payload, "task_id", 256)?.to_owned();
        let automation_context: Option<crate::automation_events::TaskStartedContext> =
            match payload.get("automation_context") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    serde_json::from_value(value.clone())
                        .map_err(|_| SemanticExecutionError::InvalidPayload)?,
                ),
            };
        let native_automation_event = match payload.get("native_automation_event") {
            None => false,
            Some(Value::Bool(true)) if automation_context.is_none() => true,
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        if let Some(context) = &automation_context {
            context
                .validate()
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
        }
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnAttemptStart {
                attempt_id,
                task_id,
                automation_context,
                native_automation_event,
                worker_claim: crate::worker_job::PublicationClaim::parse(
                    payload.get("worker_claim"),
                )
                .map_err(|_| SemanticExecutionError::InvalidPayload)?,
                worker_process: payload.get("worker_process").cloned(),
                project_segmented_grants: payload
                    .get(tofu_contracts::project_dispatch::SEGMENTED_GRANTS_WORKER)
                    == Some(&Value::Bool(true)),
                committed_at_ms: now_unix_ms,
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if admitted.operation.name == "turn.attempt.claim" {
        let attempt_id = required_text(&payload, "attempt_id", 128)?.to_owned();
        let dispatch_owner_id = match payload.get("dispatch_owner_id") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(value)) if value.is_empty() => String::new(),
            Some(Value::String(value)) if value.chars().count() <= 64 => value.clone(),
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnAttemptClaim {
                attempt_id,
                dispatch_owner_id,
                committed_at_ms: now_unix_ms,
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"false".to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if admitted.operation.name == "turn.attempt.get" {
        let include_execution_config = match payload.get("include_execution_config") {
            None => false,
            Some(Value::Bool(value)) => *value,
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        let (attempt_id, command_lookup) = match payload.get("attempt_id") {
            Some(Value::Null) | None
                if payload.contains_key("conversation_id")
                    || payload.contains_key("command_id") =>
            {
                let conversation_id = required_text(&payload, "conversation_id", 256)?.to_owned();
                let command_id = required_text(&payload, "command_id", 256)?.to_owned();
                (String::new(), Some((conversation_id, command_id)))
            }
            _ => (required_text(&payload, "attempt_id", 128)?.to_owned(), None),
        };
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnAttemptGet {
                attempt_id,
                command_lookup,
                include_execution_config,
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: None,
        });
    }
    if admitted.operation.name == "turn.events.list" {
        let attempt_id = required_text(&payload, "attempt_id", 128)?.to_owned();
        let after = optional_nonnegative_integer(&payload, "after", 0)?;
        let limit = optional_nonnegative_integer(&payload, "limit", 1_000)?;
        if !(1..=5_000).contains(&limit) {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let patch_mode = payload
            .get("projection_mode")
            .and_then(Value::as_str)
            .is_some_and(|mode| mode == "patch");
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::TurnEventsList {
                attempt_id,
                after,
                limit: limit as usize,
                patch_mode,
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: None,
        });
    }
    let conversation_id = required_text(&payload, "conversation_id", 256)
        .map_err(|_| {
            SemanticExecutionError::InvalidPayloadFence(
                "turn payload needs conversation_id".to_owned(),
            )
        })?
        .to_owned();
    let (steps, result, effects) = match admitted.operation.name {
        "turn.create_pair" => {
            use SemanticExecutionError::InvalidPayloadFence as Fence;
            let command_id = required_text(&payload, "command_id", 256)
                .map_err(|_| Fence("turn.create_pair: command_id is required".to_owned()))?
                .to_owned();
            let defaulted_text = |field: &'static str, fallback: &str, maximum: usize| match payload
                .get(field)
            {
                None | Some(Value::Null) => Ok(fallback.to_owned()),
                Some(Value::String(value)) if value.is_empty() => Ok(fallback.to_owned()),
                Some(Value::String(value)) if value.chars().count() <= maximum => Ok(value.clone()),
                _ => Err(Fence(match field {
                    "dispatch_mode" => {
                        "turn.create_pair: dispatch_mode must be a short string".to_owned()
                    }
                    "lane_id" => "turn.create_pair: lane_id must be a short string".to_owned(),
                    "input_actor" => {
                        "turn.create_pair: input_actor must be a short string".to_owned()
                    }
                    "output_actor" => {
                        "turn.create_pair: output_actor must be a short string".to_owned()
                    }
                    "input_presentation_id" => {
                        "turn.create_pair: input_presentation_id must be a short string".to_owned()
                    }
                    "output_presentation_id" => {
                        "turn.create_pair: output_presentation_id must be a short string".to_owned()
                    }
                    "kind" => "turn.create_pair: kind must be a short string".to_owned(),
                    "input_kind" => {
                        "turn.create_pair: input_kind must be a short string".to_owned()
                    }
                    "run_id" => "turn.create_pair: run_id must be a short string".to_owned(),
                    _ => "turn.create_pair: text field must be a short string".to_owned(),
                })),
            };
            use tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE;
            let mut dispatch_mode = defaulted_text("dispatch_mode", "", 64)?;
            let planner_dispatch =
                dispatch_mode == tofu_contracts::conversation_dispatch::PLANNER_DISPATCH_MODE;
            if planner_dispatch {
                dispatch_mode = CONVERSATION_EXECUTOR_DISPATCH_MODE.to_owned();
            }
            let project_birth = if dispatch_mode == crate::turn::project_birth::MODE {
                let birth = crate::turn::project_birth::Request::parse(&payload).ok_or(Fence(
                    "turn.create_pair: project birth request is malformed".to_owned(),
                ))?;
                dispatch_mode.clear();
                Some(birth)
            } else {
                None
            };
            if !dispatch_mode.is_empty() && dispatch_mode != CONVERSATION_EXECUTOR_DISPATCH_MODE {
                return Err(Fence(format!(
                    "turn.create_pair: unsupported dispatch_mode {dispatch_mode:?}"
                )));
            }
            let lane_id = defaulted_text("lane_id", "main", 256)?;
            let input_actor = defaulted_text("input_actor", "human", 32)?;
            let output_actor = defaulted_text("output_actor", "assistant", 32)?;
            if !matches!(input_actor.as_str(), "human" | "virtual_user" | "critic")
                || !matches!(
                    output_actor.as_str(),
                    "assistant" | "planner" | "critic" | "virtual_user"
                )
            {
                return Err(Fence(
                    "turn.create_pair: input_actor/output_actor is not supported".to_owned(),
                ));
            }
            let input_projection = match payload.get("input_projection") {
                Some(Value::String(content)) => {
                    Map::from_iter([("content".to_owned(), Value::String(content.clone()))])
                }
                Some(Value::Object(value)) => value.clone(),
                _ => Map::from_iter([("content".to_owned(), Value::String(String::new()))]),
            };
            let input_projection = normalized_turn_projection(input_projection);
            let config = match payload.get("config") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(value)) => value.clone(),
                Some(value) if is_python_falsy_json(value) => Map::new(),
                _ => {
                    return Err(Fence(
                        "turn.create_pair: config must be an object".to_owned(),
                    ))
                }
            };
            let logical_now = match payload.get("now") {
                None | Some(Value::Null) => now_unix_ms,
                Some(value) => value.as_u64().filter(|value| *value > 0).ok_or(Fence(
                    "turn.create_pair: now must be a positive timestamp".to_owned(),
                ))?,
            };
            let defaults = payload
                .get("conversation_defaults")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut settings = defaults
                .get("settings")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            settings.remove("activeTaskId");
            let turn_defaults = crate::conversation_header::TurnDefaults {
                allow_create: defaults
                    .get("allowCreate")
                    .is_some_and(|value| !is_python_falsy_json(value)),
                title: defaults
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("New Chat")
                    .chars()
                    .take(500)
                    .collect(),
                settings_json: canonical_json(&Value::Object(settings))?,
                created_at_ms: defaults
                    .get("createdAt")
                    .and_then(Value::as_u64)
                    .filter(|value| *value > 0)
                    .unwrap_or(logical_now),
            };
            let parent_turn_id = match payload.get("parent_turn_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) if value.is_empty() => None,
                Some(Value::String(value)) if value.chars().count() <= 128 => Some(value.clone()),
                _ => {
                    return Err(Fence(
                        "turn.create_pair: parent_turn_id must be a short string".to_owned(),
                    ))
                }
            };
            let raw_binding = match payload.get("queue_binding") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(value)) => value.clone(),
                Some(value) if is_python_falsy_json(value) => Map::new(),
                _ => {
                    return Err(Fence(
                        "turn.create_pair: queue_binding must be an object".to_owned(),
                    ))
                }
            };
            let queue_id = raw_binding
                .get("queueId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if queue_id.chars().count() > 256 || (!queue_id.is_empty() && input_actor != "human") {
                return Err(Fence(
                    "turn.create_pair: queue binding needs a human input actor and a short queueId"
                        .to_owned(),
                ));
            }
            let queue_binding = if queue_id.is_empty() {
                None
            } else {
                let message = raw_binding
                    .get("message")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_else(|| {
                        Map::from_iter([
                            (
                                "text".to_owned(),
                                Value::String(
                                    input_projection
                                        .get("content")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_owned(),
                                ),
                            ),
                            (
                                "_user_msg".to_owned(),
                                Value::Object(input_projection.clone()),
                            ),
                        ])
                    });
                let kind = raw_binding
                    .get("kind")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("real")
                    .to_owned();
                if !matches!(kind.as_str(), "real" | "goal_continuation") {
                    return Err(Fence(
                        "turn.create_pair: queue_binding kind is not supported".to_owned(),
                    ));
                }
                let priority = optional_nonnegative_integer(&raw_binding, "priority", 100)
                    .map_err(|_| {
                        Fence(
                            "turn.create_pair: queue_binding priority must be an unsigned integer"
                                .to_owned(),
                        )
                    })?;
                if priority > 1000 {
                    return Err(Fence(
                        "turn.create_pair: queue_binding priority exceeds 1000".to_owned(),
                    ));
                }
                Some(crate::turn::CreatePairQueueBinding {
                    queue_id,
                    message,
                    kind,
                    priority,
                    created_at_ms: optional_nonnegative_integer(
                        &raw_binding,
                        "createdAt",
                        logical_now,
                    )
                    .map_err(|_| {
                        Fence(
                            "turn.create_pair: queue_binding createdAt must be an unsigned integer"
                                .to_owned(),
                        )
                    })?,
                })
            };
            let input_presentation_id = defaulted_text(
                "input_presentation_id",
                &format!("{command_id}:input"),
                MAX_TURN_PRESENTATION_ID_CHARACTERS,
            )?;
            let output_presentation_id = defaulted_text(
                "output_presentation_id",
                &format!("{command_id}:output"),
                MAX_TURN_PRESENTATION_ID_CHARACTERS,
            )?;
            let dispatch_worker = match payload.get("dispatch_worker") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(value)) => *value,
                _ => {
                    return Err(Fence(
                        "turn.create_pair: dispatch_worker must be a boolean".to_owned(),
                    ))
                }
            };
            // `dispatch_worker` names exactly one delivery path: a direct
            // conversation-executor Turn. `dispatch_mode` is an optional wire
            // declaration of that same fact, so a producer that asks for worker
            // dispatch without repeating it is unambiguous, not conflicting.
            // Refusing that pair turned every delegation into a permanent
            // protocol error and kept the attempt out of the dispatchable index
            // (no executor could ever claim it). Normalize the declaration and
            // keep the fence for genuine conflicts: an unsupported dispatch mode
            // or a real queue binding on worker dispatch.
            // `resolved_dispatch_mode` is the one contract both authorities and
            // every producer read, so the pair cannot drift apart again.
            dispatch_mode = tofu_contracts::conversation_dispatch::resolved_dispatch_mode(
                &dispatch_mode,
                dispatch_worker,
            )
            .to_owned();
            if dispatch_worker && dispatch_mode != CONVERSATION_EXECUTOR_DISPATCH_MODE {
                return Err(Fence(format!(
                    "turn.create_pair: dispatch_worker needs dispatch_mode {CONVERSATION_EXECUTOR_DISPATCH_MODE:?}, not {dispatch_mode:?}"
                )));
            }
            if dispatch_worker && queue_binding.is_some() {
                // Keep the documented refusal phrase the behaviour tests pin
                // ("...requires conversation_executor dispatch without a queue
                // binding") and state why the queued Turn is not lost.
                return Err(Fence(
                    "turn.create_pair: dispatch_worker requires conversation_executor dispatch without a queue binding; the queued Turn dispatches when its queue row drains".to_owned(),
                ));
            }
            let output_kind = defaulted_text("kind", "reply", 128)?;
            if planner_dispatch
                && (!dispatch_worker
                    || input_actor != "human"
                    || !payload.contains_key("dispatch_principal")
                    || !tofu_contracts::conversation_dispatch::managed_planner(
                        config.get("planMode").unwrap_or(&Value::Null),
                        &output_actor,
                        &output_kind,
                    ))
            {
                return Err(Fence(
                    "turn.create_pair: planner dispatch requires dispatch_worker, a human input actor, dispatch_principal and a managed planner config".to_owned(),
                ));
            }
            use tofu_contracts::automation_agent::{
                AttemptBinding, QueueClaim, ATTEMPT_FIELD, QUEUE_FIELD,
            };
            let automation_agent: Option<QueueClaim> = payload
                .get(QUEUE_FIELD)
                .map(|value| {
                    serde_json::from_value(value.clone()).map_err(|_| {
                        Fence("turn.create_pair: automation queue claim is malformed".to_owned())
                    })
                })
                .transpose()?;
            let binding: Option<AttemptBinding> = config
                .get(ATTEMPT_FIELD)
                .map(|value| {
                    serde_json::from_value(value.clone()).map_err(|_| {
                        Fence(
                            "turn.create_pair: automation attempt binding is malformed".to_owned(),
                        )
                    })
                })
                .transpose()?;
            if automation_agent.is_some() != binding.is_some()
                || binding.as_ref().is_some_and(|binding| {
                    !binding.matches_objective(
                        input_projection.get("content").unwrap_or(&Value::Null),
                        |bytes| format!("{:x}", Sha256::digest(bytes)),
                    )
                })
                || (automation_agent.is_some()
                    && (!dispatch_worker
                        || project_birth.is_some()
                        || input_actor != "virtual_user"
                        || !payload.contains_key("dispatch_principal")))
            {
                return Err(Fence(
                    "turn.create_pair: automation agent claim/binding mismatch".to_owned(),
                ));
            }
            let ids = binding
                .map(|binding| binding.attempt_ids(|bytes| format!("{:x}", Sha256::digest(bytes))));
            let dispatch_principal = payload
                .get("dispatch_principal")
                .map(|raw| {
                    if automation_agent.is_some() {
                        let principal = raw.as_object().ok_or(Fence(
                            "turn.create_pair: dispatch_principal must be an object".to_owned(),
                        ))?;
                        let tenant_label =
                            validate_conversation_dispatch_principal(principal, user_id)?;
                        return Ok((raw.clone(), tenant_label));
                    }
                    if !dispatch_worker || project_birth.is_some() || input_actor != "human" {
                        return Err(Fence(
                            "turn.create_pair: attended dispatch requires dispatch_worker, a human input actor and no project birth".to_owned(),
                        ));
                    }
                    let identity = config
                        .get("_conversationExecutionIdentity")
                        .unwrap_or(&Value::Null);
                    let tenant_label =
                        validate_attended_dispatch(raw, identity, user_id, tenant_id)?;
                    Ok((raw.clone(), tenant_label))
                })
                .transpose()?;
            let input_attempt_id = (input_actor != "human").then(|| Uuid::new_v4().to_string());
            (
                vec![TransactionIrStep::TurnCreatePair {
                    request: Box::new(crate::turn::CreatePairRequest {
                        automation_agent,
                        require_new_conversation: match payload.get("require_new_conversation") {
                            None | Some(Value::Null) => false,
                            Some(Value::Bool(value)) => *value,
                            _ => return Err(Fence(
                                "turn.create_pair: require_new_conversation must be a boolean".to_owned(),
                            )),
                        },
                        dispatch_worker,
                        dispatch_principal,
                        project_birth,
                        conversation_id,
                        command_id,
                        dispatch_mode,
                        lane_id,
                        input_actor,
                        output_actor,
                        input_projection,
                        input_presentation_id,
                        output_presentation_id,
                        input_kind: defaulted_text("input_kind", "input", 128)?,
                        output_kind,
                        run_id: defaulted_text("run_id", "", 256)?,
                        config,
                        parent_turn_id,
                        require_lane_idle: payload
                            .get("require_lane_idle")
                            .is_some_and(|value| !is_python_falsy_json(value)),
                        require_parent_is_lane_tail: payload
                            .get("require_parent_is_lane_tail")
                            .is_some_and(|value| !is_python_falsy_json(value)),
                        expected_conversation_revision: payload
                            .get("expected_conversation_revision")
                            .filter(|value| !value.is_null())
                            .map(|value| {
                                value.as_u64().ok_or(Fence(
                                    "turn.create_pair: expected_conversation_revision must be an unsigned integer".to_owned(),
                                ))
                            })
                            .transpose()?,
                        expected_parent_projection_revision: payload
                            .get("expected_parent_projection_revision")
                            .filter(|value| !value.is_null())
                            .map(|value| {
                                value.as_u64().ok_or(Fence(
                                    "turn.create_pair: expected_parent_projection_revision must be an unsigned integer".to_owned(),
                                ))
                            })
                            .transpose()?,
                        require_parent_not_stopped: payload
                            .get("require_parent_not_stopped")
                            .is_some_and(|value| !is_python_falsy_json(value)),
                        reject_if_human_queued: payload
                            .get("reject_if_human_queued")
                            .is_some_and(|value| !is_python_falsy_json(value)),
                        input_turn_id: ids.as_ref().map_or_else(
                            || Uuid::new_v4().to_string(),
                            |ids| ids.input_turn.clone(),
                        ),
                        output_turn_id: ids.as_ref().map_or_else(
                            || Uuid::new_v4().to_string(),
                            |ids| ids.output_turn.clone(),
                        ),
                        input_attempt_id,
                        output_attempt_id: ids
                            .map_or_else(|| Uuid::new_v4().to_string(), |ids| ids.attempt),
                        queue_binding,
                        created_at_ms: logical_now,
                        committed_at_ms: now_unix_ms,
                        defaults: turn_defaults,
                    }),
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "turn.queue.activate" | "turn.queue.cancel" => {
            let queue_id = required_text(&payload, "queue_id", 256)?.to_owned();
            let optional_identity =
                |field: &str, max: usize| -> Result<Option<String>, SemanticExecutionError> {
                    match payload.get(field) {
                        None | Some(Value::Null) => Ok(None),
                        Some(Value::String(value))
                            if !value.is_empty() && value.chars().count() <= max =>
                        {
                            Ok(Some(value.clone()))
                        }
                        Some(_) => Err(SemanticExecutionError::InvalidPayload),
                    }
                };
            let expected_row_instance_id = optional_identity("expected_row_instance_id", 512)?;
            let expected_attempt_id = optional_identity("expected_attempt_id", 128)?;
            let request = crate::turn::QueueTransitionRequest {
                conversation_id,
                queue_id,
                committed_at_ms: now_unix_ms,
                expected_row_instance_id,
                expected_attempt_id,
            };
            let step = if admitted.operation.name == "turn.queue.activate" {
                TransactionIrStep::TurnQueueActivate { request, slot: 0 }
            } else {
                TransactionIrStep::TurnQueueCancel { request, slot: 0 }
            };
            (
                vec![step],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "turn.steer.commit" => {
            let attempt_id = required_text(&payload, "attempt_id", 128)?.to_owned();
            let command_id = required_text(&payload, "command_id", 256)?.to_owned();
            let text = required_text(&payload, "text", 1024 * 1024)?.to_owned();
            // Same rule as the SQL authority (_turns_write._turn_steer_commit):
            // anything but a list carries no images.
            let images = match payload.get("images") {
                Some(Value::Array(images)) => images.clone(),
                _ => Vec::new(),
            };
            let author = match payload.get("author") {
                None | Some(Value::Null) => None,
                Some(value @ Value::Object(_)) => Some(value.clone()),
                Some(_) => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::TurnSteerCommit {
                    request: crate::turn::SteerCommitRequest {
                        conversation_id,
                        attempt_id,
                        command_id,
                        text,
                        images,
                        author,
                        router_report_notice: None,
                        updated_at_ms: now_unix_ms,
                        committed_at_ms: now_unix_ms,
                    },
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "turn.visible.sync" => {
            let attempt_id = required_text(&payload, "attempt_id", 128)?.to_owned();
            let root_turn_id = required_text(&payload, "root_turn_id", 128)?.to_owned();
            let live = payload
                .get("live")
                .is_some_and(|value| !is_python_falsy_json(value));
            let start_index = optional_nonnegative_integer(&payload, "start_index", 0)?;
            let default_kind = match payload.get("default_kind") {
                None | Some(Value::Null) => "flow_node".to_owned(),
                Some(Value::String(value)) if value.is_empty() => "flow_node".to_owned(),
                Some(Value::String(value)) if value.chars().count() <= 128 => value.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let run_id = match payload.get("run_id") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(value)) if value.chars().count() <= 256 => value.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let raw_messages = match payload.get("messages") {
                None | Some(Value::Null) => &[][..],
                Some(Value::Array(messages)) => messages.as_slice(),
                Some(value) if is_python_falsy_json(value) => &[][..],
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            if raw_messages.len() > crate::turn::MAX_VISIBLE_TURNS_PER_SYNCHRONIZATION {
                return Err(crate::resource_exhaustion::semantic_bound(
                    "visible sync message list exceeds its Turn bound",
                ));
            }
            let messages = if live {
                // A live admission carries in-flight phase shells; the ghost
                // partition is a completed-import filter and must never eat
                // them (SQL sidecar parity: `_partition_visible_messages` is
                // skipped entirely for live syncs).
                raw_messages
                    .iter()
                    .map(|message| {
                        message
                            .as_object()
                            .cloned()
                            .ok_or(SemanticExecutionError::InvalidPayload)
                    })
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                let mut dropped = vec![false; raw_messages.len()];
                let empty_text = |value: Option<&Value>| match value {
                    None | Some(Value::Null) | Some(Value::Bool(false)) => true,
                    Some(Value::Number(value)) => value.as_f64() == Some(0.0),
                    Some(Value::String(value)) => value.trim().is_empty(),
                    Some(Value::Array(value)) => value.is_empty(),
                    Some(Value::Object(value)) => value.is_empty(),
                    Some(Value::Bool(true)) => false,
                };
                for (index, message) in raw_messages.iter().enumerate() {
                    if let Some(message) = message.as_object() {
                        if message.get("role").and_then(Value::as_str) == Some("user")
                            && message
                                .get("_isVirtualUser")
                                .is_some_and(|value| !is_python_falsy_json(value))
                            && !message
                                .get("_flowLivePhase")
                                .is_some_and(|value| !is_python_falsy_json(value))
                            && empty_text(message.get("content"))
                        {
                            dropped[index] = true;
                        }
                    }
                }
                for (index, message) in raw_messages.iter().enumerate() {
                    if dropped[index] {
                        continue;
                    }
                    if let Some(message) = message.as_object() {
                        if message.get("role").and_then(Value::as_str) == Some("assistant")
                            && empty_text(message.get("content"))
                            && empty_text(message.get("thinking"))
                            && message.get("finishReason").and_then(Value::as_str)
                                == Some("aborted")
                            && message.get("toolRounds").is_none_or(is_python_falsy_json)
                            && index > 0
                            && dropped[index - 1]
                        {
                            dropped[index] = true;
                        }
                    }
                }
                raw_messages
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| !dropped[*index])
                    .map(|(_, message)| {
                        message
                            .as_object()
                            .cloned()
                            .ok_or(SemanticExecutionError::InvalidPayload)
                    })
                    .collect::<Result<Vec<_>, _>>()?
            };
            // SQL sidecar parity: the visible window is bounded absolutely,
            // and a live sync admits exactly one in-flight phase.
            if start_index.saturating_add(messages.len() as u64)
                > crate::turn::MAX_VISIBLE_PHASE_INDEX
                || (live && messages.len() != 1)
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::TurnVisibleSync {
                    request: Box::new(crate::turn::VisibleSyncRequest {
                        worker_claim: crate::worker_job::PublicationClaim::parse(
                            payload.get("worker_claim"),
                        )
                        .map_err(|_| SemanticExecutionError::InvalidPayload)?,
                        conversation_id,
                        attempt_id,
                        root_turn_id,
                        messages,
                        default_kind,
                        run_id,
                        live,
                        start_index,
                        updated_at_ms: now_unix_ms,
                        committed_at_ms: now_unix_ms,
                    }),
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "turn.exists" => (
            vec![TransactionIrStep::TurnExists {
                conversation_id,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"false".to_vec(),
            },
            None,
        ),
        "turn.revision" => (
            vec![TransactionIrStep::TurnRevision {
                conversation_id,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"0".to_vec(),
            },
            None,
        ),
        "turn.timing_trace.list" => {
            let limit = usize::try_from(optional_nonnegative_integer(&payload, "limit", 30)?)
                .ok()
                .filter(|limit| {
                    (1..=crate::generated_tofudb_ir::MAX_TIMING_TRACE_ROWS_PER_QUERY)
                        .contains(limit)
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let before_created_at = match payload.get("before_created_at") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .filter(|value| *value <= i64::MAX as u64)
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                ),
            };
            let include_request_counts = match payload.get("include_request_counts") {
                None => false,
                Some(Value::Bool(flag)) => *flag,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::TurnTimingTraceList {
                    conversation_id,
                    before_created_at,
                    limit,
                    include_request_counts,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                None,
            )
        }
        "turn.get" => {
            let turn_id = required_text(&payload, "turn_id", 128)?.to_owned();
            let include_projection = match payload.get("include_projection") {
                None => true,
                Some(Value::Bool(value)) => *value,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            // A content preview replaces the projection, so it is only
            // valid on a metadata read.
            let content_preview_chars = match payload.get("content_preview_chars") {
                None => None,
                Some(value) if !include_projection => Some(
                    value
                        .as_u64()
                        .and_then(|value| usize::try_from(value).ok())
                        .filter(|value| *value > 0)
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                ),
                Some(_) => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::TurnGet {
                    conversation_id,
                    turn_id,
                    include_projection,
                    content_preview_chars,
                    expected: None,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                None,
            )
        }
        "turn.resume.plan.read" => {
            let turn_id = required_text(&payload, "turn_id", 128)?.to_owned();
            let attempt_id = required_text(&payload, "attempt_id", 128)?.to_owned();
            let projection_revision = payload
                .get("projection_revision")
                .and_then(Value::as_u64)
                .filter(|value| *value <= i64::MAX as u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::TurnResumePlanRead {
                    conversation_id,
                    turn_id,
                    attempt_id,
                    projection_revision,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                None,
            )
        }
        "turn.image.get" => {
            let turn_id = required_text(&payload, "turn_id", 128)?.to_owned();
            let projection_revision = payload
                .get("projection_revision")
                .and_then(Value::as_u64)
                .filter(|value| *value > 0 && *value <= i64::MAX as u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let image_index = payload
                .get("image_index")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .filter(|value| *value < crate::generated_tofudb_ir::MAX_LEGACY_TURN_IMAGES)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::TurnImageGet {
                    conversation_id,
                    turn_id,
                    projection_revision,
                    image_index,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                None,
            )
        }
        "turn.projection.page" => {
            let turn_id = required_text(&payload, "turn_id", 128)?.to_owned();
            let page = payload
                .get("page")
                .and_then(Value::as_u64)
                .filter(|value| *value <= i64::MAX as u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let projection_revision = match payload.get("projection_revision") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .filter(|value| *value > 0 && *value <= i64::MAX as u64)
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                ),
            };
            (
                vec![TransactionIrStep::TurnProjectionPage {
                    conversation_id,
                    turn_id,
                    projection_revision,
                    page,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                None,
            )
        }
        "turn.context.read" => {
            let turn_id = required_text(&payload, "turn_id", 128)?.to_owned();
            let replay = match payload.get("replay") {
                None => true,
                Some(Value::Bool(value)) => *value,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let after_turn_id = match payload.get("after_turn_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) if !value.is_empty() && value.chars().count() <= 128 => {
                    Some(value.clone())
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let continue_plan = payload
                .get("continue_plan")
                .map(crate::turn::model_context::ContinuePlanRequest::parse)
                .transpose()
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if continue_plan.is_some() && (replay || after_turn_id.is_some()) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::TurnContextRead {
                    conversation_id,
                    turn_id,
                    replay,
                    after_turn_id,
                    continue_plan,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                None,
            )
        }
        "turn.list" => {
            let lane_id = match payload.get("lane_id") {
                None | Some(Value::Null) => None,
                Some(value) if is_python_falsy_json(value) => None,
                Some(Value::String(value)) if !value.is_empty() && value.chars().count() <= 256 => {
                    Some(value.clone())
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::TurnList {
                    conversation_id,
                    lane_id,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"[]".to_vec(),
                },
                None,
            )
        }
        "turn.list_delta" => {
            let since_ms = optional_nonnegative_integer(&payload, "since_ms", 0)?;
            let mut known_revisions = std::collections::BTreeMap::new();
            if let Some(Value::Object(raw_revisions)) = payload.get("known_revisions") {
                for (turn_id, revision) in raw_revisions.iter().take(2_000) {
                    if !turn_id.is_empty() && turn_id.chars().count() <= 128 {
                        if let Some(revision) = lossy_nonnegative_integer(revision) {
                            known_revisions.insert(turn_id.clone(), revision);
                        }
                    }
                }
            }
            (
                vec![TransactionIrStep::TurnListDelta {
                    conversation_id,
                    since_ms,
                    known_revisions,
                    server_now_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                None,
            )
        }
        "turn.sync.snapshot" => {
            let max_projection_bytes =
                optional_nonnegative_integer(&payload, "max_projection_bytes", 0)?;
            if max_projection_bytes != 0 && !(65536..=16777216).contains(&max_projection_bytes) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let turn_limit = optional_nonnegative_integer(&payload, "turn_limit", 0)?;
            if turn_limit > 256 {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let include_artifact_hint = match payload.get("include_artifact_hint") {
                None => false,
                Some(Value::Bool(value)) => *value,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::TurnSyncSnapshot {
                    conversation_id,
                    turn_limit: turn_limit as usize,
                    max_projection_bytes: max_projection_bytes as usize,
                    include_artifact_hint,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                None,
            )
        }
        "turn.sync.round_directory" => {
            let lane_id = required_text(&payload, "lane_id", 128)?.to_owned();
            let offset = optional_nonnegative_integer(&payload, "offset", 0)?;
            let limit = optional_nonnegative_integer(&payload, "limit", 50)?;
            let sync_sequence = payload
                .get("sync_sequence")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let anchor_turn_id = match payload.get("anchor_turn_id") {
                None => String::new(),
                Some(Value::String(s)) if s.chars().count() <= 128 => s.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            if !(1..=100).contains(&limit) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::TurnSyncRoundDirectory {
                    conversation_id,
                    lane_id,
                    offset,
                    limit: limit as usize,
                    sync_sequence,
                    anchor_turn_id,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                None,
            )
        }
        "turn.sync.page" => {
            let max_projection_bytes =
                optional_nonnegative_integer(&payload, "max_projection_bytes", 0)?;
            if max_projection_bytes != 0 && !(65536..=16777216).contains(&max_projection_bytes) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let lane_id = required_text(&payload, "lane_id", 128)?.to_owned();
            let before_ordinal =
                optional_nonnegative_integer(&payload, "before_ordinal", i64::MAX as u64)?;
            if before_ordinal > i64::MAX as u64 {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let limit = optional_nonnegative_integer(&payload, "limit", 64)?;
            if !(1..=256).contains(&limit) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let sync_sequence = payload
                .get("sync_sequence")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let anchor_sequence = optional_nonnegative_integer(&payload, "anchor_sequence", 0)?;
            (
                vec![TransactionIrStep::TurnSyncPage {
                    conversation_id,
                    lane_id,
                    before_ordinal,
                    limit: limit as usize,
                    sync_sequence,
                    anchor_sequence,
                    max_projection_bytes: max_projection_bytes as usize,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                None,
            )
        }
        "turn.sync.changes" => {
            use crate::generated_conversation_change_page::{
                CHANGE_PAGE_MAX_BYTES, CHANGE_PAGE_MIN_BYTES,
            };
            let after = optional_nonnegative_integer(&payload, "after", 0)?;
            let limit = optional_nonnegative_integer(&payload, "limit", 500)?;
            if !(1..=2_000).contains(&limit) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            // A subscription's windowBytes (conversation-sync contract).
            let max_bytes = match payload.get("max_bytes") {
                None => None,
                Some(value) => match value.as_u64().and_then(|bytes| usize::try_from(bytes).ok()) {
                    Some(bytes)
                        if (CHANGE_PAGE_MIN_BYTES..=CHANGE_PAGE_MAX_BYTES).contains(&bytes) =>
                    {
                        Some(bytes)
                    }
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                },
            };
            (
                vec![TransactionIrStep::TurnSyncChanges {
                    conversation_id,
                    after,
                    limit: limit as usize,
                    max_bytes,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                None,
            )
        }
        "turn.branch.create" => {
            let parent_turn_id = required_text(&payload, "parent_turn_id", 128)?.to_owned();
            let expected_projection_revision = payload
                .get("expected_projection_revision")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let lane_id =
                deterministic_branch_lane_id(admitted, &conversation_id, &parent_turn_id)?;
            let title = legacy_text_field(&payload, "title", "Branch", 200)?;
            let kind = legacy_text_field(&payload, "kind", "branch", 80)?;
            let anchor_text = legacy_text_field(&payload, "anchor_text", "", 1_000)?;
            let parent_selection = legacy_text_field(&payload, "parent_selection", "", 10_000)?;
            (
                vec![TransactionIrStep::TurnBranchCreate {
                    conversation_id,
                    parent_turn_id,
                    lane_id,
                    title,
                    kind,
                    anchor_text,
                    parent_selection,
                    expected_projection_revision,
                    updated_at_ms: now_unix_ms,
                    committed_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "turn.branch.delete" => {
            let parent_turn_id = required_text(&payload, "parent_turn_id", 128)?.to_owned();
            let lane_id = required_text(&payload, "lane_id", 128)?.to_owned();
            (
                vec![TransactionIrStep::TurnBranchDelete {
                    conversation_id,
                    parent_turn_id,
                    lane_id,
                    deleted_at_ms: now_unix_ms,
                    committed_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "turn.delete" => {
            let raw_turn_ids = payload
                .get("turn_ids")
                .and_then(Value::as_array)
                .filter(|turn_ids| !turn_ids.is_empty() && turn_ids.len() <= 256)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let mut seen = std::collections::BTreeSet::new();
            let mut turn_ids = Vec::with_capacity(raw_turn_ids.len());
            for value in raw_turn_ids {
                let turn_id = value
                    .as_str()
                    .filter(|turn_id| !turn_id.is_empty() && turn_id.chars().count() <= 128)
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                if seen.insert(turn_id.to_owned()) {
                    turn_ids.push(turn_id.to_owned());
                }
            }
            (
                vec![TransactionIrStep::TurnDelete {
                    conversation_id,
                    turn_ids,
                    deleted_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "turn.projection.update" => {
            let turn_id = required_text(&payload, "turn_id", 128)?.to_owned();
            let expected_projection_revision = payload
                .get("expected_projection_revision")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let projection = match payload.get("projection") {
                Some(Value::Object(projection)) => normalized_turn_projection(projection.clone()),
                Some(Value::String(content)) => {
                    Map::from_iter([("content".to_owned(), Value::String(content.clone()))])
                }
                Some(Value::Bool(true)) => {
                    Map::from_iter([("content".to_owned(), Value::String("True".to_owned()))])
                }
                Some(Value::Number(number)) if number.as_f64() != Some(0.0) => {
                    Map::from_iter([("content".to_owned(), Value::String(number.to_string()))])
                }
                Some(Value::Array(values)) if !values.is_empty() => Map::from_iter([(
                    "content".to_owned(),
                    Value::String(
                        serde_json::to_string(values)
                            .map_err(|_| SemanticExecutionError::InvalidPayload)?,
                    ),
                )]),
                _ => Map::from_iter([("content".to_owned(), Value::String(String::new()))]),
            };
            let human_guidance_answer_json = match payload.get("human_guidance_answer") {
                None => None,
                Some(Value::Object(answer)) => {
                    Some(canonical_json(&Value::Object(answer.clone()))?)
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            // A guidance answer edits a running Turn; a retirement settles a closed one.
            let background_command_retirement_json =
                match payload.get("background_command_retirement") {
                    None => None,
                    Some(Value::Object(_)) if human_guidance_answer_json.is_some() => {
                        return Err(SemanticExecutionError::InvalidPayload)
                    }
                    Some(Value::Object(retirement)) => {
                        Some(canonical_json(&Value::Object(retirement.clone()))?)
                    }
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                };
            (
                vec![TransactionIrStep::TurnProjectionUpdate {
                    human_guidance_answer_json,
                    background_command_retirement_json,
                    preserve_activity: match payload.get("preserve_activity") {
                        None => false,
                        Some(Value::Bool(value)) => *value,
                        _ => return Err(SemanticExecutionError::InvalidPayload),
                    },
                    conversation_id,
                    turn_id,
                    projection_json: canonical_json(&Value::Object(projection))?,
                    expected_projection_revision,
                    updated_at_ms: now_unix_ms,
                    committed_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "turn.append_settled" => {
            let actor = required_text(&payload, "actor", 32)?.to_owned();
            if !matches!(
                actor.as_str(),
                "human" | "assistant" | "planner" | "critic" | "virtual_user"
            ) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let status = match payload.get("status") {
                None | Some(Value::Null) => "completed".to_owned(),
                Some(Value::String(value))
                    if matches!(
                        value.as_str(),
                        "completed" | "failed" | "interrupted" | "truncated" | "superseded"
                    ) =>
                {
                    value.clone()
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let mut raw_fields = append_settled_raw
                .take()
                .expect("the append_settled admission split carries raw fields");
            // The receipt canonical bytes/digest/outbox must cover the FULL
            // payload: compute them before the big documents leave the raw
            // map (canonical_request_raw is byte-identical to the typed path
            // for the compact wire producers).
            let canonical = canonical_request_raw(
                admitted.operation.name,
                &raw_fields,
                admitted
                    .request
                    .payload
                    .len()
                    .saturating_add(admitted.operation.name.len() + 32),
            );
            let (projection_json, projection_timestamp) = match raw_fields.remove("projection") {
                None => (canonical_json(&Value::Object(Map::new()))?, None),
                Some(value) if value.get() == "null" => {
                    (canonical_json(&Value::Object(Map::new()))?, None)
                }
                Some(value) => {
                    let projection: std::collections::BTreeMap<
                        String,
                        Box<serde_json::value::RawValue>,
                    > = serde_json::from_str(value.get())
                        .map_err(|_| SemanticExecutionError::InvalidPayload)?;
                    let projection_timestamp = projection
                        .get("timestamp")
                        .map(|raw| serde_json::from_str(raw.get()))
                        .transpose()
                        .map_err(|_| SemanticExecutionError::InvalidPayload)?;
                    let projection_json =
                        serde_json::to_vec(&normalized_turn_projection_raw(projection))
                            .map_err(|_| SemanticExecutionError::InvalidPayload)?;
                    (projection_json, projection_timestamp)
                }
            };
            let settlement_json = match raw_fields.remove("settlement") {
                None => canonical_json(&json!({
                    "outcome": status, "cause": "ingested", "resumeOptions": []
                }))?,
                Some(value) if value.get() == "null" => canonical_json(&json!({
                    "outcome": status, "cause": "ingested", "resumeOptions": []
                }))?,
                Some(value) => {
                    let settlement: std::collections::BTreeMap<
                        String,
                        Box<serde_json::value::RawValue>,
                    > = serde_json::from_str(value.get())
                        .map_err(|_| SemanticExecutionError::InvalidPayload)?;
                    serde_json::to_vec(&settlement)
                        .map_err(|_| SemanticExecutionError::InvalidPayload)?
                }
            };
            let lane_id = match payload.get("lane_id") {
                None | Some(Value::Null) => "main".to_owned(),
                Some(Value::String(value)) if value.is_empty() => "main".to_owned(),
                Some(Value::String(value)) if value.chars().count() <= 256 => value.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let payload_command_id = required_text(&payload, "command_id", 256)?.to_owned();
            let kind = match payload.get("kind") {
                None | Some(Value::Null) => "ingested".to_owned(),
                Some(Value::String(value)) if value.is_empty() => "ingested".to_owned(),
                Some(Value::String(value)) if value.chars().count() <= 128 => value.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let run_id = match payload.get("run_id") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(value)) if value.chars().count() <= 256 => value.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let turn_id = match payload.get("turn_id") {
                None | Some(Value::Null) => Uuid::new_v4().to_string(),
                Some(Value::String(value)) if value.is_empty() => Uuid::new_v4().to_string(),
                Some(Value::String(value)) if value.chars().count() <= 128 => value.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let attempt_id = (actor != "human").then(|| Uuid::new_v4().to_string());
            let logical_now = match payload.get("now") {
                None | Some(Value::Null) => now_unix_ms,
                Some(value) => value
                    .as_u64()
                    .filter(|value| *value > 0)
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
            };
            let created_at_ms = optional_nonnegative_integer(&payload, "created_at", logical_now)?;
            let defaults = match payload.get("conversation_defaults") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(value)) => value.clone(),
                Some(value) if is_python_falsy_json(value) => Map::new(),
                Some(_) => Map::new(),
            };
            let allow_create = defaults
                .get("allowCreate")
                .is_some_and(|value| !is_python_falsy_json(value));
            let mut default_settings = defaults
                .get("settings")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            default_settings.remove("activeTaskId");
            let default_title = defaults
                .get("title")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("New Chat")
                .chars()
                .take(500)
                .collect();
            let default_created_at_ms = defaults
                .get("createdAt")
                .and_then(Value::as_u64)
                .filter(|value| *value > 0)
                .unwrap_or(logical_now);
            (
                vec![TransactionIrStep::TurnAppendSettled {
                    conversation_id,
                    actor,
                    status,
                    projection_json,
                    projection_timestamp,
                    settlement_json,
                    lane_id,
                    command_id: payload_command_id,
                    kind,
                    run_id,
                    turn_id,
                    attempt_id,
                    created_at_ms,
                    committed_at_ms: now_unix_ms,
                    allow_create,
                    default_title,
                    default_settings_json: canonical_json(&Value::Object(default_settings))?,
                    default_created_at_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                Some(command_effects_from_canonical(
                    admitted,
                    &payload,
                    now_unix_ms,
                    canonical,
                    None,
                )?),
            )
        }
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id: user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result,
        command_effects: effects,
    })
}
