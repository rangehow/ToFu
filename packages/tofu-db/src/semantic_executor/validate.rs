use super::{map_storage_error, SemanticExecutionError};
use crate::entity::EntityKey;
use crate::generated_storage_operations::STORAGE_REGISTRY_VERSION;
use crate::generated_storage_operations::STORAGE_SCHEMA_VERSION;
use crate::generated_tofudb_ir::DESKTOP_PREFERENCE_NAMESPACE;
use crate::generated_tofudb_ir::MAX_DESKTOP_AGENT_ID_CHARACTERS;
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIrCommandEffects;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use uuid::Uuid;

const DESKTOP_PREFERENCE_KEY: &[u8] = b"preference";

pub(super) fn canonical_json(value: &Value) -> Result<Vec<u8>, SemanticExecutionError> {
    serde_json::to_vec(value).map_err(|_| {
        SemanticExecutionError::InvalidPayloadFence("value cannot be encoded as JSON".to_owned())
    })
}

/// Consume the parsed root for every generic compiler. The same Value parser
/// retains numeric, Unicode, depth and duplicate-key admission semantics;
/// transferring the root avoids cloning every nested field before compilation.
pub(super) fn payload_object(payload: &[u8]) -> Result<Map<String, Value>, SemanticExecutionError> {
    let _decode = crate::fsync_stats::StageTimer::diagnostic(
        crate::fsync_stats::STAGE_SEMANTIC_PAYLOAD_DECODE,
    );
    let value: Value = serde_json::from_slice(payload).map_err(|_| {
        SemanticExecutionError::InvalidPayloadFence("payload is not valid JSON".to_owned())
    })?;
    crate::request_profile::work(
        crate::request_profile::Work::SemanticPayloadDecodedBytes,
        payload.len() as u64,
    );
    match value {
        Value::Object(payload) => Ok(payload),
        _ => Err(SemanticExecutionError::InvalidPayloadFence(
            "payload must be a JSON object".to_owned(),
        )),
    }
}

pub(super) fn python_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Number(value)) => value.as_f64() != Some(0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
        Some(Value::Bool(true)) => true,
    }
}

pub(super) fn owner_user_id(payload: &Map<String, Value>) -> Result<u64, SemanticExecutionError> {
    payload
        .get("owner_user_id")
        .and_then(Value::as_u64)
        .filter(|owner| *owner > 0)
        .ok_or(SemanticExecutionError::InvalidPayloadFence(
            "owner_user_id must be positive".to_owned(),
        ))
}

pub(super) fn positive_identity(
    payload: &Map<String, Value>,
    field: &str,
) -> Result<u64, SemanticExecutionError> {
    payload
        .get(field)
        .and_then(Value::as_u64)
        .filter(|identity| *identity > 0)
        .ok_or(SemanticExecutionError::InvalidPayloadFence(format!(
            "{field} must be positive"
        )))
}

pub(super) fn optional_nonnegative_integer(
    payload: &Map<String, Value>,
    field: &str,
    default: u64,
) -> Result<u64, SemanticExecutionError> {
    match payload.get(field) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .ok_or(SemanticExecutionError::InvalidPayloadFence(format!(
                "{field} must be a nonnegative integer"
            ))),
    }
}

pub(super) fn lossy_nonnegative_integer(value: &Value) -> Option<u64> {
    match value {
        Value::Bool(value) => Some(u64::from(*value)),
        Value::Number(value) => value
            .as_u64()
            .or_else(|| value.as_i64().map(|number| number.max(0) as u64))
            .or_else(|| {
                value.as_f64().and_then(|number| {
                    number.is_finite().then(|| {
                        if number <= 0.0 {
                            0
                        } else if number >= u64::MAX as f64 {
                            u64::MAX
                        } else {
                            number.trunc() as u64
                        }
                    })
                })
            }),
        Value::String(value) => value.trim().parse::<i128>().ok().map(|number| {
            if number <= 0 {
                0
            } else {
                u64::try_from(number).unwrap_or(u64::MAX)
            }
        }),
        _ => None,
    }
}

pub(super) fn is_python_falsy_json(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(value) => !value,
        Value::Number(value) => value.as_f64() == Some(0.0),
        Value::String(value) => value.is_empty(),
        Value::Array(value) => value.is_empty(),
        Value::Object(value) => value.is_empty(),
    }
}

pub(super) fn agent_id(payload: &Map<String, Value>) -> Result<&str, SemanticExecutionError> {
    payload
        .get("agent_id")
        .and_then(Value::as_str)
        .filter(|agent| agent.chars().count() <= MAX_DESKTOP_AGENT_ID_CHARACTERS)
        .ok_or(SemanticExecutionError::InvalidPayloadFence(
            "agent_id is malformed".to_owned(),
        ))
}

pub(super) struct CanonicalRequest {
    pub(super) bytes: Vec<u8>,
    pub(super) digest: [u8; 32],
    pub(super) ownerless_digest: Option<[u8; 32]>,
}

struct SortedCanonicalValue<'a>(&'a Value);

impl serde::Serialize for SortedCanonicalValue<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        match self.0 {
            Value::Object(map) => {
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                if entries.len() > 1 {
                    entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
                }
                let mut state = serializer.serialize_map(Some(entries.len()))?;
                for (k, v) in entries {
                    state.serialize_entry(k, &SortedCanonicalValue(v))?;
                }
                state.end()
            }
            Value::Array(items) => {
                let mut state = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    state.serialize_element(&SortedCanonicalValue(item))?;
                }
                state.end()
            }
            other => other.serialize(serializer),
        }
    }
}

// Encode each borrowed value once with explicitly sorted object keys so the
// canonical bytes and SHA-256 digests stay invariant even when Cargo unifies
// `serde_json/preserve_order` across the workspace. Removing `user_id` is a
// byte-range omission, not a second cloned JSON tree or a second escaping pass.
pub(super) fn canonical_request(
    operation: &str,
    payload: &Map<String, Value>,
    capacity: usize,
) -> CanonicalRequest {
    let mut bytes = Vec::with_capacity(capacity);
    bytes.extend_from_slice(b"{\"operation\":");
    serde_json::to_writer(&mut bytes, operation).expect("JSON strings always encode");
    bytes.extend_from_slice(b",\"payload\":{");
    let mut entries: Vec<(&String, &Value)> = payload.iter().collect();
    if entries.len() > 1 {
        entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    }
    let mut owner_range = None;
    for (index, (key, value)) in entries.iter().enumerate() {
        let start = bytes.len();
        if index > 0 {
            bytes.push(b',');
        }
        serde_json::to_writer(&mut bytes, *key).expect("JSON keys always encode");
        bytes.push(b':');
        serde_json::to_writer(&mut bytes, &SortedCanonicalValue(value))
            .expect("JSON values always encode");
        if key.as_str() == "user_id" {
            // For the first member omit its trailing comma, otherwise its
            // leading comma. A sole member leaves the empty object intact.
            let end = bytes.len() + usize::from(index == 0 && entries.len() > 1);
            owner_range = Some(start..end);
        }
    }
    bytes.extend_from_slice(b"}}");
    let digest = Sha256::digest(&bytes).into();
    let ownerless_digest = owner_range.map(|range| {
        let mut hasher = Sha256::new();
        hasher.update(&bytes[..range.start]);
        hasher.update(&bytes[range.end..]);
        hasher.finalize().into()
    });
    CanonicalRequest {
        bytes,
        digest,
        ownerless_digest,
    }
}

pub(super) fn request_digest(operation: &str, payload: &Map<String, Value>) -> [u8; 32] {
    canonical_request(operation, payload, 0).digest
}

fn correlation_request_id(correlation_id: &[u8; 16]) -> String {
    let mut encoded = String::with_capacity(32);
    for byte in correlation_id {
        use std::fmt::Write as _;
        write!(&mut encoded, "{byte:02x}").expect("writing to String cannot fail");
    }
    encoded
}

pub(super) fn command_effects(
    admitted: AdmittedRequest<'_>,
    payload: &Map<String, Value>,
    now_unix_ms: u64,
) -> Result<TransactionIrCommandEffects, SemanticExecutionError> {
    let canonical = canonical_request(
        admitted.operation.name,
        payload,
        admitted
            .request
            .payload
            .len()
            .saturating_add(admitted.operation.name.len() + 32),
    );
    command_effects_from_canonical(admitted, payload, now_unix_ms, canonical, None)
}

pub(super) fn command_effects_with_outbox(
    admitted: AdmittedRequest<'_>,
    payload: &Map<String, Value>,
    now_unix_ms: u64,
    outbox_payload: Vec<u8>,
) -> Result<TransactionIrCommandEffects, SemanticExecutionError> {
    let canonical = canonical_request(
        admitted.operation.name,
        payload,
        admitted
            .request
            .payload
            .len()
            .saturating_add(admitted.operation.name.len() + 32),
    );
    command_effects_from_canonical(
        admitted,
        payload,
        now_unix_ms,
        canonical,
        Some(outbox_payload),
    )
}

pub(super) fn command_effects_from_canonical(
    admitted: AdmittedRequest<'_>,
    payload: &Map<String, Value>,
    now_unix_ms: u64,
    canonical: CanonicalRequest,
    outbox_override: Option<Vec<u8>>,
) -> Result<TransactionIrCommandEffects, SemanticExecutionError> {
    let command_id =
        admitted
            .request
            .command_id
            .clone()
            .ok_or(SemanticExecutionError::InvalidPayloadFence(
                "command_id is required".to_owned(),
            ))?;
    // Historical v1 receipts may omit the session-injected owner. Accept
    // their alternate digest only for the authenticated owner, never on store.
    let owner_bound =
        payload.get("user_id").and_then(Value::as_u64) == Some(admitted.request.owner_id);
    Ok(TransactionIrCommandEffects {
        legacy_receipt_owner_bound: owner_bound,
        command_id,
        request_digest: canonical.digest,
        alternate_request_digest: if owner_bound {
            canonical.ownerless_digest
        } else {
            None
        },
        request_id: correlation_request_id(&admitted.request.correlation_id),
        schema_version: STORAGE_SCHEMA_VERSION,
        registry_version: STORAGE_REGISTRY_VERSION,
        committed_at_ms: now_unix_ms,
        outbox_payload: outbox_override.unwrap_or(canonical.bytes),
        store_receipt: admitted.operation.receipt_required
            || admitted
                .operation
                .receipt_when_true
                .is_some_and(|field| payload.get(field) == Some(&Value::Bool(true))),
    })
}

pub(super) fn missing_preference() -> Value {
    json!({"present": false, "agent_id": "", "updated_at_ms": 0})
}

pub(super) fn present_preference(agent_id: &str, now_unix_ms: u64) -> Value {
    json!({"present": true, "agent_id": agent_id, "updated_at_ms": now_unix_ms})
}

pub(super) fn preference_key(
    tenant_id: u64,
    owner_user_id: u64,
) -> Result<EntityKey, SemanticExecutionError> {
    EntityKey::new(
        tenant_id,
        owner_user_id,
        DESKTOP_PREFERENCE_NAMESPACE,
        DESKTOP_PREFERENCE_KEY,
    )
    .map_err(map_storage_error)
}

pub(super) fn required_text<'a>(
    payload: &'a Map<String, Value>,
    field: &str,
    maximum_characters: usize,
) -> Result<&'a str, SemanticExecutionError> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.chars().count() <= maximum_characters)
        .ok_or(SemanticExecutionError::InvalidPayloadFence(format!(
            "{field} is required"
        )))
}

pub(super) fn legacy_text_field(
    payload: &Map<String, Value>,
    field: &str,
    fallback: &str,
    maximum_characters: usize,
) -> Result<String, SemanticExecutionError> {
    let value = match payload.get(field) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => fallback.to_owned(),
        Some(Value::String(value)) if value.is_empty() => fallback.to_owned(),
        Some(Value::Array(value)) if value.is_empty() => fallback.to_owned(),
        Some(Value::Object(value)) if value.is_empty() => fallback.to_owned(),
        Some(Value::Number(value)) if value.as_f64() == Some(0.0) => fallback.to_owned(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(value) => serde_json::to_string(value).map_err(|_| {
            SemanticExecutionError::InvalidPayloadFence(format!("{field} cannot be encoded"))
        })?,
    };
    Ok(value.chars().take(maximum_characters).collect())
}

pub(super) fn deterministic_branch_lane_id(
    admitted: AdmittedRequest<'_>,
    conversation_id: &str,
    parent_turn_id: &str,
) -> Result<String, SemanticExecutionError> {
    let command_id = admitted.request.command_id.as_deref().ok_or(
        SemanticExecutionError::InvalidPayloadFence("command_id is required".to_owned()),
    )?;
    let mut hasher = Sha256::new();
    hasher.update(b"tofu-db.branch-lane.v1\0");
    hasher.update(
        admitted
            .request
            .tenant_id
            .ok_or(SemanticExecutionError::InvalidPayloadFence(
                "tenant_id is required".to_owned(),
            ))?
            .to_le_bytes(),
    );
    hasher.update(admitted.request.owner_id.to_le_bytes());
    hasher.update(conversation_id.as_bytes());
    hasher.update([0]);
    hasher.update(parent_turn_id.as_bytes());
    hasher.update([0]);
    hasher.update(command_id.as_bytes());
    let digest = hasher.finalize();
    let mut bytes: [u8; 16] = digest[..16]
        .try_into()
        .expect("SHA-256 is at least 16 bytes");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!("lane_{}", Uuid::from_bytes(bytes)))
}

pub(super) fn deterministic_attempt_id(
    admitted: AdmittedRequest<'_>,
    conversation_id: &str,
    turn_id: &str,
    command_id: &str,
) -> Result<String, SemanticExecutionError> {
    let mut hasher = Sha256::new();
    hasher.update(b"tofu-db.turn-attempt.v1\0");
    hasher.update(
        admitted
            .request
            .tenant_id
            .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?
            .to_le_bytes(),
    );
    hasher.update(admitted.request.owner_id.to_le_bytes());
    for component in [conversation_id, turn_id, command_id] {
        hasher.update(component.as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    let mut bytes: [u8; 16] = digest[..16]
        .try_into()
        .expect("SHA-256 is at least 16 bytes");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(Uuid::from_bytes(bytes).to_string())
}

pub(super) fn conversation_clone_identity_seed(
    admitted: &AdmittedRequest<'_>,
    source_conversation_id: &str,
    destination_conversation_id: &str,
) -> Result<[u8; 32], SemanticExecutionError> {
    let command_id = admitted.request.command_id.as_deref().ok_or(
        SemanticExecutionError::InvalidPayloadFence("command_id is required".to_owned()),
    )?;
    let mut hasher = Sha256::new();
    hasher.update(b"tofu-db.conversation-clone-seed.v1\0");
    hasher.update(
        admitted
            .request
            .tenant_id
            .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?
            .to_le_bytes(),
    );
    hasher.update(admitted.request.owner_id.to_le_bytes());
    hasher.update(source_conversation_id.as_bytes());
    hasher.update([0]);
    hasher.update(destination_conversation_id.as_bytes());
    hasher.update([0]);
    hasher.update(command_id.as_bytes());
    Ok(hasher.finalize().into())
}

pub(super) fn normalized_turn_projection(mut projection: Map<String, Value>) -> Map<String, Value> {
    for key in [
        "turnId",
        "attemptId",
        "_turnId",
        "_attemptId",
        "_msgId",
        "_taskId",
        "activeTaskId",
        "role",
        "_turnActor",
        "_turnKind",
        "_turnLaneId",
        "_turnStatus",
        "_turnSettlement",
        "_projectionRevision",
        "_commandPending",
        "branches",
    ] {
        projection.remove(key);
    }
    if !projection.contains_key("providerId") {
        if let Some(provider_id) = projection.remove("provider_id") {
            projection.insert("providerId".to_owned(), provider_id);
        }
    } else {
        projection.remove("provider_id");
    }
    if !projection.contains_key("content") {
        let content = projection
            .remove("text")
            .unwrap_or_else(|| Value::String(String::new()));
        projection.insert(
            "content".to_owned(),
            if content.is_null() {
                Value::String(String::new())
            } else {
                content
            },
        );
    } else {
        projection.remove("text");
    }
    crate::turn::fold_projection_initiator(&mut projection);
    tofu_contracts::turn_steer::normalize_projection_wire_hygiene(&mut projection);
    projection
}

/// The exact same normalization as [`normalized_turn_projection`], but over
/// top-level raw JSON fields: large projection values (e.g. a 256 KiB
/// tool-result string) are never unescaped, cloned, or re-escaped at
/// admission — `RawValue` keeps the producer's verbatim bytes and the
/// canonical re-encode copies the slice (2026-09-19 turn_append_large
/// decomposition: escaped-string processing cost 277µs → 4,992µs per op
/// before this path existed). Key order is unchanged because both paths use
/// the same `Map` implementation.
pub(super) fn normalized_turn_projection_raw(
    mut projection: std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>,
) -> std::collections::BTreeMap<String, Box<serde_json::value::RawValue>> {
    for key in [
        "turnId",
        "attemptId",
        "_turnId",
        "_attemptId",
        "_msgId",
        "_taskId",
        "activeTaskId",
        "role",
        "_turnActor",
        "_turnKind",
        "_turnLaneId",
        "_turnStatus",
        "_turnSettlement",
        "_projectionRevision",
        "_commandPending",
        "branches",
    ] {
        projection.remove(key);
    }
    if !projection.contains_key("providerId") {
        if let Some(provider_id) = projection.remove("provider_id") {
            projection.insert("providerId".to_owned(), provider_id);
        }
    } else {
        projection.remove("provider_id");
    }
    if !projection.contains_key("content") {
        let empty_string = || {
            serde_json::from_str::<Box<serde_json::value::RawValue>>("\"\"")
                .expect("a static empty JSON string is a valid raw value")
        };
        let content = match projection.remove("text") {
            None => empty_string(),
            Some(text) if text.get() == "null" => empty_string(),
            Some(text) => text,
        };
        projection.insert("content".to_owned(), content);
    } else {
        projection.remove("text");
    }
    projection.remove("_steerFallback");
    projection.remove("input_actor");
    projection.remove("_requeuedFromSteer");
    if let Some(raw_author) = projection.remove("author") {
        if !projection.contains_key("origin") {
            if let Ok(Value::Object(author)) = serde_json::from_str::<Value>(raw_author.get()) {
                if let Some(Value::Object(mut origin)) = author.get("origin").cloned() {
                    tofu_contracts::turn_steer::normalize_origin_object(&mut origin);
                    if let Ok(encoded) = serde_json::to_string(&Value::Object(origin)) {
                        if let Ok(raw) = serde_json::value::RawValue::from_string(encoded) {
                            projection.insert("origin".to_owned(), raw);
                        }
                    }
                }
            }
        }
    }
    if projection.contains_key("initiator") {
        let mut origin_subset = Map::new();
        for key in [
            "initiator",
            "origin",
            "_initiator",
            "_peerMessage",
            "_peerHuman",
            "_fromConv",
            "_brainDispatch",
            "_brainEpic",
            "_isVirtualUser",
            "_autopilotRunId",
            "_proactive",
            "_proactiveTaskId",
            "_timer",
            "_swarmAutoContinue",
            "_boardTaskId",
            "boardTaskId",
        ] {
            if let Some(raw) = projection.get(key) {
                if let Ok(parsed) = serde_json::from_str::<Value>(raw.get()) {
                    origin_subset.insert(key.to_owned(), parsed);
                }
            }
        }
        crate::turn::fold_projection_initiator(&mut origin_subset);
        projection.remove("initiator");
        match origin_subset.remove("origin") {
            Some(origin) => {
                if let Ok(encoded) = serde_json::to_string(&origin) {
                    if let Ok(raw) = serde_json::value::RawValue::from_string(encoded) {
                        projection.insert("origin".to_owned(), raw);
                    }
                }
            }
            None => {
                projection.remove("origin");
            }
        }
    }
    projection
}

/// The append_settled admission carries two megabyte-class JSON documents
/// (`projection`, `settlement`) as nested objects. Splitting the payload
/// into a raw top-level map avoids unescaping/cloning/re-escaping them (see
/// `normalized_turn_projection_raw`); the typed map rebuilt for the
/// remaining small fields keeps their exact validation below. The intact
/// raw map ALSO feeds the receipt canonical bytes (`canonical_request_raw`)
/// so the request digest/outbox still covers the full payload.
pub(super) struct AppendSettledRawFields {
    pub(super) fields: Map<String, Value>,
    pub(super) raw: std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>,
}

pub(super) fn split_append_settled_payload(
    payload: &[u8],
) -> Result<AppendSettledRawFields, SemanticExecutionError> {
    let raw: std::collections::BTreeMap<String, Box<serde_json::value::RawValue>> =
        serde_json::from_slice(payload).map_err(|_| {
            SemanticExecutionError::InvalidPayloadFence(
                "turn.append_settled payload is not valid JSON".to_owned(),
            )
        })?;
    let mut fields = Map::with_capacity(raw.len());
    for (key, value) in &raw {
        if key == "projection" || key == "settlement" {
            continue;
        }
        fields.insert(
            key.clone(),
            serde_json::from_str(value.get()).map_err(|_| {
                SemanticExecutionError::InvalidPayloadFence(
                    "turn.append_settled payload field is malformed".to_owned(),
                )
            })?,
        );
    }
    Ok(AppendSettledRawFields { fields, raw })
}

/// The exact byte shape of [`canonical_request`], but over the raw top-level
/// map: values are written as their verbatim slices instead of a
/// parse-then-re-encode round trip. For the compact producers the wire
/// client emits (`json.dumps(separators=(",", ":"), ensure_ascii=False)`),
/// the bytes — and therefore the receipt digest and outbox payload — are
/// identical to the typed path; any non-canonical producer spelling stays
/// self-consistent under replay and diverges only as a fail-closed
/// receipt conflict.
pub(super) fn canonical_request_raw(
    operation: &str,
    payload: &std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>,
    capacity: usize,
) -> CanonicalRequest {
    let mut bytes = Vec::with_capacity(capacity);
    bytes.extend_from_slice(b"{\"operation\":");
    serde_json::to_writer(&mut bytes, operation).expect("JSON strings always encode");
    bytes.extend_from_slice(b",\"payload\":{");
    let mut owner_range = None;
    for (index, (key, value)) in payload.iter().enumerate() {
        let start = bytes.len();
        if index > 0 {
            bytes.push(b',');
        }
        serde_json::to_writer(&mut bytes, key).expect("JSON keys always encode");
        bytes.push(b':');
        bytes.extend_from_slice(value.get().as_bytes());
        if key == "user_id" {
            // For the first member omit its trailing comma, otherwise its
            // leading comma. A sole member leaves the empty object intact.
            let end = bytes.len() + usize::from(index == 0 && payload.len() > 1);
            owner_range = Some(start..end);
        }
    }
    bytes.extend_from_slice(b"}}");
    let digest = Sha256::digest(&bytes).into();
    let ownerless_digest = owner_range.map(|range| {
        let mut hasher = Sha256::new();
        hasher.update(&bytes[..range.start]);
        hasher.update(&bytes[range.end..]);
        hasher.finalize().into()
    });
    CanonicalRequest {
        bytes,
        digest,
        ownerless_digest,
    }
}
