//! Authenticated SQLite owner adapter for durable desktop waits.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::desktop_device_waits::{self as waits, PENDING, WAITS};

use crate::codec::load;
use crate::error::{fail, OpResult};
use crate::ops::core::records::{self, record_delete_owned, record_get_owned, record_put_owned};
use crate::ops::identity::credential_get;
use crate::ops::turns::{lane_has_live_attempt, require_owner_publication_claim};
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
        "record.put" if payload.contains_key(waits::DELIVER) => deliver(session, owner, payload),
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
    use waits::RegistrationRecord::{Get, Online, Put};

    let settings = load(current.get("settings_json"))?;
    let config = load(current.get("config_json"))?;
    if !settings.as_object().is_some_and(|settings| request.permits_conversation(settings, &config)) {
        return fail("database_forbidden", "Desktop wait requires a conversation with its own desktop capability");
    }
    let created_at = records::now_ms() as u64;
    request.apply(
        owner,
        &config,
        |bytes| format!("{:x}", Sha256::digest(bytes)),
        created_at,
        || {
            let nonce = uuid::Uuid::new_v4().simple().to_string();
            format!("dw-{created_at:013}-{}", &nonce[..12])
        },
        |operation| match operation {
            Online(node) => {
                let agent_id = node["nodeId"].as_str().expect("verified active node");
                let key = format!("{owner}:{agent_id}");
                let row = get(session, waits::OBSERVATIONS, &key)?;
                let stamp = waits::Observation::load(owner, agent_id, &row).map_err(registration_error)?;
                let online = match stamp {
                    Some(stamp) if stamp.fresh_at(created_at) => {
                        usable_bridge(session, owner, &stamp, node, created_at)?
                    }
                    _ => false,
                };
                Ok(Value::Bool(online))
            }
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

fn deliver(session: &Session<'_>, owner: u64, payload: &Payload) -> OpResult<Value> {
    use tofu_contracts::desktop_pairing::{binding_version, NODES, NODE_CREDENTIALS};
    use waits::WakeCandidate;

    let now_ms = records::now_ms() as u64;
    let Ok(request) = serde_json::from_value::<waits::Delivery>(payload[waits::DELIVER].clone()) else {
        return fail("database_protocol_error", "Invalid desktop wait delivery");
    };
    if !request.valid(now_ms) || !request.tenant_label.is_empty() {
        return fail("database_protocol_error", "Invalid desktop wait delivery observation");
    }
    let Ok(owner_id) = i64::try_from(owner) else {
        return fail("database_forbidden", "Invalid configured desktop wait owner");
    };
    let forbidden = || {
        registration_error(waits::RegistrationRejection::Forbidden(
            "Desktop wake requires the active owner bridge binding",
        ))
    };
    let node = get(session, NODES, &format!("{owner}:{}", request.agent_id))?;
    let binding = get(session, NODE_CREDENTIALS, &format!("{owner}:{}", request.credential_id))?;
    if !request.matches_active_node(owner, &node["value"])
        || binding_version(&binding, owner, &request.credential_id, &request.agent_id).is_none()
    {
        return Err(forbidden());
    }
    let credential = credential_get(
        session,
        json!({
            "owner_user_id":owner,"tenant_id":"","credential_id":request.credential_id,
        })
        .as_object()
        .unwrap(),
    )?;
    if !request.permits_credential(&credential, now_ms) {
        return Err(forbidden());
    }
    let mut pending = match request.read_pending(
        owner,
        &node["value"],
        now_ms,
        |bytes| format!("{:x}", Sha256::digest(bytes)),
        |namespace, key| get(session, namespace, key),
        registration_error,
    )? {
        WakeCandidate::Pending(pending) => pending,
        WakeCandidate::Unchanged(response) => return Ok(response),
    };

    let conversation = pending.conversation.as_str();
    let header = session.fetch_one(
        "SELECT settings_json, rev FROM storage_conversations WHERE id=? AND user_id=?",
        &params![conversation, owner_id],
    )?;
    let mut execution = Value::Null;
    let mut publication = Value::Null;
    let outcome = if let Some(header) = header {
        let settings = load(header.get("settings_json"))?;
        let Some(settings) = settings.as_object() else {
            return fail("database_integrity", "Desktop wake conversation settings are malformed");
        };
        if settings.get("planMode").is_some_and(|mode| mode == true)
            || lane_has_live_attempt(session, owner_id, conversation, "main")?
            || session.fetch_one(
                "SELECT id FROM storage_queue_items WHERE conv_id=? AND user_id=?                  AND kind IN ('real','goal_continuation') LIMIT 1",
                &params![conversation, owner_id],
            )?.is_some()
        {
            return Ok(json!({"outcome":"busy"}));
        }
        let config = match request.continuation_config(&pending, settings) {
            Ok(config) => config,
            Err(outcome) => return Ok(json!({"outcome":outcome})),
        };
        let identity = serde_json::to_vec(&(owner, &request.wait_id)).map_err(|_| {
            registration_error(waits::RegistrationRejection::Integrity("Desktop wake identity cannot be encoded"))
        })?;
        let command = format!("device-wait:{:x}", Sha256::digest(identity));
        let turn = json!({
            "user_id":owner,"conversation_id":conversation,"command_id":command,
            "dispatch_mode":"conversation_executor","dispatch_worker":true,
            "kind":"proactive_reply","require_lane_idle":true,"reject_if_human_queued":true,
            "expected_conversation_revision":header.int("rev")?,
            "input_projection":request.input_projection(&pending, &node["value"], now_ms),
            "config":config,
        });
        let turn = turn.as_object().expect("owned Turn request is an object");
        let spec = &crate::ops::registry()["turn.create_pair"];
        let result = match (spec.handler)(session, turn) {
            Ok(result) => result,
            Err(crate::error::Failure::Storage(error))
                if matches!(
                    error.code.as_str(),
                    "turn_in_progress" | "turn_lane_advanced" | "turn_superseded_by_human"
                ) =>
            {
                return Ok(json!({"outcome":"busy"}));
            }
            Err(error) => return Err(error),
        };
        if result["aborted"] == true {
            return Ok(json!({"outcome":"busy"}));
        }
        execution = result["attempt"]["taskId"].clone();
        if execution.as_str().is_none_or(str::is_empty) {
            return fail("database_integrity", "Desktop wake Turn has no bound worker");
        }
        publication = spec.after.expect("Turn operations publish")(session, "turn.create_pair", turn, result)?;
        request.close(&mut pending, Some(&command), now_ms);
        "started"
    } else {
        request.close(&mut pending, None, now_ms);
        "target_missing"
    };

    put(session, WAITS, &pending.key, &pending.wait, pending.version)?;
    let deleted = record_delete_owned(
        session,
        json!({
            "namespace":PENDING,"key":pending.pointer_key,"expected_version":pending.pointer_version,
        })
        .as_object()
        .unwrap(),
    )?;
    if deleted["deleted"] != true {
        return fail("database_conflict", "Desktop wake pending pointer changed");
    }
    let value = json!({"outcome":outcome,"wait":pending.wait,"execution_task_id":execution});
    if publication["_storageCommitContract"].is_string() {
        publication["value"] = value;
        Ok(publication)
    } else {
        Ok(value)
    }
}

fn usable_bridge(
    session: &Session<'_>,
    owner: u64,
    observation: &waits::Observation,
    node: &Value,
    now_ms: u64,
) -> OpResult<bool> {
    use tofu_contracts::desktop_pairing::{binding_version, NODE_CREDENTIALS};
    if !observation.tenant_label.is_empty() || !observation.matches_node(owner, node) {
        return Ok(false);
    }
    let key = format!("{owner}:{}", observation.credential_id);
    let reverse = get(session, NODE_CREDENTIALS, &key)?;
    if binding_version(&reverse, owner, &observation.credential_id, &observation.agent_id).is_none() {
        return Ok(false);
    }
    let credential = credential_get(
        session,
        json!({
            "owner_user_id":owner,"tenant_id":"","credential_id":observation.credential_id,
        })
        .as_object()
        .unwrap(),
    )?;
    Ok(observation.permits_credential(&credential, now_ms))
}

pub(crate) fn observe(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    use tofu_contracts::desktop_pairing::NODES;
    let Some(owner) = payload.get("owner_user_id").and_then(Value::as_u64) else {
        return fail("database_forbidden", "Desktop observation has no configured owner");
    };
    let Some(observation) = waits::observed_sqlite(owner, payload) else {
        return fail("database_forbidden", "Desktop observation escaped its configured owner");
    };
    let now_ms = records::now_ms() as u64;
    if !observation.valid(now_ms) {
        return fail("database_protocol_error", "Invalid desktop connection observation");
    }
    let key = observation.key(owner);
    let node = get(session, NODES, &key)?;
    if !usable_bridge(session, owner, &observation, &node["value"], now_ms)? {
        return fail("database_forbidden", "Desktop observation requires the active owner bridge binding");
    }
    let keys = waits::connection_lookup_keys(
        &observation.agent_id,
        node["value"]["name"].as_str().unwrap_or(""),
        |bytes| format!("{:x}", Sha256::digest(bytes)),
    );
    let row = get(session, waits::OBSERVATIONS, &key)?;
    let previous = waits::Observation::load(owner, &observation.agent_id, &row).map_err(registration_error)?;
    let Some((next, new_connection, previous_observed_at)) = observation.publish(owner, previous, now_ms) else {
        return Ok(json!({"observed":false,"newConnection":false}));
    };
    put(session, waits::OBSERVATIONS, &key, &next, row["version"].as_u64().unwrap_or(0))?;
    Ok(json!({
        "observed":true,"newConnection":new_connection,"previousObservedAt":previous_observed_at,
        "lookupKeys":keys,"connectionEpoch":next["observation"]["connectionEpoch"],
        "connectedAt":next["observation"]["connectedAt"],
    }))
}
