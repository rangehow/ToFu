use super::super::{
    canonical_json, command_effects_with_outbox, map_storage_error, optional_nonnegative_integer,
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

pub(super) struct ResearchResumeIndex {
    pub(super) logical_key: String,
    pub(super) summary: Value,
    pub(super) index_version: u64,
    pub(super) record_version: u64,
    pub(super) budget_key: String,
    pub(super) discovery: Option<(
        String,
        tofu_contracts::research_discovery::PublicationEvidence,
    )>,
}

pub(super) fn research_resume_index(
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

pub(in super::super) fn try_compile_research_record_put(
    payload: &Map<String, Value>,
    _tenant_id: u64,
    owner_user_id: u64,
    namespace: &str,
    now_unix_ms: u64,
) -> Result<Option<(Vec<TransactionIrStep>, TransactionIrResult)>, SemanticExecutionError> {
    let op = "record.put";
    let compiled = match op {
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
        "record.put"
            if payload.get("expected_version").and_then(Value::as_str)
                == Some(tofu_contracts::research_ideate::PROTOCOL) =>
        {
            use tofu_contracts::research_ideate::DispatchCommand;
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
            let command: DispatchCommand = serde_json::from_value(
                payload
                    .get("research_ideate")
                    .cloned()
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
            )
            .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            let claim = crate::worker_job::PublicationClaim::parse(payload.get("worker_claim"))
                .map_err(map_storage_error)?
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::ResearchIdeateTransition {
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
                == Some(tofu_contracts::research_discovery_birth::SEEDS_PROTOCOL) =>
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
            let seeds_payload = payload
                .get("research_discovery_seeds")
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let version = seeds_payload
                .get("version")
                .and_then(Value::as_u64)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let seeds: Vec<String> = seeds_payload
                .get("seed_arxiv_ids")
                .and_then(Value::as_array)
                .ok_or(SemanticExecutionError::InvalidPayload)?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            if seeds.is_empty() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let rounds = seeds_payload
                .get("rounds")
                .cloned()
                .unwrap_or(Value::Array(Vec::new()));
            let claim = crate::worker_job::PublicationClaim::parse(payload.get("worker_claim"))
                .map_err(map_storage_error)?
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            (
                vec![TransactionIrStep::ResearchDiscoverySeeds {
                    task: task.to_owned(),
                    claim,
                    version,
                    seeds,
                    rounds,
                    updated_at_ms: now_unix_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        _ => return Ok(None),
    };
    Ok(Some(compiled))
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

pub(super) fn compile_research_publication_pair(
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

pub(in super::super) fn compile_research(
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
