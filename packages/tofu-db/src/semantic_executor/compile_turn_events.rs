use super::{
    compile_event_item, is_python_falsy_json, positive_identity, required_text,
    SemanticExecutionError,
};
use serde_json::{Map, Value};

/// Compile one ordinary `turn.event.record` payload. The single command and
/// every `turn.event.record_batch` entry share this exact admission.
pub(super) fn compile_turn_event_record_request(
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
pub(super) fn compile_turn_event_record_batch(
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
