use super::super::{
    canonical_json, command_effects, command_effects_with_outbox, map_storage_error,
    payload_object, required_text, SemanticExecutionError,
};
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::RECORD_DOCUMENT_NAMESPACE;
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use super::record_device_channels::compile_device_policy_commit;
use super::research::{compile_research_publication_pair, research_resume_index};
use super::task_result::compile_task_result;
pub(in super::super) fn optional_expected_version(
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

pub(in super::super) fn record_composite_key(
    namespace: &str,
    key: &str,
) -> Result<Vec<u8>, SemanticExecutionError> {
    crate::versioned_document::record_composite_key(namespace, key).map_err(map_storage_error)
}

pub(in super::super) fn record_key(
    tenant_id: u64,
    owner_user_id: u64,
    namespace: &str,
    key: &str,
) -> Result<EntityKey, SemanticExecutionError> {
    crate::versioned_document::record_key(tenant_id, owner_user_id, namespace, key)
        .map_err(map_storage_error)
}

pub(in super::super) fn compile_record(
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
            let updated_at_filter = |field: &str| match payload.get(field) {
                None | Some(Value::Null) => Ok(None),
                Some(value) => value
                    .as_u64()
                    .filter(|value| *value <= i64::MAX as u64)
                    .map(Some)
                    .ok_or(SemanticExecutionError::InvalidPayload),
            };
            let updated_at_gte = updated_at_filter("updated_at_gte")?;
            let updated_at_lt = updated_at_filter("updated_at_lt")?;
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
                    updated_at_gte,
                    updated_at_lt,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"[]".to_vec(),
                },
            )
        }
        "record.put" => {
            if let Some(compiled) = super::research::try_compile_research_record_put(
                &payload,
                tenant_id,
                owner_user_id,
                &namespace,
                now_unix_ms,
            )? {
                compiled
            } else if let Some(compiled) =
                super::record_device_channels::try_compile_device_channel_record_put(
                    &payload,
                    tenant_id,
                    owner_user_id,
                    &namespace,
                    now_unix_ms,
                )?
            {
                compiled
            } else {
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
                    let worker =
                        crate::worker_job::PublicationClaim::parse(Some(claim.worker_claim))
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
                    let conversation =
                        required_text(&payload, facts::CONVERSATION, 128)?.to_owned();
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

pub(in super::super) fn compile_hybrid_index_search(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let owner_user_id = admitted.request.owner_id;
    if let Some(uid_val) = payload.get("user_id") {
        let uid = uid_val
            .as_u64()
            .filter(|id| *id > 0)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        if uid != owner_user_id {
            return Err(SemanticExecutionError::AuthorityScopeMismatch);
        }
    }
    let namespace = match payload.get("namespace") {
        None | Some(Value::Null) => crate::hybrid_index::OWNER_MEMORY_NAMESPACE.to_owned(),
        Some(Value::String(ns)) if !ns.is_empty() && ns.chars().count() <= 128 => ns.clone(),
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let query = match payload.get("query").or_else(|| payload.get("text")) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.chars().count()
                > tofu_contracts::storage_protocol::HYBRID_INDEX_MAX_QUERY_CHARS
            {
                return Err(SemanticExecutionError::InvalidPayloadFence(
                    "hybrid_index.search query exceeds character bound".to_owned(),
                ));
            }
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        _ => {
            return Err(SemanticExecutionError::InvalidPayloadFence(
                "hybrid_index.search query must be a string".to_owned(),
            ));
        }
    };
    let embedding = match payload.get("embedding") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) if arr.is_empty() => None,
        Some(Value::Array(arr)) if arr.len() <= 8192 => {
            let mut vec = Vec::with_capacity(arr.len());
            for item in arr {
                let v = item
                    .as_f64()
                    .ok_or(SemanticExecutionError::InvalidPayload)? as f32;
                if !v.is_finite() {
                    return Err(SemanticExecutionError::InvalidPayload);
                }
                vec.push(v);
            }
            Some(vec)
        }
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let scope = match payload.get("scope") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.chars().count() <= 256 => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let mut metadata_eq = std::collections::BTreeMap::new();
    if let Some(meta_val) = payload.get("metadata_eq") {
        match meta_val {
            Value::Null => {}
            Value::Object(map) if map.len() <= 16 => {
                for (k, v) in map {
                    if k.is_empty() || k.chars().count() > 128 {
                        return Err(SemanticExecutionError::InvalidPayload);
                    }
                    metadata_eq.insert(k.clone(), v.clone());
                }
            }
            _ => return Err(SemanticExecutionError::InvalidPayload),
        }
    }
    let limit = match payload.get("limit") {
        None | Some(Value::Null) => 20usize,
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .filter(|v| (1..=1000).contains(v))
            .ok_or(SemanticExecutionError::InvalidPayload)?,
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let rrf_k = match payload.get("rrf_k") {
        None | Some(Value::Null) => tofu_harness_index::DEFAULT_RRF_K,
        Some(Value::Number(n)) => {
            let v = n.as_f64().ok_or(SemanticExecutionError::InvalidPayload)? as f32;
            if !v.is_finite() || v <= 0.0 {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            v
        }
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let temporal_boost = match payload.get("temporal_boost") {
        None | Some(Value::Null) => None,
        Some(Value::Object(tb)) => {
            let reference_time_ms = match tb.get("reference_time_ms") {
                None | Some(Value::Null) => now_unix_ms,
                Some(v) => v.as_u64().ok_or(SemanticExecutionError::InvalidPayload)?,
            };
            let half_life_ms = tb
                .get("half_life_ms")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let weight = tb
                .get("weight")
                .and_then(Value::as_f64)
                .filter(|w| w.is_finite() && *w >= 0.0)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            Some(tofu_harness_index::TemporalBoost {
                reference_time_ms,
                half_life_ms,
                weight,
            })
        }
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let include_records = match payload.get("include_records") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        _ => return Err(SemanticExecutionError::InvalidPayload),
    };
    let request = crate::hybrid_index::HybridSearchRequest {
        namespace,
        query,
        embedding,
        scope,
        metadata_eq,
        limit,
        rrf_k,
        temporal_boost,
        include_records,
    };
    request.validate().map_err(map_storage_error)?;
    Ok(TransactionIr {
        tenant_id,
        owner_user_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps: vec![TransactionIrStep::HybridIndexSearch { request, slot: 0 }],
        result: TransactionIrResult::SlotOrLiteral {
            slot: 0,
            missing: br#"{"mode":"empty","count":0,"hits":[]}"#.to_vec(),
        },
        command_effects: None,
    })
}

#[cfg(test)]
mod hybrid_index_tests {
    use super::super::super::SemanticExecutionError;
    use super::compile_hybrid_index_search;
    use crate::generated_storage_operations::STORAGE_SCHEMA_VERSION;
    use crate::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};
    use crate::semantic::{admit_request, AuthenticatedScope};
    use crate::transaction_ir::TransactionIrStep;
    use serde_json::json;
    use tofu_contracts::storage_protocol::HYBRID_INDEX_MAX_QUERY_CHARS;

    fn compile_payload(
        payload: serde_json::Value,
    ) -> Result<Option<String>, SemanticExecutionError> {
        let request = Request {
            correlation_id: [1u8; 16],
            deadline_unix_ms: 200_000,
            owner_id: 9,
            tenant_id: Some(7),
            command_id: None,
            schema_id: STORAGE_SCHEMA_VERSION,
            operation: "hybrid_index.search".to_owned(),
            payload: serde_json::to_vec(&payload).unwrap(),
        };
        let admitted = admit_request(
            &request,
            NegotiatedProtocol {
                protocol_version: PROTOCOL_VERSION,
                schema_id: STORAGE_SCHEMA_VERSION,
            },
            AuthenticatedScope {
                owner_id: 9,
                tenant_id: Some(7),
            },
            100_000,
        )
        .unwrap();
        let ir = compile_hybrid_index_search(admitted, 100_000)?;
        match &ir.steps[0] {
            TransactionIrStep::HybridIndexSearch { request, .. } => Ok(request.query.clone()),
            other => panic!("unexpected step: {other:?}"),
        }
    }

    fn compile_query(query: &str) -> Result<Option<String>, SemanticExecutionError> {
        compile_payload(json!({ "query": query }))
    }

    #[test]
    fn hybrid_index_compile_validates_query_bound_after_trim() {
        let padded_4097 = format!(" {} ", "a".repeat(HYBRID_INDEX_MAX_QUERY_CHARS - 1));
        assert_eq!(
            padded_4097.chars().count(),
            HYBRID_INDEX_MAX_QUERY_CHARS + 1
        );
        assert_eq!(
            compile_query(&padded_4097).unwrap().as_deref(),
            Some("a".repeat(HYBRID_INDEX_MAX_QUERY_CHARS - 1).as_str())
        );

        let exact_padded = format!("  {}  ", "中".repeat(HYBRID_INDEX_MAX_QUERY_CHARS));
        assert_eq!(
            compile_query(&exact_padded).unwrap().as_deref(),
            Some("中".repeat(HYBRID_INDEX_MAX_QUERY_CHARS).as_str())
        );

        assert_eq!(compile_query("   \n\t  ").unwrap(), None);
        assert_eq!(
            compile_query(&" ".repeat(HYBRID_INDEX_MAX_QUERY_CHARS + 10)).unwrap(),
            None
        );

        let too_long = format!("  {}  ", "a".repeat(HYBRID_INDEX_MAX_QUERY_CHARS + 1));
        assert!(matches!(
            compile_query(&too_long),
            Err(SemanticExecutionError::InvalidPayloadFence(ref reason))
                if reason.contains("query")
        ));
        assert!(matches!(
            compile_payload(json!({ "query": 123 })),
            Err(SemanticExecutionError::InvalidPayloadFence(ref reason))
                if reason.contains("query")
        ));
    }
}
