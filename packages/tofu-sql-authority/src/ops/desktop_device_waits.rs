//! Authenticated SQLite owner adapter for durable desktop waits.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::desktop_device_waits::{self as waits, PENDING, WAITS};

use crate::codec::load;
use crate::error::{fail, OpResult};
use crate::ops::core::records::{self, record_delete_owned, record_get_owned, record_put_owned};
use crate::ops::turns::require_owner_publication_claim;
use crate::params;
use crate::payload::Payload;
use crate::session::Session;

pub(crate) fn execute(session: &Session<'_>, operation: &str, payload: &Payload) -> OpResult<Value> {
    let Some(owner) = payload.get("owner_user_id").and_then(Value::as_u64) else {
        return fail("database_forbidden", "Desktop wait has no configured owner");
    };
    if session.sqlite_connection().is_none() || waits::sqlite_kind(owner, operation, payload).is_none() {
        return fail("database_forbidden", "Desktop wait request escaped the configured owner");
    }
    let namespace = waits::namespace(payload).expect("validated wait namespace");
    match operation {
        "record.get" => {
            let key = payload["key"].as_str().expect("validated wait key");
            let row = record_get_owned(session, payload)?;
            if !row.is_null() && !waits::record_matches(owner, namespace, key, &row["value"]) {
                return fail("database_integrity", "Desktop wait record does not match its owner and key");
            }
            Ok(row)
        }
        "record.list" => {
            let rows = records::record_list(session, payload)?;
            if !rows.as_array().is_some_and(|rows| {
                rows.iter().all(|row| {
                    row["key"].as_str().is_some_and(|key| waits::record_matches(owner, namespace, key, &row["value"]))
                })
            }) {
                return fail("database_integrity", "Desktop wait page escaped the configured owner");
            }
            Ok(rows)
        }
        "record.put" if payload.contains_key(waits::REGISTER) => register(session, owner, payload),
        "record.put" => cancel(session, owner, payload),
        _ => fail("database_forbidden", "Desktop wait operation is outside the native scope"),
    }
}

fn cancel(session: &Session<'_>, owner: u64, payload: &Payload) -> OpResult<Value> {
    let key = payload["key"].as_str().expect("validated wait key");
    let current = record_get_owned(session, payload)?;
    let value = &current["value"];
    if current["version"] != payload["expected_version"] || value["state"] != "pending" {
        return fail("database_conflict", "Desktop wait changed before cancellation");
    }
    if !waits::record_matches(owner, WAITS, key, value) {
        return fail("database_integrity", "Desktop wait record does not match its owner and key");
    }
    let proposed = &payload["value"];
    let mut closed = value.clone();
    for field in ["state", "closedAt", "closeReason", "delivery"] {
        closed[field] = proposed[field].clone();
    }
    if &closed != proposed {
        return fail("database_forbidden", "Desktop wait cancellation cannot change its registration");
    }
    let Some(pointer_key) = waits::pending_key(owner, &value["device"]["key"], &value["conversationId"]) else {
        return fail("database_integrity", "Invalid desktop wait pending key");
    };
    let pointer_query = json!({"namespace":PENDING, "key":pointer_key});
    let pointer = record_get_owned(session, pointer_query.as_object().unwrap())?;
    if !pointer.is_null() && !waits::record_matches(owner, PENDING, &pointer_key, &pointer["value"]) {
        return fail("database_integrity", "Desktop wait pending pointer does not match its owner and key");
    }

    let receipt = record_put_owned(session, payload)?;
    if pointer["value"]["waitId"] == value["waitId"] {
        let deleted = record_delete_owned(
            session,
            json!({
                "namespace":PENDING, "key":pointer_key, "expected_version":pointer["version"],
            })
            .as_object()
            .unwrap(),
        )?;
        if deleted["deleted"] != true {
            return fail("database_conflict", "Desktop wait pending pointer changed");
        }
    }
    Ok(receipt)
}

fn register(session: &Session<'_>, owner: u64, payload: &Payload) -> OpResult<Value> {
    let Some(request) = waits::Registration::parse(&payload[waits::REGISTER]) else {
        return fail("database_protocol_error", "Invalid desktop wait registration");
    };
    let Ok(owner_id) = i64::try_from(owner) else {
        return fail("database_forbidden", "Invalid configured desktop wait owner");
    };
    let task_id = format!("conversation-attempt:{}", request.attempt_id);
    require_owner_publication_claim(session, &request.attempt_id, &task_id, owner_id, &request.worker_claim)?;
    let Some(current) = session.fetch_one(
        "SELECT a.config_json, c.settings_json FROM storage_generation_attempts a \
         JOIN storage_conversation_turns t ON t.turn_id=a.turn_id AND t.conversation_id=a.conversation_id \
         JOIN storage_conversations c ON c.id=t.conversation_id AND c.user_id=t.user_id \
         WHERE t.user_id=? AND t.conversation_id=? AND t.turn_id=? AND t.current_attempt_id=? \
         AND a.attempt_id=t.current_attempt_id AND a.task_id=? AND a.status='running' \
         AND a.queue_state='' AND t.status='running' AND t.lane_id='main'",
        &params![
            owner_id,
            request.conversation_id.as_str(),
            request.turn_id.as_str(),
            request.attempt_id.as_str(),
            task_id.as_str()
        ],
    )?
    else {
        return fail("database_conflict", "Desktop wait requires the current running conversation attempt");
    };
    use waits::RegistrationRecord::{Get, Put};

    let settings = load(current.get("settings_json"))?;
    let config = load(current.get("config_json"))?;
    if !settings.as_object().is_some_and(|settings| request.permits_conversation(settings, &config)) {
        return fail("database_forbidden", "Desktop wait requires a conversation with its own desktop capability");
    }
    let agent_id = request.known_agent().map_err(registration_error)?;
    let digest = format!("{:x}", Sha256::digest(format!("id:{agent_id}")));
    let created_at = records::now_ms() as u64;
    request.apply(
        owner,
        &config,
        &digest[..32],
        created_at,
        || {
            let nonce = uuid::Uuid::new_v4().simple().to_string();
            format!("dw-{created_at:013}-{}", &nonce[..12])
        },
        |operation| match operation {
            Get(namespace, key) => get(session, namespace, key),
            Put(namespace, key, value, version) => put(session, namespace, key, value, version),
        },
        registration_error,
    )
}

fn registration_error(reason: waits::RegistrationRejection) -> crate::error::Failure {
    use waits::RegistrationRejection::{Forbidden, Integrity, Invalid};
    let (code, message) = match reason {
        Forbidden(message) => ("database_forbidden", message),
        Invalid(message) => ("database_protocol_error", message),
        Integrity(message) => ("database_integrity", message),
    };
    crate::error::Failure::Storage(crate::error::StorageError::new(code, message))
}

fn get(session: &Session<'_>, namespace: &str, key: &str) -> OpResult<Value> {
    record_get_owned(session, json!({"namespace":namespace,"key":key}).as_object().unwrap())
}

fn put(session: &Session<'_>, namespace: &str, key: &str, value: &Value, version: u64) -> OpResult<Value> {
    record_put_owned(
        session,
        json!({
            "namespace":namespace,"key":key,"value":value,"expected_version":version,
        })
        .as_object()
        .unwrap(),
    )
}
