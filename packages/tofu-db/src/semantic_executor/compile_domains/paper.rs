use super::super::{
    canonical_json, command_effects, command_effects_with_outbox, map_storage_error,
    payload_object, positive_identity, required_text, SemanticExecutionError,
};
use crate::generated_tofudb_ir::MAX_LEGACY_DOCUMENT_BYTES;
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;

pub(in super::super) fn compile_paper_document(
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

pub(in super::super) fn compile_paper_build_artifact(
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

pub(in super::super) fn compile_paper_artifact(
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

pub(in super::super) fn compile_paper_podcast(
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

pub(in super::super) fn compile_paper_library(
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

pub(in super::super) fn compile_paper(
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
