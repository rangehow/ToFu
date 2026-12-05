//! One headless task's storage-backed checkpoints and ordered replay stream.

use std::sync::Arc;

use serde_json::{json, Map, Value};
use tofu_contracts::headless_completion_sqlite;

use crate::routes::tasks::wake_task_stream;
use crate::routes::{now_millis, ApiStoragePort, RouteStorageError};

pub(super) enum SqliteChatMode {
    Blocking,
    Streaming,
}

pub(crate) struct TaskJournal {
    store: Arc<dyn ApiStoragePort>,
    task_id: String,
    user_id: i64,
    record: Value,
    version: u64,
    next_sequence: u64,
}

impl TaskJournal {
    pub fn new(
        store: Arc<dyn ApiStoragePort>,
        user_id: i64,
        task_id: &str,
        conversation: Option<&str>,
        model: &str,
        messages: &[Value],
    ) -> Self {
        Self {
            store,
            task_id: task_id.to_owned(),
            user_id,
            record: json!({
                "task_id": task_id, "user_id": user_id, "conv_id": conversation.unwrap_or(""),
                "created_at": now_millis(), "completed_at": 0,
                "messages_snapshot": messages, "metadata": {"model": model},
            }),
            version: 0,
            next_sequence: 1,
        }
    }

    pub(super) fn scope_sqlite_completion(&mut self, mode: SqliteChatMode) {
        self.record[headless_completion_sqlite::RECORD_SCOPE] = json!(true);
        if matches!(mode, SqliteChatMode::Streaming) {
            self.record[headless_completion_sqlite::STREAM_RECORD_SCOPE] = json!(true);
        }
    }

    pub(crate) fn set_metadata(&mut self, key: &str, value: Value) {
        self.record["metadata"][key] = value;
    }

    pub(crate) fn checkpoint_receipt(&self) -> Value {
        json!({"record": self.record, "version": self.version})
    }

    pub async fn checkpoint(
        &mut self,
        status: &str,
        details: Value,
    ) -> Result<(), RouteStorageError> {
        let event_type = if status == "running" { "start" } else { status };
        let mut record = self.record.clone();
        record["status"] = json!(status);
        if status != "running" {
            record["completed_at"] = json!(now_millis());
            for field in ["content", "error", "usage"] {
                if let Some(value) = details.get(field) {
                    record[field] = value.clone();
                }
            }
            if let Some(reason) = details.get("finishReason") {
                record["metadata"]["finishReason"] = reason.clone();
            }
        }
        let event = self.event(event_type, details);
        let mut payload = json!({
            "key": self.task_id, "user_id": self.user_id, "expected_version": self.version,
            "guard_contract": "tofu.task-results.checkpoint.guard/v1",
            "value": record, "headless_event": event,
        });
        if record[headless_completion_sqlite::RECORD_SCOPE] == true {
            payload[headless_completion_sqlite::CHECKPOINT_SCOPE] = json!(true);
        }
        let command_id = format!("headless-task:{}:{event_type}", self.task_id);
        let reply = self
            .command("task_results.checkpoint", payload, Some(command_id))
            .await?;
        let version = reply["version"]
            .as_u64()
            .filter(|version| *version > self.version);
        let Some(version) =
            version.filter(|_| reply["owned"] == true && reply["key"] == self.task_id)
        else {
            return Err(storage_error(
                "database_conflict",
                "Storage did not confirm the task checkpoint.",
            ));
        };
        self.record = record;
        self.version = version;
        self.advance();
        Ok(())
    }

    pub async fn append_delta(&mut self, content: &str) -> Result<(), RouteStorageError> {
        let event = self.event("delta", json!({"content": content}));
        let mut payload = json!({
            "task_id": self.task_id, "user_id": self.user_id,
            "sequence": self.next_sequence, "event": event,
        });
        let command_id = if self.record[headless_completion_sqlite::STREAM_RECORD_SCOPE] == true {
            payload[headless_completion_sqlite::DELTA_SCOPE] = json!(true);
            Some(format!("headless-task:{}:delta:{}", self.task_id, self.next_sequence))
        } else {
            None
        };
        let reply = self.command("event.append", payload, command_id).await?;
        if reply["task_id"] != self.task_id
            || reply["sequence"] != self.next_sequence
            || !reply["inserted"].is_boolean()
            || reply.get("rejected").is_some()
        {
            return Err(storage_error(
                "database_conflict",
                "Storage did not confirm the task event.",
            ));
        }
        self.advance();
        Ok(())
    }

    fn event(&self, kind: &str, details: Value) -> Value {
        let mut fields = details.as_object().cloned().unwrap_or_else(Map::new);
        fields.insert("type".into(), json!(kind));
        fields.insert("taskId".into(), json!(self.task_id));
        fields.insert("seq".into(), json!(self.next_sequence));
        Value::Object(fields)
    }

    fn advance(&mut self) {
        self.next_sequence += 1;
        wake_task_stream(&self.task_id);
    }

    async fn command(
        &self,
        name: &'static str,
        payload: Value,
        command_id: Option<String>,
    ) -> Result<Value, RouteStorageError> {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || {
            store.command(
                name,
                payload.as_object().expect("task storage command"),
                command_id.as_deref(),
            )
        })
        .await
        .map_err(|_| storage_error("database_internal", "Task storage call did not finish."))?
    }
}

fn storage_error(code: &str, message: &str) -> RouteStorageError {
    RouteStorageError::new(code, message, false, None, None)
}
