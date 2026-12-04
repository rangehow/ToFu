//! Publish truthful, non-waking C3 references through the existing project mailbox.

use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_storage_client::{StorageError, StorageResult, StorageV2Client};
use tofu_turn_lifecycle::mailbox_progress_ops::validate_submit_same;
use tofu_turn_lifecycle::project_domain::{
    claim_locator, mailbox_binding_key, prepare_submit_message,
};

const CHANNELS: &str = "channels.v1";
const BINDING: &str = "project.coordination.binding.v1";
static CONTRACT: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../../contracts/project_messages_v1.json"
    ))
    .expect("valid project message contract")
});

fn mailbox_namespace() -> &'static str {
    CONTRACT["namespace"]
        .as_str()
        .expect("project mailbox namespace")
}

fn limit(name: &str) -> usize {
    CONTRACT["limits"][name]
        .as_u64()
        .expect("project message limit") as usize
}

/// Only host-computed plans may reach the append path. This function
/// independently loads the plans from current durable rows.
pub(crate) fn append(client: &StorageV2Client, router_home: &str) -> StorageResult<Value> {
    let owner = client.owner_id();
    let snapshot = tofu_channels_router::channels::pending_delivery::plan(client, router_home)?;
    let mut recorded = 0;
    for plan in snapshot["plans"].as_array().into_iter().flatten() {
        if plan["kind"] != "observation" {
            continue;
        }
        let Some(conversation) = plan["conversationId"].as_str() else {
            return Err(invalid("Observation has no router destination"));
        };
        let Some(binding_key) = snapshot["bindingKey"].as_str() else {
            return Err(invalid("Observation has no router binding"));
        };
        if !is_current(
            client,
            &snapshot,
            plan,
            router_home,
            binding_key,
            conversation,
        )? {
            continue;
        }
        let recipient = mailbox_binding_key(
            i64::try_from(owner).map_err(|_| invalid("Invalid mailbox owner"))?,
            router_home,
            conversation,
        );
        let binding = json!({"owner":owner,"project":router_home,"recipient":conversation});
        let observation = &plan["observation"];
        let Some(thread) = observation["thread"].as_str() else {
            return Err(invalid("Observation has no source thread"));
        };
        let subscribers = observation["subscribers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        for event in plan["events"].as_array().into_iter().flatten() {
            let Some(event_id) = event["eventId"].as_str() else {
                continue;
            };
            let Some(key) = event["rowKey"].as_str() else {
                continue;
            };
            let row = get(client, CHANNELS, key)?;
            if row["version"] != event["version"]
                || row["value"]["state"] != "pending"
                || row["value"]["eventId"] != event["eventId"]
            {
                continue;
            }
            // A separate stable message per event survives a partial receipt
            // commit even when a retry sees a different set of pending rows.
            let args = tofu_channels_router::channels::delivery::observe_router_payload(
                thread,
                &[event_id.to_owned()],
                &subscribers,
            );
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            let prepared = prepare_submit_message(
                &recipient,
                conversation,
                &args,
                "",
                "",
                now,
                limit("messageChars"),
                limit("messageBytes"),
            )
            .map_err(|_| invalid("Invalid channel observation reference"))?;
            let stored = append_original(client, &recipient, &binding, &prepared)?;
            let mail_id = stored["id"]
                .as_str()
                .ok_or_else(|| invalid("Invalid mailbox observation receipt"))?;
            let mut value = row["value"].clone();
            let Some(receipts) = value["deliveries"].as_array_mut() else {
                return Err(invalid("Invalid channel delivery receipt list"));
            };
            let disposition = row["value"]["disposition"].as_str().unwrap_or_default();
            receipts.push(json!({"conversationId":conversation,"kind":"observation",
                "disposition":disposition,"mailboxMessageId":mail_id}));
            if put(client, CHANNELS, key, &value, row["version"].as_u64(), None)?.is_some() {
                recorded += 1;
            }
        }
    }
    Ok(json!({"observationReceipts":recorded}))
}

fn is_current(
    client: &StorageV2Client,
    snapshot: &Value,
    plan: &Value,
    router_home: &str,
    binding_key: &str,
    conversation: &str,
) -> StorageResult<bool> {
    let account_key = format!("u{}/account/github", client.owner_id());
    let binding = get(client, BINDING, binding_key)?;
    if binding["version"] != snapshot["bindingVersion"]
        || binding["value"]["conversationId"] != conversation
        || binding["value"]["projectPath"] != router_home
        || binding["value"]["user_id"] != client.owner_id()
        || get(client, CHANNELS, &account_key)?["version"] != snapshot["accountVersion"]
    {
        return Ok(false);
    }
    let query = json!({"conv_id":conversation,"derive_messages":false});
    let target = match client.query("conversation.get", query.as_object(), None, None) {
        Ok(target) => target,
        Err(error) if error.code == "database_not_found" => return Ok(false),
        Err(error) => return Err(error),
    };
    if target["metadata"]["rev"] != plan["conversationRevision"] {
        return Ok(false);
    }
    for (thread, version) in plan["threadVersions"].as_object().into_iter().flatten() {
        let key = format!("u{}/thread/{thread}", client.owner_id());
        if get(client, CHANNELS, &key)?["version"] != *version {
            return Ok(false);
        }
    }
    for event in plan["events"].as_array().into_iter().flatten() {
        let Some(key) = event["rowKey"].as_str() else {
            return Ok(false);
        };
        let row = get(client, CHANNELS, key)?;
        if row["version"] != event["version"]
            || row["value"]["state"] != "pending"
            || row["value"]["eventId"] != event["eventId"]
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn append_original(
    client: &StorageV2Client,
    mailbox: &str,
    binding: &Value,
    prepared: &Value,
) -> StorageResult<Value> {
    let namespace = mailbox_namespace();
    let id = prepared["message_id"]
        .as_str()
        .ok_or_else(|| invalid("No observation message ID"))?;
    let key = format!("{mailbox}:message:{id}");
    let void = json!({"void":true});
    let mut past_void = 0;
    for _ in 0..limit("casAttempts") {
        let locator = get(client, namespace, &key)?;
        let version = locator["version"].as_u64().unwrap_or_default();
        if !locator.is_null() {
            let (kind, number) = claim_locator(&locator["value"])
                .map_err(|_| invalid("Invalid observation mailbox locator"))?;
            let ticket = u64::try_from(number)
                .map_err(|_| invalid("Invalid observation mailbox position"))?;
            if kind == "segment" {
                return observed_in_segment(client, mailbox, binding, ticket, id, prepared);
            }
            if ticket != past_void {
                let value = fill(client, mailbox, ticket, &prepared["message"])?;
                if value != void {
                    return validate_receipt(prepared, value);
                }
                past_void = ticket;
            }
        }

        let ticket_key = format!("{mailbox}:tickets");
        let digest = Sha256::digest(format!("{mailbox}:{id}:{past_void}"));
        let receipt = put(
            client,
            namespace,
            &ticket_key,
            &json!({"messageId":id}),
            None,
            Some(&format!("project-message-ticket:{digest:x}")),
        )?;
        let ticket = receipt
            .as_ref()
            .and_then(|receipt| receipt["version"].as_u64())
            .filter(|ticket| *ticket > 0)
            .ok_or_else(|| invalid("Invalid observation mailbox ticket"))?;
        let claim = json!({"ticket":ticket});
        if put(client, namespace, &key, &claim, Some(version), None)?.is_none()
            && get(client, namespace, &key)?["value"] != claim
        {
            fill(client, mailbox, ticket, &void)?;
            continue;
        }
        let value = fill(client, mailbox, ticket, &prepared["message"])?;
        if value != void {
            return validate_receipt(prepared, value);
        }
        past_void = ticket;
    }
    Err(StorageError::new(
        "database_conflict",
        "Observation mailbox append remains uncertain",
    ))
}

fn observed_in_segment(
    client: &StorageV2Client,
    mailbox: &str,
    binding: &Value,
    segment: u64,
    id: &str,
    prepared: &Value,
) -> StorageResult<Value> {
    let namespace = mailbox_namespace();
    let head = get(client, namespace, mailbox)?;
    let sealed = head["value"]["sealed"].as_u64().unwrap_or_default();
    if &head["value"]["binding"] != binding || segment > sealed {
        return Err(invalid("Observation locator escaped its mailbox"));
    }
    let row = if segment < sealed {
        get(client, namespace, &format!("{mailbox}:segment:{segment}"))?
    } else {
        head
    };
    if &row["value"]["binding"] != binding {
        return Err(invalid("Observation segment escaped its mailbox"));
    }
    let old = row["value"]
        .get("open")
        .or_else(|| row["value"].get("messages"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|message| message["id"] == id);
    let Some(old) = old else {
        return Err(StorageError::new(
            "database_conflict",
            "Observation locator has no confirmed original",
        ));
    };
    validate_receipt(prepared, old.clone())
}

fn validate_receipt(prepared: &Value, old: Value) -> StorageResult<Value> {
    validate_submit_same(
        &json!({"old":old,"message_id":prepared["message_id"],"body":prepared["body"]}),
    )
    .map_err(|_| invalid("Observation mailbox body does not match its receipt"))
}

fn fill(
    client: &StorageV2Client,
    mailbox: &str,
    ticket: u64,
    content: &Value,
) -> StorageResult<Value> {
    let namespace = mailbox_namespace();
    let key = format!("{mailbox}:arrival:{ticket}");
    match put(client, namespace, &key, content, Some(0), None) {
        Ok(Some(_)) => Ok(content.clone()),
        Ok(None) => Ok(get(client, namespace, &key)?["value"].clone()),
        Err(error) if error.retryable => {
            let read = get(client, namespace, &key)?;
            if read.is_null() {
                return Err(error);
            }
            Ok(read["value"].clone())
        }
        Err(error) => Err(error),
    }
}

fn get(client: &StorageV2Client, namespace: &str, key: &str) -> StorageResult<Value> {
    let payload = json!({"namespace":namespace,"key":key});
    client.query("record.get", payload.as_object(), None, None)
}

fn put(
    client: &StorageV2Client,
    namespace: &str,
    key: &str,
    value: &Value,
    expected: Option<u64>,
    command_id: Option<&str>,
) -> StorageResult<Option<Value>> {
    let mut payload = json!({"namespace":namespace,"key":key,"value":value});
    if let Some(expected) = expected {
        payload["expected_version"] = json!(expected);
    }
    match client.command("record.put", payload.as_object(), command_id, None) {
        Ok(receipt) if receipt["version"].is_u64() => Ok(Some(receipt)),
        Ok(_) => Err(invalid("Invalid channel observation write receipt")),
        Err(error) if error.code == "database_conflict" => Ok(None),
        Err(error) => Err(error),
    }
}

fn invalid(detail: &str) -> StorageError {
    StorageError::new("database_integrity", detail)
}
