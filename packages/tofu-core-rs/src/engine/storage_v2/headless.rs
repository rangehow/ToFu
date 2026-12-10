//! Storage.v2 binding for tasks with no saved conversation. The accepted
//! task-result checkpoint owns the transcript and the indexed task stream owns
//! its event ordering. Both settle in the same transaction.

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::headless_client_sqlite as client_tools;
pub use tofu_contracts::headless_client_sqlite::PaidProtocol as PaidHeadlessProtocol;
pub use tofu_contracts::headless_client_sqlite::{
    is_task_id as is_scoped_headless_tool_task_id, owns_record as owns_sqlite_headless_tool_record,
    owns_tofudb_record as owns_tofudb_headless_tool_record, PaidRoute as PaidHeadlessRoute,
    PAID_CONTEXT,
};
use tofu_orchestration::runner_policy::project_child_event;
use tofu_storage_client::StorageV2Client;

use super::WorkerClaim;
use crate::engine::ports::{DurableStore, StoreError};

pub struct HeadlessTaskStore {
    client: Arc<StorageV2Client>,
    task_id: String,
    worker_claim: Option<WorkerClaim>,
    role_progress: Option<RoleProgress>,
    state: Mutex<HeadlessState>,
}

struct RoleProgress {
    run_id: String,
    step: Value,
    model_route: Value,
    checklist: bool,
}

struct HeadlessState {
    record: Value,
    version: u64,
    next_sequence: u64,
    terminal_at: Option<u64>,
    /// `[rounds, segments, messages]` already persisted as append-only
    /// segment records. Zero after (re)binding: the first checkpoint of a
    /// binding writes the full arrays as its segment, later ones deltas.
    written: [usize; 3],
    /// Checkpoint versions whose segment this binding actually wrote.
    /// Terminal checkpoints delete exactly these rows so segment records
    /// do not accumulate unboundedly behind the inline terminal record.
    segment_versions: Vec<u64>,
}

impl HeadlessTaskStore {
    pub fn new(
        client: Arc<StorageV2Client>,
        owner: u64,
        task_id: &str,
        record: Value,
        version: u64,
    ) -> Result<Self, StoreError> {
        if owner == 0
            || client.owner_id() != owner
            || task_id.is_empty()
            || version == 0
            || record["task_id"] != task_id
            || record["user_id"] != owner
            || record["status"] != "running"
        {
            return Err(protocol(
                "Headless checkpoint does not belong to the accepted task.",
            ));
        }
        Ok(Self {
            client,
            task_id: task_id.to_owned(),
            worker_claim: None,
            role_progress: None,
            state: Mutex::new(HeadlessState {
                record,
                version,
                next_sequence: 2,
                terminal_at: None,
                written: [0; 3],
                segment_versions: Vec::new(),
            }),
        })
    }

    /// Attach the resident's storage claim and the next durable replay sequence.
    pub fn with_worker_claim(
        mut self,
        claim: WorkerClaim,
        next_sequence: u64,
    ) -> Result<Self, StoreError> {
        if next_sequence < 2 {
            return Err(protocol(
                "A claimed headless task requires its accepted start event.",
            ));
        }
        self.worker_claim = Some(claim);
        self.state
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .next_sequence = next_sequence;
        Ok(self)
    }

    /// The orchestration authority commits its canonical graph replay together
    /// with these task events under the accepted resident claim.
    pub(crate) fn with_role_progress(
        mut self,
        run_id: &str,
        step: &Value,
        model_route: &Value,
        checklist: bool,
    ) -> Self {
        self.role_progress = Some(RoleProgress {
            run_id: run_id.to_owned(),
            step: step.clone(),
            model_route: model_route.clone(),
            checklist,
        });
        self
    }

    fn event(&self, event: &Value, sequence: u64) -> Value {
        let mut event = event.clone();
        event["taskId"] = json!(self.task_id);
        event["seq"] = json!(sequence);
        event
    }

    /// Persist the not-yet-written tail of the record arrays as one
    /// append-only segment record and return the thin head to checkpoint:
    /// sampled checkpoints then carry only the head plus the new round's
    /// payload instead of rewriting every prior round and message on each
    /// round end (quadratic in task length). Segment keys are the
    /// checkpoint version they belong to; the head's `_segmented.upto`
    /// fences orphaned segments from a crashed checkpoint write. Readers
    /// on both authorities assemble by absolute `from` indices. Terminal
    /// records keep the legacy single-row publication.
    fn segmented_head(
        &self,
        state: &mut HeadlessState,
        record: &Value,
    ) -> Result<Value, StoreError> {
        let array_len = |key: &str| record[key].as_array().map_or(0, Vec::len);
        let lens = [
            array_len("toolRounds"),
            array_len("segments"),
            array_len("messages_snapshot"),
        ];
        let mut from = state.written;
        if lens.iter().zip(&from).any(|(len, written)| len < written) {
            // History shrank (compaction adopted a shorter view): rewrite
            // from zero; assembly clears arrays at `from == 0`.
            from = [0; 3];
        }
        let version = state.version;
        let delta = json!({
            "from": from,
            "rounds": record["toolRounds"].as_array().map_or_else(Vec::new, |rows| rows[from[0]..].to_vec()),
            "segments": record["segments"].as_array().map_or_else(Vec::new, |rows| rows[from[1]..].to_vec()),
            "messages": record["messages_snapshot"].as_array().map_or_else(Vec::new, |rows| rows[from[2]..].to_vec()),
        });
        let has_delta = delta["rounds"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
            || delta["segments"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty())
            || delta["messages"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty())
            || from == [0; 3];
        if has_delta {
            // The command ID must name the delta digest, not only the
            // version: a crash between this put and the checkpoint leaves
            // the segment landed under this version, and the retry after
            // rebind writes the full arrays (`written=[0;3]`) under the
            // same version — a version-only ID would be a permanent
            // receipt conflict. The segment key stays version-only so
            // retries blindly overwrite.
            let digest = Sha256::digest(serde_json::to_vec(&delta).unwrap_or_default());
            self.command(
                "record.put",
                &json!({
                    "namespace": "task_results_segments",
                    "key": format!("{}:{version:06}", self.task_id),
                    "value": delta,
                }),
                Some(&format!(
                    "headless-task:{}:segment:{version}:{digest:x}",
                    self.task_id
                )),
            )?;
            state.segment_versions.push(version);
        }
        let mut head = record.clone();
        if let Some(object) = head.as_object_mut() {
            for key in ["toolRounds", "segments", "messages_snapshot"] {
                object.remove(key);
            }
            object.insert("_segmented".into(), json!({"upto": version, "lens": lens}));
        }
        Ok(head)
    }

    fn checkpoint(
        &self,
        state: &mut HeadlessState,
        record: Value,
        event: Option<Value>,
    ) -> Result<(), StoreError> {
        let terminal = matches!(
            record["status"].as_str(),
            Some("done" | "error" | "aborted")
        );
        let wire_record = if terminal {
            record.clone()
        } else {
            self.segmented_head(state, &record)?
        };
        let mut payload = json!({
            "key": self.task_id, "user_id": self.client.owner_id(), "expected_version": state.version,
            "guard_contract": "tofu.task-results.checkpoint.guard/v1", "value": wire_record,
        });
        if record[client_tools::RECORD_SCOPE] == true {
            payload[client_tools::CHECKPOINT_SCOPE] = json!(true);
            payload["tenant_id"] = json!("");
        }
        if let Some(claim) = &self.worker_claim {
            payload["worker_claim"] = claim.to_json();
        }
        if let Some(event) = event {
            payload["headless_event"] = event;
        }
        let id = format!(
            "headless-task:{}:checkpoint:{}",
            self.task_id, state.version
        );
        let ack = self.command("task_results.checkpoint", &payload, Some(&id))?;
        let Some(next) = ack["version"]
            .as_u64()
            .filter(|next| *next >= state.version)
            .filter(|_| ack["key"] == self.task_id && ack["owned"] == true)
        else {
            return Err(protocol("Storage did not confirm the headless checkpoint."));
        };
        if terminal {
            // The terminal record is published inline above, so this
            // binding's segment rows are orphaned. Delete them now;
            // deterministic delete command ids make a settle retry after
            // a mid-cleanup failure converge instead of conflicting.
            for version in std::mem::take(&mut state.segment_versions) {
                self.command(
                    "record.delete",
                    &json!({
                        "namespace": "task_results_segments",
                        "key": format!("{}:{version:06}", self.task_id),
                    }),
                    Some(&format!(
                        "headless-task:{}:segment-delete:{version}",
                        self.task_id
                    )),
                )?;
            }
        }
        if !terminal {
            let array_len = |key: &str| record[key].as_array().map_or(0, Vec::len);
            state.written = [
                array_len("toolRounds"),
                array_len("segments"),
                array_len("messages_snapshot"),
            ];
        }
        state.record = record;
        state.version = next;
        Ok(())
    }

    fn command(&self, name: &str, payload: &Value, id: Option<&str>) -> Result<Value, StoreError> {
        self.client
            .command(name, payload.as_object(), id, None)
            .map_err(|error| StoreError {
                transient: error.is_transient(),
                not_dispatched: error.request_not_dispatched,
                code: error.code,
                message: error.message,
            })
    }
}

impl DurableStore for HeadlessTaskStore {
    fn commit_tool_intent(&self, intent: &Value) -> Result<(), StoreError> {
        self.record_events(std::slice::from_ref(intent))
    }

    fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError> {
        self.record_events(std::slice::from_ref(settlement))
    }

    fn save_checkpoint(&self, checkpoint: &Value) -> Result<(), StoreError> {
        let Some(messages) = checkpoint
            .get("postMessages")
            .filter(|value| value.is_array())
        else {
            return Err(protocol(
                "Headless checkpoint requires a replayable message array.",
            ));
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut record = state.record.clone();
        record["messages_snapshot"] = messages.clone();
        self.checkpoint(&mut state, record, None)
    }

    fn record_events(&self, events: &[Value]) -> Result<(), StoreError> {
        if events.is_empty() {
            return Ok(());
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let start = state.next_sequence;
        let rows: Vec<_> = events.iter().enumerate().map(|(offset, event)| {
            let sequence = start + offset as u64;
            let mut row = json!({
                "task_id": self.task_id, "user_id": self.client.owner_id(), "sequence": sequence,
                "event": self.event(event, sequence),
            });
            if let Some(claim) = &self.worker_claim {
                row["worker_claim"] = claim.to_json();
            }
            row
        }).collect();
        let reply = if let Some(role) = &self.role_progress {
            let claim = self.worker_claim.as_ref().ok_or_else(|| {
                protocol("Orchestration progress requires the resident worker lease.")
            })?;
            let role_name = role.step["role"].as_str().unwrap_or("general");
            let projected_rows: Vec<_> = rows
                .iter()
                .map(|row| {
                    let projected = project_child_event(
                        &row["event"],
                        &role.step["node_id"],
                        role_name,
                        &role.step["emits"],
                        &role.model_route,
                    )
                    .into_iter()
                    .filter(|item| role.checklist || item["type"] != "step_tool_event")
                    .collect::<Vec<_>>();
                    json!({"sequence":row["sequence"],"event":row["event"],"projected":projected})
                })
                .collect();
            self.command("orchestration.event.project", &json!({
                "user_id":self.client.owner_id(),"run_id":role.run_id,
                "native_text_role_progress":{
                    "task_id":self.task_id,"worker_claim":claim.to_json(),"events":projected_rows,
                },
            }), None)?
        } else {
            let mut payload = json!({"events": rows});
            let command = (state.record[client_tools::RECORD_SCOPE] == true).then(|| {
                payload[client_tools::EVENT_BATCH_SCOPE] = json!(true);
                payload["tenant_id"] = json!("");
                payload["user_id"] = json!(self.client.owner_id());
                format!("headless-task:{}:event-batch:{start}", self.task_id)
            });
            self.command("event.append_batch", &payload, command.as_deref())?
        };
        let confirmed = reply["results"].as_array().is_some_and(|items| {
            items.len() == events.len()
                && items.iter().enumerate().all(|(offset, item)| {
                    item["task_id"] == self.task_id
                        && item["sequence"] == start + offset as u64
                        && item["inserted"].is_boolean()
                        && item.get("rejected").is_none()
                })
        });
        if !confirmed {
            return Err(protocol(
                "Storage did not confirm the headless event batch.",
            ));
        }
        state.next_sequence += events.len() as u64;
        Ok(())
    }

    fn settle_terminal(&self, terminal: &Value, projection: &Value) -> Result<(), StoreError> {
        let status = match projection["status"].as_str() {
            Some("error" | "failed") => "error",
            Some("aborted" | "interrupted") => "aborted",
            _ if terminal["finishReason"] == "aborted" => "aborted",
            _ => "done",
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let at = *state.terminal_at.get_or_insert_with(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64
        });
        let mut record = state.record.clone();
        record["status"] = json!(status);
        record["content"] = projection["content"].clone();
        record["completed_at"] = json!(at);
        record["metadata"]["finishReason"] = terminal["finishReason"].clone();
        let error = &terminal["error"];
        if let Some(message) = error
            .as_str()
            .or_else(|| error["message"].as_str())
            .or_else(|| error["detail"].as_str())
        {
            record["error"] = json!(message);
        }
        let mut event = self.event(terminal, state.next_sequence);
        event["type"] = json!(status);
        event["status"] = json!(status);
        event["content"] = projection["content"].clone();
        self.checkpoint(&mut state, record, Some(event))
    }

    fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
        Ok(Vec::new())
    }
    fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
    fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
}

pub fn paid_headless_round_id(owner: u64, task: &str, round: u32) -> Option<String> {
    if !client_tools::is_task_id(task) || round == 0 {
        return None;
    }
    let digest = Sha256::digest(format!("headless-client-tool-round:{task}:{round}"));
    tofu_contracts::direct_model_pricing::direct_chat_request_id(owner, &format!("{digest:x}"))
}

fn protocol(message: &str) -> StoreError {
    StoreError {
        code: "database_protocol_error".into(),
        message: message.into(),
        transient: false,
        not_dispatched: false,
    }
}
