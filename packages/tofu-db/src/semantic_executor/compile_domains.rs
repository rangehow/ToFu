use super::{
    canonical_json, command_effects, command_effects_with_outbox, compile_event_item,
    integrity_failure, is_python_falsy_json, map_storage_error, optional_nonnegative_integer,
    owner_user_id, payload_object, positive_identity, python_truthy, request_digest, required_text,
    SemanticExecutionError,
};
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::MAX_DESKTOP_AGENT_ID_CHARACTERS;
use crate::generated_tofudb_ir::MAX_LEGACY_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_MODEL_ROUTING_CIPHERTEXT_CHARACTERS;
use crate::generated_tofudb_ir::MAX_MODEL_ROUTING_KEY_HINT_CHARACTERS;
use crate::generated_tofudb_ir::MAX_MODEL_ROUTING_SECRET_REFERENCE_CHARACTERS;
use crate::generated_tofudb_ir::MAX_MODEL_ROUTING_TIMESTAMP_SECONDS;
use crate::generated_tofudb_ir::MAX_RECENT_PROJECT_PATH_CHARACTERS;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_CACHE_BASELINE_BYTES;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_CACHE_FACT;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_COST_EXPERIMENT_ROWS;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_COST_EXPERIMENT_SCAN_ROWS;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_RECOVERY_ROWS;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_RECOVERY_SCAN_ROWS;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_SUMMARY_ROWS;
use crate::generated_tofudb_ir::MAX_TASK_RESULT_SUMMARY_SCAN_ROWS;
use crate::generated_tofudb_ir::MAX_TENANT_USER_LIST_ROWS;
use crate::generated_tofudb_ir::MAX_TENANT_USER_LIST_SCAN_ROWS;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_CLAIM_KINDS;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_CLOCK_MILLISECONDS;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_ERROR_BYTES;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_FUTURE_CLOCK_SKEW_MILLISECONDS;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_PAYLOAD_BYTES;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_PRIORITY;
use crate::generated_tofudb_ir::RECORD_DOCUMENT_NAMESPACE;
use crate::generated_tofudb_ir::TASK_RESULT_CACHE_SETTINGS_CONTRACT;
use crate::generated_tofudb_ir::TASK_RESULT_CHECKPOINT_GUARD_CONTRACT;
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use base64::Engine as _;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;

fn artifact_optional_text(
    payload: &Map<String, Value>,
    field: &str,
    maximum_characters: usize,
) -> Result<String, SemanticExecutionError> {
    match payload.get(field) {
        None => Ok(String::new()),
        Some(Value::String(value)) if value.chars().count() <= maximum_characters => {
            Ok(value.clone())
        }
        _ => Err(SemanticExecutionError::InvalidPayload),
    }
}

fn artifact_bool(
    payload: &Map<String, Value>,
    field: &str,
    default: bool,
) -> Result<bool, SemanticExecutionError> {
    match payload.get(field) {
        None => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(SemanticExecutionError::InvalidPayload),
    }
}

pub(super) fn compile_artifact(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let artifact_id = || required_text(&payload, "artifact_id", 256).map(str::to_owned);
    let (steps, result) = match admitted.operation.name {
        "artifact.create" => {
            let source_ref = payload
                .get("source_ref")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let meta = payload.get("meta").cloned().unwrap_or_else(|| json!({}));
            if !source_ref.is_object() || !meta.is_object() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let content = artifact_optional_text(&payload, "content", usize::MAX)?;
            (
                vec![TransactionIrStep::ArtifactCreate {
                    request: crate::artifact::CreateRequest {
                        artifact_id: artifact_id()?,
                        conv_id: required_text(&payload, "conv_id", 512)?.to_owned(),
                        task_id: artifact_optional_text(&payload, "task_id", 512)?,
                        msg_id: artifact_optional_text(&payload, "msg_id", 512)?,
                        source: required_text(&payload, "source", 256)?.to_owned(),
                        source_ref,
                        format: required_text(&payload, "format", 32)?.to_owned(),
                        title: artifact_optional_text(&payload, "title", 300)?
                            .trim()
                            .to_owned(),
                        content,
                        parent_id: artifact_optional_text(&payload, "parent_id", 256)?,
                        meta,
                        created_at: payload
                            .get("created_at")
                            .and_then(Value::as_u64)
                            .ok_or(SemanticExecutionError::InvalidPayload)?,
                    },
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "artifact.get" => (
            vec![TransactionIrStep::ArtifactGet {
                artifact_id: artifact_id()?,
                include_content: artifact_bool(&payload, "include_content", false)?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "artifact.list" => (
            vec![TransactionIrStep::ArtifactList {
                conversation_id: required_text(&payload, "conv_id", 512)?.to_owned(),
                include_deleted: artifact_bool(&payload, "include_deleted", false)?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        "artifact.delete" => (
            vec![TransactionIrStep::ArtifactDelete {
                artifact_id: artifact_id()?,
                deleted_at_ms: positive_identity(&payload, "deleted_at")?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        "artifact.versions" => (
            vec![TransactionIrStep::ArtifactVersions {
                artifact_id: artifact_id()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        "artifact.library" => (
            vec![TransactionIrStep::ArtifactLibrary {
                limit: usize::try_from(optional_nonnegative_integer(&payload, "limit", 50)?)
                    .ok()
                    .filter(|limit| (1..=200).contains(limit))
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        "artifact.pin" => (
            vec![TransactionIrStep::ArtifactPin {
                artifact_id: artifact_id()?,
                pinned: payload
                    .get("pinned")
                    .and_then(Value::as_bool)
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        "tool_result_artifact.put" => {
            let owner = positive_identity(&payload, "user_id")?;
            if owner != admitted.request.owner_id {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            let content = artifact_optional_text(
                &payload,
                "content",
                crate::generated_tofudb_ir::MAX_TOOL_RESULT_ARTIFACT_BYTES,
            )?;
            if content.len() > crate::generated_tofudb_ir::MAX_TOOL_RESULT_ARTIFACT_BYTES {
                return Err(crate::resource_exhaustion::semantic_bound(
                    "tool result artifact content exceeds its byte bound",
                ));
            }
            (
                vec![TransactionIrStep::ToolResultArtifactPut {
                    content,
                    media_type: artifact_optional_text(&payload, "media_type", 128)?
                        .trim()
                        .to_owned(),
                    created_at_ms: positive_identity(&payload, "created_at_ms")?,
                    expires_at_ms: positive_identity(&payload, "expires_at_ms")?,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "tool_result_artifact.prune" => (
            vec![TransactionIrStep::ToolResultArtifactPrune {
                now_ms: positive_identity(&payload, "now_ms")?,
                limit: usize::try_from(optional_nonnegative_integer(&payload, "limit", 1_000)?)
                    .ok()
                    .filter(|limit| {
                        (1..=crate::generated_tofudb_ir::MAX_TOOL_RESULT_PRUNE_ROWS).contains(limit)
                    })
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        "tool_result_artifact.read" | "tool_result_artifact.search" => {
            let owner = positive_identity(&payload, "user_id")?;
            if owner != admitted.request.owner_id {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            let artifact_ref = required_text(&payload, "artifact_ref", 96)?.to_owned();
            let now_ms = positive_identity(&payload, "now_ms")?;
            let selector = match payload.get("selector") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(value)) => value.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            if admitted.operation.name.ends_with(".read") {
                let offset = payload
                    .get("cursor")
                    .or_else(|| payload.get("offset"))
                    .cloned()
                    .unwrap_or(json!(0));
                let limit = usize::try_from(optional_nonnegative_integer(&payload, "limit", 8192)?)
                    .ok()
                    .filter(|limit| (1..=64 * 1024).contains(limit))
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                (
                    vec![TransactionIrStep::ToolResultArtifactRead {
                        artifact_ref,
                        now_ms,
                        offset,
                        selector,
                        limit,
                        slot: 0,
                    }],
                    TransactionIrResult::SlotOrLiteral {
                        slot: 0,
                        missing: b"null".to_vec(),
                    },
                )
            } else {
                let cursor = payload.get("cursor").cloned().unwrap_or(json!(0));
                let limit = usize::try_from(optional_nonnegative_integer(&payload, "limit", 8)?)
                    .ok()
                    .filter(|limit| (1..=20).contains(limit))
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                (
                    vec![TransactionIrStep::ToolResultArtifactSearch {
                        artifact_ref,
                        query: required_text(&payload, "query", 200)?.to_owned(),
                        now_ms,
                        cursor,
                        selector,
                        limit,
                        slot: 0,
                    }],
                    TransactionIrResult::SlotOrLiteral {
                        slot: 0,
                        missing: b"null".to_vec(),
                    },
                )
            }
        }
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    let effects = if admitted.operation.kind.mutates_state() {
        let effects = if matches!(
            admitted.operation.name,
            "artifact.create" | "tool_result_artifact.put"
        ) {
            let content = payload
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut replay_payload = payload.clone();
            replay_payload.remove("content");
            replay_payload.insert(
                "content_sha256".to_owned(),
                Value::String(format!("{:x}", Sha256::digest(content.as_bytes()))),
            );
            replay_payload.insert("size_bytes".to_owned(), json!(content.len()));
            let outbox_payload = canonical_json(&json!({
                "operation": admitted.operation.name,
                "payload": replay_payload,
                "contentAuthority": "owner-bound-artifact-blob"
            }))?;
            command_effects_with_outbox(admitted, &payload, now_unix_ms, outbox_payload)?
        } else {
            command_effects(admitted, &payload, now_unix_ms)?
        };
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
        command_effects: effects,
    })
}

pub(super) fn compile_receipt_prune(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let user_id = positive_identity(&payload, "user_id")?;
    let committed_before_ms = payload
        .get("created_before_ms")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0 && *value <= MAX_WORKER_JOB_CLOCK_MILLISECONDS)
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    let max_rows = usize::try_from(optional_nonnegative_integer(&payload, "limit", 1_000)?)
        .ok()
        .filter(|value| (1..=20_000).contains(value))
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    Ok(TransactionIr {
        tenant_id,
        owner_user_id: user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::CommandReceiptPrune {
            committed_before_ms,
            max_rows,
            slot: 0,
        }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: br#"{"deleted":0,"has_more":false}"#.to_vec(),
        },
        command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
    })
}

fn optional_expected_version(
    payload: &Map<String, Value>,
) -> Result<Option<u64>, SemanticExecutionError> {
    match payload.get("expected_version") {
        None => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .map(Some)
            .ok_or(SemanticExecutionError::InvalidPayload),
        _ => Err(SemanticExecutionError::InvalidPayload),
    }
}

pub(super) fn record_composite_key(
    namespace: &str,
    key: &str,
) -> Result<Vec<u8>, SemanticExecutionError> {
    crate::versioned_document::record_composite_key(namespace, key).map_err(map_storage_error)
}

pub(super) fn record_key(
    tenant_id: u64,
    owner_user_id: u64,
    namespace: &str,
    key: &str,
) -> Result<EntityKey, SemanticExecutionError> {
    crate::versioned_document::record_key(tenant_id, owner_user_id, namespace, key)
        .map_err(map_storage_error)
}

fn compile_device_policy_commit(
    admitted: AdmittedRequest<'_>,
    payload: &Map<String, Value>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let invalid = SemanticExecutionError::InvalidPayload;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = admitted.request.owner_id;
    let owner = payload
        .get("owner")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid.clone())?;
    let value = payload
        .get("value")
        .filter(|v| v["owner"].as_u64() == Some(owner))
        .ok_or_else(|| invalid.clone())?;
    let expected = optional_expected_version(payload)?.ok_or_else(|| invalid.clone())?;
    let nodes = payload
        .get("nodes")
        .and_then(Value::as_array)
        .filter(|v| (1..=2).contains(&v.len()))
        .ok_or_else(|| invalid.clone())?;
    let check_only = payload
        .get("check_only")
        .and_then(Value::as_bool)
        .ok_or_else(|| invalid.clone())?;
    let mut steps = Vec::new();
    let mut seen = Vec::new();
    let namespace = "desktop.node.v1";
    for node in nodes {
        let node = node.as_object().ok_or_else(|| invalid.clone())?;
        let id = required_text(node, "id", 128)?;
        if seen.contains(&id) {
            return Err(invalid);
        }
        seen.push(id);
        let logical_key = format!("{owner}:{id}");
        let key = record_key(tenant_id, owner_user_id, namespace, &logical_key)?;
        let version = node
            .get("version")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid.clone())?;
        let credential = match node.get("credential") {
            Some(Value::String(value)) => Some(value.clone()),
            Some(Value::Null) => None,
            _ => return Err(invalid),
        };
        let active = node
            .get("active")
            .and_then(Value::as_bool)
            .ok_or_else(|| invalid.clone())?;
        let next = node.get("next");
        let metadata_state = if check_only {
            if let Some(next) = next {
                let state = if active { "active" } else { "pending" };
                if version == 0
                    || next["state"].as_str() != Some(state)
                    || (active
                        && (credential.is_none()
                            || next["credentialId"].as_str() != credential.as_deref()))
                {
                    return Err(invalid);
                }
                Some(state)
            } else {
                None
            }
        } else {
            None
        };
        steps.push(TransactionIrStep::DeviceNodeWitness {
            key: key.clone(),
            logical_key: logical_key.clone(),
            owner,
            node_id: Some(id.to_owned()),
            version,
            credential,
            state: metadata_state.or(active.then_some("active")),
            slot: steps.len() + 1,
        });
        if let Some(next) = next {
            if version == 0 && next.is_null() {
                return Err(invalid);
            }
            steps.push(if next.is_null() {
                TransactionIrStep::VersionedDocumentDelete {
                    key,
                    namespace: namespace.to_owned(),
                    logical_key,
                    expected_version: Some(version),
                    expected_value_json: None,
                    slot: steps.len() + 1,
                }
            } else {
                if next["owner"].as_u64() != Some(owner) || next["nodeId"].as_str() != Some(id) {
                    return Err(invalid);
                }
                TransactionIrStep::VersionedDocumentPut {
                    key,
                    namespace: namespace.to_owned(),
                    logical_key,
                    value_json: canonical_json(next)?,
                    expected_version: Some(version),
                    updated_at_ms: now_unix_ms,
                    slot: steps.len() + 1,
                }
            });
        }
    }
    let namespace = "desktop.device_policy.v1";
    let logical_key = owner.to_string();
    let key = record_key(tenant_id, owner_user_id, namespace, &logical_key)?;
    steps.push(if check_only {
        TransactionIrStep::DeviceNodeWitness {
            key,
            logical_key,
            owner,
            node_id: None,
            version: expected,
            credential: None,
            state: None,
            slot: 0,
        }
    } else {
        TransactionIrStep::VersionedDocumentPut {
            key,
            namespace: namespace.to_owned(),
            logical_key,
            value_json: canonical_json(value)?,
            expected_version: Some(expected),
            updated_at_ms: now_unix_ms,
            slot: 0,
        }
    });
    Ok(TransactionIr {
        tenant_id,
        owner_user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: Vec::new(),
        },
        command_effects: Some(command_effects(admitted, payload, now_unix_ms)?),
    })
}

fn compile_channel_approval_records(
    payload: &Map<String, Value>,
    tenant_id: u64,
    owner: u64,
    now_ms: u64,
) -> Result<(Vec<TransactionIrStep>, TransactionIrResult), SemanticExecutionError> {
    let invalid = SemanticExecutionError::InvalidPayload;
    if payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload
            .keys()
            .any(|key| !matches!(key.as_str(), "namespace" | "user_id" | "channels_approval"))
    {
        return Err(invalid);
    }
    let approval = payload["channels_approval"]
        .as_object()
        .ok_or_else(|| invalid.clone())?;
    let item_id = required_text(approval, "item_id", 512)?;
    if item_id.contains('/') {
        return Err(invalid);
    }
    let item = approval
        .get("item")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid.clone())?;
    let thread = approval
        .get("thread")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid.clone())?;
    let thread_id = required_text(item, "thread", 512)?;
    let number = |key| {
        approval
            .get(key)
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid.clone())
    };
    let previous = number("previous_queue_seq")?;
    let item_version = number("item_version")?;
    let position = item
        .get("queueSeq")
        .and_then(Value::as_u64)
        .filter(|value| *value > previous)
        .ok_or_else(|| invalid.clone())?;
    if item_version == 0
        || item.get("id").and_then(Value::as_str) != Some(item_id)
        || item.get("state").and_then(Value::as_str) != Some("queued")
        || thread.get("key").and_then(Value::as_str) != Some(thread_id)
        || thread.get("outboxSeq").and_then(Value::as_u64) != Some(position)
    {
        return Err(invalid);
    }
    let namespace = "channels.v1";
    let base = format!("u{owner}");
    let index_key = |sequence| format!("{base}/outbox-active/{thread_id}/{sequence:020}-{item_id}");
    let put = |logical_key: String, value: Value, version, slot| {
        let key = record_key(tenant_id, owner, namespace, &logical_key)?;
        Ok(TransactionIrStep::VersionedDocumentPut {
            key,
            namespace: namespace.into(),
            logical_key,
            value_json: canonical_json(&value)?,
            expected_version: Some(version),
            updated_at_ms: now_ms,
            slot,
        })
    };
    let old_key = index_key(previous);
    Ok((
        vec![
            put(
                format!("{base}/thread/{thread_id}"),
                Value::Object(thread.clone()),
                number("thread_version")?,
                0,
            )?,
            put(
                format!("{base}/outbox/{item_id}"),
                Value::Object(item.clone()),
                item_version,
                1,
            )?,
            put(index_key(position), json!({"itemId":item_id}), 0, 2)?,
            TransactionIrStep::VersionedDocumentDelete {
                key: record_key(tenant_id, owner, namespace, &old_key)?,
                namespace: namespace.into(),
                logical_key: old_key,
                expected_version: None,
                expected_value_json: None,
                slot: 3,
            },
        ],
        TransactionIrResult::SlotOrLiteral {
            slot: 1,
            missing: Vec::new(),
        },
    ))
}

struct ResearchResumeIndex {
    logical_key: String,
    summary: Value,
    index_version: u64,
    record_version: u64,
    budget_key: String,
    discovery: Option<(
        String,
        tofu_contracts::research_discovery::PublicationEvidence,
    )>,
}

fn research_resume_index(
    payload: &Map<String, Value>,
    namespace: &str,
    owner: u64,
) -> Result<Option<ResearchResumeIndex>, SemanticExecutionError> {
    let Some(index_version) = payload.get("research_resume_index_version") else {
        return Ok(None);
    };
    let record = payload
        .get("value")
        .and_then(Value::as_object)
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    let task = required_text(record, "task_id", 160)?;
    let protocol = payload.get("expected_version").and_then(Value::as_str);
    let budgeted = protocol == Some(tofu_contracts::research_discovery::publication_protocol());
    let expected_protocol = if budgeted && payload.contains_key("publication_pair") {
        tofu_contracts::research_discovery::publication_protocol()
    } else if payload.contains_key("publication_pair") {
        tofu_contracts::research_discovery::legacy_publication_protocol()
    } else {
        tofu_contracts::research_discovery::acknowledged_publication_protocol()
    };
    let created_at = record
        .get("created_at")
        .and_then(Value::as_u64)
        .and_then(|value| 9_999_999_999_999u64.checked_sub(value))
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    let key = required_text(payload, "key", 512)?;
    if namespace != "research.runs.v1"
        || key != format!("{owner}:{task}")
        || payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || !task
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        || !matches!(
            record.get("status").and_then(Value::as_str),
            Some("done" | "degraded")
        )
        || record.get("published_resume_v1") != Some(&Value::Bool(true))
        || protocol != Some(expected_protocol)
    {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    let mut summary = Map::new();
    for field in [
        "schema_version",
        "task_id",
        "direction",
        "lang",
        "status",
        "created_at",
        "updated_at",
        "research_progress",
    ] {
        summary.insert(
            field.to_owned(),
            record.get(field).cloned().unwrap_or(Value::Null),
        );
    }
    let index_version = index_version
        .as_u64()
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    let record_version = payload
        .get("research_resume_record_version")
        .and_then(Value::as_u64)
        .filter(|version| *version > 0)
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    let discovery = if budgeted {
        let evidence = tofu_contracts::research_discovery::PublicationEvidence::from_terminal(
            &payload["value"],
            crate::research::discovery_publication::hash,
        )
        .ok_or(SemanticExecutionError::InvalidPayload)?;
        Some((task.to_owned(), evidence))
    } else {
        None
    };
    Ok(Some(ResearchResumeIndex {
        logical_key: format!("{owner}:{created_at:013}:{task}"),
        summary: Value::Object(summary),
        index_version,
        record_version,
        budget_key: format!("{owner}:{:x}", Sha256::digest(task.as_bytes())),
        discovery,
    }))
}

pub(super) fn compile_record(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    if payload.contains_key(tofu_contracts::coordinator_deadline::RECOVERY) {
        if admitted.operation.name != "record.put" {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let request = tofu_contracts::coordinator_deadline::Recovery::from_payload(&payload)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        if request.user_id != admitted.request.owner_id {
            return Err(SemanticExecutionError::AuthorityScopeMismatch);
        }
        return Ok(TransactionIr {
            tenant_id: admitted
                .request
                .tenant_id
                .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
            owner_user_id: request.user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::RecoverCoordinatorDeadline {
                request,
                updated_at_ms: now_unix_ms.max(1),
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if payload.contains_key(tofu_contracts::coordinator_deadline::DELIVERY) {
        if admitted.operation.name != "record.put" {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let delivery = tofu_contracts::coordinator_deadline::Delivery::from_payload(&payload)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        if delivery.user_id != admitted.request.owner_id {
            return Err(SemanticExecutionError::AuthorityScopeMismatch);
        }
        return Ok(TransactionIr {
            tenant_id: admitted
                .request
                .tenant_id
                .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
            owner_user_id: delivery.user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::CoordinatorDeadline {
                delivery,
                updated_at_ms: now_unix_ms.max(1),
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if payload.contains_key(tofu_contracts::coordinator_board::WRITE) {
        if admitted.operation.name != "record.put" {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let write = tofu_contracts::coordinator_board::from_payload(&payload, |input| {
            format!("{:x}", Sha256::digest(input.as_bytes()))
        })
        .ok_or(SemanticExecutionError::InvalidPayload)?;
        if write.scope.owner != admitted.request.owner_id {
            return Err(SemanticExecutionError::AuthorityScopeMismatch);
        }
        return Ok(TransactionIr {
            tenant_id: admitted
                .request
                .tenant_id
                .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
            owner_user_id: write.scope.owner,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::CoordinatorBoard {
                write,
                updated_at_ms: now_unix_ms.max(1),
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    use tofu_contracts::working_facts_records as facts;
    if payload.contains_key(crate::tool_archive_records::CONVERSATION)
        && crate::tool_archive_records::scope(
            admitted.request.owner_id,
            admitted.operation.name,
            &payload,
            |bytes| format!("{:x}", Sha256::digest(bytes)),
        )
        .is_none()
    {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let working_fact_admission =
        facts::worker_admission(&payload).map_err(|_| SemanticExecutionError::InvalidPayload)?;
    if working_fact_admission.is_some() && admitted.operation.name != "record.put" {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    if admitted.operation.name == "record.device_policy_commit" {
        return compile_device_policy_commit(admitted, &payload, now_unix_ms);
    }
    let namespace = required_text(&payload, "namespace", 128)?.to_owned();
    if namespace == tofu_contracts::optimizer_run::NAMESPACE
        && !tofu_contracts::optimizer_run::owns_record(
            admitted.request.owner_id,
            admitted.operation.name,
            &payload,
        )
    {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let namespace_for_guard = namespace.clone();
    if namespace == facts::CONSUMERS
        && admitted.operation.name == "record.put"
        && working_fact_admission.is_none()
    {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    if namespace == tofu_contracts::desktop_device_waits::OBSERVATIONS {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    if matches!(
        namespace.as_str(),
        crate::generated_project_dispatch_storage::HEADS
            | crate::generated_project_dispatch_storage::DOCUMENTS
    ) {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    if namespace == "tool_result_private" {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    if matches!(
        namespace.as_str(),
        crate::native_checkpoint_store::HEADERS
            | crate::native_checkpoint_store::SNAPSHOTS
            | crate::native_checkpoint_store::REPLAY
    ) {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    if matches!(
        namespace.as_str(),
        "automation.runs.v1"
            | "automation.active.v1"
            | "automation.history.v1"
            | "automation.subscriptions.v1"
            | "automation.event-failures.v1"
            | "automation.presentations.v1"
            | "automation.targets.v1"
            | "automation.skillSources.v1"
    ) && matches!(admitted.operation.name, "record.put" | "record.delete")
    {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    // Task-result reads must pass through their tenant-global owner header
    // and bounded payload codec. Generic record mutations remain forbidden.
    if namespace == "task_results" {
        return if admitted.operation.name == "record.get" {
            compile_task_result(admitted, now_unix_ms)
        } else {
            Err(SemanticExecutionError::UnsupportedOperation)
        };
    }
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = admitted.request.owner_id;
    let (mut steps, result) = match admitted.operation.name {
        "record.get" => {
            let logical_key = required_text(&payload, "key", 512)?.to_owned();
            let key = record_key(tenant_id, owner_user_id, &namespace, &logical_key)?;
            (
                vec![TransactionIrStep::VersionedDocumentGet {
                    key,
                    namespace,
                    logical_key,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
        "record.list" => {
            let include_value = match payload.get("include_value") {
                None => true,
                Some(Value::Bool(value)) => *value,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let prefix = match payload.get("prefix") {
                None => "",
                Some(Value::String(prefix)) if prefix.chars().count() <= 512 => prefix,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let limit = match payload.get("limit") {
                None => 100,
                Some(Value::Number(number)) => number
                    .as_u64()
                    .and_then(|limit| usize::try_from(limit).ok())
                    .filter(|limit| (1..=1000).contains(limit))
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let cursor = |name| match payload.get(name) {
                None => Ok(""),
                Some(Value::String(value))
                    if value.chars().count() <= 512 && value.starts_with(prefix) =>
                {
                    Ok(value.as_str())
                }
                Some(Value::String(value)) if value.is_empty() => Ok(""),
                _ => Err(SemanticExecutionError::InvalidPayload),
            };
            let after = cursor("after_key")?;
            let before = cursor("before_key")?;
            if !after.is_empty() && !before.is_empty() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let composite_prefix = record_composite_key(&namespace, prefix)?;
            let (mut start, mut end) = EntityKey::prefix_range(
                tenant_id,
                owner_user_id,
                RECORD_DOCUMENT_NAMESPACE,
                &composite_prefix,
            )
            .map_err(map_storage_error)?;
            if !after.is_empty() {
                start = record_key(tenant_id, owner_user_id, &namespace, after)?
                    .exact_range()
                    .map_err(map_storage_error)?
                    .1;
            }
            if !before.is_empty() {
                end = record_key(tenant_id, owner_user_id, &namespace, before)?;
            }
            (
                vec![TransactionIrStep::VersionedDocumentList {
                    include_value,
                    start,
                    end,
                    namespace,
                    limit,
                    reverse: !before.is_empty(),
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"[]".to_vec(),
                },
            )
        }
        "record.put"
            if matches!(
                payload.get("expected_version").and_then(Value::as_str),
                Some(
                    tofu_contracts::research_discovery_birth::BIRTH_PROTOCOL
                        | tofu_contracts::research_discovery_birth::HARVEST_PROTOCOL
                )
            ) =>
        {
            use tofu_contracts::research_discovery_birth::{self as birth, BirthRequest};
            let logical_key = required_text(&payload, "key", 512)?;
            let task =
                tofu_contracts::research_review_dispatch::scoped_task(owner_user_id, logical_key)
                    .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
            if namespace != tofu_contracts::research_discovery::RUNS
                || payload
                    .get("user_id")
                    .is_some_and(|user| user.as_u64() != Some(owner_user_id))
                || !task.starts_with("research-")
            {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            let step = if payload["expected_version"] == birth::BIRTH_PROTOCOL {
                let request: BirthRequest =
                    serde_json::from_value(payload["research_birth"].clone())
                        .map_err(|_| SemanticExecutionError::InvalidPayload)?;
                if !birth::valid_request(&request) || birth::task_id(&request) != task {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                TransactionIrStep::ResearchDiscoveryBirth {
                    request,
                    updated_at_ms: now_unix_ms,
                    slot: 0,
                }
            } else {
                let claim = crate::worker_job::PublicationClaim::parse(payload.get("worker_claim"))
                    .map_err(map_storage_error)?
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                TransactionIrStep::ResearchDiscoveryHarvest {
                    task: task.to_owned(),
                    claim,
                    updated_at_ms: now_unix_ms,
                    slot: 0,
                }
            };
            (
                vec![step],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "record.put"
            if payload.get("expected_version").and_then(Value::as_str)
                == Some(tofu_contracts::research_survey_map::PROTOCOL) =>
        {
            let logical_key = required_text(&payload, "key", 512)?;
            let task =
                tofu_contracts::research_review_dispatch::scoped_task(owner_user_id, logical_key)
                    .filter(|task| task.starts_with("research-"))
                    .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
            if namespace != tofu_contracts::research_discovery::RUNS
                || payload
                    .get("user_id")
                    .is_some_and(|user| user.as_u64() != Some(owner_user_id))
            {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            let command = serde_json::from_value(
                payload
                    .get("research_survey_map")
                    .cloned()
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
            )
            .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            let claim = crate::worker_job::PublicationClaim::parse(payload.get("worker_claim"))
                .map_err(map_storage_error)?
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::ResearchSurveyMap {
                    task: task.to_owned(),
                    claim,
                    command,
                    updated_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "record.put"
            if payload.get("expected_version").and_then(Value::as_str)
                == Some(tofu_contracts::research_review_dispatch::protocol()) =>
        {
            use tofu_contracts::research_review_dispatch::{scoped_task, DispatchCommand};
            let logical_key = required_text(&payload, "key", 512)?;
            let task = scoped_task(owner_user_id, logical_key)
                .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
            if namespace != tofu_contracts::research_discovery::RUNS
                || payload
                    .get("user_id")
                    .is_some_and(|user| user.as_u64() != Some(owner_user_id))
            {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            let command: DispatchCommand = serde_json::from_value(
                payload
                    .get("research_review")
                    .cloned()
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
            )
            .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::ResearchReviewTransition {
                    task: task.to_owned(),
                    command,
                    updated_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "record.put" if namespace == "channels.v1" && payload.contains_key("channels_approval") => {
            compile_channel_approval_records(&payload, tenant_id, owner_user_id, now_unix_ms)?
        }
        "record.put"
            if namespace == tofu_contracts::desktop_device_waits::WAITS
                && payload.contains_key(tofu_contracts::desktop_device_waits::DELIVER) =>
        {
            use tofu_contracts::desktop_device_waits::{Delivery, DELIVER};
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "namespace" | "user_id" | DELIVER))
                || payload
                    .get("user_id")
                    .is_some_and(|id| id.as_u64() != Some(owner_user_id))
            {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            let request: Delivery = serde_json::from_value(payload[DELIVER].clone())
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if !request.valid(now_unix_ms) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::DesktopWaitDelivery {
                    request: Box::new(request),
                    now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "record.put"
            if namespace == tofu_contracts::desktop_device_waits::WAITS
                && payload.contains_key(tofu_contracts::desktop_device_waits::REGISTER) =>
        {
            use tofu_contracts::desktop_device_waits::{Registration, REGISTER};
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "namespace" | "user_id" | REGISTER))
                || payload
                    .get("user_id")
                    .is_some_and(|id| id.as_u64() != Some(owner_user_id))
            {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            let request = Registration::parse(&payload[REGISTER])
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::DesktopWaitRegistration {
                    request: Box::new(request),
                    now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "record.put"
            if namespace == tofu_contracts::desktop_pairing::RECORDS
                && payload.contains_key(tofu_contracts::desktop_pairing::REDEEM) =>
        {
            use tofu_contracts::desktop_pairing::{Redemption, REDEEM};
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "namespace" | "user_id" | REDEEM))
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            if payload
                .get("user_id")
                .is_some_and(|id| id.as_u64() != Some(owner_user_id))
            {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            let request: Redemption = serde_json::from_value(payload[REDEEM].clone())
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if !request.valid() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::DesktopPairingRedemption {
                    request: Box::new(request),
                    now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "record.put"
            if namespace == tofu_contracts::desktop_pairing::RECORDS
                && payload.contains_key(tofu_contracts::desktop_pairing::REPLACE) =>
        {
            use tofu_contracts::desktop_pairing::{Replacement, REPLACE};
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "namespace" | "user_id" | REPLACE))
                || payload
                    .get("user_id")
                    .is_some_and(|id| id.as_u64() != Some(owner_user_id))
            {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            let request: Replacement = serde_json::from_value(payload[REPLACE].clone())
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if !request.valid() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::DesktopPairingReplacement {
                    request: Box::new(request),
                    now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "record.put"
            if namespace == tofu_contracts::desktop_pairing::RECORDS
                && payload.contains_key(tofu_contracts::desktop_pairing::DETACH) =>
        {
            use tofu_contracts::desktop_pairing::{TokenDetach, DETACH};
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "namespace" | "user_id" | DETACH))
                || payload
                    .get("user_id")
                    .is_some_and(|id| id.as_u64() != Some(owner_user_id))
            {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            let request: TokenDetach = serde_json::from_value(payload[DETACH].clone())
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if !request.valid() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::DesktopTokenDetach {
                    request: Box::new(request),
                    now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "record.put" => {
            let logical_key = required_text(&payload, "key", 512)?.to_owned();
            let key = record_key(tenant_id, owner_user_id, &namespace, &logical_key)?;
            let claim = if payload.contains_key(tofu_contracts::scheduled_compaction::CLAIM) {
                let claim = tofu_contracts::scheduled_compaction::MarkerClaim::parse(&payload)
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                let expected_key = format!(
                    "{}:{:x}",
                    claim.owner,
                    Sha256::digest(claim.conversation.as_bytes())
                );
                if claim.owner != owner_user_id || logical_key != expected_key {
                    return Err(SemanticExecutionError::AuthorityScopeMismatch);
                }
                Some(claim)
            } else {
                if namespace == tofu_contracts::scheduled_compaction::NAMESPACE
                    && (payload.get("expected_version").and_then(Value::as_u64) != Some(0)
                        || payload
                            .get("value")
                            .is_some_and(|value| value.get("claim").is_some()))
                {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                None
            };
            let claimed_value = claim.as_ref().map(|claim| claim.claimed_value());
            let value_json = canonical_json(
                claimed_value
                    .as_ref()
                    .or_else(|| payload.get("value"))
                    .unwrap_or(&Value::Null),
            )?;
            let index = research_resume_index(&payload, &namespace, owner_user_id)?;
            let (expected_version, result) = match &index {
                Some(index) => (
                    Some(index.record_version),
                    TransactionIrResult::SlotArray {
                        slots: if payload.contains_key("publication_pair") {
                            vec![0, 1, 2, 3]
                        } else {
                            vec![0, 1]
                        },
                    },
                ),
                None => (
                    optional_expected_version(&payload)?,
                    TransactionIrResult::SlotOrLiteral {
                        slot: 0,
                        missing: Vec::new(),
                    },
                ),
            };
            let mut steps = Vec::new();
            if let Some(claim) = claim {
                let worker = crate::worker_job::PublicationClaim::parse(Some(claim.worker_claim))
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                steps.push(TransactionIrStep::ScheduledCompactionAdmission {
                    key: key.clone(),
                    logical_key: logical_key.clone(),
                    conversation: claim.conversation.to_owned(),
                    turn: claim.turn.to_owned(),
                    attempt: claim.attempt.to_owned(),
                    version: claim.version,
                    expected: claim.expected.clone(),
                    worker,
                });
            }
            let working_fact_guard = if let Some(admission) = working_fact_admission {
                let conversation = required_text(&payload, facts::CONVERSATION, 128)?.to_owned();
                let document = payload
                    .get("value")
                    .and_then(Value::as_object)
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                let tenant = match document.get("tenant") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(tenant)) => Some(tenant.as_str()),
                    _ => return Err(SemanticExecutionError::AuthorityScopeMismatch),
                };
                let hash = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
                let record_key = if namespace == facts::CONSUMERS {
                    if !admission.matches_consumer(&payload, document) {
                        return Err(SemanticExecutionError::AuthorityScopeMismatch);
                    }
                    facts::consumer_key(
                        owner_user_id,
                        tenant,
                        &conversation,
                        &admission.task_id(),
                        hash,
                    )
                } else {
                    facts::key(owner_user_id, tenant, &conversation, hash)
                };
                if expected_version.is_none()
                    || payload.get("user_id").and_then(Value::as_u64) != Some(owner_user_id)
                    || document.get("owner").and_then(Value::as_u64) != Some(owner_user_id)
                    || document.get("conversationId").and_then(Value::as_str)
                        != Some(conversation.as_str())
                    || record_key != logical_key
                {
                    return Err(SemanticExecutionError::AuthorityScopeMismatch);
                }
                Some(TransactionIrStep::WorkingFactWorkerGuard {
                    conversation,
                    api_tenant: tenant.map(str::to_owned),
                    admission,
                })
            } else {
                None
            };
            if let Some(guard) = working_fact_guard {
                steps.push(guard);
            }
            steps.push(TransactionIrStep::VersionedDocumentPut {
                key,
                namespace,
                logical_key,
                value_json,
                expected_version,
                updated_at_ms: now_unix_ms,
                slot: 0,
            });
            if let Some(index) = index {
                let guard = match index.discovery {
                    Some((task, evidence)) => {
                        TransactionIrStep::ResearchDiscoveryPublication { task, evidence }
                    }
                    None => TransactionIrStep::EntityRequireAbsent {
                        key: record_key(
                            tenant_id,
                            owner_user_id,
                            tofu_contracts::research_discovery::BUDGETS,
                            &index.budget_key,
                        )?,
                    },
                };
                steps.insert(0, guard);
                let namespace = "research.run_index.v1";
                steps.push(TransactionIrStep::VersionedDocumentPut {
                    key: record_key(tenant_id, owner_user_id, namespace, &index.logical_key)?,
                    namespace: namespace.to_owned(),
                    logical_key: index.logical_key,
                    value_json: canonical_json(&index.summary)?,
                    expected_version: Some(index.index_version),
                    updated_at_ms: now_unix_ms,
                    slot: 1,
                });
                if let Some(pair) = payload.get("publication_pair") {
                    let record = &payload["value"];
                    let rows = pair
                        .as_array()
                        .ok_or(SemanticExecutionError::InvalidPayload)?;
                    let lang = record["lang"]
                        .as_str()
                        .ok_or(SemanticExecutionError::InvalidPayload)?;
                    if rows.iter().any(|row| {
                        row["meta"]["direction"] != record["direction"]
                            || row["lang_key"]
                                .as_str()
                                .and_then(|key| key.split_once(':'))
                                .map(|(_, language)| language)
                                != Some(lang)
                    }) {
                        return Err(SemanticExecutionError::InvalidPayload);
                    }
                    steps.extend(compile_research_publication_pair(pair, now_unix_ms, 2)?);
                }
            }
            (steps, result)
        }
        "record.delete" => {
            let logical_key = required_text(&payload, "key", 512)?.to_owned();
            let key = record_key(tenant_id, owner_user_id, &namespace, &logical_key)?;
            let expected_version = optional_expected_version(&payload)?;
            let expected_value_json = payload
                .get("expected_value")
                .map(canonical_json)
                .transpose()?;
            if expected_value_json.is_some() && !expected_version.is_some_and(|version| version > 0)
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::VersionedDocumentDelete {
                    key,
                    namespace,
                    logical_key,
                    expected_version,
                    expected_value_json,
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
    if namespace_for_guard == "automation.definitions.v1"
        && matches!(admitted.operation.name, "record.put" | "record.delete")
    {
        if admitted.operation.name == "record.put"
            && ["grant", "triggerState", "publicationCommand"]
                .iter()
                .any(|field| {
                    payload
                        .get("value")
                        .and_then(|v| v.get(*field))
                        .is_some_and(|v| !v.is_null())
                })
        {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        steps.insert(
            0,
            TransactionIrStep::AutomationDefinitionDraftGuard {
                key: required_text(&payload, "key", 512)?.to_owned(),
            },
        );
    }
    let command_effects = if admitted.operation.name == "record.put"
        && payload.get("expected_version").and_then(Value::as_str)
            == Some(tofu_contracts::research_discovery::legacy_publication_protocol())
    {
        let mut replay = payload.clone();
        let artifacts = canonical_json(
            &replay
                .remove("publication_pair")
                .ok_or(SemanticExecutionError::InvalidPayload)?,
        )?;
        replay.insert(
            "publication_pair_sha256".into(),
            Value::String(format!("{:x}", Sha256::digest(&artifacts))),
        );
        replay.insert("publication_pair_bytes".into(), json!(artifacts.len()));
        Some(command_effects_with_outbox(
            admitted,
            &payload,
            now_unix_ms,
            canonical_json(&json!({"operation":admitted.operation.name,"payload":replay}))?,
        )?)
    } else {
        admitted
            .operation
            .kind
            .mutates_state()
            .then(|| command_effects(admitted, &payload, now_unix_ms))
            .transpose()?
    };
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

pub(super) fn compile_recent_project(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let owner_user_id = positive_identity(&payload, "user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let (steps, result) = match admitted.operation.name {
        "project.recent.list" => (
            vec![TransactionIrStep::RecentProjectList { slot: 0 }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"[]".to_vec(),
            },
        ),
        "project.recent.touch" => {
            let path = required_text(&payload, "project_path", MAX_RECENT_PROJECT_PATH_CHARACTERS)?
                .to_owned();
            let last_used = payload
                .get("last_used")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::RecentProjectTouch {
                    path,
                    last_used,
                    updated_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "project.recent.touch_many" => {
            let values = payload
                .get("project_paths")
                .and_then(Value::as_array)
                .filter(|paths| !paths.is_empty())
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let mut paths = Vec::with_capacity(values.len());
            let mut seen = std::collections::BTreeSet::new();
            for value in values {
                let path = value
                    .as_str()
                    .filter(|path| {
                        !path.is_empty()
                            && path.chars().count() <= MAX_RECENT_PROJECT_PATH_CHARACTERS
                    })
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                if seen.insert(path) {
                    paths.push(path.to_owned());
                }
            }
            let last_used = payload
                .get("last_used")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::RecentProjectTouchMany {
                    paths,
                    last_used,
                    updated_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "project.recent.clear" => (
            vec![TransactionIrStep::RecentProjectClear { slot: 0 }],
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
        tenant_id,
        owner_user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result,
        command_effects,
    })
}

pub(super) fn compile_project_relink(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let owner_user_id = positive_identity(&payload, "user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let old_path =
        required_text(&payload, "old_path", MAX_RECENT_PROJECT_PATH_CHARACTERS)?.to_owned();
    let new_path =
        required_text(&payload, "new_path", MAX_RECENT_PROJECT_PATH_CHARACTERS)?.to_owned();
    if old_path == new_path {
        return Err(SemanticExecutionError::InvalidPayload);
    }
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
        steps: vec![TransactionIrStep::ProjectRelink {
            old_path,
            new_path,
            updated_at_ms: now_unix_ms,
            slot: 0,
        }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: Vec::new(),
        },
        command_effects,
    })
}

fn log_aggregate_optional_text(
    payload: &Map<String, Value>,
    field: &str,
    default: &str,
    maximum: usize,
) -> Result<String, SemanticExecutionError> {
    match payload.get(field) {
        None => Ok(default.to_owned()),
        Some(Value::String(value)) if value.chars().count() <= maximum => Ok(value.clone()),
        _ => Err(SemanticExecutionError::InvalidPayload),
    }
}

pub(super) fn compile_log_aggregate(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = admitted.request.owner_id;
    let (steps, result) = match admitted.operation.name {
        "log_aggregate.flush" => {
            let values = payload
                .get("rows")
                .and_then(Value::as_array)
                .filter(|rows| {
                    rows.len() <= crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_FLUSH_BATCH
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let mut rows = Vec::with_capacity(values.len());
            for value in values {
                let item = value
                    .as_object()
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                rows.push(crate::log_aggregate::FlushRow {
                    fingerprint: required_text(
                        item,
                        "fingerprint",
                        crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_FINGERPRINT_CHARACTERS,
                    )?
                    .to_owned(),
                    level: required_text(
                        item,
                        "level",
                        crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_LEVEL_CHARACTERS,
                    )?
                    .to_owned(),
                    logger: log_aggregate_optional_text(
                        item,
                        "logger",
                        "",
                        crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_LOGGER_CHARACTERS,
                    )?,
                    template: log_aggregate_optional_text(
                        item,
                        "template",
                        "",
                        crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_TEMPLATE_CHARACTERS,
                    )?,
                    sample: log_aggregate_optional_text(
                        item,
                        "sample",
                        "",
                        crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_SAMPLE_CHARACTERS,
                    )?,
                    count: item
                        .get("count")
                        .and_then(Value::as_u64)
                        .filter(|count| {
                            (1..=crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_ROW_COUNT)
                                .contains(count)
                        })
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                    first_seen: item
                        .get("first_seen")
                        .and_then(Value::as_u64)
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                    last_seen: item
                        .get("last_seen")
                        .and_then(Value::as_u64)
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                });
            }
            let cutoff_ms = match payload.get("cutoff_ms") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                ),
            };
            let rows_json =
                serde_json::to_vec(&rows).map_err(|_| SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::LogAggregateFlush {
                    rows_json,
                    cutoff_ms,
                    updated_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "log_aggregate.query" => {
            let level = log_aggregate_optional_text(
                &payload,
                "level",
                "",
                crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_LEVEL_CHARACTERS,
            )?;
            let q = log_aggregate_optional_text(
                &payload,
                "q",
                "",
                crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_TEMPLATE_CHARACTERS,
            )?;
            let sort = match log_aggregate_optional_text(&payload, "sort", "count", 32)?.as_str() {
                "count" => crate::log_aggregate::QuerySort::Count,
                "last_seen" => crate::log_aggregate::QuerySort::LastSeen,
                "level" => crate::log_aggregate::QuerySort::Level,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let limit = match payload.get("limit") {
                None => 100_usize,
                Some(value) => usize::try_from(
                    value
                        .as_u64()
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                )
                .ok()
                .filter(|limit| {
                    (1..=crate::generated_tofudb_ir::MAX_LOG_AGGREGATE_QUERY_ROWS).contains(limit)
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?,
            };
            (
                vec![TransactionIrStep::LogAggregateQuery {
                    level,
                    q,
                    sort,
                    limit,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: br#"{"items":[],"total_rows":0,"total_events":0}"#.to_vec(),
                },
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

pub(super) fn compile_plugin(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = admitted.request.owner_id;
    let (steps, result) = match admitted.operation.name {
        "plugin.register" => {
            // A missing manifest reaches execution as JSON null so the legacy
            // plugin_storage_incompatible rejection shape is preserved.
            let manifest = payload.get("manifest").cloned().unwrap_or(Value::Null);
            let manifest_json = canonical_json(&manifest)?;
            (
                vec![TransactionIrStep::PluginRegister {
                    manifest_json,
                    updated_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "plugin.manifest.get" => {
            // Legacy `_required_text`: a missing, empty, non-string, or
            // over-long namespace is a database_protocol_error.
            let namespace = match payload.get("namespace") {
                Some(Value::String(value))
                    if !value.is_empty()
                        && value.chars().count()
                            <= crate::generated_tofudb_ir::MAX_PLUGIN_NAMESPACE_CHARACTERS =>
                {
                    value.clone()
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::PluginManifestGet { namespace, slot: 0 }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
        _ => {
            // Manifest-declared row operation: `plugin.<namespace>.<operation>`
            // (the namespace itself may contain dots; the operation name is
            // the final segment). The manifest — read at execution time — is
            // the only authority for the operation's existence and kind.
            let (namespace, operation) = admitted
                .operation
                .name
                .strip_prefix("plugin.")
                .and_then(|rest| rest.rsplit_once('.'))
                .filter(|(namespace, operation)| {
                    !namespace.is_empty()
                        && namespace.chars().count()
                            <= crate::generated_tofudb_ir::MAX_PLUGIN_NAMESPACE_CHARACTERS
                        && !operation.is_empty()
                        && operation.chars().count() <= 63
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::PluginRowOperation {
                    request: crate::plugin_rows::DynRequest {
                        namespace: namespace.to_owned(),
                        operation: operation.to_owned(),
                        command: admitted.operation.kind.mutates_state(),
                        payload: payload.clone(),
                        updated_at_ms: now_unix_ms,
                    },
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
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

pub(super) fn compile_optimizer(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let owner_user_id = positive_identity(&payload, "user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let optional =
        |field: &str, maximum: usize| log_aggregate_optional_text(&payload, field, "", maximum);
    let limit = |field: &str, default: usize, maximum: usize| match payload.get(field) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| (1..=maximum).contains(value))
            .ok_or(SemanticExecutionError::InvalidPayload),
    };
    let boolean = |field: &str, default: bool| match payload.get(field) {
        None => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(SemanticExecutionError::InvalidPayload),
    };
    use tofu_contracts::optimizer_fetch_quality as quality;
    let native_fetch_quality = payload.contains_key(quality::FLAG);
    if native_fetch_quality
        && !quality::owns_operation(owner_user_id, admitted.operation.name, &payload)
    {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let request = match admitted.operation.name {
        quality::APPLY if native_fetch_quality => crate::optimizer::Request::ApplyFetchQuality {
            proposal_id: required_text(&payload, "proposal_id", 128)?.to_owned(),
            now_unix_ms,
        },
        quality::REVERT if native_fetch_quality => crate::optimizer::Request::RevertFetchQuality {
            proposal_id: required_text(&payload, "proposal_id", 128)?.to_owned(),
            now_unix_ms,
        },
        quality::ACTIVE if native_fetch_quality => {
            crate::optimizer::Request::ActiveFetchQuality { now_unix_ms }
        }
        "optimizer.proposal.create" => crate::optimizer::Request::ProposalCreate {
            proposal: crate::optimizer::Proposal {
                user_id: owner_user_id,
                id: required_text(&payload, "proposal_id", 128)?.to_owned(),
                created_at: required_text(&payload, "created_at", 64)?.to_owned(),
                title: optional("title", usize::MAX)?,
                rationale: optional("rationale", usize::MAX)?,
                action_type: required_text(&payload, "action_type", 256)?.to_owned(),
                action_args: required_text(&payload, "action_args", usize::MAX)?.to_owned(),
                severity: log_aggregate_optional_text(&payload, "severity", "low", 64)?,
                confidence: payload
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                evidence: required_text(&payload, "evidence", usize::MAX)?.to_owned(),
                status: log_aggregate_optional_text(&payload, "status", "pending_review", 64)?,
                status_reason: optional("status_reason", usize::MAX)?,
            },
            updated_at_ms: now_unix_ms,
        },
        "optimizer.proposal.update" => crate::optimizer::Request::ProposalUpdate {
            id: required_text(&payload, "proposal_id", 128)?.to_owned(),
            status: required_text(&payload, "status", 64)?.to_owned(),
            expected_status: payload
                .get("expected_status")
                .map(|_| required_text(&payload, "expected_status", 64).map(str::to_owned))
                .transpose()?,
            reason: optional("reason", usize::MAX)?,
            updated_at_ms: now_unix_ms,
        },
        "optimizer.proposal.get" => crate::optimizer::Request::ProposalGet {
            id: required_text(&payload, "proposal_id", 128)?.to_owned(),
        },
        "optimizer.proposal.list" => crate::optimizer::Request::ProposalList {
            status: optional("status", 64)?,
            limit: limit(
                "limit",
                crate::generated_tofudb_ir::DEFAULT_OPTIMIZER_LIST_ROWS,
                usize::MAX,
            )?,
        },
        "optimizer.action.record" => crate::optimizer::Request::ActionRecord {
            action: crate::optimizer::Action {
                user_id: owner_user_id,
                id: required_text(&payload, "log_id", 128)?.to_owned(),
                proposal_id: required_text(&payload, "proposal_id", 128)?.to_owned(),
                applied_at: required_text(&payload, "applied_at", 64)?.to_owned(),
                expires_at: required_text(&payload, "expires_at", 64)?.to_owned(),
                pre_metric: required_text(&payload, "pre_metric", usize::MAX)?.to_owned(),
                outcome_metric: String::new(),
                outcome_recorded_at: String::new(),
                reverted_at: String::new(),
                revert_reason: String::new(),
            },
            updated_at_ms: now_unix_ms,
        },
        "optimizer.action.outcome" => crate::optimizer::Request::ActionOutcome {
            id: required_text(&payload, "log_id", 128)?.to_owned(),
            metric: required_text(&payload, "outcome_metric", usize::MAX)?.to_owned(),
            recorded_at: required_text(&payload, "recorded_at", 64)?.to_owned(),
            updated_at_ms: now_unix_ms,
        },
        "optimizer.action.revert" => crate::optimizer::Request::ActionRevert {
            id: required_text(&payload, "log_id", 128)?.to_owned(),
            reverted_at: required_text(&payload, "reverted_at", 64)?.to_owned(),
            reason: optional("reason", usize::MAX)?,
            updated_at_ms: now_unix_ms,
        },
        "optimizer.action.list" => crate::optimizer::Request::ActionList {
            include_reverted: boolean("include_reverted", false)?,
            limit: limit(
                "limit",
                crate::generated_tofudb_ir::DEFAULT_OPTIMIZER_LIST_ROWS,
                usize::MAX,
            )?,
        },
        "optimizer.action.expired" => crate::optimizer::Request::ActionExpired {
            now_iso: required_text(&payload, "now_iso", 64)?.to_owned(),
        },
        "optimizer.action.for_proposal" => crate::optimizer::Request::ActionForProposal {
            proposal_id: required_text(&payload, "proposal_id", 128)?.to_owned(),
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
        steps: vec![TransactionIrStep::Optimizer { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(super) fn compile_paper_document(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = positive_identity(&payload, "user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let command_effects = if admitted.operation.kind.mutates_state() {
        Some(command_effects(admitted, &payload, now_unix_ms)?)
    } else {
        None
    };
    let request =
        crate::paper_document::Request::parse(admitted.operation.name, payload, now_unix_ms)
            .map_err(map_storage_error)?;
    Ok(TransactionIr {
        tenant_id,
        owner_user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::PaperDocument { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(super) fn compile_paper_build_artifact(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = positive_identity(&payload, "user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let request =
        crate::paper_build_artifact::Request::parse(admitted.operation.name, &payload, now_unix_ms)
            .map_err(map_storage_error)?;
    let command_effects = if admitted.operation.kind.mutates_state() {
        let mut replay_payload: Map<String, Value> = payload
            .iter()
            .filter(|(field, _)| !matches!(field.as_str(), "data" | "receipt"))
            .map(|(field, value)| (field.clone(), value.clone()))
            .collect();
        for field in ["data", "receipt"] {
            if let Some(value) = payload.get(field) {
                let (digest, bytes) =
                    crate::paper_build_receipt::digest_bounded(value, MAX_LEGACY_DOCUMENT_BYTES)
                        .map_err(map_storage_error)?;
                replay_payload.insert(
                    format!("{field}_sha256"),
                    Value::String(digest.iter().map(|byte| format!("{byte:02x}")).collect()),
                );
                replay_payload.insert(format!("{field}_bytes"), Value::from(bytes));
            }
        }
        Some(command_effects_with_outbox(
            admitted,
            &payload,
            now_unix_ms,
            canonical_json(&json!({
                "operation":admitted.operation.name,"payload":replay_payload,"contentAuthority":"owner-bound-retained-paper-build-documents"
            }))?,
        )?)
    } else {
        None
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::PaperBuildArtifact { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(super) fn compile_paper_artifact(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = positive_identity(&payload, "user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let optional_text = |field: &str, default: &str, maximum: usize| match payload.get(field) {
        None => Ok(default.to_owned()),
        Some(Value::String(value)) if value.chars().count() <= maximum => Ok(value.clone()),
        _ => Err(SemanticExecutionError::InvalidPayload),
    };
    let unsigned = |field: &str, default: Option<u64>| {
        payload
            .get(field)
            .map(|value| value.as_u64().ok_or(SemanticExecutionError::InvalidPayload))
            .transpose()?
            .or(default)
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let report_scope = || -> Result<(String, String), SemanticExecutionError> {
        Ok((
            required_text(&payload, "paper_hash", 128)?.to_owned(),
            required_text(&payload, "lang", 64)?.to_owned(),
        ))
    };
    let request = match admitted.operation.name {
        "paper.report.upsert" => {
            let (paper_hash, lang) = report_scope()?;
            crate::paper_artifact::Request::ReportUpsert(Box::new(
                crate::paper_artifact::ReportPut {
                    paper_hash,
                    lang,
                    report: optional_text("report", "", 10_000_000)?,
                    model: optional_text("model", "", 512)?,
                    meta: match payload.get("meta") {
                        None => Map::new(),
                        Some(Value::Object(value)) => value.clone(),
                        _ => return Err(SemanticExecutionError::InvalidPayload),
                    },
                    created_at: unsigned("created_at", None)?,
                    physical_updated_at_ms: now_unix_ms,
                },
            ))
        }
        "paper.report.get" => {
            let (paper_hash, lang) = report_scope()?;
            crate::paper_artifact::Request::ReportGet {
                paper_hash,
                lang,
                max_report_characters: match payload.get("max_report_chars") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(
                        usize::try_from(
                            value
                                .as_u64()
                                .ok_or(SemanticExecutionError::InvalidPayload)?,
                        )
                        .map_err(|_| SemanticExecutionError::InvalidPayload)?,
                    ),
                },
            }
        }
        "paper.report.resolve" => crate::paper_artifact::Request::ReportResolve {
            paper_hash: required_text(&payload, "paper_hash", 128)?.to_owned(),
            preferred_lang: required_text(&payload, "preferred_lang", 64)?.to_owned(),
            fallback_lang: match payload.get("fallback_lang") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) if !value.is_empty() && value.chars().count() <= 64 => {
                    Some(value.clone())
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            },
        },
        "paper.report.reopen" => {
            let preferred_lang = required_text(&payload, "preferred_lang", 64)?.to_owned();
            let fallback_lang = match payload.get("fallback_lang") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) if !value.is_empty() && value.chars().count() <= 64 => {
                    Some(value.clone())
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let offered = match payload.get("sibling_langs_by_base") {
                None => Map::new(),
                Some(Value::Object(value)) => value.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let mut groups = BTreeMap::new();
            let mut offered_count = 0usize;
            for (base, values) in offered {
                let values = values
                    .as_array()
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                offered_count += values.len();
                if offered_count > 8 {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                let mut normalized = Vec::new();
                for value in values {
                    let lang = value
                        .as_str()
                        .map(str::trim)
                        .filter(|value| !value.is_empty() && value.chars().count() <= 64)
                        .ok_or(SemanticExecutionError::InvalidPayload)?;
                    if !normalized.iter().any(|value| value == lang) {
                        normalized.push(lang.to_owned());
                    }
                }
                groups.insert(base, normalized);
            }
            crate::paper_artifact::Request::ReportReopen {
                paper_hash: required_text(&payload, "paper_hash", 128)?.to_owned(),
                preferred_lang,
                fallback_lang,
                sibling_langs_by_base: groups,
            }
        }
        "paper.report.excerpts" => {
            let offered = payload
                .get("paper_hashes")
                .and_then(Value::as_array)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            if offered.len() > 40 {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let mut hashes = Vec::new();
            for value in offered {
                let hash = value
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty() && value.chars().count() <= 128)
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                if !hashes.iter().any(|value| value == hash) {
                    hashes.push(hash.to_owned());
                }
            }
            crate::paper_artifact::Request::ReportExcerpts {
                paper_hashes: hashes,
                lang: required_text(&payload, "lang", 64)?.to_owned(),
                max_report_characters: usize::try_from(unsigned("max_report_chars", None)?)
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?,
            }
        }
        "paper.report.latest" => crate::paper_artifact::Request::ReportLatest {
            paper_hash: required_text(&payload, "paper_hash", 128)?.to_owned(),
        },
        "paper.report.second_pass.merge" => {
            let (paper_hash, lang) = report_scope()?;
            crate::paper_artifact::Request::ReportSecondPassMerge {
                paper_hash,
                lang,
                name: required_text(&payload, "name", 64)?.to_owned(),
                entry: payload
                    .get("entry")
                    .and_then(Value::as_object)
                    .cloned()
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                physical_updated_at_ms: now_unix_ms,
            }
        }
        "paper.report.second_pass.accumulate" => {
            let (paper_hash, lang) = report_scope()?;
            let raw_usage = payload
                .get("usage")
                .and_then(Value::as_object)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let mut usage = BTreeMap::new();
            for key in [
                "prompt_tokens",
                "completion_tokens",
                "cache_read_tokens",
                "cache_write_tokens",
                "reasoning_tokens",
            ] {
                usage.insert(
                    key.to_owned(),
                    raw_usage
                        .get(key)
                        .map(|value| value.as_u64().ok_or(SemanticExecutionError::InvalidPayload))
                        .transpose()?
                        .unwrap_or(0),
                );
            }
            let cost = |field: &str| {
                payload
                    .get(field)
                    .map(|value| value.as_f64().ok_or(SemanticExecutionError::InvalidPayload))
                    .transpose()
                    .map(|value| value.unwrap_or(0.0))
            };
            crate::paper_artifact::Request::ReportSecondPassAccumulate {
                paper_hash,
                lang,
                name: required_text(&payload, "name", 64)?.to_owned(),
                usage,
                cost_cny: cost("costCny")?,
                cost_usd: cost("costUsd")?,
                physical_updated_at_ms: now_unix_ms,
            }
        }
        "paper.translation.upsert" => crate::paper_artifact::Request::TranslationUpsert(Box::new(
            crate::paper_artifact::TranslationPut {
                paper_hash: required_text(&payload, "paper_hash", 128)?.to_owned(),
                lang: required_text(&payload, "lang", 128)?.to_owned(),
                text: optional_text("text", "", 2_000_000)?,
                model: optional_text("model", "", 512)?,
                created_at: unsigned("created_at", None)?,
                physical_updated_at_ms: now_unix_ms,
            },
        )),
        "paper.translation.get" => crate::paper_artifact::Request::TranslationGet {
            paper_hash: required_text(&payload, "paper_hash", 128)?.to_owned(),
            lang: required_text(&payload, "lang", 128)?.to_owned(),
        },
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    request.validate().map_err(map_storage_error)?;
    let command_effects = if admitted.operation.kind.mutates_state() {
        let mut replay_payload = payload.clone();
        for field in ["report", "meta", "entry", "text"] {
            if let Some(value) = replay_payload.remove(field) {
                let encoded = canonical_json(&value)?;
                replay_payload.insert(
                    format!("{field}_sha256"),
                    Value::String(format!("{:x}", Sha256::digest(&encoded))),
                );
                replay_payload.insert(format!("{field}_bytes"), Value::from(encoded.len()));
            }
        }
        Some(command_effects_with_outbox(
            admitted,
            &payload,
            now_unix_ms,
            canonical_json(
                &json!({"operation": admitted.operation.name, "payload": replay_payload, "contentAuthority": "owner-bound-paper-artifact-documents"}),
            )?,
        )?)
    } else {
        None
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::PaperArtifact { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(super) fn compile_paper_podcast(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = if admitted.operation.name == "paper.podcast.mark_interrupted" {
        admitted.request.owner_id
    } else {
        let requested = positive_identity(&payload, "user_id")?;
        if requested != admitted.request.owner_id {
            return Err(SemanticExecutionError::AuthorityScopeMismatch);
        }
        requested
    };
    let optional_text = |field: &str, maximum: usize| match payload.get(field) {
        None => Ok(String::new()),
        Some(Value::String(value)) if value.chars().count() <= maximum => Ok(value.clone()),
        _ => Err(SemanticExecutionError::InvalidPayload),
    };
    let unsigned = |field: &str| {
        payload
            .get(field)
            .and_then(Value::as_u64)
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let podcast_key = || -> Result<crate::paper_podcast::PodcastKey, SemanticExecutionError> {
        Ok(crate::paper_podcast::PodcastKey {
            paper_hash: required_text(&payload, "paper_hash", 128)?.to_owned(),
            mode: required_text(&payload, "mode", 64)?.to_owned(),
            lang: required_text(&payload, "lang", 32)?.to_owned(),
            voice: optional_text("voice", 256)?,
        })
    };
    let request = match admitted.operation.name {
        "paper.podcast.upsert" => {
            let object_or_empty = |field: &str| match payload.get(field) {
                None => Ok(Map::new()),
                Some(Value::Object(value)) => Ok(value.clone()),
                _ => Err(SemanticExecutionError::InvalidPayload),
            };
            let duration_sec = payload
                .get("duration_sec")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            crate::paper_podcast::Request::Upsert(Box::new(crate::paper_podcast::PodcastPut {
                key: podcast_key()?,
                status: required_text(&payload, "status", 64)?.to_owned(),
                script: object_or_empty("script")?,
                file_path: optional_text("file_path", 10_000)?,
                duration_sec,
                model: optional_text("model", 512)?,
                tts_model: optional_text("tts_model", 512)?,
                meta: object_or_empty("meta")?,
                created_at: unsigned("created_at")?,
                updated_at: unsigned("updated_at")?,
                physical_updated_at_ms: now_unix_ms,
            }))
        }
        "paper.podcast.get" => crate::paper_podcast::Request::Get(podcast_key()?),
        "paper.podcast.mark_interrupted" => crate::paper_podcast::Request::MarkInterrupted {
            updated_at: unsigned("updated_at")?,
            physical_updated_at_ms: now_unix_ms,
        },
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    request.validate().map_err(map_storage_error)?;
    let command_effects = if admitted.operation.kind.mutates_state() {
        let mut replay_payload = payload.clone();
        for field in ["script", "meta", "file_path"] {
            if let Some(value) = replay_payload.remove(field) {
                let encoded = canonical_json(&value)?;
                replay_payload.insert(
                    format!("{field}_sha256"),
                    Value::String(format!("{:x}", Sha256::digest(&encoded))),
                );
                replay_payload.insert(format!("{field}_bytes"), Value::from(encoded.len()));
            }
        }
        Some(command_effects_with_outbox(
            admitted,
            &payload,
            now_unix_ms,
            canonical_json(&json!({
                "operation": admitted.operation.name,
                "payload": replay_payload,
                "contentAuthority": "owner-bound-paper-podcast-documents"
            }))?,
        )?)
    } else {
        None
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::PaperPodcast { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(super) fn compile_paper_library(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = positive_identity(&payload, "user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let optional_text = |field: &str, default: &str, maximum: usize| match payload.get(field) {
        None => Ok(default.to_owned()),
        Some(Value::String(value)) if value.chars().count() <= maximum => Ok(value.clone()),
        _ => Err(SemanticExecutionError::InvalidPayload),
    };
    let unsigned = |field: &str, default: Option<u64>| {
        payload
            .get(field)
            .map(|value| value.as_u64().ok_or(SemanticExecutionError::InvalidPayload))
            .transpose()?
            .or(default)
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let request = match admitted.operation.name {
        "paper.library.put" => {
            crate::paper_library::Request::Put(Box::new(crate::paper_library::PaperPut {
                paper_id: required_text(&payload, "id", 256)?.to_owned(),
                title: optional_text("title", "", 1_000)?,
                pdf_url: optional_text("pdf_url", "", 10_000)?,
                pdf_filename: optional_text("pdf_filename", "", 2_000)?,
                arxiv_id: optional_text("arxiv_id", "", 256)?,
                paper_hash: optional_text("paper_hash", "", 128)?,
                parsed_text: optional_text("parsed_text", "", 20_000_000)?,
                parser_version: optional_text("parser_version", "", 256)?,
                qa_history_json: optional_text("qa_history", "[]", 10_000_000)?,
                images_json: optional_text("images", "[]", 10_000_000)?,
                babel_cache_json: optional_text("babel_cache", "{}", 10_000_000)?,
                page_count: unsigned("page_count", Some(0))?,
                folder_id: optional_text("folder_id", "", 512)?,
                created_at: unsigned("created_at", None)?,
                updated_at: unsigned("updated_at", None)?,
                physical_updated_at_ms: now_unix_ms,
            }))
        }
        "paper.library.delete" => crate::paper_library::Request::Delete {
            paper_id: required_text(&payload, "id", 256)?.to_owned(),
            expected_reference: payload
                .get("expected_reference")
                .map(|value| serde_json::from_value(value.clone()))
                .transpose()
                .map_err(|_| SemanticExecutionError::InvalidPayload)?,
        },
        "paper.library.recent" => crate::paper_library::Request::Recent {
            exclude_paper_hash: optional_text("exclude_paper_hash", "", 128)?,
            limit: usize::try_from(unsigned("limit", Some(40))?)
                .map_err(|_| SemanticExecutionError::InvalidPayload)?,
        },
        "paper.library.list" | "paper.library.summaries" => crate::paper_library::Request::List {
            summaries_only: admitted.operation.name.ends_with("summaries"),
        },
        "paper.library.get" | "paper.library.reader" => crate::paper_library::Request::Get {
            paper_id: required_text(&payload, "id", 256)?.to_owned(),
            include_babel_cache: admitted.operation.name.ends_with("get"),
        },
        "paper.library.inputs" => {
            let offered = payload
                .get("arxiv_ids")
                .and_then(Value::as_array)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            if offered.len() > crate::generated_tofudb_ir::MAX_PAPER_LIBRARY_FANIN_PAPERS {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let mut arxiv_ids = Vec::with_capacity(offered.len());
            for value in offered {
                let normalized = value
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty() && value.chars().count() <= 256)
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                if !arxiv_ids.iter().any(|value| value == normalized) {
                    arxiv_ids.push(normalized.to_owned());
                }
            }
            crate::paper_library::Request::Inputs {
                arxiv_ids,
                max_text_characters: usize::try_from(unsigned("max_text_chars", Some(0))?)
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?,
            }
        }
        "paper.library.identity" => {
            let include_text_length = match payload.get("include_text_length") {
                None => true,
                Some(Value::Bool(value)) => *value,
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            let max_text_characters = match payload.get("max_text_chars") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    usize::try_from(
                        value
                            .as_u64()
                            .ok_or(SemanticExecutionError::InvalidPayload)?,
                    )
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?,
                ),
            };
            crate::paper_library::Request::Identity {
                paper_hash: required_text(&payload, "paper_hash", 128)?.to_owned(),
                max_text_characters,
                include_text_length,
            }
        }
        "paper.library.title.backfill" => crate::paper_library::Request::TitleBackfill {
            paper_hash: required_text(&payload, "paper_hash", 128)?.to_owned(),
            title: required_text(&payload, "title", 1_000)?.to_owned(),
            updated_at_seconds: now_unix_ms / 1_000,
            physical_updated_at_ms: now_unix_ms,
        },
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    request.validate().map_err(map_storage_error)?;
    let command_effects = if admitted.operation.kind.mutates_state() {
        let mut replay_payload = payload.clone();
        for field in ["parsed_text", "qa_history", "images", "babel_cache"] {
            if let Some(value) = replay_payload.remove(field) {
                let encoded = canonical_json(&value)?;
                replay_payload.insert(
                    format!("{field}_sha256"),
                    Value::String(format!("{:x}", Sha256::digest(&encoded))),
                );
                replay_payload.insert(format!("{field}_bytes"), Value::from(encoded.len()));
            }
        }
        Some(command_effects_with_outbox(
            admitted,
            &payload,
            now_unix_ms,
            canonical_json(&json!({
                "operation": admitted.operation.name,
                "payload": replay_payload,
                "contentAuthority": "owner-bound-paper-library-documents",
            }))?,
        )?)
    } else {
        None
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::PaperLibrary { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(super) fn compile_paper(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = positive_identity(&payload, "user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let optional_text = |field: &str, maximum: usize| match payload.get(field) {
        None => Ok(String::new()),
        Some(Value::String(value)) if value.chars().count() <= maximum => Ok(value.clone()),
        _ => Err(SemanticExecutionError::InvalidPayload),
    };
    let request = match admitted.operation.name {
        "paper.note.list" => crate::paper::Request::NoteList {
            paper_hash: required_text(&payload, "paper_hash", 128)?.to_owned(),
            lang: optional_text("lang", 64)?,
        },
        "paper.note.create" => crate::paper::Request::NoteCreate {
            note_id: required_text(&payload, "id", 256)?.to_owned(),
            paper_hash: required_text(&payload, "paper_hash", 128)?.to_owned(),
            lang: optional_text("lang", 64)?,
            anchor: match payload.get("anchor") {
                None => Map::new(),
                Some(Value::Object(anchor)) => anchor.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            },
            note: required_text(&payload, "note", 100_000)?.to_owned(),
            created_at: payload
                .get("created_at")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?,
            updated_at: payload
                .get("updated_at")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?,
            physical_updated_at_ms: now_unix_ms,
        },
        "paper.note.update" => crate::paper::Request::NoteUpdate {
            note_id: required_text(&payload, "id", 256)?.to_owned(),
            note: required_text(&payload, "note", 100_000)?.to_owned(),
            updated_at: payload
                .get("updated_at")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?,
            physical_updated_at_ms: now_unix_ms,
        },
        "paper.note.delete" => crate::paper::Request::NoteDelete {
            note_id: required_text(&payload, "id", 256)?.to_owned(),
        },
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    request.validate().map_err(map_storage_error)?;
    let command_effects = if admitted.operation.kind.mutates_state() {
        let mut replay_payload = payload.clone();
        for field in ["note", "anchor"] {
            if let Some(value) = replay_payload.remove(field) {
                let encoded = canonical_json(&value)?;
                replay_payload.insert(
                    format!("{field}_sha256"),
                    Value::String(format!("{:x}", Sha256::digest(&encoded))),
                );
                replay_payload.insert(format!("{field}_bytes"), Value::from(encoded.len()));
            }
        }
        Some(command_effects_with_outbox(
            admitted,
            &payload,
            now_unix_ms,
            canonical_json(&json!({
                "operation": admitted.operation.name,
                "payload": replay_payload,
                "contentAuthority": "owner-bound-paper-note-document",
            }))?,
        )?)
    } else {
        None
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::Paper { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(super) fn compile_raw_archive(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = positive_identity(&payload, "user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let unsigned = |field: &str, default: Option<u64>| -> Result<u64, SemanticExecutionError> {
        match payload.get(field) {
            None => default.ok_or(SemanticExecutionError::InvalidPayload),
            Some(value) => value.as_u64().ok_or(SemanticExecutionError::InvalidPayload),
        }
    };
    let decoded_part = |field: &str| -> Result<Vec<u8>, SemanticExecutionError> {
        let encoded = payload
            .get(field)
            .and_then(Value::as_str)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| SemanticExecutionError::InvalidPayload)
    };
    let request = match admitted.operation.name {
        "raw_archive.put" => crate::raw_archive::Request::Put {
            archive_id: required_text(&payload, "archive_id", 160)?.to_owned(),
            conversation_id: required_text(&payload, "conversation_id", 128)?.to_owned(),
            turn_id: required_text(&payload, "turn_id", 128)?.to_owned(),
            attempt_id: required_text(&payload, "attempt_id", 128)?.to_owned(),
            task_id: required_text(&payload, "task_id", 256)?.to_owned(),
            round_num: unsigned("round_num", None)?,
            transport_attempt: unsigned("transport_attempt", Some(0))?,
            request_blob: decoded_part("request_blob_b64")?,
            response_blob: decoded_part("response_blob_b64")?,
            request_bytes: unsigned("request_bytes", None)?,
            response_bytes: unsigned("response_bytes", None)?,
            request_sha256: required_text(&payload, "request_sha256", 64)?.to_owned(),
            response_sha256: required_text(&payload, "response_sha256", 64)?.to_owned(),
            integrity: required_text(&payload, "integrity", 16)?.to_owned(),
            // Legacy coerces with `payload.get(key) or default`: every falsy
            // JSON value maps to the default while a truthy value of the wrong
            // shape is a protocol error.
            truncation_reason: match payload.get("truncation_reason") {
                None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
                Some(Value::Number(value)) if value.as_f64() == Some(0.0) => String::new(),
                Some(Value::String(value)) if value.is_empty() => String::new(),
                Some(Value::Array(value)) if value.is_empty() => String::new(),
                Some(Value::Object(value)) if value.is_empty() => String::new(),
                Some(Value::String(value)) => value.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            },
            summary: match payload.get("summary") {
                None | Some(Value::Null) | Some(Value::Bool(false)) => Map::new(),
                Some(Value::Number(value)) if value.as_f64() == Some(0.0) => Map::new(),
                Some(Value::String(value)) if value.is_empty() => Map::new(),
                Some(Value::Array(value)) if value.is_empty() => Map::new(),
                Some(Value::Object(summary)) => summary.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            },
            budget_bytes: unsigned("budget_bytes", None)?,
            min_free_bytes: unsigned("min_free_bytes", Some(0))?,
            available_free_bytes: unsigned("available_free_bytes", Some(0))?,
            created_at_ms: now_unix_ms,
        },
        "raw_archive.list" => crate::raw_archive::Request::List {
            task_id: required_text(&payload, "task_id", 256)?.to_owned(),
            round_num: payload
                .get("round_num")
                .map(|value| value.as_u64().ok_or(SemanticExecutionError::InvalidPayload))
                .transpose()?,
            limit: usize::try_from(unsigned("limit", Some(16))?)
                .map_err(|_| SemanticExecutionError::InvalidPayload)?,
        },
        "raw_archive.read" => crate::raw_archive::Request::Read {
            task_id: required_text(&payload, "task_id", 256)?.to_owned(),
            archive_id: required_text(&payload, "archive_id", 160)?.to_owned(),
            part: required_text(&payload, "part", 16)?.to_owned(),
            offset: usize::try_from(unsigned("offset", Some(0))?)
                .map_err(|_| SemanticExecutionError::InvalidPayload)?,
            limit: usize::try_from(unsigned("limit", Some(256 * 1024))?)
                .map_err(|_| SemanticExecutionError::InvalidPayload)?,
        },
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    request.validate().map_err(map_storage_error)?;
    let command_effects = if admitted.operation.kind.mutates_state() {
        let mut replay_payload = payload.clone();
        replay_payload.remove("request_blob_b64");
        replay_payload.remove("response_blob_b64");
        Some(command_effects_with_outbox(
            admitted,
            &payload,
            now_unix_ms,
            canonical_json(&json!({
                "operation": admitted.operation.name,
                "payload": replay_payload,
                "contentAuthority": "owner-bound-raw-archive-blob",
            }))?,
        )?)
    } else {
        None
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::RawArchive { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

fn parse_research_artifact(
    row: &Map<String, Value>,
    publication_only: bool,
    now_unix_ms: u64,
) -> Result<crate::research::ArtifactUpsertRequest, SemanticExecutionError> {
    let optional_text = |field: &str, maximum: usize| match row.get(field) {
        None => Ok(String::new()),
        Some(Value::String(value)) if value.chars().count() <= maximum => Ok(value.clone()),
        _ => Err(SemanticExecutionError::InvalidPayload),
    };
    let lang_key = required_text(row, "lang_key", 64)?.to_owned();
    if !(lang_key.starts_with("survey:") || lang_key.starts_with("ideate:")) {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    Ok(crate::research::ArtifactUpsertRequest {
        publication_only,
        paper_hash: required_text(row, "paper_hash", 128)?.to_owned(),
        lang_key,
        report: optional_text("report", 10_000_000)?,
        model: optional_text("model", 512)?,
        meta: row
            .get("meta")
            .and_then(Value::as_object)
            .cloned()
            .ok_or(SemanticExecutionError::InvalidPayload)?,
        created_at: row
            .get("created_at")
            .and_then(Value::as_u64)
            .ok_or(SemanticExecutionError::InvalidPayload)?,
        updated_at_ms: now_unix_ms,
    })
}

fn compile_research_publication_pair(
    pair: &Value,
    now_unix_ms: u64,
    first_slot: usize,
) -> Result<Vec<TransactionIrStep>, SemanticExecutionError> {
    let invalid = SemanticExecutionError::InvalidPayload;
    let [survey, ideas] = pair.as_array().ok_or_else(|| invalid.clone())?.as_slice() else {
        return Err(invalid);
    };
    let survey = parse_research_artifact(
        survey.as_object().ok_or_else(|| invalid.clone())?,
        true,
        now_unix_ms,
    )?;
    let ideas = parse_research_artifact(
        ideas.as_object().ok_or_else(|| invalid.clone())?,
        true,
        now_unix_ms,
    )?;
    let language = survey
        .lang_key
        .strip_prefix("survey:")
        .ok_or_else(|| invalid.clone())?;
    if !matches!(language, "en" | "zh")
        || ideas.lang_key.strip_prefix("ideate:") != Some(language)
        || survey.paper_hash != ideas.paper_hash
        || survey.meta.get("kind").and_then(Value::as_str) != Some("survey")
        || ideas.meta.get("kind").and_then(Value::as_str) != Some("ideate")
        || survey
            .meta
            .get("direction")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            != ideas.meta.get("direction").and_then(Value::as_str)
        || survey
            .meta
            .get("direction")
            .and_then(Value::as_str)
            .is_none_or(|value| value.trim().is_empty())
        || survey.created_at != ideas.created_at
    {
        return Err(invalid);
    }
    [survey, ideas]
        .into_iter()
        .enumerate()
        .map(|(slot, row)| {
            let request = crate::research::ResearchRequest::ArtifactUpsert(row);
            request.validate().map_err(map_storage_error)?;
            Ok(TransactionIrStep::Research {
                request,
                slot: slot + first_slot,
            })
        })
        .collect()
}

pub(super) fn compile_research(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = positive_identity(&payload, "user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    if admitted.operation.name == "research.artifact.upsert" {
        if let Some(pair) = payload.get("publication_pair") {
            let steps = compile_research_publication_pair(pair, now_unix_ms, 0)?;
            let encoded = canonical_json(pair)?;
            return Ok(TransactionIr {
                tenant_id,
                owner_user_id,
                operation: admitted.operation.name.to_owned(),
                operation_kind: admitted.operation.kind,
                steps,
                result: TransactionIrResult::SlotArray { slots: vec![0, 1] },
                command_effects: Some(command_effects_with_outbox(
                    admitted,
                    &payload,
                    now_unix_ms,
                    canonical_json(&json!({
                        "operation": admitted.operation.name,
                        "payload": {
                            "user_id": owner_user_id,
                            "publication_pair_sha256": format!("{:x}", Sha256::digest(&encoded)),
                            "publication_pair_bytes": encoded.len(),
                        },
                        "contentAuthority": "owner-bound-research-artifact-blob",
                    }))?,
                )?),
            });
        }
    }
    let request = match admitted.operation.name {
        "research.artifact.upsert" => crate::research::ResearchRequest::ArtifactUpsert(
            parse_research_artifact(&payload, false, now_unix_ms)?,
        ),
        "research.artifacts.get" => {
            let lang = required_text(&payload, "lang", 32)?.to_owned();
            if lang.contains(':') {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            crate::research::ResearchRequest::ArtifactsGet {
                paper_hash: required_text(&payload, "paper_hash", 128)?.to_owned(),
                lang,
            }
        }
        "research.directions.list" => crate::research::ResearchRequest::DirectionsList {
            limit: usize::try_from(optional_nonnegative_integer(&payload, "limit", 50)?)
                .ok()
                .filter(|limit| (1..=1000).contains(limit))
                .ok_or(SemanticExecutionError::InvalidPayload)?,
        },
        "research.workspace.get" => crate::research::ResearchRequest::WorkspaceGet {
            paper_hash: required_text(&payload, "paper_hash", 128)?.to_owned(),
            lang: required_text(&payload, "lang", 8)?.to_owned(),
        },
        "research.workspace.put" => {
            let invalid = SemanticExecutionError::InvalidPayload;
            let (owner, action, revision_key) = match (
                payload.get("manuscript_settlement"),
                payload.get("analysis_settlement"),
            ) {
                (None, None) => (None, "", "expected_revision"),
                (Some(settlement), None)
                    if payload["expected_revision"] == "research-manuscript-resume/v1" =>
                {
                    (
                        Some(settlement.as_object().ok_or_else(|| invalid.clone())?),
                        "manuscript",
                        "manuscript_expected_revision",
                    )
                }
                (None, Some(settlement))
                    if payload["expected_revision"] == "research-analysis-resume/v1" =>
                {
                    (
                        Some(settlement.as_object().ok_or_else(|| invalid.clone())?),
                        "analyze",
                        "analysis_expected_revision",
                    )
                }
                _ => return Err(invalid),
            };
            let expected_revision = payload
                .get(revision_key)
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid.clone())?;
            let paper_hash = required_text(&payload, "paper_hash", 128)?.to_owned();
            let lang = required_text(&payload, "lang", 8)?.to_owned();
            let workspace = payload
                .get("workspace")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| invalid.clone())?;
            let action_settlement = owner
                .map(|owner| {
                    #[cfg(not(feature = "native-runtime-checkpoints"))]
                    if !cfg!(feature = "native-runtime-checkpoints") {
                        return Err(SemanticExecutionError::UnsupportedOperation);
                    }
                    let terminal = owner
                        .get("terminal")
                        .filter(|row| row.is_object())
                        .ok_or_else(|| invalid.clone())?;
                    let response_digest = required_text(owner, "response_digest", 64)?;
                    if terminal["schema_version"] != 1
                        || terminal["user_id"] != owner_user_id
                        || terminal["action"] != action
                        || terminal["status"] != "done"
                        || terminal["replay_allowed"] != false
                        || terminal["direction_hash"] != paper_hash
                        || terminal["lang"] != lang
                        || terminal["expected_revision"] != expected_revision
                        || terminal["committed_workspace_revision"].as_u64()
                            != expected_revision.checked_add(1)
                        || terminal["result"]["workspace"].as_object() != Some(&workspace)
                        || payload.get("artifact_proof").is_some()
                        || response_digest.len() != 64
                        || !response_digest
                            .bytes()
                            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
                    {
                        return Err(invalid.clone());
                    }
                    let analysis = if action == "analyze" {
                        let evidence = owner
                            .get("evidence")
                            .and_then(crate::research::AnalysisEvidence::parse)
                            .ok_or_else(|| invalid.clone())?;
                        if terminal["result"]["action"] != "analyze"
                            || !terminal["result"]["tool_receipts"]
                                .as_array()
                                .is_some_and(Vec::is_empty)
                            || !terminal["result"]["usage_snapshot"].is_object()
                            || terminal["result"]["usage_snapshot"] != terminal["usage_snapshot"]
                        {
                            return Err(invalid.clone());
                        }
                        Some(evidence)
                    } else {
                        None
                    };
                    Ok(crate::research::ActionSettlement {
                        terminal: terminal.clone(),
                        response_digest: response_digest.to_owned(),
                        analysis,
                    })
                })
                .transpose()?;
            crate::research::ResearchRequest::WorkspacePut {
                action_settlement,
                artifact_proof: payload
                    .get("artifact_proof")
                    .filter(|v| !v.is_null())
                    .cloned(),
                paper_hash,
                lang,
                expected_revision,
                updated_at_seconds: payload
                    .get("updated_at")
                    .and_then(Value::as_u64)
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                workspace,
                physical_updated_at_ms: now_unix_ms,
            }
        }
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    request.validate().map_err(map_storage_error)?;
    let command_effects = if admitted.operation.kind.mutates_state() {
        let mut replay_payload = payload.clone();
        let content_authority = if admitted.operation.name == "research.artifact.upsert" {
            let report = replay_payload
                .remove("report")
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default();
            replay_payload.insert(
                "report_sha256".to_owned(),
                Value::String(format!("{:x}", Sha256::digest(report.as_bytes()))),
            );
            replay_payload.insert("report_bytes".to_owned(), Value::from(report.len()));
            "owner-bound-research-artifact-blob"
        } else {
            let workspace = replay_payload.remove("workspace").unwrap_or(Value::Null);
            let encoded = canonical_json(&workspace)?;
            replay_payload.insert(
                "workspace_sha256".to_owned(),
                Value::String(format!("{:x}", Sha256::digest(&encoded))),
            );
            replay_payload.insert("workspace_bytes".to_owned(), Value::from(encoded.len()));
            "owner-bound-research-workspace-blob"
        };
        let outbox_payload = canonical_json(&json!({
            "operation": admitted.operation.name,
            "payload": replay_payload,
            "contentAuthority": content_authority,
        }))?;
        Some(command_effects_with_outbox(
            admitted,
            &payload,
            now_unix_ms,
            outbox_payload,
        )?)
    } else {
        None
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::Research { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(super) fn compile_knowledge(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = positive_identity(&payload, "user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let name = admitted.operation.name;
    let bounded_integer = |field: &str, default: u64, range: std::ops::RangeInclusive<u64>| {
        let value = optional_nonnegative_integer(&payload, field, default)?;
        if !range.contains(&value) {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        Ok(value)
    };
    let document_id = || required_text(&payload, "document_id", 128).map(str::to_owned);
    let window = |offset_default: u64| {
        Ok::<(u64, u64), SemanticExecutionError>((
            optional_nonnegative_integer(&payload, "offset", offset_default)?,
            bounded_integer("limit", 80, 1..=200)?,
        ))
    };
    if name == "knowledge.search.candidates" {
        let raw_tokens = match payload.get("tokens") {
            Some(Value::Array(tokens)) => tokens,
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        let mut tokens = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for value in raw_tokens.iter().take(32) {
            let Some(raw) = value
                .as_str()
                .filter(|raw| !raw.is_empty() && raw.chars().count() <= 128)
            else {
                return Err(SemanticExecutionError::InvalidPayload);
            };
            let folded = crate::artifact::python_casefold(raw);
            // Folded terms longer than the index term bound can never match a
            // posting, so legacy IN-matching treats them as absent.
            if folded.chars().count() <= 128 && seen.insert(folded.clone()) {
                tokens.push(folded);
            }
        }
        if tokens.is_empty() {
            return Ok(TransactionIr {
                tenant_id,
                owner_user_id,
                operation: name.to_owned(),
                operation_kind: admitted.operation.kind,
                steps: Vec::new(),
                result: TransactionIrResult::Literal(b"[]".to_vec()),
                command_effects: None,
            });
        }
        let scoped_document = match payload.get("document_id") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(value)) => crate::knowledge::python_strip(value).to_owned(),
            Some(_) => return Err(SemanticExecutionError::InvalidPayload),
        };
        if scoped_document.chars().count() > 128 {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let limit = bounded_integer("limit", 80, 1..=200)?;
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id,
            operation: name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::Knowledge {
                request: crate::knowledge::KnowledgeRequest::SearchCandidates {
                    tokens,
                    document_id: scoped_document,
                    limit,
                },
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"[]".to_vec(),
            },
            command_effects: None,
        });
    }
    let request = match name {
        "knowledge.document.list" => crate::knowledge::KnowledgeRequest::DocumentList,
        "knowledge.document.get" => crate::knowledge::KnowledgeRequest::DocumentGet {
            document_id: document_id()?,
        },
        "knowledge.document.metadata" => crate::knowledge::KnowledgeRequest::DocumentMetadata {
            document_id: document_id()?,
        },
        "knowledge.document.assets" => {
            let (offset, limit) = window(0)?;
            crate::knowledge::KnowledgeRequest::DocumentAssets {
                document_id: document_id()?,
                offset,
                limit,
            }
        }
        "knowledge.document.content" => {
            let (offset, limit) = window(0)?;
            crate::knowledge::KnowledgeRequest::DocumentContent {
                document_id: document_id()?,
                offset,
                limit,
            }
        }
        "knowledge.document.patch" => {
            let updates = payload
                .get("updates")
                .and_then(Value::as_object)
                .filter(|updates| !updates.is_empty())
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let mut scope = None;
            let mut media_metadata_json = None;
            for (field, value) in updates {
                let text = value
                    .as_str()
                    .ok_or(SemanticExecutionError::InvalidPayload)?
                    .to_owned();
                match field.as_str() {
                    "scope" => scope = Some(text),
                    "media_metadata_json" => media_metadata_json = Some(text),
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                }
            }
            crate::knowledge::KnowledgeRequest::DocumentPatch {
                document_id: document_id()?,
                expected_scope_and_digest: match (
                    payload.get("expected_scope"),
                    payload.get("expected_sha256"),
                ) {
                    (None, None) => None,
                    (Some(Value::String(expected)), Some(Value::String(digest)))
                        if media_metadata_json.is_none() && scope.is_some() =>
                    {
                        Some((expected.clone(), digest.to_ascii_lowercase()))
                    }
                    _ => return Err(SemanticExecutionError::InvalidPayload),
                },
                scope,
                media_metadata_json,
                now_unix_ms,
            }
        }
        "knowledge.document.find_digest" => {
            crate::knowledge::KnowledgeRequest::DocumentFindDigest {
                sha256: required_text(&payload, "sha256", 64)?.to_ascii_lowercase(),
            }
        }
        "knowledge.document.create" | "knowledge.document.replace" => {
            let document = crate::knowledge::validate_document(
                payload
                    .get("document")
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
            )
            .map_err(map_storage_error)?;
            if name == "knowledge.document.create" {
                if required_text(&payload, "document_id", 128)? != document.id {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                crate::knowledge::KnowledgeRequest::DocumentCreate {
                    document,
                    now_unix_ms,
                }
            } else {
                crate::knowledge::KnowledgeRequest::DocumentReplace {
                    document,
                    expected_updated_at: payload
                        .get("expected_updated_at")
                        .map(|value| {
                            value
                                .as_f64()
                                .filter(|value| value.is_finite() && *value >= 0.0)
                                .ok_or(SemanticExecutionError::InvalidPayload)
                        })
                        .transpose()?,
                    now_unix_ms,
                }
            }
        }
        "knowledge.document.delete" => crate::knowledge::KnowledgeRequest::DocumentDelete {
            document_id: document_id()?,
            now_unix_ms,
            expected_scope: match payload.get("expected_scope") {
                None => None,
                Some(Value::String(scope)) => Some(scope.clone()),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            },
        },
        "knowledge.settings.get" => crate::knowledge::KnowledgeRequest::SettingsGet,
        "knowledge.settings.patch" => {
            let optional_bool = |field: &str| match payload.get(field) {
                None => Ok(None),
                Some(Value::Bool(value)) => Ok(Some(*value)),
                Some(_) => Err(SemanticExecutionError::InvalidPayload),
            };
            crate::knowledge::KnowledgeRequest::SettingsPatch {
                enabled: optional_bool("enabled")?,
                visual_enrichment: optional_bool("visual_enrichment")?,
                now_unix_ms,
            }
        }
        "knowledge.availability" => crate::knowledge::KnowledgeRequest::Availability,
        "knowledge.asset.get" => crate::knowledge::KnowledgeRequest::AssetGet {
            asset_id: required_text(&payload, "asset_id", 128)?.to_owned(),
        },
        "knowledge.enrichment.activity" => crate::knowledge::KnowledgeRequest::EnrichmentActivity,
        "knowledge.enrichment.owners" => crate::knowledge::KnowledgeRequest::EnrichmentOwners {
            limit: bounded_integer("limit", 512, 1..=512)?,
            after_user_id: bounded_integer("after_user_id", 0, 0..=i64::MAX as u64)?,
        },
        "knowledge.asset.claim" => crate::knowledge::KnowledgeRequest::AssetClaim { now_unix_ms },
        "knowledge.asset.update" => {
            let updates_object = payload
                .get("updates")
                .and_then(Value::as_object)
                .filter(|updates| !updates.is_empty())
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let mut updates = Vec::with_capacity(updates_object.len());
            for (field, value) in updates_object {
                updates.push((
                    field.clone(),
                    value
                        .as_str()
                        .ok_or(SemanticExecutionError::InvalidPayload)?
                        .to_owned(),
                ));
            }
            // Legacy validates chunk field types only after the asset
            // existence check, so any JSON value passes through to the
            // handler here.
            let optional_chunk_text = |field: &str| {
                Ok::<Option<Value>, SemanticExecutionError>(payload.get(field).cloned())
            };
            crate::knowledge::KnowledgeRequest::AssetUpdate {
                asset_id: required_text(&payload, "asset_id", 128)?.to_owned(),
                updates,
                expected_claim_updated_at: payload
                    .get("expected_claim_updated_at")
                    .map(|value| value.as_f64().ok_or(SemanticExecutionError::InvalidPayload))
                    .transpose()?,
                chunk_content: optional_chunk_text("chunk_content")?,
                chunk_search_text: optional_chunk_text("chunk_search_text")?,
                now_unix_ms,
            }
        }
        "knowledge.assets.mark_no_vision" => {
            crate::knowledge::KnowledgeRequest::AssetsMarkNoVision { now_unix_ms }
        }
        "knowledge.catalog" => {
            let filter_text = |field: &str, default: &str| match payload.get(field) {
                None | Some(Value::Null) => Ok(default.to_owned()),
                Some(Value::String(value)) if value.is_empty() => Ok(default.to_owned()),
                Some(Value::String(value)) => Ok(value.to_lowercase()),
                Some(_) => Err(SemanticExecutionError::InvalidPayload),
            };
            let query = match payload.get("query") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(value)) => crate::knowledge::python_strip(value).to_owned(),
                Some(_) => return Err(SemanticExecutionError::InvalidPayload),
            };
            if query.chars().count() > 200 {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            crate::knowledge::KnowledgeRequest::Catalog {
                page: bounded_integer("page", 1, 1..=u64::MAX)?,
                page_size: bounded_integer("page_size", 30, 1..=100)?,
                query,
                category: filter_text("category", "all")?,
                sort: filter_text("sort", "updated_desc")?,
            }
        }
        "knowledge.owner.clear" => crate::knowledge::KnowledgeRequest::OwnerClear,
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    request.validate().map_err(map_storage_error)?;
    let command_effects = if admitted.operation.kind.mutates_state() {
        let mut replay_payload = payload.clone();
        let content_authority = match name {
            "knowledge.document.create" | "knowledge.document.replace" => {
                let document = replay_payload.remove("document").unwrap_or(Value::Null);
                let encoded = canonical_json(&document)?;
                replay_payload.insert(
                    "document_sha256".to_owned(),
                    Value::String(format!("{:x}", Sha256::digest(&encoded))),
                );
                replay_payload.insert("document_bytes".to_owned(), Value::from(encoded.len()));
                "owner-bound-knowledge-document-blob"
            }
            "knowledge.asset.update" => {
                if let Some(updates) = replay_payload.remove("updates") {
                    let encoded = canonical_json(&updates)?;
                    replay_payload.insert(
                        "updates_sha256".to_owned(),
                        Value::String(format!("{:x}", Sha256::digest(&encoded))),
                    );
                    replay_payload.insert("updates_bytes".to_owned(), Value::from(encoded.len()));
                }
                for field in ["chunk_content", "chunk_search_text"] {
                    if let Some(text) = replay_payload
                        .remove(field)
                        .and_then(|value| value.as_str().map(str::to_owned))
                    {
                        replay_payload.insert(
                            format!("{field}_sha256"),
                            Value::String(format!("{:x}", Sha256::digest(text.as_bytes()))),
                        );
                        replay_payload.insert(format!("{field}_bytes"), Value::from(text.len()));
                    }
                }
                "owner-bound-knowledge-asset-blob"
            }
            _ => "owner-bound-knowledge-mutation",
        };
        Some(command_effects_with_outbox(
            admitted,
            &payload,
            now_unix_ms,
            canonical_json(&json!({
                "operation": name,
                "payload": replay_payload,
                "contentAuthority": content_authority,
            }))?,
        )?)
    } else {
        None
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id,
        operation: name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::Knowledge { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(super) fn compile_daily_cost(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let owner_user_id = positive_identity(&payload, "user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let (steps, result) = match admitted.operation.name {
        "daily_cost.month" => {
            let year = payload
                .get("year")
                .and_then(Value::as_u64)
                .filter(|value| (1970..=9999).contains(value))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let month = payload
                .get("month")
                .and_then(Value::as_u64)
                .filter(|value| (1..=12).contains(value))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::DailyCostMonth {
                    year,
                    month,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"[]".to_vec(),
                },
            )
        }
        "daily_cost.latest" => (
            vec![TransactionIrStep::DailyCostLatest { slot: 0 }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "daily_cost.persisted_dates" => {
            let values = payload
                .get("dates")
                .and_then(Value::as_array)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let mut dates = Vec::with_capacity(values.len());
            let mut seen_dates = std::collections::HashSet::with_capacity(values.len());
            for value in values {
                let date = value
                    .as_str()
                    .filter(|date| crate::daily_cost::valid_date(date))
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                if seen_dates.insert(date) {
                    dates.push(date.to_owned());
                }
            }
            (
                vec![TransactionIrStep::DailyCostPersistedDates { dates, slot: 0 }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: br#"{"dates":[]}"#.to_vec(),
                },
            )
        }
        "daily_cost.upsert" => {
            let date = required_text(&payload, "date", 10)?;
            if !crate::daily_cost::valid_date(date) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let cost = payload
                .get("cost")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && (0.0..=1_000_000_000.0).contains(value))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let conversations = match payload.get("conversations") {
                None => serde_json::Map::new(),
                Some(Value::Object(value)) => value.clone(),
                Some(_) => return Err(SemanticExecutionError::InvalidPayload),
            };
            let conversations_json = canonical_json(&Value::Object(conversations))?;
            let computed_at = payload
                .get("computed_at")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::DailyCostUpsert {
                    date: date.to_owned(),
                    cost,
                    conversations_json,
                    computed_at,
                    updated_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "daily_cost.delete" => {
            let date = match payload.get("date") {
                None | Some(Value::Null) => None,
                Some(Value::String(date)) if crate::daily_cost::valid_date(date) => {
                    Some(date.clone())
                }
                Some(_) => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::DailyCostDelete { date, slot: 0 }],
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

fn scheduler_integer(value: &Value) -> Result<i64, SemanticExecutionError> {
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

fn scheduler_optional_text(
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

fn scheduler_truncated_text(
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
            if !value.is_string() && !value.is_null() {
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

pub(super) fn compile_scheduler(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    use tofu_contracts::optimizer_run::{builtin_ensure, BUILTIN_FIELD};
    let payload = payload_object(&admitted.request.payload)?;
    let optimizer_builtin = payload.contains_key(BUILTIN_FIELD);
    if optimizer_builtin && payload[BUILTIN_FIELD].as_bool() != Some(true) {
        return Err(SemanticExecutionError::InvalidPayload);
    }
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
            if optimizer_builtin && !builtin_ensure(&payload) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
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
                optimizer_builtin,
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
            optimizer_builtin,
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

pub(super) fn timer_id(payload: &Map<String, Value>) -> Result<String, SemanticExecutionError> {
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

pub(super) fn compile_orchestration(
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

pub(super) fn compile_integration_workspace(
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

pub(super) fn compile_swarm(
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

pub(super) fn compile_queue(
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

pub(super) fn compile_timer(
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
                    fields.as_object().unwrap(),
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

pub(super) fn compile_coordinator_report(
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

pub(super) fn compile_router_report_notice(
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

pub(super) fn compile_project_brain(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    if admitted.operation.name == "project_brain.cutover.status" {
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: admitted.request.owner_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: Vec::new(),
            result: TransactionIrResult::Literal(canonical_json(&json!({"complete": true}))?),
            command_effects: None,
        });
    }
    if admitted.operation.name == "project_brain.cutover" {
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: admitted.request.owner_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: Vec::new(),
            result: TransactionIrResult::Literal(canonical_json(&json!({
                "ok": true,
                "alreadyComplete": true,
                "projects": 0
            }))?),
            command_effects: Some(command_effects(admitted, &payload, now_unix_ms)?),
        });
    }
    if admitted.operation.name == "project_brain.recovery.snapshot" {
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id: admitted.request.owner_id,
            operation: admitted.operation.name.to_owned(),
            // The wire operation remains maintenance (including command-ID
            // admission), but this plan only reads. Query IR also validates
            // that no future step can silently add writes or receipts, and
            // permits execution on the same pinned replicas as normal reads.
            operation_kind: crate::generated_storage_operations::StorageOperationKind::Query,
            steps: vec![TransactionIrStep::ProjectBrainRecoverySnapshot {
                cursor: payload
                    .get("cursor")
                    .filter(|value| !value.is_null())
                    .map(|value| {
                        serde_json::from_value(value.clone())
                            .map_err(|_| SemanticExecutionError::InvalidPayload)
                    })
                    .transpose()?,
                include_cancelled: match payload.get("include_cancelled") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(value)) => *value,
                    Some(_) => return Err(SemanticExecutionError::InvalidPayload),
                },
                slot: 0,
            }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
            command_effects: None,
        });
    }
    let owner_user_id = positive_identity(&payload, "owner_user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    if admitted.operation.name == "project_brain.active.list" {
        return Ok(TransactionIr {
            tenant_id,
            owner_user_id,
            operation: admitted.operation.name.to_owned(),
            operation_kind: admitted.operation.kind,
            steps: vec![TransactionIrStep::ProjectBrainActiveList { slot: 0 }],
            result: TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
            command_effects: None,
        });
    }
    let raw_project_key = required_text(&payload, "project_key", 4096)?;
    let project_key = crate::project_brain::normalize_project_key(raw_project_key)
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    let (steps, result) = if admitted.operation.name == "project_brain.get" {
        (
            vec![TransactionIrStep::ProjectBrainGet {
                project_key,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        )
    } else if admitted.operation.name == "project_brain.rebuild" {
        (
            vec![TransactionIrStep::ProjectBrainRebuild {
                project_key,
                timestamp: now_unix_ms,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        )
    } else {
        let action = match admitted.operation.name {
            "project_brain.work.start" => crate::project_brain::CommandAction::WorkStart,
            "project_brain.work.refine" => crate::project_brain::CommandAction::WorkRefine,
            "project_brain.work.change" => crate::project_brain::CommandAction::WorkChange,
            "project_brain.work.finish" => crate::project_brain::CommandAction::WorkFinish,
            "project_brain.narrative.add" => crate::project_brain::CommandAction::NarrativeAdd,
            "project_brain.checker.register" => {
                crate::project_brain::CommandAction::CheckerRegister
            }
            "project_brain.checker.result" => crate::project_brain::CommandAction::CheckerResult,
            "project_brain.decision.promote" => {
                crate::project_brain::CommandAction::DecisionPromote
            }
            "project_brain.watch.add" => crate::project_brain::CommandAction::WatchAdd,
            "project_brain.watch.update" => crate::project_brain::CommandAction::WatchUpdate,
            "project_brain.watch.delete" => crate::project_brain::CommandAction::WatchDelete,
            "project_brain.cursor.prepare" => crate::project_brain::CommandAction::CursorPrepare,
            "project_brain.cursor.confirm" => crate::project_brain::CommandAction::CursorConfirm,
            _ => return Err(SemanticExecutionError::UnsupportedOperation),
        };
        let timestamp = match payload.get("timestamp") {
            None => now_unix_ms,
            Some(value) => value
                .as_u64()
                .filter(|value| *value <= i64::MAX as u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?,
        };
        (
            vec![TransactionIrStep::ProjectBrainCommand {
                project_key,
                action,
                payload_json: canonical_json(&Value::Object(payload.clone()))?,
                timestamp,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        )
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

pub(super) fn compile_browser_site_observation(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let owner_user_id = positive_identity(&payload, "owner_user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let origin = required_text(&payload, "origin", 512)?.to_owned();
    let route_family = required_text(&payload, "route_family", 512)?.to_owned();
    let operation = required_text(&payload, "operation", 64)?.to_owned();
    if !crate::browser_site_observation::valid_identity(&origin, &route_family, &operation) {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    let (steps, result) = match admitted.operation.name {
        "browser.site_observation.get" => {
            let now_ms = payload
                .get("now_ms")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::BrowserSiteObservationGet {
                    origin,
                    route_family,
                    operation,
                    now_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
        "browser.site_observation.record" => {
            let observed_at_ms = payload
                .get("observed_at_ms")
                .and_then(Value::as_u64)
                .filter(|value| *value > 0)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let outcome = required_text(&payload, "outcome", 32)?.to_owned();
            if !matches!(
                outcome.as_str(),
                "success"
                    | "not_observed"
                    | "structure_mismatch"
                    | "not_found"
                    | "auth_challenge"
                    | "rate_limited"
                    | "transient_failure"
                    | "policy_denied"
            ) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let observation_json = if outcome == "success" {
                let observation = payload
                    .get("observation")
                    .filter(|value| value.is_object())
                    .ok_or(SemanticExecutionError::InvalidPayload)?;
                let encoded = canonical_json(observation)?;
                if encoded.len() > crate::generated_tofudb_ir::MAX_BROWSER_SITE_OBSERVATION_BYTES {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                Some(encoded)
            } else {
                None
            };
            (
                vec![TransactionIrStep::BrowserSiteObservationRecord {
                    origin,
                    route_family,
                    operation,
                    outcome,
                    observed_at_ms,
                    observation_json,
                    committed_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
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

fn provider_tenant_label(payload: &Map<String, Value>) -> Result<String, SemanticExecutionError> {
    match payload.get("tenant_id") {
        None => Ok(String::new()),
        Some(Value::String(value)) if value.chars().count() <= 256 => Ok(value.trim().to_owned()),
        _ => Err(SemanticExecutionError::InvalidPayload),
    }
}

fn provider_optional_text(
    payload: &Map<String, Value>,
    field: &str,
    maximum: usize,
) -> Result<String, SemanticExecutionError> {
    match payload.get(field) {
        None => Ok(String::new()),
        Some(Value::String(value)) if value.chars().count() <= maximum => {
            Ok(value.trim().to_owned())
        }
        _ => Err(SemanticExecutionError::InvalidPayload),
    }
}

fn provider_number(
    payload: &Map<String, Value>,
    field: &str,
) -> Result<f64, SemanticExecutionError> {
    let value = payload
        .get(field)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && (0.0..=32_503_680_000.0).contains(value))
        .ok_or(SemanticExecutionError::InvalidPayload)?;
    Ok(if value == 0.0 { 0.0 } else { value })
}

fn provider_physical_milliseconds(value: f64) -> u64 {
    ((value * 1_000.0) as u64).max(1)
}

pub(super) fn compile_model_continuation(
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
    let conversation_id = required_text(&payload, "conversation_id", 256)?.to_owned();
    let lane_id = required_text(&payload, "lane_id", 256)?.to_owned();
    let request = match admitted.operation.name {
        "model_continuation.get" => crate::model_continuation::Request::Get {
            conversation_id,
            lane_id,
        },
        "model_continuation.put" => {
            let projection = payload
                .get("projection")
                .and_then(Value::as_object)
                .cloned()
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            crate::model_continuation::Request::Put {
                conversation_id,
                lane_id,
                projection,
                updated_at_ms: now_unix_ms,
            }
        }
        "model_continuation.delete" => crate::model_continuation::Request::Delete {
            conversation_id,
            lane_id,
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
        owner_user_id: user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::ModelContinuation { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(super) fn compile_invocation(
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
    let request = match admitted.operation.name {
        "invocation.register_child" => crate::invocation::Request::RegisterChild {
            worker_claim: crate::worker_job::PublicationClaim::parse(payload.get("worker_claim"))
                .map_err(|_| SemanticExecutionError::InvalidPayload)?,
            conversation_id: required_text(&payload, "conversation_id", 512)?.to_owned(),
            parent_task_id: required_text(&payload, "parent_task_id", 512)?.to_owned(),
            child_task_id: required_text(&payload, "child_task_id", 512)?.to_owned(),
            created_at: (now_unix_ms / 1000) as i64,
            updated_at_ms: now_unix_ms,
        },
        "invocation.resolve_child" => crate::invocation::Request::ResolveChild {
            archive_scope: required_text(&payload, "archive_scope", 512)?.to_owned(),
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
        owner_user_id: user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::Invocation { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects,
    })
}

pub(super) fn compile_model_routing(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let owner = owner_user_id(&payload)?;
    if owner != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let tenant_label = provider_tenant_label(&payload)?;
    let updated_at = || -> Result<f64, SemanticExecutionError> {
        let value = provider_number(&payload, "updated_at")?;
        if value > MAX_MODEL_ROUTING_TIMESTAMP_SECONDS {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        Ok(value)
    };
    let secret_reference = || {
        required_text(
            &payload,
            "secret_reference",
            MAX_MODEL_ROUTING_SECRET_REFERENCE_CHARACTERS,
        )
        .map(str::to_owned)
    };
    let object_json = |field: &str| -> Result<Vec<u8>, SemanticExecutionError> {
        let object = payload
            .get(field)
            .and_then(Value::as_object)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        let encoded = canonical_json(&Value::Object(object.clone()))?;
        Ok(encoded)
    };
    let (steps, result) = match admitted.operation.name {
        "model_routing.get" => (
            vec![TransactionIrStep::ModelRoutingGet {
                tenant_label,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "model_routing.commit" => {
            let expected_revision =
                optional_nonnegative_integer(&payload, "expected_revision", u64::MAX)?;
            if expected_revision == u64::MAX {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let migration_receipt_json = match payload.get("migration_receipt") {
                None | Some(Value::Null) => None,
                Some(Value::Object(value)) => {
                    let encoded = canonical_json(&Value::Object(value.clone()))?;
                    Some(encoded)
                }
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::ModelRoutingCommit {
                    tenant_label,
                    expected_revision,
                    document_json: object_json("document")?,
                    migration_receipt_json,
                    updated_at: updated_at()?,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "model_routing.migration_receipt" => (
            vec![TransactionIrStep::ModelRoutingMigrationReceiptGet {
                tenant_label,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "model_routing.migration_receipt.put" => (
            vec![TransactionIrStep::ModelRoutingMigrationReceiptPut {
                tenant_label,
                receipt_json: object_json("migration_receipt")?,
                initial_document_json: match payload.get("document") {
                    None | Some(Value::Null) => None,
                    Some(Value::Object(document)) => {
                        let encoded = canonical_json(&Value::Object(document.clone()))?;
                        Some(encoded)
                    }
                    Some(_) => return Err(SemanticExecutionError::InvalidPayload),
                },
                updated_at: updated_at()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        "model_routing.secret.put" => (
            vec![TransactionIrStep::ModelRoutingSecretPut {
                tenant_label,
                secret_reference: secret_reference()?,
                ciphertext: required_text(
                    &payload,
                    "ciphertext",
                    MAX_MODEL_ROUTING_CIPHERTEXT_CHARACTERS,
                )?
                .to_owned(),
                key_hint: provider_optional_text(
                    &payload,
                    "key_hint",
                    MAX_MODEL_ROUTING_KEY_HINT_CHARACTERS,
                )?,
                updated_at: updated_at()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        "model_routing.secret.get" => (
            vec![TransactionIrStep::ModelRoutingSecretGet {
                tenant_label,
                secret_reference: secret_reference()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "model_routing.secret.list" => (
            vec![TransactionIrStep::ModelRoutingSecretList {
                tenant_label,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        "model_routing.secret.delete" => (
            vec![TransactionIrStep::ModelRoutingSecretDelete {
                tenant_label,
                secret_reference: secret_reference()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        "model_routing.secret.prune" => {
            let active_raw = payload
                .get("active_secret_references")
                .and_then(Value::as_array)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let active_secret_references = active_raw
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|reference| !reference.is_empty())
                .map(str::to_owned)
                .collect::<std::collections::BTreeSet<_>>();
            if active_secret_references.iter().any(|reference| {
                reference.chars().count() > MAX_MODEL_ROUTING_SECRET_REFERENCE_CHARACTERS
            }) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::ModelRoutingSecretPrune {
                    tenant_label,
                    active_secret_references,
                    updated_before: payload
                        .get("updated_before")
                        .and_then(Value::as_f64)
                        .filter(|value| {
                            value.is_finite()
                                && (0.0..=MAX_MODEL_ROUTING_TIMESTAMP_SECONDS).contains(value)
                        })
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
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
        .then(|| command_effects(admitted, &payload, now_unix_ms))
        .transpose()?;
    Ok(TransactionIr {
        tenant_id,
        owner_user_id: owner,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result,
        command_effects,
    })
}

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

pub(super) fn worker_job_now(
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

pub(super) fn compile_automation_run(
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

pub(super) fn compile_worker_job(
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
    let (steps, result) = match admitted.operation.name {
        "worker_job.active.list" => {
            let owner = match payload.get("user_id") {
                Some(Value::Null) => None,
                Some(_) => Some(positive_identity(&payload, "user_id")?),
                None => return Err(SemanticExecutionError::InvalidPayload),
            };
            (
                vec![TransactionIrStep::WorkerJobActiveList {
                    task_kinds: worker_job_claim_kinds(&payload)?,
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
                || task_kind == tofu_contracts::router_report_notice::JOB_KIND
                || task_id.starts_with(tofu_contracts::router_report_notice::RELAY_PREFIX)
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

pub(super) fn compile_task_result(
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
            let value = payload
                .get("value")
                .and_then(Value::as_object)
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
            let value_json = canonical_json(&Value::Object(value.clone()))?;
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
                serde_json::from_value(Value::Object(payload.clone()))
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

pub(super) fn compile_tenant_user(
    admitted: AdmittedRequest<'_>,
    authority_now_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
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
    let normalized_email = || -> Result<String, SemanticExecutionError> {
        Ok(required_text(&payload, "email", 320)?.trim().to_lowercase())
    };
    let role = || -> Result<String, SemanticExecutionError> {
        let value = required_text(&payload, "role", 32)?;
        matches!(value, "user" | "admin")
            .then(|| value.to_owned())
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let status = |optional: bool| -> Result<Option<String>, SemanticExecutionError> {
        match payload.get("status") {
            None if optional => Ok(None),
            Some(Value::String(value)) if optional && value.is_empty() => Ok(None),
            Some(Value::String(value))
                if matches!(value.as_str(), "active" | "suspended" | "deleted") =>
            {
                Ok(Some(value.clone()))
            }
            _ => Err(SemanticExecutionError::InvalidPayload),
        }
    };
    let (steps, result) = match admitted.operation.name {
        "tenant.user.create" => {
            let metadata = payload
                .get("metadata")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !metadata.is_object() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::TenantUserCreate {
                    request: crate::tenant_user::CreateRequest {
                        user_id: required_text(&payload, "user_id", 256)?.to_owned(),
                        email: normalized_email()?,
                        password_hash: optional_text("password_hash", 512)?,
                        display_name: optional_text("display_name", 256)?,
                        role: role()?,
                        created_at: payload
                            .get("created_at")
                            .and_then(Value::as_u64)
                            .ok_or(SemanticExecutionError::InvalidPayload)?,
                        metadata,
                        physical_updated_at_ms: authority_now_ms.max(1),
                    },
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
        "tenant.user.get" => {
            let has_user_id = python_truthy(payload.get("user_id"));
            let has_email = python_truthy(payload.get("email"));
            if has_user_id == has_email {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let selector = if has_user_id {
                crate::tenant_user::Selector::UserId(
                    required_text(&payload, "user_id", 256)?.to_owned(),
                )
            } else {
                crate::tenant_user::Selector::Email(normalized_email()?)
            };
            (
                vec![TransactionIrStep::TenantUserGet { selector, slot: 0 }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
        "tenant.user.list" => {
            let limit = usize::try_from(optional_nonnegative_integer(&payload, "limit", 100)?)
                .ok()
                .filter(|value| (1..=MAX_TENANT_USER_LIST_ROWS).contains(value))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let offset = usize::try_from(optional_nonnegative_integer(&payload, "offset", 0)?)
                .ok()
                .filter(|value| *value <= 10_000_000)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            if offset
                .checked_add(limit)
                .is_none_or(|rows| rows > MAX_TENANT_USER_LIST_SCAN_ROWS)
            {
                return Err(crate::resource_exhaustion::semantic_bound(
                    "tenant user list scan exceeds its row bound",
                ));
            }
            (
                vec![TransactionIrStep::TenantUserList {
                    request: crate::tenant_user::ListRequest {
                        status: status(true)?,
                        limit,
                        offset,
                    },
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        tofu_contracts::account_patch::ADMIN_USER_PATCH => {
            let request: tofu_contracts::account_patch::AccountPatch =
                serde_json::from_value(Value::Object(payload.clone()))
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if !request.valid() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::TenantUserPatch {
                    request,
                    authority_now_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
        "tenant.user.set_status" => (
            vec![TransactionIrStep::TenantUserSetStatus {
                user_id: required_text(&payload, "user_id", 256)?.to_owned(),
                status: status(false)?.unwrap(),
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "tenant.user.set_role" => (
            vec![TransactionIrStep::TenantUserSetRole {
                user_id: required_text(&payload, "user_id", 256)?.to_owned(),
                role: role()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "tenant.user.authentication" => (
            vec![TransactionIrStep::TenantUserAuthentication {
                email: normalized_email()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "tenant.user.record_login" => (
            vec![TransactionIrStep::TenantUserRecordLogin {
                user_id: required_text(&payload, "user_id", 256)?.to_owned(),
                last_login_at: payload
                    .get("last_login_at")
                    .and_then(Value::as_u64)
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id: admitted.request.owner_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result,
        command_effects: admitted
            .operation
            .kind
            .mutates_state()
            .then(|| command_effects(admitted, &payload, authority_now_ms))
            .transpose()?,
    })
}

pub(super) fn compile_credential(
    admitted: AdmittedRequest<'_>,
    authority_now_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let optional_trimmed = |field: &str, maximum: usize| match payload.get(field) {
        None => Ok(String::new()),
        Some(Value::String(value)) if value.chars().count() <= maximum => {
            Ok(value.trim().to_owned())
        }
        _ => Err(SemanticExecutionError::InvalidPayload),
    };
    let number = |object: &Map<String, Value>, field: &str| {
        object
            .get(field)
            .and_then(Value::as_f64)
            .filter(|value| {
                value.is_finite()
                    && (0.0..=crate::generated_tofudb_ir::MAX_CREDENTIAL_TIMESTAMP_SECONDS)
                        .contains(value)
            })
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let integer = |object: &Map<String, Value>, field: &str| {
        object
            .get(field)
            .and_then(Value::as_u64)
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let scopes = |value: Option<&Value>, require_nonempty: bool| {
        let values = value
            .and_then(Value::as_array)
            .filter(|values| values.len() <= crate::generated_tofudb_ir::MAX_CREDENTIAL_SCOPES)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        let mut normalized = values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .filter(|scope| !scope.is_empty() && scope.chars().count() <= 128)
                    .map(str::to_owned)
                    .ok_or(SemanticExecutionError::InvalidPayload)
            })
            .collect::<Result<Vec<_>, _>>()?;
        normalized.sort();
        normalized.dedup();
        if require_nonempty && normalized.is_empty() {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        Ok(normalized)
    };
    let boundary = || {
        Ok(crate::credential::Boundary {
            owner_user_id: owner_user_id(&payload)?,
            tenant_label: optional_trimmed("tenant_id", 256)?,
        })
    };
    let create_request = || {
        let metadata = payload
            .get("metadata")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !metadata.is_object() {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let expires_at = match payload.get("expires_at") {
            None | Some(Value::Null) => None,
            Some(_) => Some(number(&payload, "expires_at")?),
        };
        Ok(crate::credential::CreateRequest {
            credential_id: required_text(&payload, "credential_id", 128)?.to_owned(),
            boundary: boundary()?,
            account_user_id: optional_trimmed("account_user_id", 256)?,
            name: required_text(&payload, "name", 80)?.trim().to_owned(),
            prefix: required_text(&payload, "prefix", 32)?.to_owned(),
            secret_hash: required_text(&payload, "secret_hash", 64)?.to_owned(),
            scopes: scopes(payload.get("scopes"), true)?,
            rate_limit_rpm: integer(&payload, "rate_limit_rpm")?,
            rate_limit_tpd: integer(&payload, "rate_limit_tpd")?,
            created_at: number(&payload, "created_at")?,
            expires_at,
            metadata,
            physical_updated_at_ms: authority_now_ms.max(1),
        })
    };
    let credential_id = || required_text(&payload, "credential_id", 128).map(str::to_owned);
    let secret_hash = || required_text(&payload, "secret_hash", 64).map(str::to_owned);
    let result = || TransactionIrResult::SlotOrLiteral {
        slot: 0,
        missing: b"null".to_vec(),
    };
    let (steps, result) = match admitted.operation.name {
        "credential.create" => (
            vec![TransactionIrStep::CredentialCreate {
                request: create_request()?,
                slot: 0,
            }],
            result(),
        ),
        "credential.create_if_owner_empty" => (
            vec![TransactionIrStep::CredentialCreateIfOwnerEmpty {
                request: create_request()?,
                slot: 0,
            }],
            result(),
        ),
        "credential.get" => (
            vec![TransactionIrStep::CredentialGet {
                boundary: boundary()?,
                credential_id: credential_id()?,
                slot: 0,
            }],
            result(),
        ),
        "credential.list" => (
            vec![TransactionIrStep::CredentialList {
                boundary: boundary()?,
                slot: 0,
            }],
            result(),
        ),
        "credential.exists" => (
            vec![TransactionIrStep::CredentialExists {
                boundary: boundary()?,
                slot: 0,
            }],
            result(),
        ),
        "credential.authenticate" => (
            vec![TransactionIrStep::CredentialAuthenticate {
                secret_hash: secret_hash()?,
                now: number(&payload, "now")?,
                slot: 0,
            }],
            result(),
        ),
        "credential.validate" => (
            vec![TransactionIrStep::CredentialValidate {
                secret_hash: secret_hash()?,
                now: number(&payload, "now")?,
                slot: 0,
            }],
            result(),
        ),
        "credential.identify" => (
            vec![TransactionIrStep::CredentialIdentify {
                secret_hash: secret_hash()?,
                slot: 0,
            }],
            result(),
        ),
        "credential.touch"
            if payload.contains_key(tofu_contracts::desktop_device_waits::OBSERVE) =>
        {
            use tofu_contracts::desktop_device_waits::{Observation, OBSERVE};
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "owner_user_id" | "user_id" | OBSERVE))
                || payload.get("owner_user_id").and_then(Value::as_u64)
                    != Some(admitted.request.owner_id)
                || payload
                    .get("user_id")
                    .is_some_and(|id| id.as_u64() != Some(admitted.request.owner_id))
            {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            let observation: Observation = serde_json::from_value(payload[OBSERVE].clone())
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if !observation.valid(authority_now_ms) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::DesktopConnectionObservation {
                    observation: Box::new(observation),
                    now_unix_ms: authority_now_ms,
                    slot: 0,
                }],
                result(),
            )
        }
        "credential.touch" => (
            vec![TransactionIrStep::CredentialTouch {
                boundary: boundary()?,
                credential_id: credential_id()?,
                used_at: number(&payload, "used_at")?,
                touch_if_before: number(&payload, "touch_if_before")?,
                slot: 0,
            }],
            result(),
        ),
        "credential.update" => {
            let updates = payload
                .get("updates")
                .and_then(Value::as_object)
                .filter(|updates| !updates.is_empty())
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            const ALLOWED: [&str; 7] = [
                "name",
                "scopes",
                "rate_limit_rpm",
                "rate_limit_tpd",
                "expires_at",
                "disabled",
                "metadata",
            ];
            if updates.keys().any(|key| !ALLOWED.contains(&key.as_str())) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let name = updates
                .get("name")
                .map(|_| required_text(updates, "name", 80).map(|value| value.trim().to_owned()))
                .transpose()?;
            let scopes = updates
                .get("scopes")
                .map(|value| scopes(Some(value), false))
                .transpose()?;
            let metadata = updates.get("metadata").cloned();
            if metadata.as_ref().is_some_and(|value| !value.is_object()) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let disabled = updates
                .get("disabled")
                .map(|value| {
                    value
                        .as_bool()
                        .ok_or(SemanticExecutionError::InvalidPayload)
                })
                .transpose()?;
            let expires_at = updates
                .get("expires_at")
                .map(|value| {
                    if value.is_null() {
                        Ok(None)
                    } else {
                        number(updates, "expires_at").map(Some)
                    }
                })
                .transpose()?;
            let request = crate::credential::UpdateRequest {
                name,
                scopes,
                rate_limit_rpm: updates
                    .get("rate_limit_rpm")
                    .map(|_| integer(updates, "rate_limit_rpm"))
                    .transpose()?,
                rate_limit_tpd: updates
                    .get("rate_limit_tpd")
                    .map(|_| integer(updates, "rate_limit_tpd"))
                    .transpose()?,
                expires_at,
                disabled,
                metadata,
                physical_updated_at_ms: authority_now_ms.max(1),
            };
            (
                vec![TransactionIrStep::CredentialUpdate {
                    boundary: boundary()?,
                    credential_id: credential_id()?,
                    request,
                    slot: 0,
                }],
                result(),
            )
        }
        "credential.revoke" => (
            vec![TransactionIrStep::CredentialRevoke {
                boundary: boundary()?,
                credential_id: credential_id()?,
                revoked_at: number(&payload, "revoked_at")?,
                slot: 0,
            }],
            result(),
        ),
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id: admitted.request.owner_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result,
        command_effects: admitted
            .operation
            .kind
            .mutates_state()
            .then(|| command_effects(admitted, &payload, authority_now_ms))
            .transpose()?,
    })
}

pub(super) fn compile_billing(
    admitted: AdmittedRequest<'_>,
    authority_now_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let text =
        |field: &str, maximum: usize, required: bool| -> Result<String, SemanticExecutionError> {
            match payload.get(field) {
                None if !required => Ok(String::new()),
                Some(Value::String(value))
                    if (!required || !value.is_empty()) && value.chars().count() <= maximum =>
                {
                    Ok(value.clone())
                }
                _ => Err(SemanticExecutionError::InvalidPayload),
            }
        };
    let unsigned = |field: &str| {
        payload
            .get(field)
            .and_then(Value::as_u64)
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let signed = |field: &str| {
        payload
            .get(field)
            .and_then(Value::as_i64)
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let user = || text("user_id", 200, true);
    let entry = || {
        Ok(crate::billing::LedgerEntry {
            id: text("id", 200, true)?,
            user_id: user()?,
            ts: unsigned("ts")?,
            amount_micro: signed("amount_micro")?,
            kind: text("kind", 64, true)?,
            ref_type: text("ref_type", 100, false)?,
            ref_id: text("ref_id", 300, false)?,
            balance_after_micro: signed("balance_after_micro")?,
            note: text("note", 4000, false)?,
        })
    };
    let result = || TransactionIrResult::SlotOrLiteral {
        slot: 0,
        missing: b"null".to_vec(),
    };
    let now = authority_now_ms / 1000;
    let (steps, result) = match admitted.operation.name {
        "billing.ledger.append" => (
            vec![TransactionIrStep::BillingLedgerAppend {
                entry: entry()?,
                slot: 0,
            }],
            result(),
        ),
        "billing.ledger.find" => (
            vec![TransactionIrStep::BillingLedgerFind {
                user_id: user()?,
                kind: text("kind", 64, true)?,
                ref_type: text("ref_type", 100, false)?,
                ref_id: text("ref_id", 300, false)?,
                slot: 0,
            }],
            result(),
        ),
        "billing.ledger.list" => {
            let limit = usize::try_from(unsigned("limit")?)
                .ok()
                .filter(|v| (1..=crate::generated_tofudb_ir::MAX_BILLING_LIST_ROWS).contains(v))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let offset = usize::try_from(unsigned("offset")?)
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if offset
                .checked_add(limit)
                .is_none_or(|v| v > crate::generated_tofudb_ir::MAX_BILLING_LIST_SCAN_ROWS)
            {
                return Err(crate::resource_exhaustion::semantic_bound(
                    "billing ledger list scan exceeds its row bound",
                ));
            }
            let raw = match payload.get("kinds") {
                None | Some(Value::Null) | Some(Value::Bool(false)) => Vec::new(),
                Some(Value::Array(v)) => v.clone(),
                _ => return Err(SemanticExecutionError::InvalidPayload),
            };
            if raw.len() > 9 {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let kinds = raw
                .into_iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or(SemanticExecutionError::InvalidPayload)
                })
                .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
            let since_ts = payload
                .get("since_ts")
                .map(|_| unsigned("since_ts"))
                .transpose()?;
            (
                vec![TransactionIrStep::BillingLedgerList {
                    request: crate::billing::LedgerListRequest {
                        user_id: user()?,
                        limit,
                        offset,
                        kinds,
                        since_ts,
                    },
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.ledger.recompute" => (
            vec![TransactionIrStep::BillingLedgerRecompute {
                user_id: user()?,
                slot: 0,
            }],
            result(),
        ),
        "billing.payment.find" => (
            vec![TransactionIrStep::BillingPaymentFind {
                provider: text("provider", 100, true)?,
                provider_id: text("provider_id", 300, true)?,
                slot: 0,
            }],
            result(),
        ),
        "billing.payment.list" => {
            let limit = usize::try_from(unsigned("limit")?)
                .ok()
                .filter(|value| {
                    (1..=crate::generated_tofudb_ir::MAX_BILLING_LIST_ROWS).contains(value)
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let offset = usize::try_from(unsigned("offset")?)
                .ok()
                .filter(|value| *value <= 10_000_000)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            if offset
                .checked_add(limit)
                .is_none_or(|value| value > crate::generated_tofudb_ir::MAX_BILLING_LIST_SCAN_ROWS)
            {
                return Err(crate::resource_exhaustion::semantic_bound(
                    "billing payment list scan exceeds its row bound",
                ));
            }
            (
                vec![TransactionIrStep::BillingPaymentList {
                    request: crate::billing::PaymentListRequest {
                        user_id: text("user_id", 200, false)?,
                        provider: text("provider", 200, false)?,
                        status: text("status", 200, false)?,
                        limit,
                        offset,
                    },
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.payment.record" => {
            let provider = text("provider", 100, true)?;
            let provider_id = text("provider_id", 300, false)?;
            let payload_json = serde_json::to_vec(&Value::Object(payload.clone()))
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::BillingPaymentRecord {
                    provider,
                    provider_id,
                    payload_json,
                    created_at: now,
                    physical_updated_at_ms: authority_now_ms,
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.payment.bind" => {
            let payment_id = text("payment_id", 200, true)?;
            let payload_json = serde_json::to_vec(&Value::Object(payload.clone()))
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::BillingPaymentBind {
                    payment_id,
                    payload_json,
                    physical_updated_at_ms: authority_now_ms,
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.payment.settle" => {
            let payment_id = text("payment_id", 200, true)?;
            let payload_json = serde_json::to_vec(&Value::Object(payload.clone()))
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::BillingPaymentSettle {
                    payment_id,
                    payload_json,
                    settled_at: now,
                    physical_updated_at_ms: authority_now_ms,
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.redeem_code.apply" => (
            vec![TransactionIrStep::BillingRedeemCodeApply {
                request: crate::billing::RedeemApplyRequest {
                    code: text("code", 64, true)?,
                    user_id: user()?,
                    redeemed_at: unsigned("redeemed_at")?
                        .try_into()
                        .ok()
                        .map(|value: i64| value as u64)
                        .ok_or(SemanticExecutionError::InvalidPayload)?,
                    ledger_id: text("ledger_id", 200, true)?,
                    physical_updated_at_ms: authority_now_ms,
                },
                slot: 0,
            }],
            result(),
        ),
        "billing.redeem_codes.list" => {
            let limit = usize::try_from(unsigned("limit")?)
                .ok()
                .filter(|value| {
                    (1..=crate::generated_tofudb_ir::MAX_BILLING_LIST_ROWS).contains(value)
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let offset = usize::try_from(unsigned("offset")?)
                .ok()
                .filter(|value| *value <= 10_000_000)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            if offset
                .checked_add(limit)
                .is_none_or(|value| value > crate::generated_tofudb_ir::MAX_BILLING_LIST_SCAN_ROWS)
            {
                return Err(crate::resource_exhaustion::semantic_bound(
                    "billing redeem-code list scan exceeds its row bound",
                ));
            }
            (
                vec![TransactionIrStep::BillingRedeemCodesList {
                    request: crate::billing::RedeemListRequest {
                        batch: text("batch", 80, false)?,
                        status: text("status", 32, true)?,
                        limit,
                        offset,
                    },
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.redeem_codes.mint" => {
            let raw_codes = payload
                .get("codes")
                .and_then(Value::as_array)
                .filter(|codes| {
                    (1..=crate::generated_tofudb_ir::MAX_BILLING_REDEEM_CODES_PER_MINT)
                        .contains(&codes.len())
                })
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let codes = raw_codes
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .filter(|code| !code.is_empty() && code.chars().count() <= 64)
                        .map(str::to_owned)
                        .ok_or(SemanticExecutionError::InvalidPayload)
                })
                .collect::<Result<Vec<_>, _>>()?;
            if codes
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != codes.len()
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let bounded_integer = |field| {
                unsigned(field)?
                    .try_into()
                    .ok()
                    .map(|value: i64| value as u64)
                    .ok_or(SemanticExecutionError::InvalidPayload)
            };
            let amount_micro = bounded_integer("amount_micro")?;
            if !(1..=10_000_000_000_000).contains(&amount_micro) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::BillingRedeemCodesMint {
                    request: crate::billing::RedeemMintRequest {
                        codes,
                        amount_micro,
                        batch: text("batch", 80, true)?,
                        created_by: text("created_by", 200, false)?,
                        created_at: bounded_integer("created_at")?,
                        expires_at: bounded_integer("expires_at")?,
                        note: text("note", 200, false)?,
                        physical_updated_at_ms: authority_now_ms,
                    },
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.reserve.stale" => {
            let cutoff_ts = unsigned("cutoff_ts")?
                .try_into()
                .ok()
                .map(|value: i64| value as u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let limit = usize::try_from(unsigned("limit")?)
                .ok()
                .filter(|value| (1..=10_000).contains(value))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::BillingReserveStale {
                    cutoff_ts,
                    limit,
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.wallet.get" => (
            vec![TransactionIrStep::BillingWalletGet {
                user_id: user()?,
                slot: 0,
            }],
            result(),
        ),
        "billing.wallet.apply" => {
            let occurred_at = payload
                .get("occurred_at")
                .map(|_| unsigned("occurred_at"))
                .transpose()?
                .unwrap_or(now);
            (
                vec![TransactionIrStep::BillingWalletApply {
                    request: crate::billing::WalletApplyRequest {
                        user_id: user()?,
                        amount_micro: signed("amount_micro")?,
                        kind: text("kind", 64, true)?,
                        ref_type: text("ref_type", 100, false)?,
                        ref_id: text("ref_id", 300, false)?,
                        note: text("note", 4000, false)?,
                        ledger_id: text("ledger_id", 200, true)?,
                        occurred_at,
                        allow_negative: payload.get("allow_negative") == Some(&Value::Bool(true)),
                    },
                    slot: 0,
                }],
                result(),
            )
        }
        "billing.wallet.settle" => (
            vec![TransactionIrStep::BillingWalletSettle {
                request: crate::billing::WalletSettleRequest {
                    user_id: user()?,
                    ref_id: text("ref_id", 300, true)?,
                    reserved_micro: unsigned("reserved_micro")?,
                    actual_micro: unsigned("actual_micro")?,
                    note: text("note", 4000, false)?,
                    release_id: text("release_id", 200, true)?,
                    debit_id: text("debit_id", 200, true)?,
                    occurred_at: now,
                },
                slot: 0,
            }],
            result(),
        ),
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id: admitted.request.owner_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result,
        command_effects: admitted
            .operation
            .kind
            .mutates_state()
            .then(|| command_effects(admitted, &payload, authority_now_ms))
            .transpose()?,
    })
}

fn validate_provider_update(field: &str, value: &Value) -> Result<Value, SemanticExecutionError> {
    let singleton = Map::from_iter([(field.to_owned(), value.clone())]);
    match field {
        "name" => required_text(&singleton, field, 80).map(|value| json!(value.trim())),
        "base_url" => required_text(&singleton, field, 500).map(|value| json!(value.trim())),
        "api_key_ciphertext" => {
            provider_optional_text(&singleton, field, 32_768).map(Value::String)
        }
        "key_hint" => provider_optional_text(&singleton, field, 64).map(Value::String),
        "thinking_format" => provider_optional_text(&singleton, field, 64).map(Value::String),
        "models" => value
            .as_array()
            .filter(|values| values.len() <= 64)
            .cloned()
            .map(Value::Array)
            .ok_or(SemanticExecutionError::InvalidPayload),
        "extra_headers" => value
            .as_object()
            .filter(|values| values.len() <= 16)
            .cloned()
            .map(Value::Object)
            .ok_or(SemanticExecutionError::InvalidPayload),
        "disabled" => value
            .as_bool()
            .map(Value::Bool)
            .ok_or(SemanticExecutionError::InvalidPayload),
        _ => Err(SemanticExecutionError::InvalidPayload),
    }
}

pub(super) fn compile_provider(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let owner_user_id = positive_identity(&payload, "owner_user_id")?;
    if owner_user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let tenant_label = provider_tenant_label(&payload)?;
    let provider_id = || required_text(&payload, "provider_id", 128).map(str::to_owned);
    let (steps, result) = match admitted.operation.name {
        "provider.list" => (
            vec![TransactionIrStep::ProviderList {
                tenant_label,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"[]".to_vec(),
            },
        ),
        "provider.get" => (
            vec![TransactionIrStep::ProviderGet {
                tenant_label,
                provider_id: provider_id()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "provider.create" => {
            let provider_id = provider_id()?;
            let name = required_text(&payload, "name", 80)?.trim();
            let base_url = required_text(&payload, "base_url", 500)?.trim();
            let models = payload
                .get("models")
                .and_then(Value::as_array)
                .filter(|values| values.len() <= 64)
                .cloned()
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let extra_headers = payload
                .get("extra_headers")
                .and_then(Value::as_object)
                .filter(|values| values.len() <= 16)
                .cloned()
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let created_at = provider_number(&payload, "created_at")?;
            let document = json!({
                "id": provider_id.clone(),
                "owner_user_id": owner_user_id,
                "tenant_id": tenant_label.clone(),
                "name": name,
                "base_url": base_url,
                "api_key_ciphertext": provider_optional_text(&payload, "api_key_ciphertext", 32_768)?,
                "key_hint": provider_optional_text(&payload, "key_hint", 64)?,
                "models": models,
                "extra_headers": extra_headers,
                "thinking_format": provider_optional_text(&payload, "thinking_format", 64)?,
                "disabled": false,
                "created_at": created_at,
                "updated_at": created_at,
                "last_used_at": Value::Null
            });
            (
                vec![TransactionIrStep::ProviderCreate {
                    tenant_label: document["tenant_id"].as_str().unwrap().to_owned(),
                    provider_id: provider_id.to_owned(),
                    document_json: canonical_json(&document)?,
                    physical_updated_at_ms: provider_physical_milliseconds(created_at),
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        "provider.update" => {
            let provider_id = provider_id()?;
            let updates = payload
                .get("updates")
                .and_then(Value::as_object)
                .filter(|updates| !updates.is_empty())
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let mut normalized = Map::new();
            for (field, value) in updates {
                normalized.insert(field.clone(), validate_provider_update(field, value)?);
            }
            let updated_at = provider_number(&payload, "updated_at")?;
            (
                vec![TransactionIrStep::ProviderUpdate {
                    tenant_label,
                    provider_id,
                    updates_json: canonical_json(&Value::Object(normalized))?,
                    updated_at,
                    physical_updated_at_ms: provider_physical_milliseconds(updated_at),
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
        "provider.delete" => (
            vec![TransactionIrStep::ProviderDelete {
                tenant_label,
                provider_id: provider_id()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        "provider.touch" => {
            let used_at = provider_number(&payload, "used_at")?;
            (
                vec![TransactionIrStep::ProviderTouch {
                    tenant_label,
                    provider_id: provider_id()?,
                    used_at,
                    physical_updated_at_ms: provider_physical_milliseconds(used_at),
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

pub(super) fn validate_desktop_response(response: &[u8]) -> Result<(), SemanticExecutionError> {
    let value: Value = serde_json::from_slice(response)
        .map_err(|_| integrity_failure("desktop egress agent response is not valid JSON"))?;
    let object = value
        .as_object()
        .ok_or_else(|| integrity_failure("desktop egress agent response is not a JSON object"))?;
    if object.len() != 3
        || object.get("present").and_then(Value::as_bool).is_none()
        || object.get("agent_id").and_then(Value::as_str).is_none()
        || object
            .get("updated_at_ms")
            .and_then(Value::as_u64)
            .is_none()
    {
        return Err(integrity_failure(
            "desktop egress agent response has invalid fields",
        ));
    }
    let present = object["present"].as_bool().unwrap();
    let agent = object["agent_id"].as_str().unwrap();
    let updated_at_ms = object["updated_at_ms"].as_u64().unwrap();
    if agent.chars().count() > MAX_DESKTOP_AGENT_ID_CHARACTERS
        || (!present && (!agent.is_empty() || updated_at_ms != 0))
    {
        return Err(integrity_failure(
            "desktop egress agent response violates its presence contract",
        ));
    }
    Ok(())
}

pub(super) fn compile_system(
    admitted: AdmittedRequest<'_>,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    if !payload.is_empty() || admitted.operation.name != "system.schema_version" {
        return Err(SemanticExecutionError::InvalidPayload);
    }
    Ok(TransactionIr {
        tenant_id: admitted
            .request
            .tenant_id
            .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
        owner_user_id: admitted.request.owner_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::SystemSchemaVersion { slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects: None,
    })
}

pub(super) fn compile_rate_limit(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let request = crate::rate_limit::RecordAndCheckRequest {
        endpoint: required_text(&payload, "endpoint", 256)?.to_owned(),
        client_key: required_text(&payload, "client_key", 512)?.to_owned(),
        event_id: required_text(&payload, "event_id", 200)?.to_owned(),
        limit: payload
            .get("limit")
            .and_then(Value::as_u64)
            .filter(|value| (1..=1_000_000).contains(value))
            .ok_or(SemanticExecutionError::InvalidPayload)?,
        per_seconds: payload
            .get("per_seconds")
            .and_then(Value::as_u64)
            .filter(|value| (1..=7 * 24 * 60 * 60).contains(value))
            .ok_or(SemanticExecutionError::InvalidPayload)?,
        now_ms: now_unix_ms,
    };
    let outbox_payload = canonical_json(&json!({
        "operation": admitted.operation.name,
        "requestDigest": request_digest(admitted.operation.name, &payload),
    }))?;
    Ok(TransactionIr {
        tenant_id: admitted
            .request
            .tenant_id
            .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?,
        owner_user_id: admitted.request.owner_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::RateLimitRecordAndCheck { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: b"null".to_vec(),
        },
        command_effects: Some(command_effects_with_outbox(
            admitted,
            &payload,
            now_unix_ms,
            outbox_payload,
        )?),
    })
}
