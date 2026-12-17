//! One headless task's storage-backed checkpoints and ordered replay stream.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{json, Map, Value};
use tofu_contracts::{headless_client_sqlite, headless_completion_sqlite};

use crate::routes::tasks::wake_task_stream;
use crate::routes::{now_millis, ApiStoragePort, RouteStorageError};

pub(crate) type PendingDeltaFuture =
    Pin<Box<dyn Future<Output = Result<Value, RouteStorageError>> + Send>>;

pub(super) enum TaskJournalMode {
    Blocking,
    Streaming,
    FreeAgent,
    ClientTools {
        birth_nonce: Option<String>,
        replay_digest: Option<String>,
        tofudb_tenant: Option<u64>,
    },
}

fn headless_task_checkpoint_command_id(
    user_id: i64,
    task_id: &str,
    event_type: &str,
    birth_nonce: Option<&str>,
) -> String {
    match birth_nonce.filter(|_| event_type == "start") {
        // A distinct contender must hit the version-zero CAS even when its
        // request bytes and timestamp match the first request exactly.
        Some(nonce) => crate::routes::wire_helpers::bounded_receipt_command_id(
            "headless-task",
            user_id,
            format!("headless-task:{task_id}:{event_type}:{nonce}"),
            &[task_id, "checkpoint", event_type, nonce],
        ),
        None => crate::routes::wire_helpers::bounded_receipt_command_id(
            "headless-task",
            user_id,
            format!("headless-task:{task_id}:{event_type}"),
            &[task_id, "checkpoint", event_type],
        ),
    }
}

fn headless_task_delta_command_id(user_id: i64, task_id: &str, sequence: u64) -> String {
    let seq_str = sequence.to_string();
    crate::routes::wire_helpers::bounded_receipt_command_id(
        "headless-task",
        user_id,
        format!("headless-task:{task_id}:delta:{sequence}"),
        &[task_id, "delta", seq_str.as_str()],
    )
}

pub(crate) struct TaskJournal {
    store: Arc<dyn ApiStoragePort>,
    task_id: String,
    user_id: i64,
    record: Value,
    version: u64,
    next_sequence: u64,
    birth_nonce: Option<String>,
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
            birth_nonce: None,
        }
    }

    pub(super) fn configure_headless(&mut self, mode: TaskJournalMode) {
        if !matches!(
            &mode,
            TaskJournalMode::ClientTools {
                tofudb_tenant: Some(_),
                ..
            }
        ) {
            self.record[headless_completion_sqlite::RECORD_SCOPE] = json!(true);
        }
        match mode {
            TaskJournalMode::Blocking => {}
            TaskJournalMode::Streaming => {
                self.record[headless_completion_sqlite::STREAM_RECORD_SCOPE] = json!(true);
            }
            TaskJournalMode::ClientTools {
                birth_nonce,
                replay_digest,
                tofudb_tenant,
            } => {
                self.birth_nonce = birth_nonce;
                if let Some(digest) = replay_digest {
                    self.set_metadata(super::client_task::REPLAY_DIGEST, json!(digest));
                }
                if let Some(tenant) = tofudb_tenant {
                    self.set_metadata(
                        headless_client_sqlite::STORAGE_TENANT_METADATA,
                        json!(tenant),
                    );
                    // TofuDB acknowledges a byte-identical record before version
                    // checking. Only this contender may win the task birth.
                    if let Some(nonce) = &self.birth_nonce {
                        self.set_metadata("_headlessBirthNonce", json!(nonce));
                    }
                } else {
                    self.record[headless_client_sqlite::RECORD_SCOPE] = json!(true);
                }
            }
            TaskJournalMode::FreeAgent => {
                self.record[headless_completion_sqlite::FREE_AGENT_RECORD_SCOPE] = json!(true);
            }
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
        if record[headless_client_sqlite::RECORD_SCOPE] == true {
            payload[headless_client_sqlite::CHECKPOINT_SCOPE] = json!(true);
            payload["tenant_id"] = json!("");
        } else if record[headless_completion_sqlite::RECORD_SCOPE] == true {
            payload[headless_completion_sqlite::CHECKPOINT_SCOPE] = json!(true);
        }
        let command_id = headless_task_checkpoint_command_id(
            self.user_id,
            &self.task_id,
            event_type,
            self.birth_nonce.as_deref(),
        );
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

    pub async fn adopt_durable_stop(&mut self) -> Result<bool, RouteStorageError> {
        let stop = json!({"task_id": self.task_id, "user_id": self.user_id});
        let stop_map = stop.as_object().cloned().expect("task Stop query");
        let result = crate::routes::storage_port::port_query_async(
            &self.store,
            "task_results.abort_requested",
            stop_map,
        )
        .await;
        match result {
            Ok(reply) if reply["requested"] == false => return Ok(false),
            Ok(reply) if reply["requested"] == true => {}
            Ok(_) => {
                return Err(storage_error(
                    "database_conflict",
                    "Storage returned an invalid Stop projection.",
                ))
            }
            Err(error) if error.code == "database_unsupported" => return Ok(false),
            Err(error) => return Err(error),
        }
        let lookup = json!({"key": self.task_id, "user_id": self.user_id});
        let lookup_map = lookup
            .as_object()
            .cloned()
            .expect("task Stop checkpoint query");
        let record = crate::routes::storage_port::port_query_async(
            &self.store,
            "task_results.replay_get",
            lookup_map,
        )
        .await?;
        let next = record["version"]
            .as_u64()
            .filter(|next| *next >= self.version);
        if record["task_id"] != self.task_id
            || record["user_id"] != self.user_id
            || record["status"] != "running"
        {
            return Err(storage_error(
                "database_conflict",
                "The stopped task checkpoint is no longer active.",
            ));
        }
        let version = next.ok_or_else(|| {
            storage_error(
                "database_conflict",
                "The Stop checkpoint version is unavailable.",
            )
        })?;
        self.version = version;
        Ok(true)
    }

    /// Start one `event.append` commit for `content` without holding a mutable
    /// borrow on `self`, enabling backpressure-driven delta coalescing while
    /// one storage write is in flight. Callers must keep at most one commit in
    /// flight and call [`Self::finish_delta_commit`] with its result before
    /// launching another commit or checkpointing.
    pub(crate) fn start_delta_commit(&self, content: &str) -> PendingDeltaFuture {
        let event = self.event("delta", json!({"content": content}));
        let mut payload = json!({
            "task_id": self.task_id, "user_id": self.user_id,
            "sequence": self.next_sequence, "event": event,
        });
        let command_id = if self.record[headless_completion_sqlite::STREAM_RECORD_SCOPE] == true {
            payload[headless_completion_sqlite::DELTA_SCOPE] = json!(true);
            Some(headless_task_delta_command_id(
                self.user_id,
                &self.task_id,
                self.next_sequence,
            ))
        } else {
            None
        };
        let store = Arc::clone(&self.store);
        let map = payload.as_object().cloned().unwrap_or_default();
        Box::pin(async move {
            crate::routes::storage_port::port_command_async(&store, "event.append", map, command_id)
                .await
        })
    }

    /// Confirm an in-flight delta commit started by [`Self::start_delta_commit`]
    /// and advance the replay sequence.
    pub(crate) fn finish_delta_commit(
        &mut self,
        reply: Result<Value, RouteStorageError>,
    ) -> Result<(), RouteStorageError> {
        let reply = reply?;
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

    pub async fn append_delta(&mut self, content: &str) -> Result<(), RouteStorageError> {
        let reply = self.start_delta_commit(content).await;
        self.finish_delta_commit(reply)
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
        wake_task_stream(self.user_id, &self.task_id);
    }

    async fn command(
        &self,
        name: &'static str,
        payload: Value,
        command_id: Option<String>,
    ) -> Result<Value, RouteStorageError> {
        let map = payload.as_object().cloned().expect("task storage command");
        crate::routes::storage_port::port_command_async(&self.store, name, map, command_id).await
    }
}

fn storage_error(code: &str, message: &str) -> RouteStorageError {
    RouteStorageError::new(code, message, false, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::wire_helpers::{bounded_receipt_command_id, MAX_RECEIPT_COMMAND_ID_BYTES};
    use std::collections::HashSet;
    use std::sync::Mutex;

    #[test]
    fn headless_task_command_ids_preserve_short_and_bound_without_collisions() {
        assert_eq!(
            headless_task_checkpoint_command_id(7, "task-1", "start", Some("n1")),
            "headless-task:task-1:start:n1"
        );
        assert_eq!(
            headless_task_checkpoint_command_id(7, "task-1", "start", None),
            "headless-task:task-1:start"
        );
        assert_eq!(
            headless_task_checkpoint_command_id(7, "task-1", "completed", Some("n1")),
            "headless-task:task-1:completed"
        );
        assert_eq!(
            headless_task_delta_command_id(7, "task-1", 3),
            "headless-task:task-1:delta:3"
        );

        let long_ascii = "h".repeat(220);
        let long_utf8 = "任".repeat(80);
        for task in [long_ascii.as_str(), long_utf8.as_str()] {
            let start_n1 = headless_task_checkpoint_command_id(7, task, "start", Some("n1"));
            let start_n2 = headless_task_checkpoint_command_id(7, task, "start", Some("n2"));
            let start_none = headless_task_checkpoint_command_id(7, task, "start", None);
            let completed = headless_task_checkpoint_command_id(7, task, "completed", None);
            let error = headless_task_checkpoint_command_id(7, task, "error", None);
            let aborted = headless_task_checkpoint_command_id(7, task, "aborted", None);
            let delta1 = headless_task_delta_command_id(7, task, 1);
            let delta2 = headless_task_delta_command_id(7, task, 2);
            // Match W26 `routes/tasks/lifecycle_handlers.rs:1019` stop command_id.
            let stop = bounded_receipt_command_id(
                "headless-task",
                7,
                format!("headless-task:{task}:stop"),
                &[task, "stop"],
            );
            assert_eq!(
                start_n1,
                headless_task_checkpoint_command_id(7, task, "start", Some("n1"))
            );
            assert_eq!(delta1, headless_task_delta_command_id(7, task, 1));

            let all = [
                &start_n1,
                &start_n2,
                &start_none,
                &completed,
                &error,
                &aborted,
                &delta1,
                &delta2,
                &stop,
            ];
            let unique: HashSet<&str> = all.iter().map(|s| s.as_str()).collect();
            assert_eq!(
                unique.len(),
                all.len(),
                "headless-task IDs must not collide"
            );
            for id in all {
                assert!(id.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{id:?}");
                assert!(!id.bytes().any(|b| b.is_ascii_control()), "{id:?}");
                assert!(id.starts_with("headless-task:7:"), "{id:?}");
            }

            // Even if a checkpoint somehow used event_type == "stop" or "delta", it stays distinct.
            assert_ne!(
                headless_task_checkpoint_command_id(7, task, "stop", None),
                stop
            );
            assert_ne!(
                headless_task_checkpoint_command_id(7, task, "delta", Some("1")),
                delta1
            );

            // Distinct owners produce distinct IDs.
            assert_ne!(
                start_n1,
                headless_task_checkpoint_command_id(8, task, "start", Some("n1"))
            );
            assert_ne!(
                start_none,
                headless_task_checkpoint_command_id(8, task, "start", None)
            );
            assert_ne!(delta1, headless_task_delta_command_id(8, task, 1));
        }

        for bad in ["t\r1", "t\n1", "t\x001"] {
            for id in [
                headless_task_checkpoint_command_id(7, bad, "start", Some("n1")),
                headless_task_checkpoint_command_id(7, "task-1", "start", Some(bad)),
                headless_task_checkpoint_command_id(7, bad, "completed", None),
                headless_task_delta_command_id(7, bad, 1),
            ] {
                assert!(id.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{id:?}");
                assert!(!id.bytes().any(|b| b.is_ascii_control()), "{id:?}");
            }
        }
    }

    #[tokio::test]
    async fn task_journal_emits_bounded_command_ids_for_checkpoint_and_stream_delta() {
        struct JournalStore {
            task_id: String,
            next_version: Mutex<u64>,
            commands: Mutex<Vec<(String, Option<String>)>>,
        }
        impl ApiStoragePort for JournalStore {
            fn query(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                self.commands
                    .lock()
                    .unwrap()
                    .push((operation.to_owned(), command_id.map(str::to_owned)));
                if operation == "task_results.checkpoint" {
                    let mut v = self.next_version.lock().unwrap();
                    *v += 1;
                    Ok(json!({"version": *v, "owned": true, "key": self.task_id}))
                } else {
                    Ok(json!({
                        "task_id": self.task_id,
                        "sequence": payload["sequence"],
                        "inserted": true,
                    }))
                }
            }
        }

        let long_task = "t".repeat(220);
        let store = Arc::new(JournalStore {
            task_id: long_task.clone(),
            next_version: Mutex::new(0),
            commands: Mutex::new(Vec::new()),
        });
        let mut journal = TaskJournal::new(store.clone(), 7, &long_task, None, "m", &[]);
        journal.configure_headless(TaskJournalMode::Streaming);
        journal.checkpoint("running", json!({})).await.unwrap();
        journal.append_delta("chunk").await.unwrap();
        journal.checkpoint("completed", json!({})).await.unwrap();

        let cmds = store.commands.lock().unwrap();
        assert_eq!(cmds.len(), 3);
        let mut seen = HashSet::new();
        for (op, cmd_id) in cmds.iter() {
            let id = cmd_id
                .as_deref()
                .expect("streaming journal emits command_id");
            assert!(id.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{op}: {id:?}");
            assert!(!id.bytes().any(|b| b.is_ascii_control()), "{op}: {id:?}");
            assert!(seen.insert(id.to_owned()), "duplicate command_id {id:?}");
        }
    }
}
