use super::super::{
    canonical_json, command_effects, command_effects_with_outbox, integrity_failure,
    optional_nonnegative_integer, payload_object, positive_identity, request_digest, required_text,
    SemanticExecutionError,
};
use crate::generated_tofudb_ir::MAX_DESKTOP_AGENT_ID_CHARACTERS;
use crate::generated_tofudb_ir::MAX_WORKER_JOB_CLOCK_MILLISECONDS;
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Value;

pub(in super::super) fn compile_receipt_prune(
    admitted: AdmittedRequest<'_>,
    now_unix_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let user_id = positive_identity(&payload, "user_id")?;
    if user_id != admitted.request.owner_id {
        return Err(SemanticExecutionError::AuthorityScopeMismatch);
    }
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

pub(in super::super) fn compile_browser_site_observation(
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

pub(in super::super) fn validate_desktop_response(
    response: &[u8],
) -> Result<(), SemanticExecutionError> {
    let value: Value = serde_json::from_slice(response)
        .map_err(|_| integrity_failure("desktop egress agent response is not valid JSON"))?;
    let object = value
        .as_object()
        .ok_or_else(|| integrity_failure("desktop egress agent response is not a JSON object"))?;
    if object.len() != 3 {
        return Err(integrity_failure(
            "desktop egress agent response has invalid fields",
        ));
    }
    let (Some(present), Some(agent), Some(updated_at_ms)) = (
        object.get("present").and_then(Value::as_bool),
        object.get("agent_id").and_then(Value::as_str),
        object.get("updated_at_ms").and_then(Value::as_u64),
    ) else {
        return Err(integrity_failure(
            "desktop egress agent response has invalid fields",
        ));
    };
    if agent.chars().count() > MAX_DESKTOP_AGENT_ID_CHARACTERS
        || (!present && (!agent.is_empty() || updated_at_ms != 0))
    {
        return Err(integrity_failure(
            "desktop egress agent response violates its presence contract",
        ));
    }
    Ok(())
}

pub(in super::super) fn compile_system(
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

pub(in super::super) fn compile_rate_limit(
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
