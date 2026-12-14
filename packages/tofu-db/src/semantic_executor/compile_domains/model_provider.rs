use super::super::{
    canonical_json, command_effects, optional_nonnegative_integer, owner_user_id, payload_object,
    positive_identity, required_text, SemanticExecutionError,
};
use crate::generated_tofudb_ir::MAX_MODEL_ROUTING_CIPHERTEXT_CHARACTERS;
use crate::generated_tofudb_ir::MAX_MODEL_ROUTING_KEY_HINT_CHARACTERS;
use crate::generated_tofudb_ir::MAX_MODEL_ROUTING_SECRET_REFERENCE_CHARACTERS;
use crate::generated_tofudb_ir::MAX_MODEL_ROUTING_TIMESTAMP_SECONDS;
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;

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

pub(in super::super) fn compile_model_continuation(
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

pub(in super::super) fn compile_invocation(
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

pub(in super::super) fn compile_model_routing(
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

pub(in super::super) fn compile_provider(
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
