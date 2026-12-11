//! A recovered command batch enters the existing conversation Turn authority.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};
use tofu_storage_client::{StorageError, StorageResult, StorageV2Client};
use tofu_tasks::background::uuidv5_namespace_url;

use crate::engine::storage_v2::read_attempt;
use crate::engine::types::{Message, Role};

const COMMAND_PREFIX: &str = "background-batch:";
const RECEIPT_IDS: &str = "_nativeBackgroundWakeReceipts";
const BATCH_PROMPT: &str = "The background commands for the previous task have finished. Review the attached results together, complete any remaining work, and give the user one consolidated update.";

fn invalid(message: &str) -> StorageError {
    StorageError::new("database_protocol_error", message)
}

pub(super) fn background_rows(
    storage: &StorageV2Client,
    conversation: &str,
    selected: &BTreeSet<String>,
) -> StorageResult<BTreeMap<String, Value>> {
    let mut matches = BTreeMap::new();
    let mut cursor = Value::Null;
    while matches.len() < selected.len() {
        let payload = json!({
            "user_id": storage.owner_id(), "conv_id": conversation, "mode":"background_page",
            "cursor":cursor,
        });
        let page = storage.query("queue.list", payload.as_object(), None, None)?;
        let rows = page["items"]
            .as_array()
            .ok_or_else(|| invalid("Background receipt page is invalid"))?;
        for row in rows {
            let Some(id) = row["queueId"].as_str() else {
                continue;
            };
            if selected.contains(id)
                && row["kind"] == "background_receipt"
                && row["userId"] == storage.owner_id()
                && row["payload"]["text"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
                && row["payload"]["_backgroundCommand"].as_str() == id.strip_prefix("background:")
            {
                matches.insert(id.to_owned(), row.clone());
            }
        }
        let next = &page["nextCursor"];
        if next.is_null() {
            break;
        }
        if next == &cursor {
            return Err(invalid("Background receipt page did not progress"));
        }
        cursor = next.clone();
    }
    Ok(matches)
}

fn command_id(owner: u64, conversation: &str, selected: &BTreeSet<String>) -> String {
    let keys = selected
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(":");
    let id = uuidv5_namespace_url(&format!(
        "tofu:background-batch:{owner}:{conversation}:{keys}"
    ));
    format!("{COMMAND_PREFIX}{id}")
}

/// The authority owns the idle lane, queued human intent, command replay and
/// worker publication checks in the same transaction.
pub(super) fn admit(
    storage: &StorageV2Client,
    conversation: &str,
    launch_attempts: &BTreeMap<String, String>,
) -> StorageResult<bool> {
    let selected = launch_attempts.keys().cloned().collect();
    let rows = background_rows(storage, conversation, &selected)?;
    let Some((first_id, _)) = rows.iter().min_by_key(|(id, row)| {
        (
            row["priority"].as_u64(),
            row["timestamp"].as_u64(),
            id.as_str(),
        )
    }) else {
        // The user or an existing delivery already removed these receipts.
        return Ok(true);
    };
    let source = read_attempt(
        storage,
        storage.owner_id(),
        &launch_attempts[first_id],
        true,
    )
    .map_err(|error| StorageError::new(&error.code, error.message))?;
    if source["conversationId"] != conversation || !source["config"].is_object() {
        return Err(invalid(
            "Background batch lost the original conversation attempt",
        ));
    }
    let mut config = tofu_core_utils::ops_state::bg_deliv_completion_config(
        &source["config"],
        "_projectDispatchAdmission",
    );
    if config
        .remove("_projectDispatchAdmission")
        .is_some_and(|value| !value.is_null())
    {
        return Ok(true);
    }
    let selected: BTreeSet<_> = rows.keys().cloned().collect();
    let id = command_id(storage.owner_id(), conversation, &selected);
    config.insert(RECEIPT_IDS.into(), json!(selected));
    let now = rows
        .values()
        .filter_map(|row| row["timestamp"].as_u64())
        .max()
        .unwrap_or(1);
    let payload = json!({
        "user_id":storage.owner_id(),"conversation_id":conversation,"command_id":id,
        "dispatch_mode":tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,"dispatch_worker":true,
        "require_lane_idle":true,"reject_if_human_queued":true,"lane_id":"main",
        "kind":"reply","input_actor":"human","output_actor":"assistant","now":now,
        "input_projection":{"content":BATCH_PROMPT,"timestamp":now,
            "_initiator":"proactive","_proactive":true},
        "conversation_defaults":{"allowCreate":false},
        "config":config,
    });
    match storage.command("turn.create_pair", payload.as_object(), Some(&id), None) {
        Ok(value) => {
            Ok(value["aborted"] == true || value["attempt"]["attemptId"].as_str().is_some())
        }
        Err(error)
            if matches!(
                error.code.as_str(),
                "database_conflict"
                    | "turn_in_progress"
                    | "turn_superseded_by_human"
                    | "turn_lane_advanced"
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

pub(in crate::engine) fn wake_command_id(attempt: &Value) -> Option<&str> {
    attempt["commandId"]
        .as_str()
        .filter(|id| id.starts_with(COMMAND_PREFIX))
}

/// Include the owner-scoped durable evidence in the model request without
/// publishing the complete command logs as a user transcript message.
pub(in crate::engine) fn add_receipt_messages(
    storage: &StorageV2Client,
    conversation: &str,
    attempt: &Value,
    config: &Map<String, Value>,
    messages: &mut Vec<Message>,
) -> StorageResult<()> {
    let Some(id) = wake_command_id(attempt) else {
        return Ok(());
    };
    let Some(ids) = config.get(RECEIPT_IDS).and_then(Value::as_array) else {
        return Ok(());
    };
    let ids = ids
        .iter()
        .map(|entry| entry.as_str().map(str::to_owned))
        .collect::<Option<BTreeSet<_>>>()
        .ok_or_else(|| invalid("Background wake receipt IDs are invalid"))?;
    if ids.is_empty() || id != command_id(storage.owner_id(), conversation, &ids) {
        return Err(invalid(
            "Background wake receipt IDs differ from the recorded batch",
        ));
    }
    let rows = background_rows(storage, conversation, &ids)?;
    if rows.is_empty() {
        return Err(invalid("Background wake no longer has an eligible receipt"));
    }
    for row in rows.values() {
        let text = row["payload"]["text"]
            .as_str()
            .expect("validated receipt text");
        messages.push(Message::text(Role::User, text));
    }
    Ok(())
}
