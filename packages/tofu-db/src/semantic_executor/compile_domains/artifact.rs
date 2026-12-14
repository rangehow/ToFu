use super::super::{
    canonical_json, command_effects, command_effects_with_outbox, optional_nonnegative_integer,
    payload_object, positive_identity, required_text, SemanticExecutionError,
};
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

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

pub(in super::super) fn compile_artifact(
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
