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
        let command_id = match self.birth_nonce.as_ref().filter(|_| event_type == "start") {
            // A distinct contender must hit the version-zero CAS even when its
            // request bytes and timestamp match the first request exactly.
            Some(nonce) => format!("headless-task:{}:{event_type}:{nonce}", self.task_id),
            None => format!("headless-task:{}:{event_type}", self.task_id),
        };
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
            Some(format!(
                "headless-task:{}:delta:{}",
                self.task_id, self.next_sequence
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
