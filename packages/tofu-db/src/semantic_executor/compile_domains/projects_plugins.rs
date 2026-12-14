use super::super::{
    canonical_json, command_effects, payload_object, positive_identity, required_text,
    SemanticExecutionError,
};
use crate::generated_tofudb_ir::MAX_RECENT_PROJECT_PATH_CHARACTERS;
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;

pub(in super::super) fn compile_recent_project(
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

pub(in super::super) fn compile_project_relink(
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

pub(in super::super) fn compile_log_aggregate(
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

pub(in super::super) fn compile_plugin(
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

pub(in super::super) fn compile_project_brain(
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
