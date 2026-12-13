//! Owner-only SQLite writes and the shared standalone Headless wallet binding.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const CAPABILITY: &str = "ownerScopedHeadlessClientTools";
pub const PAID_CONTEXT: &str = "paidHeadlessRoute";
pub const STORAGE_TENANT_METADATA: &str = "_headlessStorageTenant";
pub const REPLAY_PAGE_OPERATION: &str = "task_results.headless_replay_page";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayPage {
    pub key: String,
    pub user_id: u64,
    pub cursor: i64,
    pub limit: usize,
}

impl ReplayPage {
    pub fn valid_for(&self, owner: u64) -> bool {
        owner > 0
            && self.user_id == owner
            && is_task_id(&self.key)
            && self.cursor >= 0
            && (1..=1000).contains(&self.limit)
    }

    pub fn after_sequence(&self, bounds: &Value) -> Option<i64> {
        let base = bounds["base_cursor"].as_i64()?;
        let next = bounds["next_cursor"].as_i64()?;
        if base < 0 || next < base {
            return None;
        }
        let cursor = self.cursor.min(next).max(base);
        (cursor < next).then_some(cursor - 1)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PaidProtocol {
    #[default]
    OpenAi,
    Anthropic,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PaidRoute {
    pub owner: u64,
    pub wallet: String,
    pub storage_tenant: Option<u64>,
    #[serde(default)]
    pub protocol: PaidProtocol,
    pub price: super::direct_model_pricing::DirectModelPriceWitness,
}

pub const TASK_PREFIX: &str = "agent_client_";
pub const RECORD_SCOPE: &str = "_nativeHeadlessClientTools";
pub const CHECKPOINT_SCOPE: &str = "_nativeHeadlessClientCheckpoint";
pub const EVENT_BATCH_SCOPE: &str = "_nativeHeadlessClientEventBatch";

pub fn is_task_id(id: &str) -> bool {
    id.strip_prefix(TASK_PREFIX).is_some_and(|nonce| {
        nonce.len() == 24
            && nonce
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub fn owns_standalone_task(record: &Value, task: &str, owner: u64) -> bool {
    is_task_id(task)
        && record["task_id"] == task
        && record["user_id"].as_u64() == Some(owner)
        && record["conv_id"] == ""
}

pub fn owns_tofudb_record(record: &Value, task: &str, owner: u64, tenant: u64) -> bool {
    owns_standalone_task(record, task, owner)
        && record["metadata"][STORAGE_TENANT_METADATA].as_u64() == Some(tenant)
        && record.get(RECORD_SCOPE).is_none()
}

pub fn owns_record(record: &Value, task: &str, owner: u64) -> bool {
    owns_standalone_task(record, task, owner)
        && record[RECORD_SCOPE] == true
        && record[super::headless_completion_sqlite::RECORD_SCOPE] == true
}

pub fn checkpoint(payload: &Map<String, Value>, owner: u64) -> bool {
    let (Some(task), Some(version), Some(record)) = (
        payload.get("key").and_then(Value::as_str),
        payload.get("expected_version").and_then(Value::as_u64),
        payload.get("value"),
    ) else {
        return false;
    };
    if payload.get(CHECKPOINT_SCOPE) != Some(&Value::Bool(true))
        || payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("tenant_id").and_then(Value::as_str) != Some("")
        || payload.get("guard_contract").and_then(Value::as_str)
            != Some("tofu.task-results.checkpoint.guard/v1")
        || !owns_record(record, task, owner)
        || !record["created_at"].is_u64()
        || !record["messages_snapshot"].is_array()
        || record["metadata"]["model"]
            .as_str()
            .is_none_or(str::is_empty)
        || !payload.keys().all(|key| {
            matches!(
                key.as_str(),
                CHECKPOINT_SCOPE
                    | "key"
                    | "user_id"
                    | "tenant_id"
                    | "guard_contract"
                    | "expected_version"
                    | "value"
                    | "headless_event"
            )
        })
        || !record.as_object().is_some_and(|record| {
            record.keys().all(|key| {
                matches!(
                    key.as_str(),
                    RECORD_SCOPE
                        | super::headless_completion_sqlite::RECORD_SCOPE
                        | "task_id"
                        | "user_id"
                        | "conv_id"
                        | "created_at"
                        | "completed_at"
                        | "messages_snapshot"
                        | "metadata"
                        | "status"
                        | "content"
                        | "error"
                )
            })
        })
    {
        return false;
    }
    let event = payload.get("headless_event");
    let event_matches =
        |event: &Value, kind: &str| event["taskId"] == task && event["type"] == kind;
    match (version, record["status"].as_str(), event) {
        (0, Some("running"), Some(event)) => {
            record["completed_at"] == 0
                && event_matches(event, "start")
                && event["seq"] == 1
                && event["model"] == record["metadata"]["model"]
        }
        (1.., Some("running"), None) => record["completed_at"] == 0,
        (1.., Some(status @ ("done" | "error" | "aborted")), Some(event)) => {
            record["completed_at"].as_u64().is_some_and(|at| at > 0)
                && event_matches(event, status)
                && event["seq"].as_u64().is_some_and(|seq| seq >= 2)
                && event["content"] == record["content"]
        }
        _ => false,
    }
}

pub fn event_batch(payload: &Map<String, Value>, owner: u64) -> Option<(&str, u64)> {
    if payload.len() != 4
        || payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get(EVENT_BATCH_SCOPE) != Some(&Value::Bool(true))
        || payload.get("tenant_id").and_then(Value::as_str) != Some("")
    {
        return None;
    }
    let rows = payload.get("events")?.as_array()?;
    let first = rows.first()?;
    let task = first["task_id"].as_str().filter(|id| is_task_id(id))?;
    let start = first["sequence"].as_u64().filter(|seq| *seq >= 2)?;
    rows.iter()
        .enumerate()
        .all(|(offset, row)| {
            let event = &row["event"];
            row.as_object().is_some_and(|row| row.len() == 4)
                && row["task_id"] == task
                && row["user_id"].as_u64() == Some(owner)
                && start.checked_add(offset as u64).is_some_and(|sequence| {
                    i64::try_from(sequence).is_ok() && row["sequence"].as_u64() == Some(sequence)
                })
                && event["taskId"] == task
                && event["seq"] == row["sequence"]
                && event["type"].as_str().is_some_and(|kind| {
                    !kind.is_empty() && !matches!(kind, "start" | "done" | "error" | "aborted")
                })
        })
        .then_some((task, start))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn valid_task() -> String {
        format!("{TASK_PREFIX}{}", "a".repeat(24))
    }

    fn base_record(task: &str, owner: u64, status: &str, completed_at: u64) -> Value {
        json!({
            RECORD_SCOPE: true,
            super::super::headless_completion_sqlite::RECORD_SCOPE: true,
            "task_id": task,
            "user_id": owner,
            "conv_id": "",
            "created_at": 100,
            "completed_at": completed_at,
            "messages_snapshot": [],
            "metadata": {"model": "gpt-5"},
            "status": status,
            "content": "final answer",
            "error": null,
        })
    }

    #[test]
    fn replay_page_validation_and_cursor_clamping() {
        let task = valid_task();
        assert!(is_task_id(&task));
        assert!(!is_task_id("agent_client_short"));
        assert!(!is_task_id(&format!("{TASK_PREFIX}{}", "A".repeat(24))));

        let page = ReplayPage {
            key: task,
            user_id: 7,
            cursor: 5,
            limit: 100,
        };
        assert!(page.valid_for(7));
        assert!(!page.valid_for(8));
        assert!(!page.valid_for(0));
        assert!(!ReplayPage {
            limit: 0,
            ..page.clone()
        }
        .valid_for(7));
        assert!(!ReplayPage {
            limit: 1001,
            ..page.clone()
        }
        .valid_for(7));

        assert_eq!(
            page.after_sequence(&json!({"base_cursor": 1, "next_cursor": 10})),
            Some(4)
        );
        // Cursor below base_cursor clamps up to base_cursor.
        assert_eq!(
            page.after_sequence(&json!({"base_cursor": 8, "next_cursor": 10})),
            Some(7)
        );
        // Cursor at/past next_cursor returns None (already caught up).
        assert_eq!(
            page.after_sequence(&json!({"base_cursor": 1, "next_cursor": 5})),
            None
        );
        // Inverted bounds return None.
        assert_eq!(
            page.after_sequence(&json!({"base_cursor": 10, "next_cursor": 5})),
            None
        );
    }

    #[test]
    fn ownership_and_checkpoint_rules_cover_start_running_and_terminal_transitions() {
        let task = valid_task();
        let rec = base_record(&task, 7, "running", 0);
        assert!(owns_record(&rec, &task, 7));
        assert!(!owns_record(&rec, &task, 8));

        let tofudb_rec = json!({
            "task_id": task,
            "user_id": 7,
            "conv_id": "",
            "metadata": {STORAGE_TENANT_METADATA: 3},
        });
        assert!(owns_tofudb_record(&tofudb_rec, &task, 7, 3));
        assert!(!owns_tofudb_record(&tofudb_rec, &task, 7, 4));

        // 1. Initial start checkpoint (version 0).
        let start_payload = json!({
            CHECKPOINT_SCOPE: true,
            "key": task,
            "user_id": 7,
            "tenant_id": "",
            "guard_contract": "tofu.task-results.checkpoint.guard/v1",
            "expected_version": 0,
            "value": rec,
            "headless_event": {"taskId": task, "type": "start", "seq": 1, "model": "gpt-5"},
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(checkpoint(&start_payload, 7));
        assert!(!checkpoint(&start_payload, 8));

        // 2. Intermediate running checkpoint (version >= 1, no event).
        let mut mid = start_payload.clone();
        mid.insert("expected_version".into(), json!(1));
        mid.remove("headless_event");
        assert!(checkpoint(&mid, 7));

        // 3. Terminal done checkpoint requires completed_at > 0, seq >= 2, matching content.
        let done_payload = json!({
            CHECKPOINT_SCOPE: true,
            "key": task,
            "user_id": 7,
            "tenant_id": "",
            "guard_contract": "tofu.task-results.checkpoint.guard/v1",
            "expected_version": 2,
            "value": base_record(&task, 7, "done", 500),
            "headless_event": {"taskId": task, "type": "done", "seq": 4, "content": "final answer"},
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(checkpoint(&done_payload, 7));

        // Terminal checkpoint with completed_at == 0 is refused.
        let mut bad_done = done_payload;
        bad_done.insert("value".into(), base_record(&task, 7, "done", 0));
        assert!(!checkpoint(&bad_done, 7));
    }

    #[test]
    fn event_batch_validates_contiguous_sequences_and_rejects_lifecycle_events() {
        let task = valid_task();
        let batch = json!({
            EVENT_BATCH_SCOPE: true,
            "user_id": 7,
            "tenant_id": "",
            "events": [
                {"task_id": task, "user_id": 7, "sequence": 2, "event": {"taskId": task, "seq": 2, "type": "delta"}},
                {"task_id": task, "user_id": 7, "sequence": 3, "event": {"taskId": task, "seq": 3, "type": "tool_call"}},
            ]
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(event_batch(&batch, 7), Some((task.as_str(), 2)));
        assert_eq!(event_batch(&batch, 8), None);

        // Non-contiguous sequence rejected.
        let mut gap = batch.clone();
        gap["events"][1]["sequence"] = json!(5);
        gap["events"][1]["event"]["seq"] = json!(5);
        assert_eq!(event_batch(&gap, 7), None);

        // Terminal/start event inside event_batch rejected.
        let mut bad_type = batch;
        bad_type["events"][0]["event"]["type"] = json!("done");
        assert_eq!(event_batch(&bad_type, 7), None);
    }
}
