//! Native wire semantics adapted to the backend-neutral application port
//! (`packages/tofu-storage-client/src` plus the committed-event envelope check of
//! `StorageV2Client.command`). Rules come from `contracts/storage_v2.json`.

use serde_json::{Map, Value};

use crate::contract::contract;
use crate::error::{StorageError, StorageResult};

/// `^[a-z][a-z0-9_.:-]{0,191}$` (`packages/tofu-storage-client/src`).
pub fn validate_operation(operation: &str) -> StorageResult<()> {
    let bytes = operation.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 192
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'_' | b'.' | b':' | b'-')
        });
    if valid {
        Ok(())
    } else {
        Err(StorageError::new(
            "database_protocol_error",
            "Invalid storage operation name",
        ))
    }
}

fn exact_integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) if number.is_i64() || number.is_u64() => number.as_i64(),
        _ => None,
    }
}

/// The injections one attempt needs on top of the caller's payload: the
/// owner field (unless the operation's strict contract omits it and the
/// payload does not already carry it) and the bounded-progress limit
/// clamped to one native maintenance transaction.
fn request_injections(
    operation: &str,
    payload: Option<&Map<String, Value>>,
) -> StorageResult<(bool, Option<(String, i64)>)> {
    let contract = contract();
    let inject_user_id = !contract.owner_omitted_operations.contains(operation)
        && !payload.is_some_and(|body| body.contains_key("user_id"));
    let limit_override = match contract.bounded_progress_operations.get(operation) {
        None => None,
        Some(rule) => {
            let limit = match payload.and_then(|body| body.get(&rule.request_limit_field)) {
                None => Some(rule.default_limit),
                Some(value) => exact_integer(value),
            };
            let limit = match limit {
                Some(limit) if (1..=rule.maximum_limit).contains(&limit) => limit,
                _ => {
                    return Err(StorageError::new(
                        "database_protocol_error",
                        format!("Invalid {operation} limit"),
                    ))
                }
            };
            Some((
                rule.request_limit_field.clone(),
                limit.min(rule.native_maximum_limit),
            ))
        }
    };
    Ok((inject_user_id, limit_override))
}

/// The request body for one attempt: the owner field injected unless the
/// operation's strict contract omits it, and bounded-progress limits clamped
/// to one native maintenance transaction.
pub fn request_payload(
    operation: &str,
    payload: Option<&Map<String, Value>>,
    owner_id: u64,
) -> StorageResult<Map<String, Value>> {
    let (inject_user_id, limit_override) = request_injections(operation, payload)?;
    let mut body = payload.cloned().unwrap_or_default();
    if inject_user_id {
        body.insert("user_id".to_owned(), Value::from(owner_id));
    }
    if let Some((field, limit)) = limit_override {
        body.insert(field, Value::from(limit));
    }
    Ok(body)
}

/// Serialized form of [`request_payload`] written directly from the caller's
/// payload: the injected fields are appended (the clamped limit field is
/// replaced, never duplicated) without cloning the payload tree. The parsed
/// object is identical to `request_payload`'s result; only key order for
/// the replaced limit field may differ, which JSON object consumers do not
/// observe.
pub fn request_payload_bytes(
    operation: &str,
    payload: Option<&Map<String, Value>>,
    owner_id: u64,
) -> StorageResult<Vec<u8>> {
    let (inject_user_id, limit_override) = request_injections(operation, payload)?;
    let empty = Map::new();
    let map = payload.unwrap_or(&empty);
    let capacity = map
        .iter()
        .map(|(key, _)| key.len() + 2)
        .sum::<usize>()
        .saturating_add(64);
    let mut out: Vec<u8> = Vec::with_capacity(capacity);
    let codec_error = |error: serde_json::Error| {
        StorageError::new("database_protocol_error", format!("TypeError: {error}"))
    };
    out.push(b'{');
    let mut first = true;
    let mut write_entry = |out: &mut Vec<u8>, key: &str, value: &Value| -> StorageResult<()> {
        if !first {
            out.push(b',');
        }
        first = false;
        serde_json::to_writer(&mut *out, key).map_err(codec_error)?;
        out.push(b':');
        serde_json::to_writer(&mut *out, value).map_err(codec_error)
    };
    for (key, value) in map {
        if let Some((field, _)) = &limit_override {
            if key == field {
                continue;
            }
        }
        write_entry(&mut out, key, value)?;
    }
    if inject_user_id {
        write_entry(&mut out, "user_id", &Value::from(owner_id))?;
    }
    if let Some((field, limit)) = &limit_override {
        write_entry(&mut out, field, &Value::from(*limit))?;
    }
    out.push(b'}');
    Ok(out)
}

/// The application-facing result shape for one operation.
pub fn application_result(operation: &str, result: Value) -> StorageResult<Value> {
    let contract = contract();
    let result = match (operation, result) {
        ("turn.sync.snapshot", Value::Object(mut object)) => {
            if let Some(Value::Object(settings)) = object.get("settings") {
                let public: Map<String, Value> = settings
                    .iter()
                    .filter(|(key, _)| !contract.private_conversation_setting_keys.contains(*key))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                object.insert("settings".to_owned(), Value::Object(public));
            }
            Value::Object(object)
        }
        (_, result) => result,
    };
    let Some(rule) = contract.bounded_progress_operations.get(operation) else {
        return Ok(result);
    };
    let count = result
        .as_object()
        .and_then(|object| object.get(&rule.result_count_field))
        .and_then(exact_integer);
    match count {
        Some(count) if (0..=rule.native_maximum_limit).contains(&count) => Ok(Value::from(count)),
        _ => Err(StorageError::new(
            "database_protocol_error",
            format!("Malformed {operation} progress response"),
        )),
    }
}

/// Map one engine topic/key hint into the application's observer contract.
pub fn application_notice(
    notice: Map<String, Value>,
    owner_id: Option<u64>,
) -> StorageResult<Value> {
    let contract = contract();
    if notice.get("contract").and_then(Value::as_str) != Some(&contract.commit_notice_contract) {
        return Ok(Value::Object(notice));
    }
    let Some(topic) = notice.get("topic").and_then(Value::as_str) else {
        return Err(StorageError::new(
            "database_protocol_error",
            "Malformed committed storage notification topic",
        ));
    };
    let Some(rule) = contract.notification_topics.get(topic) else {
        return Ok(Value::Object(notice));
    };
    let malformed = || {
        StorageError::new(
            "database_protocol_error",
            "Malformed committed storage notification",
        )
    };
    let owner = notice
        .get("userId")
        .and_then(exact_integer)
        .filter(|owner| *owner > 0)
        .ok_or_else(malformed)?;
    if owner_id.is_some_and(|expected| owner as u64 != expected) {
        return Err(malformed());
    }
    let key = notice
        .get("key")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty() && key.len() <= contract.max_commit_notice_key_bytes)
        .ok_or_else(malformed)?;
    let sequence = notice
        .get("sequence")
        .and_then(exact_integer)
        .filter(|sequence| *sequence > 0)
        .ok_or_else(malformed)?;
    let mut event = Map::new();
    event.insert(rule.key_field.clone(), Value::from(key));
    event.insert(rule.sequence_field.clone(), Value::from(sequence));
    let mut mapped = Map::new();
    mapped.insert("contract".to_owned(), Value::from(rule.contract.clone()));
    mapped.insert("userId".to_owned(), Value::from(owner));
    mapped.insert("event".to_owned(), Value::Object(event));
    Ok(Value::Object(mapped))
}

/// A command's semantic value and the notices its commit published.
pub struct CommittedResult {
    pub value: Value,
    pub events: Option<Vec<Value>>,
}

/// Split the private committed-events envelope off a command result.
pub fn committed_result(result: Value) -> StorageResult<CommittedResult> {
    let contract = contract();
    let mut object = match result {
        Value::Object(object) if object.contains_key("_storageCommitContract") => object,
        other => {
            return Ok(CommittedResult {
                value: other,
                events: None,
            })
        }
    };
    if object.get("_storageCommitContract").and_then(Value::as_str)
        != Some(contract.committed_events_contract.as_str())
    {
        return Err(StorageError::new(
            "database_protocol_error",
            "Storage committed-event envelope version mismatch",
        ));
    }
    let well_formed = object.contains_key("value")
        && matches!(object.get("events"), Some(Value::Array(events))
            if events.len() <= contract.max_commit_notice_keys
                && events.iter().all(Value::is_object));
    if !well_formed {
        return Err(StorageError::new(
            "database_protocol_error",
            "Malformed storage committed-event envelope",
        ));
    }
    let events = match object.remove("events") {
        Some(Value::Array(events)) => events,
        _ => unreachable!("checked above"),
    };
    Ok(CommittedResult {
        value: object.remove("value").unwrap_or(Value::Null),
        events: Some(events),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn owner_is_injected_except_for_owner_omitted_operations() {
        let body =
            request_payload("conversation.get", Some(&object(json!({"id": "c"}))), 7).unwrap();
        assert_eq!(Value::Object(body), json!({"id": "c", "user_id": 7}));
        let explicit =
            request_payload("conversation.get", Some(&object(json!({"user_id": 9}))), 7).unwrap();
        assert_eq!(explicit["user_id"], 9);
        for operation in [
            "system.schema_version",
            "worker_job.active.list",
            "worker_job.defer",
            tofu_contracts::coordinator_report::PUBLISH_OPERATION,
        ] {
            assert!(
                request_payload(operation, None, 7)
                    .unwrap()
                    .get("user_id")
                    .is_none(),
                "{operation}"
            );
        }
    }

    #[test]
    fn request_payload_bytes_matches_request_payload() {
        let cases: Vec<(&str, Option<Map<String, Value>>, u64)> = vec![
            ("conversation.get", Some(object(json!({"id": "c"}))), 7),
            ("conversation.get", Some(object(json!({"user_id": 9}))), 7),
            ("conversation.get", None, 7),
            ("system.schema_version", None, 7),
            ("turn.cleanup", None, 1),
            ("turn.cleanup", Some(object(json!({"limit": 5000}))), 1),
            (
                "turn.cleanup",
                Some(object(json!({"limit": 3, "x": [1, {"a": "b"}]}))),
                1,
            ),
            (
                "record.put",
                Some(object(
                    json!({"namespace": "n", "value": {"t": "v", "n": [true, null]}}),
                )),
                42,
            ),
        ];
        for (operation, payload, owner) in &cases {
            let parsed: Value = serde_json::from_slice(
                &request_payload_bytes(operation, payload.as_ref(), *owner).unwrap(),
            )
            .unwrap();
            assert_eq!(
                parsed,
                Value::Object(request_payload(operation, payload.as_ref(), *owner).unwrap()),
                "{operation}"
            );
        }
        for bad in [json!(0), json!(true), json!("3")] {
            let payload = object(json!({"limit": bad}));
            let bytes_err = request_payload_bytes("turn.cleanup", Some(&payload), 1).unwrap_err();
            assert_eq!(bytes_err.code, "database_protocol_error");
            assert_eq!(bytes_err.message, "Invalid turn.cleanup limit");
            let map_err = request_payload("turn.cleanup", Some(&payload), 1).unwrap_err();
            assert_eq!(map_err.code, "database_protocol_error");
            assert_eq!(map_err.message, "Invalid turn.cleanup limit");
        }
    }

    #[test]
    fn bounded_progress_requests_and_results_follow_the_contract() {
        let body = request_payload("turn.cleanup", None, 1).unwrap();
        assert_eq!(body["limit"], 64);
        let clamped =
            request_payload("turn.cleanup", Some(&object(json!({"limit": 5000}))), 1).unwrap();
        assert_eq!(clamped["limit"], 64);
        for bad in [json!(0), json!(5001), json!(true), json!(1.5), json!("3")] {
            let error = request_payload("turn.cleanup", Some(&object(json!({"limit": bad}))), 1)
                .unwrap_err();
            assert_eq!(error.message, "Invalid turn.cleanup limit");
        }
        assert_eq!(
            application_result("turn.cleanup", json!({"deletedAttempts": 3})).unwrap(),
            json!(3)
        );
        let overflow_err =
            application_result("turn.cleanup", json!({"deletedAttempts": 65})).unwrap_err();
        assert_eq!(overflow_err.code, "database_protocol_error");
        assert_eq!(
            overflow_err.message,
            "Malformed turn.cleanup progress response"
        );
    }

    #[test]
    fn snapshot_settings_drop_private_keys() {
        let result = application_result(
            "turn.sync.snapshot",
            json!({"settings": {"model": "m", "_mcpWireDeclarations": [], "_turnId": "t"}}),
        )
        .unwrap();
        assert_eq!(result, json!({"settings": {"model": "m"}}));
    }

    #[test]
    fn operation_names_follow_the_storage_v1_pattern() {
        validate_operation("turn.sync.snapshot").expect("dot-separated operation is valid");
        validate_operation("plugin.ns:op-1").expect("colon/hyphen/digit operation is valid");
        validate_operation(&"a".repeat(192)).expect("192-byte operation name is at exact limit");
        for bad in ["", "Turn", "1x", "a b", &"a".repeat(193)] {
            let err = validate_operation(bad).unwrap_err();
            assert_eq!(err.code, "database_protocol_error", "{bad}");
            assert_eq!(err.message, "Invalid storage operation name", "{bad}");
            assert!(!err.retryable, "{bad}");
        }
    }

    #[test]
    fn envelopes_and_notices_are_validated() {
        let contract = contract();
        let envelope = json!({
            "_storageCommitContract": contract.committed_events_contract,
            "value": {"ok": true},
            "events": [{"contract": contract.commit_notice_contract, "topic": "conversation",
                        "userId": 7, "key": "c1", "sequence": 3}],
        });
        let committed = committed_result(envelope).unwrap();
        assert_eq!(committed.value, json!({"ok": true}));
        let notice = application_notice(
            committed.events.unwrap()[0].as_object().unwrap().clone(),
            Some(7),
        )
        .unwrap();
        assert_eq!(
            notice,
            json!({"contract": "storage.conversation-commit/v1", "userId": 7,
                   "event": {"conversationId": "c1", "syncSeq": 3}})
        );
        let version_err = committed_result(json!({"_storageCommitContract": "other", "value": 1}))
            .err()
            .expect("mismatched commit contract must be rejected");
        assert_eq!(version_err.code, "database_protocol_error");
        assert_eq!(
            version_err.message,
            "Storage committed-event envelope version mismatch"
        );
        let malformed_err = committed_result(json!({
            "_storageCommitContract": contract.committed_events_contract, "value": 1, "events": [1]
        }))
        .err()
        .expect("non-object event in envelope must be rejected");
        assert_eq!(malformed_err.code, "database_protocol_error");
        assert_eq!(
            malformed_err.message,
            "Malformed storage committed-event envelope"
        );

        // Notice owner mismatch and missing topic are rejected with exact codes.
        let wrong_owner = application_notice(
            object(json!({
                "contract": contract.commit_notice_contract,
                "topic": "conversation",
                "userId": 8,
                "key": "c1",
                "sequence": 1,
            })),
            Some(7),
        )
        .unwrap_err();
        assert_eq!(wrong_owner.code, "database_protocol_error");
        assert_eq!(
            wrong_owner.message,
            "Malformed committed storage notification"
        );

        let missing_topic = application_notice(
            object(json!({
                "contract": contract.commit_notice_contract,
                "userId": 7,
                "key": "c1",
                "sequence": 1,
            })),
            Some(7),
        )
        .unwrap_err();
        assert_eq!(missing_topic.code, "database_protocol_error");
        assert_eq!(
            missing_topic.message,
            "Malformed committed storage notification topic"
        );
    }
}
