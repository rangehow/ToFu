//! Transactional registration and delivery of owned desktop waits through storage.v2.

use std::io;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tofu_contracts::desktop_device_waits::{
    Observation, Registration,
    RegistrationRecord::{Get, Online, Put},
    RegistrationRejection::{self, Forbidden, Integrity, Invalid},
    OBSERVATIONS,
};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::semantic_executor::conflict_fence;
use crate::versioned_document::{self, record_key, PutRequest};
use crate::worker_job::{self, PublicationClaim};

pub(crate) fn register(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &Registration,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    let owner = transaction.owner_user_id();
    let tenant = transaction.tenant_id();
    let task = format!("conversation-attempt:{}", request.attempt_id);
    let proof = PublicationClaim::parse(Some(&request.worker_claim))?;
    worker_job::require_conversation_publication_claim(
        database,
        transaction,
        &request.attempt_id,
        &task,
        proof.as_ref(),
        false,
        false,
    )?;
    let missing =
        || conflict_fence("Desktop wait requires the current running conversation attempt");
    let config = crate::turn::desktop_wait_attempt_config(database, transaction, request, &task)?
        .ok_or_else(missing)?;
    let (_, settings) =
        crate::conversation_header::sync_header(database, transaction, &request.conversation_id)?
            .ok_or_else(missing)?;
    if !request.permits_conversation(&settings, &config) {
        return Err(rejection(Forbidden(
            "Desktop wait requires a conversation with its own desktop capability",
        )));
    }
    let result = request.apply(
        owner,
        &config,
        |bytes| format!("{:x}", Sha256::digest(bytes)),
        now_ms,
        || {
            let nonce = uuid::Uuid::new_v4().simple().to_string();
            format!("dw-{now_ms:013}-{}", &nonce[..12])
        },
        |operation| {
            let bytes = match operation {
                Online(node) => {
                    let agent_id = node["nodeId"].as_str().ok_or_else(|| {
                        crate::entity::invalid_data("desktop wait active node missing nodeId")
                    })?;
                    let owner_key = format!("{owner}:{agent_id}");
                    let row = read_record(database, transaction, OBSERVATIONS, &owner_key)?;
                    let observation =
                        Observation::load(owner, agent_id, &row).map_err(rejection)?;
                    let online = match observation {
                        Some(observation) if observation.fresh_at(now_ms) => {
                            usable_bridge(database, transaction, &observation, node, now_ms)?
                        }
                        _ => false,
                    };
                    return Ok(Value::Bool(online));
                }
                Get(namespace, key) => versioned_document::get(
                    database,
                    transaction,
                    &record_key(tenant, owner, namespace, key)?,
                    namespace,
                    key,
                )?,
                Put(namespace, key, value, version) => Some(versioned_document::put(
                    database,
                    transaction,
                    PutRequest {
                        key: record_key(tenant, owner, namespace, key)?,
                        namespace: namespace.to_owned(),
                        logical_key: key.to_owned(),
                        value_json: serde_json::to_vec(value).map_err(io::Error::other)?,
                        expected_version: Some(version),
                        updated_at_ms: now_ms,
                    },
                )?),
            };
            match bytes {
                Some(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
                None => Ok(Value::Null),
            }
        },
        rejection,
    )?;
    serde_json::to_vec(&result).map_err(io::Error::other)
}

fn rejection(reason: RegistrationRejection) -> io::Error {
    let (kind, message) = match reason {
        Forbidden(message) => (io::ErrorKind::PermissionDenied, message),
        Invalid(message) => (io::ErrorKind::InvalidInput, message),
        Integrity(message) => (io::ErrorKind::InvalidData, message),
    };
    io::Error::new(kind, message)
}

/// Settle one accepted connection against the exact active bridge binding.
/// The wait closes only after the native Turn and its resident job are staged.
pub(crate) fn deliver(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    request: &tofu_contracts::desktop_device_waits::Delivery,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    use serde_json::json;
    use tofu_contracts::desktop_device_waits::{WakeCandidate, PENDING, WAITS};
    use tofu_contracts::desktop_pairing::{binding_version, NODES, NODE_CREDENTIALS};

    let owner = tx.owner_user_id();
    let tenant = tx.tenant_id();
    let forbidden = || {
        rejection(Forbidden(
            "Desktop wake requires the active owner bridge binding",
        ))
    };
    if !request.tenant_label.is_empty() && request.tenant_label != tenant.to_string() {
        return Err(forbidden());
    }
    let get = |tx: &mut AuthorityTransaction, namespace: &str, key: &str| {
        versioned_document::get(
            database,
            tx,
            &record_key(tenant, owner, namespace, key)?,
            namespace,
            key,
        )?
        .map(|bytes| serde_json::from_slice::<Value>(&bytes).map_err(io::Error::other))
        .transpose()
        .map(|row| row.unwrap_or(Value::Null))
    };
    let encode = |response: Value| serde_json::to_vec(&response).map_err(io::Error::other);
    let node = get(tx, NODES, &format!("{owner}:{}", request.agent_id))?;
    let binding = get(
        tx,
        NODE_CREDENTIALS,
        &format!("{owner}:{}", request.credential_id),
    )?;
    if !request.matches_active_node(owner, &node["value"])
        || binding_version(&binding, owner, &request.credential_id, &request.agent_id).is_none()
    {
        return Err(forbidden());
    }
    let boundary = crate::credential::Boundary {
        owner_user_id: owner,
        tenant_label: request.tenant_label.clone(),
    };
    let bytes = crate::credential::get(database, tx, &boundary, &request.credential_id)?
        .ok_or_else(forbidden)?;
    let credential: Value = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if !request.permits_credential(&credential, now_ms) {
        return Err(forbidden());
    }
    let mut pending = match request.read_pending(
        owner,
        &node["value"],
        now_ms,
        |bytes| format!("{:x}", Sha256::digest(bytes)),
        |namespace, key| get(tx, namespace, key),
        rejection,
    )? {
        WakeCandidate::Pending(pending) => pending,
        WakeCandidate::Unchanged(response) => return encode(response),
    };
    let conversation = &pending.conversation;
    let integrity = || {
        rejection(Integrity(
            "Desktop wake record or pending index is inconsistent",
        ))
    };
    let mut execution = Value::Null;

    let outcome = if let Some((revision, settings)) =
        crate::conversation_header::sync_header(database, tx, conversation)?
    {
        if settings.get("planMode").is_some_and(|mode| mode == true)
            || crate::turn::lane_has_live_attempt(database, tx, conversation, "main")?
            || crate::queue::contains_kind(database, tx, conversation, "real")?
            || crate::queue::contains_kind(database, tx, conversation, "goal_continuation")?
        {
            return encode(json!({"outcome":"busy"}));
        }
        let config = match request.continuation_config(&pending, &settings) {
            Ok(config) => config,
            Err(outcome) => return encode(json!({"outcome":outcome})),
        };
        let identity = serde_json::to_vec(&(owner, &request.wait_id)).map_err(io::Error::other)?;
        let command = format!("device-wait:{:x}", Sha256::digest(identity));
        let id = || uuid::Uuid::new_v4().to_string();
        let pair = crate::turn::CreatePairRequest {
            automation_agent: None,
            require_new_conversation: false,
            project_birth: None,
            dispatch_worker: true,
            dispatch_principal: None,
            conversation_id: conversation.clone(),
            command_id: command.clone(),
            dispatch_mode: "conversation_executor".into(),
            lane_id: "main".into(),
            input_actor: "human".into(),
            output_actor: "assistant".into(),
            input_projection: request.input_projection(&pending, &node["value"], now_ms),
            input_presentation_id: format!("{command}:input"),
            output_presentation_id: format!("{command}:output"),
            input_kind: "input".into(),
            output_kind: "proactive_reply".into(),
            run_id: String::new(),
            config,
            parent_turn_id: None,
            require_lane_idle: true,
            require_parent_is_lane_tail: false,
            expected_parent_projection_revision: None,
            expected_conversation_revision: Some(revision),
            require_parent_not_stopped: false,
            reject_if_human_queued: true,
            input_turn_id: id(),
            output_turn_id: id(),
            input_attempt_id: None,
            output_attempt_id: id(),
            queue_binding: None,
            created_at_ms: now_ms,
            committed_at_ms: now_ms,
            defaults: crate::conversation_header::TurnDefaults {
                allow_create: false,
                title: String::new(),
                settings_json: b"{}".to_vec(),
                created_at_ms: now_ms,
            },
        };
        let result: Value = serde_json::from_slice(&crate::turn::create_pair(database, tx, &pair)?)
            .map_err(io::Error::other)?;
        if result["aborted"] == true {
            return encode(json!({"outcome":"busy"}));
        }
        execution = json!(result["attempt"]["taskId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(integrity)?);
        request.close(&mut pending, Some(&command), now_ms);
        "started"
    } else {
        request.close(&mut pending, None, now_ms);
        "target_missing"
    };
    versioned_document::put(
        database,
        tx,
        PutRequest {
            key: record_key(tenant, owner, WAITS, &pending.key)?,
            namespace: WAITS.into(),
            logical_key: pending.key,
            value_json: serde_json::to_vec(&pending.wait).map_err(io::Error::other)?,
            expected_version: Some(pending.version),
            updated_at_ms: now_ms,
        },
    )?;
    let deleted: Value = serde_json::from_slice(&versioned_document::delete(
        database,
        tx,
        record_key(tenant, owner, PENDING, &pending.pointer_key)?,
        PENDING,
        &pending.pointer_key,
        Some(pending.pointer_version),
    )?)
    .map_err(io::Error::other)?;
    if deleted["deleted"] != true {
        return Err(integrity());
    }
    encode(json!({"outcome":outcome,"wait":pending.wait,"execution_task_id":execution}))
}

fn read_record(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    namespace: &str,
    key: &str,
) -> io::Result<Value> {
    let key_bytes = record_key(tx.tenant_id(), tx.owner_user_id(), namespace, key)?;
    versioned_document::get(database, tx, &key_bytes, namespace, key)?
        .map(|bytes| serde_json::from_slice::<Value>(&bytes).map_err(io::Error::other))
        .transpose()
        .map(|row| row.unwrap_or(Value::Null))
}

fn usable_bridge(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    observation: &Observation,
    node: &Value,
    now_ms: u64,
) -> io::Result<bool> {
    use tofu_contracts::desktop_pairing::{binding_version, NODE_CREDENTIALS};
    let owner = tx.owner_user_id();
    if !observation.matches_node(owner, node)
        || (!observation.tenant_label.is_empty()
            && observation.tenant_label != tx.tenant_id().to_string())
    {
        return Ok(false);
    }
    let key = format!("{owner}:{}", observation.credential_id);
    let reverse = read_record(database, tx, NODE_CREDENTIALS, &key)?;
    if binding_version(
        &reverse,
        owner,
        &observation.credential_id,
        &observation.agent_id,
    )
    .is_none()
    {
        return Ok(false);
    }
    let boundary = crate::credential::Boundary {
        owner_user_id: owner,
        tenant_label: observation.tenant_label.clone(),
    };
    let Some(credential) =
        crate::credential::get(database, tx, &boundary, &observation.credential_id)?
    else {
        return Ok(false);
    };
    let credential: Value = serde_json::from_slice(&credential).map_err(io::Error::other)?;
    Ok(observation.permits_credential(&credential, now_ms))
}

pub(crate) fn observe(
    database: &AuthorityDatabase,
    tx: &mut AuthorityTransaction,
    observation: &Observation,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    use serde_json::json;
    use tofu_contracts::desktop_pairing::NODES;
    let owner = tx.owner_user_id();
    let key = observation.key(owner);
    let node = read_record(database, tx, NODES, &key)?;
    if !usable_bridge(database, tx, observation, &node["value"], now_ms)? {
        return Err(rejection(Forbidden(
            "Desktop observation requires the active owner bridge binding",
        )));
    }
    let row = read_record(database, tx, OBSERVATIONS, &key)?;
    let previous = Observation::load(owner, &observation.agent_id, &row).map_err(rejection)?;
    let Some((next, new_connection, previous_observed_at)) =
        observation.clone().publish(owner, previous, now_ms)
    else {
        return serde_json::to_vec(&json!({"observed":false,"newConnection":false}))
            .map_err(io::Error::other);
    };
    versioned_document::put(
        database,
        tx,
        PutRequest {
            key: record_key(tx.tenant_id(), owner, OBSERVATIONS, &key)?,
            namespace: OBSERVATIONS.into(),
            logical_key: key,
            value_json: serde_json::to_vec(&next).map_err(io::Error::other)?,
            expected_version: Some(row["version"].as_u64().unwrap_or(0)),
            updated_at_ms: now_ms,
        },
    )?;
    let keys = tofu_contracts::desktop_device_waits::connection_lookup_keys(
        &observation.agent_id,
        node["value"]["name"].as_str().unwrap_or(""),
        |bytes| format!("{:x}", Sha256::digest(bytes)),
    );
    serde_json::to_vec(&json!({
        "observed":true,"newConnection":new_connection,"previousObservedAt":previous_observed_at,
        "lookupKeys":keys,"connectionEpoch":next["observation"]["connectionEpoch"],
        "connectedAt":next["observation"]["connectedAt"],
    }))
    .map_err(io::Error::other)
}
