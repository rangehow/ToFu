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
    let settings = load(current.get("settings_json"))?;
    let config = load(current.get("config_json"))?;
    if settings["desktopEnabled"] != true
        || request.conversation_id.starts_with("worker-")
        || request.conversation_id.starts_with("coordinator-")
        || ["projectRole", "conversationRole", "workerBinding", "workerId", "coordinatorId", "project_remote"]
            .iter()
            .any(|key| !settings[*key].is_null())
        || !config["_projectDispatchAdmission"].is_null()
        || !config["project_remote"].is_null()
    {
        return fail("database_forbidden", "Desktop wait requires a conversation with its own desktop capability");
    }
    let Some(agent_id) = request.device["agentId"].as_str() else {
        return fail("database_forbidden", "Native desktop wait requires a registered desktop device");
    };
    let digest = format!("{:x}", Sha256::digest(format!("id:{agent_id}")));
    if request.device["key"] != digest[..32] {
        return fail("database_protocol_error", "Desktop wait key does not match the device ID");
    }
    let node = get(session, tofu_contracts::desktop_pairing::NODES, &format!("{owner}:{agent_id}"))?;
    if node["value"]["owner"] != owner || node["value"]["nodeId"] != agent_id || node["value"]["state"] != "active" {
        return fail("database_forbidden", "Native desktop wait requires an owned active desktop registration");
    }
    let conversation_id = json!(request.conversation_id);
    let Some(pointer_key) = waits::pending_key(owner, &request.device["key"], &conversation_id) else {
        return fail("database_protocol_error", "Invalid desktop wait pending key");
    };
    let pointer = get(session, PENDING, &pointer_key)?;
    let pointer_present = !pointer.is_null();
    if pointer_present && !waits::record_matches(owner, PENDING, &pointer_key, &pointer["value"]) {
        return fail("database_integrity", "Desktop wait pointer does not match its registration");
    }
    let mut legacy_wait_id = None;
    if let Some(wait_id) = pointer["value"]["waitId"].as_str() {
        let key = format!("{owner}:{wait_id}");
        let row = get(session, WAITS, &key)?;
        let value = &row["value"];
        if row.is_null() {
            // A pre-native writer could have committed the pointer first.
            legacy_wait_id = Some(wait_id.to_owned());
        } else {
            if !waits::record_matches(owner, WAITS, &key, value)
                || value["conversationId"] != conversation_id
                || value["device"]["key"] != request.device["key"]
                || value["device"]["agentId"] != agent_id
            {
                return fail("database_integrity", "Desktop wait pointer points to a different registration");
            }
            if value["state"] == "pending" {
                return Ok(json!({"wait":value,"created":false}));
            }
        }
    }
    let created_at = records::now_ms();
    let wait_id = legacy_wait_id.unwrap_or_else(|| {
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        format!("dw-{created_at:013}-{}", &nonce[..12])
    });
    let wait = json!({
        "version":1,"owner":owner,"waitId":wait_id,"state":"pending","conversationId":conversation_id,
        "device":request.device,"reason":request.reason,"createdAt":created_at,
        "source":{"taskId":task_id,"turnId":request.turn_id},
        "wake":{
            "toolsConfig":tofu_contracts::continuation_policy::extract_continuation_tools_config(&config),
            "overrides":{"desktopEnabled":true,"schedulerEnabled":config["schedulerEnabled"] == true},
        },
        "delivery":null,"closedAt":null,"closeReason":null,
    });
    put(session, WAITS, &format!("{owner}:{wait_id}"), &wait, &json!(0))?;
    if pointer["value"]["waitId"] != wait_id {
        put(
            session,
            PENDING,
            &pointer_key,
            &json!({
                "version":1,"owner":owner,"waitId":wait_id,"conversationId":conversation_id,
                "deviceKey":wait["device"]["key"],
            }),
            &if pointer_present { pointer["version"].clone() } else { json!(0) },
        )?;
    }
    Ok(json!({"wait":wait,"created":true}))
}

fn get(session: &Session<'_>, namespace: &str, key: &str) -> OpResult<Value> {
    record_get_owned(session, json!({"namespace":namespace,"key":key}).as_object().unwrap())
}

fn put(session: &Session<'_>, namespace: &str, key: &str, value: &Value, version: &Value) -> OpResult<Value> {
    record_put_owned(
        session,
        json!({
            "namespace":namespace,"key":key,"value":value,"expected_version":version,
        })
        .as_object()
        .unwrap(),
    )
}
