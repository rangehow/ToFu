//! Authenticated SQLite owner adapter for reading and cancelling durable desktop waits.

use serde_json::{json, Value};
use tofu_contracts::desktop_device_waits::{self as waits, PENDING, WAITS};

use crate::error::{fail, OpResult};
use crate::ops::core::records::{self, record_delete_owned, record_get_owned, record_put_owned};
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
