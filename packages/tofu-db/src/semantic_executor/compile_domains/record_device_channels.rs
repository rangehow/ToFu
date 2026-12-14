use super::super::{canonical_json, command_effects, required_text, SemanticExecutionError};
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;

use super::record::{optional_expected_version, record_key};
pub(in super::super) fn compile_device_policy_commit(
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

pub(in super::super) fn compile_channel_approval_records(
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

pub(in super::super) fn try_compile_device_channel_record_put(
    payload: &Map<String, Value>,
    tenant_id: u64,
    owner_user_id: u64,
    namespace: &str,
    now_unix_ms: u64,
) -> Result<Option<(Vec<TransactionIrStep>, TransactionIrResult)>, SemanticExecutionError> {
    let op = "record.put";
    let compiled = match op {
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
        _ => return Ok(None),
    };
    Ok(Some(compiled))
}
