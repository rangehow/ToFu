//! Transactional registration and delivery of owned desktop waits through storage.v2.

use std::io;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tofu_contracts::desktop_device_waits::{
    Registration,
    RegistrationRecord::{Get, Put},
    RegistrationRejection::{self, Forbidden, Integrity, Invalid},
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
    let agent_id = request.known_agent().map_err(rejection)?;
    let digest = format!("{:x}", Sha256::digest(format!("id:{agent_id}")));
    let result = request.apply(
        owner,
        &config,
        &digest[..32],
        now_ms,
        || {
            let nonce = uuid::Uuid::new_v4().simple().to_string();
            format!("dw-{now_ms:013}-{}", &nonce[..12])
        },
        |operation| {
            let bytes = match operation {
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
    use tofu_contracts::desktop_device_waits::{self as waits, PENDING, WAITS};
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
    if credential["disabled"] != false
        || credential["expires_at"]
            .as_f64()
            .is_some_and(|at| at <= now_ms as f64 / 1000.0)
        || !credential["scopes"]
            .as_array()
            .is_some_and(|scopes| scopes.iter().any(|scope| scope == "agents:bridge"))
    {
        return Err(forbidden());
    }

    let key = format!("{owner}:{}", request.wait_id);
    let row = get(tx, WAITS, &key)?;
    if row.is_null() {
        return encode(json!({"outcome":"missing"}));
    }
    let mut wait = row["value"].clone();
    let integrity = || {
        rejection(Integrity(
            "Desktop wake record or pending index is inconsistent",
        ))
    };
    if !waits::record_matches(owner, WAITS, &key, &wait) {
        return Err(integrity());
    }
    if wait["device"]["agentId"] != request.agent_id {
        return Err(forbidden());
    }
    if wait["state"] != "pending" {
        return encode(json!({"outcome":"closed","wait":wait}));
    }
    if wait["createdAt"].as_u64().ok_or_else(integrity)? > request.observed_at {
        return encode(json!({"outcome":"stale"}));
    }
    let pointer_key = waits::pending_key(owner, &wait["device"]["key"], &wait["conversationId"])
        .ok_or_else(integrity)?;
    let pointer = get(tx, PENDING, &pointer_key)?;
    if !waits::record_matches(owner, PENDING, &pointer_key, &pointer["value"])
        || pointer["value"]["waitId"] != request.wait_id
    {
        return Err(integrity());
    }
    let updated_wait_version = row["version"]
        .as_u64()
        .filter(|version| *version > 0)
        .ok_or_else(integrity)?;
    let pointer_version = pointer["version"]
        .as_u64()
        .filter(|version| *version > 0)
        .ok_or_else(integrity)?;
    let conversation = wait["conversationId"]
        .as_str()
        .ok_or_else(integrity)?
        .to_owned();
    let mut execution = Value::Null;

    let outcome = if let Some((revision, settings)) =
        crate::conversation_header::sync_header(database, tx, &conversation)?
    {
        if settings.get("planMode").is_some_and(|mode| mode == true)
            || crate::turn::lane_has_live_attempt(database, tx, &conversation, "main")?
            || crate::queue::contains_kind(database, tx, &conversation, "real")?
            || crate::queue::contains_kind(database, tx, &conversation, "goal_continuation")?
        {
            return encode(json!({"outcome":"busy"}));
        }
        if !waits::permits_ordinary_desktop_conversation(&conversation, &settings) {
            return encode(json!({"outcome":"desktop_unavailable"}));
        }
        let wake = &wait["wake"];
        if !wake["overrides"]["project_remote"].is_null() {
            return encode(json!({"outcome":"unsupported_binding"}));
        }
        let mut config = tofu_contracts::continuation_policy::extract_continuation_tools_config(
            &wake["toolsConfig"],
        )
        .as_object()
        .cloned()
        .ok_or_else(integrity)?;
        config.insert("desktopEnabled".into(), json!(true));
        config.insert("convDesktopEnabled".into(), json!(true));
        config.insert(
            "_dispatchRequestStartedAtMs".into(),
            json!(request.observed_at),
        );
        config.insert(
            "schedulerEnabled".into(),
            json!(wake["overrides"]["schedulerEnabled"] == true),
        );
        if config
            .get("model")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return encode(json!({"outcome":"model_missing"}));
        }
        let identity = serde_json::to_vec(&(owner, &request.wait_id)).map_err(io::Error::other)?;
        let command = format!("device-wait:{:x}", Sha256::digest(identity));
        let id = || uuid::Uuid::new_v4().to_string();
        let pair = crate::turn::CreatePairRequest {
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
            input_projection: serde_json::Map::from_iter([
                (
                    "content".into(),
                    json!(request.notice(&wait, &node["value"])),
                ),
                ("timestamp".into(), json!(now_ms as f64 / 1000.0)),
                ("initiator".into(), json!("proactive")),
                ("_initiator".into(), json!("proactive")),
                ("_proactive".into(), json!(true)),
                ("_deviceWaitId".into(), json!(request.wait_id)),
            ]),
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
        wait["state"] = json!("delivered");
        wait["delivery"] = request.started(&command, now_ms);
        wait["closeReason"] = Value::Null;
        "started"
    } else {
        wait["state"] = json!("cancelled");
        wait["closeReason"] = json!("conversation_missing");
        wait["delivery"] = Value::Null;
        "target_missing"
    };
    wait["closedAt"] = json!(now_ms);
    versioned_document::put(
        database,
        tx,
        PutRequest {
            key: record_key(tenant, owner, WAITS, &key)?,
            namespace: WAITS.into(),
            logical_key: key,
            value_json: serde_json::to_vec(&wait).map_err(io::Error::other)?,
            expected_version: Some(updated_wait_version),
            updated_at_ms: now_ms,
        },
    )?;
    let deleted: Value = serde_json::from_slice(&versioned_document::delete(
        database,
        tx,
        record_key(tenant, owner, PENDING, &pointer_key)?,
        PENDING,
        &pointer_key,
        Some(pointer_version),
    )?)
    .map_err(io::Error::other)?;
    if deleted["deleted"] != true {
        return Err(integrity());
    }
    encode(json!({"outcome":outcome,"wait":wait,"execution_task_id":execution}))
}
