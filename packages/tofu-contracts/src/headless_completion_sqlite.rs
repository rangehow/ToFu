//! Owner-bound checkpoints and replay reads for SQLite's blocking chat completion.

use serde_json::{Map, Value};

pub const CAPABILITY: &str = "ownerScopedBlockingChatCompletion";
pub const EVENTS_CAPABILITY: &str = "ownerScopedBlockingChatEvents";
pub const STREAM_CAPABILITY: &str = "ownerScopedStreamingChatCompletion";
pub const STOP_CAPABILITY: &str = "ownerScopedStreamingChatStop";
pub const FREE_AGENT_CAPABILITY: &str = "ownerScopedFreeBlockingAgent";
pub const FREE_AGENT_RECORD_SCOPE: &str = "_nativeFreeBlockingAgent";
pub const STOP_SCOPE: &str = "_nativeStreamingChatStop";
pub const STREAM_RECORD_SCOPE: &str = "_nativeStreamingChatCompletion";
pub const DELTA_SCOPE: &str = "_nativeStreamingChatDelta";
pub const EVENTS_SCOPE: &str = "_nativeBlockingChatEvents";
pub const CHECKPOINT_SCOPE: &str = "_nativeBlockingChatCheckpoint";
pub const REPLAY_SCOPE: &str = "_nativeBlockingChatReplay";
pub const RECORD_SCOPE: &str = "_nativeBlockingChatCompletion";

fn is_task_id(id: &str) -> bool {
    scoped_nonce(id.strip_prefix("task_"))
}

fn is_agent_id(id: &str) -> bool {
    scoped_nonce(id.strip_prefix("agent_"))
}

fn scoped_nonce(value: Option<&str>) -> bool {
    value.is_some_and(|nonce| {
        nonce.len() == 24
            && nonce
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn task_id(payload: &Map<String, Value>) -> Option<&str> {
    payload.get("key")?.as_str().filter(|id| {
        is_task_id(id) || is_agent_id(id) || super::headless_client_sqlite::is_task_id(id)
    })
}

pub fn event_read(payload: &Map<String, Value>, page: bool) -> bool {
    payload
        .get("task_id")
        .and_then(Value::as_str)
        .is_some_and(|id| {
            is_task_id(id) || is_agent_id(id) || super::headless_client_sqlite::is_task_id(id)
        })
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
    let streaming = record[STREAM_RECORD_SCOPE] == true;
    let free_agent = record[FREE_AGENT_RECORD_SCOPE] == true;
    if (free_agent && (streaming || !is_agent_id(id)))
        || (!free_agent && (!is_task_id(id) || record.get(FREE_AGENT_RECORD_SCOPE).is_some()))
    {
        return false;
    }
    let phase = match (
        payload.get("expected_version").and_then(Value::as_u64),
        record["status"].as_str(),
        event["seq"].as_u64(),
    ) {
        (Some(0), Some("running"), Some(1)) => "start",
        (Some(1), Some(status @ ("done" | "error")), Some(2)) if !streaming => status,
        (Some(1), Some(status @ ("done" | "error")), Some(2..)) if streaming => status,
        (Some(2), Some("aborted"), Some(2..)) if streaming => "aborted",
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
                        | STREAM_RECORD_SCOPE
                        | FREE_AGENT_RECORD_SCOPE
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
            "error" | "aborted" => {
                record["completed_at"].as_u64().is_some_and(|at| at > 0)
                    && record["error"].is_string()
                    && event["error"] == record["error"]
            }
            _ => false,
        }
        && (streaming || record.get(STREAM_RECORD_SCOPE).is_none())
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

pub fn delta(payload: &Map<String, Value>, owner: u64) -> bool {
    let Some(id) = payload
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|id| is_task_id(id))
    else {
        return false;
    };
    let Some(event) = payload.get("event").and_then(Value::as_object) else {
        return false;
    };
    let sequence = payload.get("sequence").and_then(Value::as_u64);
    payload.get(DELTA_SCOPE) == Some(&Value::Bool(true))
        && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && sequence.is_some_and(|sequence| sequence >= 2)
        && event.get("seq").and_then(Value::as_u64) == sequence
        && event.get("taskId").and_then(Value::as_str) == Some(id)
        && event.get("type").and_then(Value::as_str) == Some("delta")
        && event.get("content").is_some_and(Value::is_string)
        && event.len() == 4
        && payload.len() == 5
}

pub fn stop(payload: &Map<String, Value>, owner: u64, command: bool) -> bool {
    payload
        .get("task_id")
        .and_then(Value::as_str)
        .is_some_and(is_task_id)
        && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
        && payload.keys().all(|key| {
            matches!(key.as_str(), "task_id" | "user_id" | STOP_SCOPE)
                || (command && key == "source")
        })
        && (!command || payload.get("source").and_then(Value::as_str) == Some("user"))
}

pub fn owns_stream(record: &Value, task_id: &str, owner: i64) -> bool {
    record["task_id"] == task_id
        && record["user_id"].as_i64() == Some(owner)
        && record["conv_id"] == ""
        && record[RECORD_SCOPE] == true
        && record[STREAM_RECORD_SCOPE] == true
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tid() -> String {
        format!("task_{}", "b".repeat(24))
    }

    fn aid() -> String {
        format!("agent_{}", "c".repeat(24))
    }

    #[test]
    fn blocking_streaming_and_free_agent_checkpoints_enforce_scope_and_phase() {
        let task = tid();
        let start_val = json!({
            RECORD_SCOPE: true,
            "task_id": task,
            "user_id": 7,
            "conv_id": "",
            "created_at": 100,
            "completed_at": 0,
            "messages_snapshot": [],
            "metadata": {"model": "gpt-5"},
            "status": "running",
        });
        let start_payload = json!({
            CHECKPOINT_SCOPE: true,
            "key": task,
            "user_id": 7,
            "guard_contract": "tofu.task-results.checkpoint.guard/v1",
            "expected_version": 0,
            "value": start_val,
            "headless_event": {"taskId": task, "type": "start", "seq": 1, "model": "gpt-5"},
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(checkpoint(&start_payload, 7));
        assert!(!checkpoint(&start_payload, 8));

        // Blocking completion done at version 1 requires seq == 2 and matching usage/finishReason.
        let done_payload = json!({
            CHECKPOINT_SCOPE: true,
            "key": task,
            "user_id": 7,
            "guard_contract": "tofu.task-results.checkpoint.guard/v1",
            "expected_version": 1,
            "value": {
                RECORD_SCOPE: true,
                "task_id": task,
                "user_id": 7,
                "conv_id": "",
                "created_at": 100,
                "completed_at": 200,
                "messages_snapshot": [],
                "metadata": {"model": "gpt-5", "finishReason": "stop"},
                "status": "done",
                "content": "hello",
                "usage": {"total_tokens": 10},
            },
            "headless_event": {
                "taskId": task,
                "type": "done",
                "seq": 2,
                "content": "hello",
                "usage": {"total_tokens": 10},
                "finishReason": "stop",
            },
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(checkpoint(&done_payload, 7));

        // Blocking mode refuses seq > 2; streaming mode allows seq > 2 and aborted at version 2.
        let mut seq3_blocking = done_payload.clone();
        seq3_blocking["headless_event"]["seq"] = json!(3);
        assert!(!checkpoint(&seq3_blocking, 7));

        let mut seq3_streaming = seq3_blocking;
        seq3_streaming["value"][STREAM_RECORD_SCOPE] = json!(true);
        assert!(checkpoint(&seq3_streaming, 7));
        assert!(owns_stream(&seq3_streaming["value"], &task, 7));
        assert!(!owns_stream(&seq3_streaming["value"], &task, 8));

        // Free agent requires `agent_` prefix and cannot combine with streaming.
        let agent = aid();
        let free_agent = json!({
            CHECKPOINT_SCOPE: true,
            "key": agent,
            "user_id": 7,
            "guard_contract": "tofu.task-results.checkpoint.guard/v1",
            "expected_version": 0,
            "value": {
                RECORD_SCOPE: true,
                FREE_AGENT_RECORD_SCOPE: true,
                "task_id": agent,
                "user_id": 7,
                "conv_id": "",
                "created_at": 100,
                "completed_at": 0,
                "messages_snapshot": [],
                "metadata": {"model": "gpt-5"},
                "status": "running",
            },
            "headless_event": {"taskId": agent, "type": "start", "seq": 1, "model": "gpt-5"},
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(checkpoint(&free_agent, 7));
        let mut bad_free = free_agent;
        bad_free["value"][STREAM_RECORD_SCOPE] = json!(true);
        assert!(!checkpoint(&bad_free, 7));
    }

    #[test]
    fn delta_stop_event_read_and_replay_guards_reject_extra_fields_and_bad_scopes() {
        let task = tid();
        let d = json!({
            DELTA_SCOPE: true,
            "task_id": task,
            "user_id": 7,
            "sequence": 2,
            "event": {"taskId": task, "seq": 2, "type": "delta", "content": "chunk"},
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(delta(&d, 7));
        assert!(!delta(&d, 8));

        let mut bad_seq = d;
        bad_seq.insert("sequence".into(), json!(1));
        bad_seq["event"]["seq"] = json!(1);
        assert!(!delta(&bad_seq, 7));

        let stop_cmd = json!({STOP_SCOPE: true, "task_id": task, "user_id": 7, "source": "user"})
            .as_object()
            .unwrap()
            .clone();
        assert!(stop(&stop_cmd, 7, true));
        assert!(!stop(&stop_cmd, 7, false));
        let stop_query = json!({STOP_SCOPE: true, "task_id": task, "user_id": 7})
            .as_object()
            .unwrap()
            .clone();
        assert!(stop(&stop_query, 7, false));
        assert!(!stop(&stop_query, 7, true));

        let read_page = json!({EVENTS_SCOPE: true, "task_id": task, "user_id": 7, "after_sequence": 1, "limit": 50})
            .as_object()
            .unwrap()
            .clone();
        assert!(event_read(&read_page, true));
        assert!(!event_read(&read_page, false));

        let replay_ok =
            json!({REPLAY_SCOPE: true, "key": task, "user_id": 7, "include_metadata": true})
                .as_object()
                .unwrap()
                .clone();
        assert!(replay(&replay_ok));
        let mut replay_bad = replay_ok;
        replay_bad.insert("include_metadata".into(), json!("yes"));
        assert!(!replay(&replay_bad));
    }
}
