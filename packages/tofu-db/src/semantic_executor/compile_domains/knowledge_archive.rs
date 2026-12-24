use super::super::{
    canonical_json, command_effects_with_outbox, map_storage_error, optional_nonnegative_integer,
    payload_object, positive_identity, required_text, SemanticExecutionError,
};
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

pub(in super::super) fn compile_raw_archive(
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

pub(in super::super) fn compile_knowledge(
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
            None | Some(Value::Null) => None,
            Some(Value::Array(tokens)) => Some(tokens),
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        let query = match payload.get("query") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.chars().count() <= 4096 => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        let embedding = match payload.get("embedding") {
            None | Some(Value::Null) => None,
            Some(Value::Array(arr)) if arr.is_empty() => None,
            Some(Value::Array(arr)) if arr.len() <= 8192 => {
                let mut vec = Vec::with_capacity(arr.len());
                for item in arr {
                    let v = item
                        .as_f64()
                        .ok_or(SemanticExecutionError::InvalidPayload)?
                        as f32;
                    if !v.is_finite() {
                        return Err(SemanticExecutionError::InvalidPayload);
                    }
                    vec.push(v);
                }
                Some(vec)
            }
            _ => return Err(SemanticExecutionError::InvalidPayload),
        };
        if raw_tokens.is_none() && query.is_none() && embedding.is_none() {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let mut tokens = Vec::new();
        let mut seen = std::collections::HashSet::new();
        if let Some(raw_tokens) = raw_tokens {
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
        }
        if tokens.is_empty() && query.is_none() && embedding.is_none() {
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
                    query,
                    embedding,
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
