use super::{
    agent_id, canonical_json, command_effects, command_effects_with_outbox,
    conversation_clone_identity_seed, is_python_falsy_json, missing_preference,
    optional_nonnegative_integer, owner_user_id, payload_object, positive_identity, preference_key,
    present_preference, required_text, SemanticExecutionError,
};
use crate::generated_tofudb_ir::EVENT_FORMAT_VERSION;
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::EntityWriteCondition;
use crate::transaction_ir::IndexedStreamAppendItem;
use crate::transaction_ir::IndexedStreamRetentionClass;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

fn contains_private_wire_graph(value: &Value) -> bool {
    match value {
        Value::Object(object) => object
            .iter()
            .any(|(key, value)| key.starts_with("_wire_") || contains_private_wire_graph(value)),
        Value::Array(values) => values.iter().any(contains_private_wire_graph),
        _ => false,
    }
}

fn event_cursor(payload: &Map<String, Value>) -> Result<Option<u64>, SemanticExecutionError> {
    match payload.get("after_sequence") {
        None => Ok(None),
        Some(Value::Number(number)) if number.as_i64() == Some(-1) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .map(Some)
            .ok_or(SemanticExecutionError::InvalidPayload),
        _ => Err(SemanticExecutionError::InvalidPayload),
    }
}

fn event_type_filters(
    payload: &Map<String, Value>,
) -> Result<(Vec<String>, Vec<String>), SemanticExecutionError> {
    let parse =
        |field: &str, maximum_items: usize, maximum_characters: usize| match payload.get(field) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(values)) if values.len() <= maximum_items => values
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .filter(|value| {
                            !value.is_empty() && value.chars().count() <= maximum_characters
                        })
                        .map(str::to_owned)
                        .ok_or(SemanticExecutionError::InvalidPayload)
                })
                .collect(),
            _ => Err(SemanticExecutionError::InvalidPayload),
        };
    let types = parse("types", 64, 128)?;
    let type_prefixes = parse("type_prefixes", 16, 64)?;
    if type_prefixes.iter().any(|prefix| {
        !prefix.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphanumeric()
                || byte == b'_'
                || (index > 0 && matches!(byte, b'.' | b':' | b'-'))
        })
    }) {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    Ok((types, type_prefixes))
}

/// Stamp the durable event-format envelope onto one event before persistence.
///
/// Every persisted task-event row carries a single integer format `v` so a
/// future reader can distinguish "parses without error" from "semantically
/// readable". A producer running newer code than this authority marks a
/// non-essential event `ignorable`; a reader that meets a newer *required*
/// event refuses rather than silently resuming a gutted stream. Reserved for
/// the envelope, never a producer namespace: a caller-supplied `v` /
/// `ignorable` is rejected outright (the caller is not the format authority).
pub(super) fn stamp_event_format_envelope(event: Value) -> Result<Value, SemanticExecutionError> {
    let mut object = match event {
        Value::Object(object) => object,
        // Non-object events (legacy scalar/Null) carry no envelope; readers
        // treat an absent envelope as the pre-versioning format (v0).
        other => return Ok(other),
    };
    if object.contains_key("v") || object.contains_key("ignorable") {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    object.insert(
        "v".to_owned(),
        Value::Number(serde_json::Number::from(EVENT_FORMAT_VERSION)),
    );
    Ok(Value::Object(object))
}

pub(super) fn compile_event_item(
    payload: &Map<String, Value>,
    now_unix_ms: u64,
) -> Result<IndexedStreamAppendItem, SemanticExecutionError> {
    let task_id = required_text(payload, "task_id", 512)?.to_owned();
    let application_sequence = payload
        .get("sequence")
        .and_then(Value::as_u64)
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    if payload
        .get("stream_kind")
        .is_some_and(|kind| kind.as_str() != Some("task"))
    {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    let event = payload.get("event").cloned().unwrap_or(Value::Null);
    if contains_private_wire_graph(&event) {
        return Err(SemanticExecutionError::UnsupportedOperation);
    }
    let event = stamp_event_format_envelope(event)?;
    let event_timestamp = match event.get("executionAtMs") {
        None if event.get("executionOriginAtMs").is_none()
            && event.get("executionClockId").is_none() =>
        {
            now_unix_ms
        }
        None => return Err(SemanticExecutionError::InvalidPayload),
        Some(value) => {
            let timestamp = value
                .as_u64()
                .filter(|value| *value > 0 && *value <= 9_007_199_254_740_991)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let origin = event.get("executionOriginAtMs").and_then(Value::as_u64);
            let clock_id = event.get("executionClockId").and_then(Value::as_str);
            let delta_spine = event.get("type").and_then(Value::as_str) == Some("delta")
                && event.get("executionOriginAtMs").is_none()
                && event.get("executionClockId").is_none();
            if !delta_spine
                && (!origin.is_some_and(|value| value > 0 && value <= timestamp)
                    || !clock_id
                        .is_some_and(|value| !value.is_empty() && value.chars().count() <= 128))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            timestamp
        }
    };
    let payload_json = canonical_json(&event)?;
    let require_attempts_live = match payload.get("require_attempts_live") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(values)) if !values.is_empty() && values.len() <= 2 => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .filter(|text| !text.is_empty() && text.chars().count() <= 128)
                    .map(str::to_owned)
                    .ok_or(SemanticExecutionError::InvalidPayload)
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    Ok(IndexedStreamAppendItem {
        task_id,
        worker_claim: crate::worker_job::PublicationClaim::parse(payload.get("worker_claim"))
            .map_err(|_| SemanticExecutionError::InvalidPayload)?,
        application_sequence,
        event_type: event
            .as_object()
            .and_then(|object| object.get("type"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(|value| value.chars().take(128).collect())
            .unwrap_or_else(|| "task_event".to_owned()),
        payload_json,
        created_at_ms: i64::try_from(event_timestamp)
            .map_err(|_| SemanticExecutionError::InvalidPayload)?,
        require_attempts_live,
    })
}

pub(super) fn compile_event(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let task_id = if matches!(
        admitted.operation.name,
        "event.append_batch" | "event.inspector_summary" | "event.prune"
    ) {
        String::new()
    } else {
        required_text(&payload, "task_id", 512)?.to_owned()
    };
    let (steps, result) = match admitted.operation.name {
        "event.append" => {
            let item = compile_event_item(&payload, now_unix_ms)?;
            (
                vec![TransactionIrStep::IndexedStreamAppend {
                    task_id: item.task_id,
                    application_sequence: item.application_sequence,
                    event_type: item.event_type,
                    payload_json: item.payload_json,
                    created_at_ms: item.created_at_ms,
                    require_attempts_live: item.require_attempts_live,
                    worker_claim: item.worker_claim,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "event.append_batch" => {
            let values = payload
                .get("events")
                .and_then(Value::as_array)
                .filter(|events| !events.is_empty())
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let items = values
                .iter()
                .map(|value| {
                    value
                        .as_object()
                        .ok_or(SemanticExecutionError::InvalidPayload)
                        .and_then(|item| compile_event_item(item, now_unix_ms))
                })
                .collect::<Result<Vec<_>, _>>()?;
            (
                vec![TransactionIrStep::IndexedStreamAppendBatch { items, slot: 0 }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "event.list" => {
            let (types, type_prefixes) = event_type_filters(&payload)?;
            let inspector_projection = match payload.get("payload_projection") {
                None => false,
                Some(Value::String(value)) if value == "full" => false,
                Some(Value::String(value)) if value == crate::generated_request_inspector_projection::PROJECTION => true,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let payload_types = match payload.get("payload_types") {
                None | Some(Value::Null) => None,
                Some(Value::Array(values)) if values.len() <= 64 => Some(values.iter()
                    .map(|value| value.as_str()
                        .filter(|value| !value.is_empty() && value.chars().count() <= 128)
                        .map(str::to_owned)
                        .ok_or(SemanticExecutionError::InvalidPayload))
                    .collect::<Result<Vec<_>, _>>()?),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let limit = match payload.get("limit") {
                None => 500,
                Some(Value::Number(number)) => number
                    .as_u64()
                    .and_then(|limit| usize::try_from(limit).ok())
                    .filter(|limit| (1..=1000).contains(limit))
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::IndexedStreamList {
                    task_id,
                    after_sequence: event_cursor(&payload)?,
                    limit,
                    types,
                    type_prefixes,
                    payload_types,
                    inspector_projection,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"[]".to_vec(),
                },
            )
        }
        "event.inspector_summary" => {
            let raw_task_ids = payload
                .get("task_ids")
                .and_then(Value::as_array)
                .filter(|task_ids| !task_ids.is_empty())
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let root_task_ids = raw_task_ids
                .iter()
                .map(|task_id| {
                    task_id
                        .as_str()
                        .filter(|task_id| !task_id.is_empty() && task_id.chars().count() <= 512)
                        .map(str::to_owned)
                        .ok_or(SemanticExecutionError::InvalidPayload)
                })
                .collect::<Result<Vec<_>, _>>()?;
            (
                vec![TransactionIrStep::IndexedStreamInspectorSummary {
                    root_task_ids,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"{\"records\":[]}".to_vec(),
                },
            )
        }
        "event.prune" => {
            let created_before_ms = payload
                .get("created_before_ms")
                .and_then(Value::as_u64)
                .and_then(|value| i64::try_from(value).ok())
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let limit = match payload.get("limit") {
                None => 100,
                Some(Value::Number(number)) => number
                    .as_u64()
                    .and_then(|value| usize::try_from(value).ok())
                    .filter(|value| (1..=1_000).contains(value))
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let retention_class = match payload.get("retention_class").and_then(Value::as_str) {
                Some("streaming") => IndexedStreamRetentionClass::Streaming,
                Some("structural") => IndexedStreamRetentionClass::Structural,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::IndexedStreamPrune {
                    created_before_ms,
                    limit,
                    retention_class,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "event.latest" => (
            vec![TransactionIrStep::IndexedStreamLatest {
                task_id,
                metadata_only: match payload.get("metadata_only") {
                    None => false,
                    Some(Value::Bool(value)) => *value,
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                },
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "event.bounds" => (
            vec![TransactionIrStep::IndexedStreamBounds {
                task_id,
                types: match payload.get("types") {
                    None => None,
                    Some(Value::Array(values)) if !values.is_empty()
                        && values.len() <= crate::generated_storage_operations::EVENT_READ_GUARD_MAX_TYPES => {
                        let mut types = values.iter().map(|value| value.as_str()
                            .filter(|value| !value.is_empty() && value.chars().count() <= 128)
                            .map(str::to_owned).ok_or(SemanticExecutionError::InvalidPayload))
                            .collect::<Result<Vec<_>, _>>()?;
                        types.sort();
                        types.dedup();
                        Some(types)
                    },
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                },
                include_read_guard: match payload.get("include_read_guard") {
                    None => false,
                    Some(Value::Bool(value)) => *value,
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                },
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    let command_effects = admitted
        .operation
        .kind
        .mutates_state()
        .then(|| command_effects(admitted, &payload, now_unix_ms))
        .transpose()?;
    Ok(TransactionIr {
        tenant_id: admitted
            .request
            .tenant_id
            .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
        owner_user_id: admitted.request.owner_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result,
        command_effects,
    })
}

pub(super) fn compile_desktop(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    if now_unix_ms == 0 {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    let payload = payload_object(&admitted.request.payload)?;
    let owner_user_id = owner_user_id(&payload)?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let key = preference_key(tenant_id, owner_user_id)?;
    let missing = canonical_json(&missing_preference())?;
    let (steps, result) = match admitted.operation.name {
        "desktop.egress_agent.get" => (
            vec![TransactionIrStep::EntityRead { key, slot: 0 }],
            TransactionIrResult::SlotOrLiteral { slot: 0, missing },
        ),
        "desktop.egress_agent.initialize" => {
            let value = canonical_json(&present_preference(agent_id(&payload)?, now_unix_ms))?;
            (
                vec![
                    TransactionIrStep::EntityRead {
                        key: key.clone(),
                        slot: 0,
                    },
                    TransactionIrStep::EntityPut {
                        key,
                        value: value.clone(),
                        condition: EntityWriteCondition::SlotMissing(0),
                    },
                ],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: value,
                },
            )
        }
        "desktop.egress_agent.set" => {
            let value = canonical_json(&present_preference(agent_id(&payload)?, now_unix_ms))?;
            (
                vec![TransactionIrStep::EntityPut {
                    key,
                    value: value.clone(),
                    condition: EntityWriteCondition::Always,
                }],
                TransactionIrResult::Literal(value),
            )
        }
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
        steps,
        result,
        command_effects,
    })
}

pub(super) fn compile_conversation(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let user_id = if admitted.operation.name == "conversation.trash.prune" {
        match payload.get("user_id") {
            None => admitted.request.owner_id,
            Some(_) => positive_identity(&payload, "user_id")?,
        }
    } else {
        positive_identity(&payload, "user_id")?
    };
    if user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let (steps, result, effects) = match admitted.operation.name {
        "conversation.activity_dates" => {
            let updated_at_gte = payload
                .get("updated_at_gte")
                .and_then(Value::as_i64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let created_at_lt = match payload.get("created_at_lt") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_i64()
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                ),
            };
            let day_boundaries_ms = payload
                .get("day_boundaries_ms")
                .and_then(Value::as_array)
                .filter(|values| (2..=367).contains(&values.len()))
                .ok_or(SemanticExecutionError::InvalidPayload)?
                .iter()
                .map(|value| value.as_i64().ok_or(SemanticExecutionError::InvalidPayload))
                .collect::<Result<Vec<_>, _>>()?;
            if day_boundaries_ms.windows(2).any(|pair| pair[0] >= pair[1]) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let limit = optional_nonnegative_integer(&payload, "limit", 10_000)?;
            if !(1..=10_000).contains(&limit) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::ConversationActivityDates {
                    updated_at_gte,
                    created_at_lt,
                    day_boundaries_ms,
                    limit: limit as usize,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
                None,
            )
        }
        "conversation.turn_usage" => {
            let conversation_id = required_text(&payload, "conv_id", 256)?.to_owned();
            let bound = |field: &str| {
                payload
                    .get(field)
                    .and_then(Value::as_i64)
                    .ok_or(SemanticExecutionError::InvalidPayload)
            };
            let (timestamp_gte, timestamp_lt) = (bound("timestamp_gte")?, bound("timestamp_lt")?);
            let title_fallback_characters =
                optional_nonnegative_integer(&payload, "title_fallback_characters", 0)?;
            if timestamp_gte >= timestamp_lt || title_fallback_characters > 256 {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::ConversationTurnUsage {
                    conversation_id,
                    timestamp_gte,
                    timestamp_lt,
                    title_fallback_characters: title_fallback_characters as usize,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
                None,
            )
        }
        "conversation.count" => (
            vec![TransactionIrStep::ConversationCount { slot: 0 }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
            None,
        ),
        "conversation.get" => {
            if payload.contains_key("include_messages") {
                return Err(SemanticExecutionError::InvalidPayloadFence(
                    "conversation.get: does not accept include_messages; use derive_messages"
                        .to_owned(),
                ));
            }
            let conversation_id = required_text(&payload, "conv_id", 256)?.to_owned();
            let include_messages = payload
                .get("derive_messages")
                .is_none_or(|value| !is_python_falsy_json(value));
            let message_window = match payload.get("message_window") {
                None => 0,
                Some(Value::Number(value)) => value
                    .as_i64()
                    .filter(|value| (0..=500).contains(value))
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let before_sequence = match payload.get("before_sequence") {
                None | Some(Value::Null) => None,
                Some(Value::Number(value)) => value.as_i64(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            if payload.get("before_sequence").is_some()
                && !payload["before_sequence"].is_null()
                && before_sequence.is_none()
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            if before_sequence.is_some() && message_window == 0
                || !include_messages && (message_window != 0 || before_sequence.is_some())
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            // An anchor positions the window around one main-lane Turn; it
            // replaces the explicit cursor and needs a transcript window.
            let anchor_turn_id = match payload.get("anchor_turn_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(value))
                    if (1..=128).contains(&value.chars().count())
                        && message_window != 0
                        && before_sequence.is_none() =>
                {
                    Some(value.clone())
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::ConversationGet {
                    conversation_id,
                    include_messages,
                    message_window: message_window as usize,
                    before_sequence,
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
        "conversation.list" => {
            let catalog_page = match payload.get("catalog_page") {
                None => false,
                Some(Value::Bool(value)) => *value,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let settings_keys = match payload.get("settings_keys") {
                None | Some(Value::Null) => None,
                Some(Value::Array(values)) => {
                    let mut keys = Vec::new();
                    for value in values {
                        let key = value
                            .as_str()
                            .filter(|key| !key.is_empty())
                            .ok_or(SemanticExecutionError::InvalidPayload)?;
                        if !keys.iter().any(|existing| existing == key) && keys.len() < 64 {
                            keys.push(key.to_owned());
                        }
                    }
                    Some(keys)
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            if catalog_page {
                if payload
                    .get("include_messages")
                    .is_some_and(|value| value != &Value::Bool(false))
                    || payload
                        .get("order_by")
                        .is_some_and(|value| value != "updated_at_desc")
                {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                let limit = optional_nonnegative_integer(&payload, "limit", 500)?;
                if !(1..=1_000).contains(&limit) {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                let folder_id = payload
                    .get("folder_id")
                    .map(|_| required_text(&payload, "folder_id", 512).map(str::to_owned))
                    .transpose()?;
                let before_updated_at_ms = match payload.get("before_updated_at") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(
                        value
                            .as_u64()
                            .ok_or(SemanticExecutionError::InvalidPayload)?,
                    ),
                };
                let before_id = match payload.get("before_id") {
                    None => String::new(),
                    Some(Value::String(value)) if value.chars().count() <= 256 => value.clone(),
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                };
                let exclude_workers = match payload.get("exclude_workers") {
                    None => false,
                    Some(Value::Bool(value)) => *value,
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                };
                if before_updated_at_ms.is_none() && !before_id.is_empty() {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                (
                    vec![TransactionIrStep::ConversationCatalogPage {
                        folder_id,
                        before_updated_at_ms,
                        before_id,
                        limit: limit as usize,
                        settings_keys,
                        exclude_workers,
                        slot: 0,
                    }],
                    TransactionIrResult::SlotOrLiteral {
                        slot: 0,
                        missing: Vec::new(),
                    },
                    None,
                )
            } else {
                let project_path = payload
                    .get("project_path")
                    .map(|_| required_text(&payload, "project_path", 4_096).map(str::to_owned))
                    .transpose()?;
                let title_contains = payload
                    .get("title_contains")
                    .map(|_| required_text(&payload, "title_contains", 512).map(str::to_owned))
                    .transpose()?;
                let ids = match payload.get("ids") {
                    None | Some(Value::Null) => None,
                    Some(Value::Array(values)) => {
                        let ids = values
                            .iter()
                            .filter(|value| !is_python_falsy_json(value))
                            .map(|value| match value {
                                Value::String(value) => value.clone(),
                                Value::Bool(true) => "True".to_owned(),
                                Value::Number(value) => value.to_string(),
                                value => {
                                    serde_json::to_string(value).expect("JSON values always encode")
                                }
                            })
                            .collect::<std::collections::BTreeSet<_>>();
                        if ids.is_empty() {
                            return Ok(TransactionIr {
                                tenant_id,
                                owner_user_id: user_id,
                                operation: admitted.operation.name.to_owned(),
                                operation_kind: admitted.operation.kind,
                                steps: Vec::new(),
                                result: TransactionIrResult::Literal(b"[]".to_vec()),
                                command_effects: None,
                            });
                        }
                        Some(ids)
                    }
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                };
                let signed_filter = |field: &str| match payload.get(field) {
                    None | Some(Value::Null) => Ok(None),
                    Some(value) => value
                        .as_i64()
                        .map(Some)
                        .ok_or(SemanticExecutionError::InvalidPayload),
                };
                let updated_at_gte = signed_filter("updated_at_gte")?;
                let updated_at_gt = signed_filter("updated_at_gt")?;
                let created_at_lt = signed_filter("created_at_lt")?;
                let updated_descending = match payload.get("order_by") {
                    None => true,
                    Some(Value::String(value)) if value == "updated_at_desc" => true,
                    Some(Value::String(value)) if value == "id_asc" => false,
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                };
                let include_messages = match payload.get("include_messages") {
                    None => true,
                    Some(Value::Bool(value)) => *value,
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                };
                let metadata_only = !include_messages
                    && [
                        updated_at_gte.is_some(),
                        updated_at_gt.is_some(),
                        created_at_lt.is_some(),
                        ids.is_some(),
                        project_path.is_some(),
                        title_contains.is_some(),
                    ]
                    .iter()
                    .all(|present| !present);
                let default_limit = if metadata_only { 10_000 } else { 1_000 };
                let limit = optional_nonnegative_integer(&payload, "limit", default_limit)?;
                if limit > 10_000 {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                (
                    vec![TransactionIrStep::ConversationList {
                        project_path,
                        title_contains,
                        ids,
                        updated_at_gte,
                        updated_at_gt,
                        created_at_lt,
                        updated_descending,
                        settings_keys,
                        include_messages,
                        limit: limit as usize,
                        slot: 0,
                    }],
                    TransactionIrResult::SlotOrLiteral {
                        slot: 0,
                        missing: Vec::new(),
                    },
                    None,
                )
            }
        }
        "conversation.settings.update" => {
            let conversation_id = required_text(&payload, "conv_id", 256)?.to_owned();
            let updates = payload
                .get("updates")
                .and_then(Value::as_object)
                .cloned()
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let replace = match payload.get("replace") {
                None => false,
                Some(Value::Bool(value)) => *value,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let expected_settings_json = match payload.get("expected_settings") {
                Some(Value::Object(value)) => Some(canonical_json(&Value::Object(value.clone()))?),
                Some(_) if replace => return Err(SemanticExecutionError::InvalidPayload),
                _ if replace => return Err(SemanticExecutionError::InvalidPayload),
                _ => None,
            };
            let expected_revision = match payload.get("expected_rev") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                ),
            };
            (
                vec![TransactionIrStep::ConversationSettingsUpdate {
                    conversation_id,
                    updates_json: canonical_json(&Value::Object(updates))?,
                    replace,
                    expected_settings_json,
                    expected_revision,
                    committed_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "conversation.metadata.update" => {
            let conversation_id = required_text(&payload, "conv_id", 256)?.to_owned();
            let updates = payload
                .get("updates")
                .and_then(Value::as_object)
                .filter(|updates| !updates.is_empty())
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            if updates
                .keys()
                .any(|key| !matches!(key.as_str(), "title" | "updated_at" | "expected_title"))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let title = match updates.get("title") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) => Some(value.clone()),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let expected_title = match updates.get("expected_title") {
                None => None,
                Some(Value::String(value)) if title.is_some() => Some(value.clone()),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let updated_at_ms = match updates.get("updated_at") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                ),
            };
            if title.is_none() && updated_at_ms.is_none() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::ConversationMetadataUpdate {
                    conversation_id,
                    title,
                    expected_title,
                    updated_at_ms,
                    committed_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "conversation.clone" => {
            let source_conversation_id = required_text(&payload, "conv_id", 256)?.to_owned();
            let destination_conversation_id =
                required_text(&payload, "destination_conv_id", 256)?.to_owned();
            let title = match payload.get("title") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) if !value.trim().is_empty() => {
                    Some(value.trim().chars().take(500).collect())
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let identity_seed = conversation_clone_identity_seed(
                &admitted,
                &source_conversation_id,
                &destination_conversation_id,
            )?;
            (
                vec![TransactionIrStep::ConversationClone {
                    source_conversation_id,
                    destination_conversation_id,
                    title,
                    identity_seed,
                    committed_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "conversation.delete" => {
            let conversation_id = required_text(&payload, "conv_id", 256)?.to_owned();
            (
                vec![TransactionIrStep::ConversationDelete {
                    conversation_id,
                    deleted_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "conversation.restore" => {
            let conversation_id = required_text(&payload, "conv_id", 256)?.to_owned();
            (
                vec![TransactionIrStep::ConversationRestore {
                    conversation_id,
                    committed_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "conversation.purge" => {
            let conversation_id = required_text(&payload, "conv_id", 256)?.to_owned();
            (
                vec![TransactionIrStep::ConversationPurge {
                    conversation_id,
                    purged_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "conversation.trash.prune" => {
            let deleted_before_ms = payload
                .get("deleted_before_ms")
                .and_then(Value::as_u64)
                .filter(|value| *value > 0)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let maximum_conversations = match payload.get("max_conversations") {
                None | Some(Value::Null) => 4,
                Some(value) => value
                    .as_u64()
                    .and_then(|value| usize::try_from(value).ok())
                    .filter(|value| (1..=64).contains(value))
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
            };
            (
                vec![TransactionIrStep::ConversationTrashPrune {
                    deleted_before_ms,
                    maximum_conversations,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
                Some(command_effects(admitted, &payload, now_unix_ms)?),
            )
        }
        "conversation.portable_import" => (
            vec![TransactionIrStep::ConversationPortableImport {
                payload: canonical_json(&Value::Object(payload.clone()))?,
                committed_at_ms: now_unix_ms,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
            Some(command_effects(admitted, &payload, now_unix_ms)?),
        ),
        "conversation.create" => {
            let conversation_id = required_text(&payload, "conv_id", 256)?.to_owned();
            let settings = match payload.get("settings") {
                None => json!({}),
                Some(value) if is_python_falsy_json(value) => json!({}),
                Some(Value::Object(value)) => Value::Object(value.clone()),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let title_value = match payload.get("title") {
                None => "New Chat",
                Some(value) if is_python_falsy_json(value) => "New Chat",
                Some(Value::String(value)) => value,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let title = title_value.chars().take(500).collect::<String>();
            let created_at_ms = optional_nonnegative_integer(&payload, "created_at", now_unix_ms)?;
            let updated_at_ms =
                optional_nonnegative_integer(&payload, "updated_at", created_at_ms)?;
            (
                vec![TransactionIrStep::ConversationCreate {
                    conversation_id,
                    title,
                    settings_json: canonical_json(&settings)?,
                    created_at_ms,
                    updated_at_ms,
                    committed_at_ms: now_unix_ms,
                }],
                TransactionIrResult::Literal(canonical_json(&json!({
                    "applied": true,
                    "rev": 0
                }))?),
                Some(command_effects(admitted, &payload, now_unix_ms)?),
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

pub(super) fn compile_compaction_archive(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let user_id = positive_identity(&payload, "user_id")?;
    if user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let optional_text = |field: &str, maximum: usize| -> Result<String, SemanticExecutionError> {
        match payload.get(field) {
            None => Ok(String::new()),
            Some(Value::String(value)) if value.chars().count() <= maximum => Ok(value.clone()),
            _ => Err(SemanticExecutionError::InvalidPayload),
        }
    };
    let number = |field: &str, default: u64| -> Result<u64, SemanticExecutionError> {
        match payload.get(field) {
            None => Ok(default),
            Some(Value::Number(value)) => {
                value.as_u64().ok_or(SemanticExecutionError::InvalidPayload)
            }
            _ => Err(SemanticExecutionError::InvalidPayload),
        }
    };
    let required_number = |field: &str| -> Result<u64, SemanticExecutionError> {
        payload
            .get(field)
            .and_then(Value::as_u64)
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let (steps, result, effects) = match admitted.operation.name {
        "compaction_archive.create" => {
            let archive_id = required_text(&payload, "archive_id", 128)?.to_owned();
            let conversation_id = required_text(&payload, "conversation_id", 256)?.to_owned();
            let archive_scope = optional_text("archive_scope", 1024)?;
            let messages = payload
                .get("messages")
                .filter(|value| {
                    value.as_array().is_some_and(|items| {
                        items.iter().all(|item| {
                            item.as_object().is_some_and(|message| {
                                !message.contains_key("_tofuArchivedMessageCodec")
                                    && !message.contains_key("_tofuStorageProjectionCodec")
                            })
                        })
                    })
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let receipt = match payload.get("receipt") {
                None => json!({}),
                Some(Value::Object(value)) => Value::Object(value.clone()),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let trigger = {
                let value = optional_text("trigger", 32)?;
                if value.is_empty() {
                    "force".to_owned()
                } else {
                    value
                }
            };
            let created_at_ms = number("created_at_ms", now_unix_ms)?;
            (
                vec![TransactionIrStep::CompactionArchiveCreate {
                    archive_id,
                    conversation_id,
                    archive_scope,
                    messages_json: canonical_json(messages)?,
                    summary: optional_text("summary", 200_000)?,
                    receipt_json: canonical_json(&receipt)?,
                    trigger,
                    task_id: optional_text("task_id", 512)?,
                    round_num: number("round_num", 0)?,
                    model: optional_text("model", 256)?,
                    tokens_before: number("tokens_before", 0)?,
                    tokens_after: number("tokens_after", 0)?,
                    msgs_before: number("msgs_before", 0)?,
                    msgs_after: number("msgs_after", 0)?,
                    reason: optional_text("reason", 500)?,
                    created_at_ms,
                    committed_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
                Some({
                    let mut outbox_payload = payload.clone();
                    for field in ["messages", "post_messages"] {
                        if let Some(value) = outbox_payload.remove(field) {
                            let encoded = canonical_json(&value)?;
                            outbox_payload.insert(
                                format!("{field}_sha256"),
                                Value::String(format!("{:x}", Sha256::digest(&encoded))),
                            );
                            outbox_payload
                                .insert(format!("{field}_bytes"), Value::from(encoded.len()));
                        }
                    }
                    command_effects_with_outbox(
                        admitted,
                        &payload,
                        now_unix_ms,
                        canonical_json(&json!({"operation":admitted.operation.name,
                            "payload":outbox_payload, "contentAuthority":"owner-bound-compaction-archive-documents"}))?,
                    )?
                }),
            )
        }
        "compaction_archive.list" => (
            vec![TransactionIrStep::CompactionArchiveList {
                conversation_id: required_text(&payload, "conversation_id", 256)?.to_owned(),
                archive_scope: optional_text("archive_scope", 1024)?,
                limit: usize::try_from(number("limit", 200)?)
                    .ok()
                    .filter(|value| (1..=1_000).contains(value))
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
            None,
        ),
        "compaction_archive.get" => (
            vec![TransactionIrStep::CompactionArchiveGet {
                conversation_id: required_text(&payload, "conversation_id", 256)?.to_owned(),
                archive_id: required_text(&payload, "archive_id", 128)?.to_owned(),
                archive_scope: optional_text("archive_scope", 1024)?,
                include_messages: match payload.get("include_messages") {
                    None => true,
                    Some(Value::Bool(value)) => *value,
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                },
                include_post_messages: match payload.get("include_post_messages") {
                    None => false,
                    Some(Value::Bool(value)) => *value,
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                },
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            None,
        ),
        "compaction_archive.update_summary" => {
            let receipt_json = match payload.get("receipt") {
                None => None,
                Some(Value::Object(value)) => Some(canonical_json(&Value::Object(value.clone()))?),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let post_messages_json = match payload.get("post_messages") {
                None => None,
                Some(value)
                    if value.as_array().is_some_and(|items| {
                        items.iter().all(|item| {
                            item.as_object().is_some_and(|message| {
                                !message.contains_key("_tofuArchivedMessageCodec")
                                    && !message.contains_key("_tofuStorageProjectionCodec")
                            })
                        })
                    }) =>
                {
                    Some(canonical_json(value)?)
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::CompactionArchiveUpdateSummary {
                    archive_id: required_text(&payload, "archive_id", 128)?.to_owned(),
                    archive_scope: optional_text("archive_scope", 1024)?,
                    summary: optional_text("summary", 200_000)?,
                    tokens_after: required_number("tokens_after")?,
                    msgs_after: required_number("msgs_after")?,
                    receipt_json,
                    post_messages_json,
                    committed_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
                Some({
                    let mut outbox_payload = payload.clone();
                    for field in ["messages", "post_messages"] {
                        if let Some(value) = outbox_payload.remove(field) {
                            let encoded = canonical_json(&value)?;
                            outbox_payload.insert(
                                format!("{field}_sha256"),
                                Value::String(format!("{:x}", Sha256::digest(&encoded))),
                            );
                            outbox_payload
                                .insert(format!("{field}_bytes"), Value::from(encoded.len()));
                        }
                    }
                    command_effects_with_outbox(
                        admitted,
                        &payload,
                        now_unix_ms,
                        canonical_json(&json!({"operation":admitted.operation.name,
                            "payload":outbox_payload, "contentAuthority":"owner-bound-compaction-archive-documents"}))?,
                    )?
                }),
            )
        }
        "compaction_archive.delete_conversation" => (
            vec![TransactionIrStep::CompactionArchiveDeleteConversation {
                conversation_id: required_text(&payload, "conversation_id", 256)?.to_owned(),
                archive_scope: optional_text("archive_scope", 1024)?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
            Some({
                let mut outbox_payload = payload.clone();
                for field in ["messages", "post_messages"] {
                    if let Some(value) = outbox_payload.remove(field) {
                        let encoded = canonical_json(&value)?;
                        outbox_payload.insert(
                            format!("{field}_sha256"),
                            Value::String(format!("{:x}", Sha256::digest(&encoded))),
                        );
                        outbox_payload.insert(format!("{field}_bytes"), Value::from(encoded.len()));
                    }
                }
                command_effects_with_outbox(
                    admitted,
                    &payload,
                    now_unix_ms,
                    canonical_json(&json!({"operation":admitted.operation.name,
                            "payload":outbox_payload, "contentAuthority":"owner-bound-compaction-archive-documents"}))?,
                )?
            }),
        ),
        "compaction_archive.prune" => (
            vec![TransactionIrStep::CompactionArchivePrune {
                conversation_id: required_text(&payload, "conversation_id", 256)?.to_owned(),
                archive_scope: optional_text("archive_scope", 1024)?,
                keep: usize::try_from(number("keep", 0)?)
                    .ok()
                    .filter(|value| (1..=1_000).contains(value))
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
            Some({
                let mut outbox_payload = payload.clone();
                for field in ["messages", "post_messages"] {
                    if let Some(value) = outbox_payload.remove(field) {
                        let encoded = canonical_json(&value)?;
                        outbox_payload.insert(
                            format!("{field}_sha256"),
                            Value::String(format!("{:x}", Sha256::digest(&encoded))),
                        );
                        outbox_payload.insert(format!("{field}_bytes"), Value::from(encoded.len()));
                    }
                }
                command_effects_with_outbox(
                    admitted,
                    &payload,
                    now_unix_ms,
                    canonical_json(&json!({"operation":admitted.operation.name,
                            "payload":outbox_payload, "contentAuthority":"owner-bound-compaction-archive-documents"}))?,
                )?
            }),
        ),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::AuthorityDatabase;
    use crate::generated_storage_operations::STORAGE_SCHEMA_VERSION;
    use crate::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};
    use crate::semantic::{admit_request, AuthenticatedScope};

    fn exec(
        database: &mut AuthorityDatabase,
        operation: &str,
        payload: Value,
        command_id: Option<&str>,
    ) -> Result<Vec<u8>, SemanticExecutionError> {
        let req = Request {
            correlation_id: [1; 16],
            deadline_unix_ms: 10_000_000_000,
            owner_id: 11,
            tenant_id: Some(7),
            command_id: command_id.map(str::to_owned),
            schema_id: STORAGE_SCHEMA_VERSION,
            operation: operation.to_owned(),
            payload: serde_json::to_vec(&payload).unwrap(),
        };
        let negotiated = NegotiatedProtocol {
            protocol_version: PROTOCOL_VERSION,
            schema_id: STORAGE_SCHEMA_VERSION,
        };
        let scope = AuthenticatedScope {
            owner_id: 11,
            tenant_id: Some(7),
        };
        let admitted = admit_request(&req, negotiated, scope, 1_000).unwrap();
        crate::semantic_executor::execute_admitted_request(database, admitted, 1_000)
    }

    #[test]
    fn conversation_get_rejects_include_messages_key_and_names_derive_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();
        exec(
            &mut db,
            "conversation.create",
            json!({"conv_id": "c1", "user_id": 11}),
            Some("create-c1"),
        )
        .unwrap();

        for bad in [
            json!({"conv_id": "c1", "user_id": 11, "include_messages": false}),
            json!({"conv_id": "c1", "user_id": 11, "include_messages": true}),
            json!({"conv_id": "c1", "user_id": 11, "include_messages": null}),
            json!({"conv_id": "c1", "user_id": 11, "include_messages": false, "derive_messages": false}),
        ] {
            let err = exec(&mut db, "conversation.get", bad.clone(), None).unwrap_err();
            assert_eq!(err.code(), "database_protocol_error", "payload={bad}");
            match &err {
                SemanticExecutionError::InvalidPayloadFence(message) => {
                    assert!(
                        message.contains("include_messages") && message.contains("derive_messages"),
                        "unexpected fence message for {bad}: {message}"
                    );
                }
                other => panic!("expected InvalidPayloadFence for {bad}, got {other:?}"),
            }
        }

        // Canonical `derive_messages: false` succeeds, and `conversation.list` keeps `include_messages`.
        let doc: Value = serde_json::from_slice(
            &exec(
                &mut db,
                "conversation.get",
                json!({"conv_id": "c1", "user_id": 11, "derive_messages": false}),
                None,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(doc["metadata"]["id"], "c1");
        assert_eq!(doc["messages"], json!([]));

        let listed: Value = serde_json::from_slice(
            &exec(
                &mut db,
                "conversation.list",
                json!({"user_id": 11, "include_messages": false, "limit": 10}),
                None,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
    }
}
