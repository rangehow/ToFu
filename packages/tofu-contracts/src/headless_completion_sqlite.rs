//! Owner-bound checkpoints and replay reads for SQLite's blocking chat completion.

use serde_json::{Map, Value};

pub const CAPABILITY: &str = "ownerScopedBlockingChatCompletion";
pub const EVENTS_CAPABILITY: &str = "ownerScopedBlockingChatEvents";
pub const EVENTS_SCOPE: &str = "_nativeBlockingChatEvents";
pub const CHECKPOINT_SCOPE: &str = "_nativeBlockingChatCheckpoint";
pub const REPLAY_SCOPE: &str = "_nativeBlockingChatReplay";
pub const RECORD_SCOPE: &str = "_nativeBlockingChatCompletion";

fn is_task_id(id: &str) -> bool {
    id.strip_prefix("task_").is_some_and(|nonce| {
        nonce.len() == 24
            && nonce
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn task_id(payload: &Map<String, Value>) -> Option<&str> {
    payload.get("key")?.as_str().filter(|id| is_task_id(id))
}

pub fn event_read(payload: &Map<String, Value>, page: bool) -> bool {
    payload
        .get("task_id")
        .and_then(Value::as_str)
        .is_some_and(is_task_id)
        && payload.keys().all(|key| {
            matches!(key.as_str(), "task_id" | "user_id" | EVENTS_SCOPE)
                || (page && matches!(key.as_str(), "after_sequence" | "limit"))
        })
}

pub fn checkpoint(payload: &Map<String, Value>, owner: u64) -> bool {
    let Some(id) = task_id(payload) else {
        return false;
    };
    let Some(record) = payload.get("value") else {
        return false;
    };
    let Some(event) = payload.get("headless_event") else {
        return false;
    };
    let phase = match (
        payload.get("expected_version").and_then(Value::as_u64),
        record["status"].as_str(),
        event["seq"].as_u64(),
    ) {
        (Some(0), Some("running"), Some(1)) => "start",
        (Some(1), Some(status @ ("done" | "error")), Some(2)) => status,
        _ => return false,
    };
    payload.get(CHECKPOINT_SCOPE) == Some(&Value::Bool(true))
        && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && payload.get("guard_contract").and_then(Value::as_str)
            == Some("tofu.task-results.checkpoint.guard/v1")
        && record["conv_id"] == ""
        && record["created_at"].is_u64()
        && record["messages_snapshot"].is_array()
        && record["metadata"]["model"]
            .as_str()
            .is_some_and(|model| !model.is_empty())
        && record.as_object().is_some_and(|record| {
            record.keys().all(|key| {
                matches!(
                    key.as_str(),
                    RECORD_SCOPE
                        | "task_id"
                        | "user_id"
                        | "conv_id"
                        | "created_at"
                        | "completed_at"
                        | "messages_snapshot"
                        | "metadata"
                        | "status"
                        | "content"
                        | "usage"
                        | "error"
                )
            })
        })
        && match phase {
            "start" => record["completed_at"] == 0 && event["model"] == record["metadata"]["model"],
            "done" => {
                record["completed_at"].as_u64().is_some_and(|at| at > 0)
                    && record["content"].is_string()
                    && event["content"] == record["content"]
                    && event["usage"] == record["usage"]
                    && event["finishReason"] == record["metadata"]["finishReason"]
            }
            "error" => {
                record["completed_at"].as_u64().is_some_and(|at| at > 0)
                    && record["error"].is_string()
                    && event["error"] == record["error"]
            }
            _ => false,
        }
        && record[RECORD_SCOPE] == true
        && record["user_id"].as_u64() == Some(owner)
        && record["task_id"] == id
        && event["taskId"] == id
        && event["type"] == phase
        && payload.keys().all(|key| {
            matches!(
                key.as_str(),
                CHECKPOINT_SCOPE
                    | "key"
                    | "user_id"
                    | "guard_contract"
                    | "expected_version"
                    | "value"
                    | "headless_event"
            )
        })
}

pub fn replay(payload: &Map<String, Value>) -> bool {
    task_id(payload).is_some()
        && payload.keys().all(|key| {
            matches!(
                key.as_str(),
                "key" | "user_id" | "include_terminal_payload" | "include_metadata" | REPLAY_SCOPE
            )
        })
        && payload
            .get("include_terminal_payload")
            .is_none_or(Value::is_boolean)
        && payload
            .get("include_metadata")
            .is_none_or(Value::is_boolean)
}
