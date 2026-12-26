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

/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
/// `tofu-core-rs` keeps `tofu-db` as a dev-dependency only; a unit test pins parity.
const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

enum HeadlessCommandOp<'a> {
    Segment {
        version: u64,
        delta_digest_hex: &'a str,
    },
    Checkpoint {
        version: u64,
    },
    SegmentDelete {
        version: u64,
    },
    EventBatch {
        start_sequence: u64,
    },
}

/// Preserve the legacy readable `command_id` iff it fits within
/// [`MAX_RECEIPT_COMMAND_ID_BYTES`] UTF-8 bytes and contains no ASCII control
/// bytes; otherwise emit `headless-task:{owner}:{digest}` where `digest` is
/// the 64-char lowercase SHA-256 hex of the canonical JSON array
/// `[op_tag, owner, task_id, ...extra]`.
///
/// Using the distinct `HeadlessTaskStore` operation tag (`"segment"`,
/// `"checkpoint"`, `"segment-delete"`, `"event-batch"`) as element 0 avoids
/// colliding across operations or with `tofu-front-host`
/// `bounded_receipt_command_id("headless-task", ...)` preimages.
fn headless_command_id(owner: u64, task_id: &str, op: HeadlessCommandOp<'_>) -> String {
    let candidate = match op {
        HeadlessCommandOp::Segment {
            version,
            delta_digest_hex,
        } => format!("headless-task:{task_id}:segment:{version}:{delta_digest_hex}"),
        HeadlessCommandOp::Checkpoint { version } => {
            format!("headless-task:{task_id}:checkpoint:{version}")
        }
        HeadlessCommandOp::SegmentDelete { version } => {
            format!("headless-task:{task_id}:segment-delete:{version}")
        }
        HeadlessCommandOp::EventBatch { start_sequence } => {
            format!("headless-task:{task_id}:event-batch:{start_sequence}")
        }
    };
    if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        return candidate;
    }
    let scope = match op {
        HeadlessCommandOp::Segment {
            version,
            delta_digest_hex,
        } => json!(["segment", owner, task_id, version, delta_digest_hex]),
        HeadlessCommandOp::Checkpoint { version } => json!(["checkpoint", owner, task_id, version]),
        HeadlessCommandOp::SegmentDelete { version } => {
            json!(["segment-delete", owner, task_id, version])
        }
        HeadlessCommandOp::EventBatch { start_sequence } => {
            json!(["event-batch", owner, task_id, start_sequence])
        }
    };
    let encoded = serde_json::to_vec(&scope).unwrap_or_default();
    let digest = tofu_bytes_util::sha256_hex(&encoded);
    format!("headless-task:{owner}:{digest}")
}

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
            let digest = format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(&delta).unwrap_or_default())
            );
            let command_id = headless_command_id(
                self.client.owner_id(),
                &self.task_id,
                HeadlessCommandOp::Segment {
                    version,
                    delta_digest_hex: &digest,
                },
            );
            self.command(
                "record.put",
                &json!({
                    "namespace": "task_results_segments",
                    "key": format!("{}:{version:06}", self.task_id),
                    "value": delta,
                }),
                Some(&command_id),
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
        let id = headless_command_id(
            self.client.owner_id(),
            &self.task_id,
            HeadlessCommandOp::Checkpoint {
                version: state.version,
            },
        );
        let ack = self.command("task_results.checkpoint", &payload, Some(&id))?;
        let Some(next) = ack["version"]
            .as_u64()
            .filter(|next| *next >= state.version)
            .filter(|_| ack["key"] == self.task_id && ack["owned"] == true)
        else {
            return Err(protocol("Storage did not confirm the headless checkpoint."));
        };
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
        if terminal {
            // The terminal record is published inline above and committed, so
            // segment GC is best-effort: preserve any un-deleted segment
            // versions on failure instead of failing an already-committed
            // terminal checkpoint.
            let versions = std::mem::take(&mut state.segment_versions);
            let mut remaining = Vec::new();
            for version in versions {
                let command_id = headless_command_id(
                    self.client.owner_id(),
                    &self.task_id,
                    HeadlessCommandOp::SegmentDelete { version },
                );
                if self
                    .command(
                        "record.delete",
                        &json!({
                            "namespace": "task_results_segments",
                            "key": format!("{}:{version:06}", self.task_id),
                        }),
                        Some(&command_id),
                    )
                    .is_err()
                {
                    remaining.push(version);
                }
            }
            state.segment_versions = remaining;
        }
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
                headless_command_id(
                    self.client.owner_id(),
                    &self.task_id,
                    HeadlessCommandOp::EventBatch {
                        start_sequence: start,
                    },
                )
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn is_hex_64(s: &str) -> bool {
        s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    #[test]
    fn headless_command_id_matches_receipt_limit_and_bounds_all_ops() {
        assert_eq!(
            MAX_RECEIPT_COMMAND_ID_BYTES,
            tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES
        );
        let digest_hex = "a".repeat(64);

        // Short ASCII IDs are preserved verbatim across all 4 operations.
        assert_eq!(
            headless_command_id(
                7,
                "task-1",
                HeadlessCommandOp::Segment {
                    version: 3,
                    delta_digest_hex: &digest_hex,
                },
            ),
            format!("headless-task:task-1:segment:3:{digest_hex}")
        );
        assert_eq!(
            headless_command_id(7, "task-1", HeadlessCommandOp::Checkpoint { version: 3 }),
            "headless-task:task-1:checkpoint:3"
        );
        assert_eq!(
            headless_command_id(7, "task-1", HeadlessCommandOp::SegmentDelete { version: 3 }),
            "headless-task:task-1:segment-delete:3"
        );
        assert_eq!(
            headless_command_id(
                7,
                "task-1",
                HeadlessCommandOp::EventBatch { start_sequence: 3 },
            ),
            "headless-task:task-1:event-batch:3"
        );

        // Exact 200-byte ASCII and UTF-8 candidates are preserved verbatim; 201-byte hashed.
        let fixed_overhead = "headless-task:".len() + ":checkpoint:1".len();
        let exact_ascii_task = "x".repeat(MAX_RECEIPT_COMMAND_ID_BYTES - fixed_overhead);
        let exact_ascii = headless_command_id(
            7,
            &exact_ascii_task,
            HeadlessCommandOp::Checkpoint { version: 1 },
        );
        assert_eq!(exact_ascii.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
        assert_eq!(
            exact_ascii,
            format!("headless-task:{exact_ascii_task}:checkpoint:1")
        );

        let exact_utf8_task = format!("aa{}", "中".repeat(57));
        assert_eq!(
            exact_utf8_task.len(),
            MAX_RECEIPT_COMMAND_ID_BYTES - fixed_overhead
        );
        let exact_utf8 = headless_command_id(
            7,
            &exact_utf8_task,
            HeadlessCommandOp::Checkpoint { version: 1 },
        );
        assert_eq!(exact_utf8.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
        assert_eq!(
            exact_utf8,
            format!("headless-task:{exact_utf8_task}:checkpoint:1")
        );

        for over_task in [
            "x".repeat(MAX_RECEIPT_COMMAND_ID_BYTES - fixed_overhead + 1),
            "中".repeat(58),
        ] {
            assert_eq!(
                over_task.len() + fixed_overhead,
                MAX_RECEIPT_COMMAND_ID_BYTES + 1
            );
            let out =
                headless_command_id(7, &over_task, HeadlessCommandOp::Checkpoint { version: 1 });
            assert!(out.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{out}");
            assert!(!out.bytes().any(|b| b.is_ascii_control()));
            let suffix = out
                .strip_prefix("headless-task:7:")
                .expect("expected headless-task:{owner}: prefix");
            assert!(is_hex_64(suffix), "{out}");
            assert!(tofu_db::receipt::command_receipt_key(&out).is_ok());
        }

        // Realistic overflow: 120-byte task_id + 64-hex digest for segment.
        let task_120 = "t".repeat(120);
        let seg_a = headless_command_id(
            7,
            &task_120,
            HeadlessCommandOp::Segment {
                version: 1,
                delta_digest_hex: &digest_hex,
            },
        );
        let seg_b = headless_command_id(
            7,
            &task_120,
            HeadlessCommandOp::Segment {
                version: 1,
                delta_digest_hex: &digest_hex,
            },
        );
        assert_eq!(seg_a, seg_b);
        assert!(seg_a.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        let expected_seg_digest = tofu_bytes_util::sha256_hex(
            &serde_json::to_vec(&json!(["segment", 7u64, task_120, 1u64, digest_hex]))
                .expect("serialize canonical scope"),
        );
        assert_eq!(seg_a, format!("headless-task:7:{expected_seg_digest}"));
        assert!(tofu_db::receipt::command_receipt_key(&seg_a).is_ok());

        // Distinct delta digest changes segment command_id even when hashed.
        let other_digest = "b".repeat(64);
        let seg_other = headless_command_id(
            7,
            &task_120,
            HeadlessCommandOp::Segment {
                version: 1,
                delta_digest_hex: &other_digest,
            },
        );
        assert_ne!(seg_a, seg_other);

        // Control bytes trigger hashing even when short.
        for ctrl in [
            "bad\rtask",
            "bad\ntask",
            "bad\r\ntask",
            "bad\x001",
            "bad\x1ftask",
            "bad\x7ftask",
        ] {
            let out = headless_command_id(7, ctrl, HeadlessCommandOp::Checkpoint { version: 1 });
            assert!(out.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{ctrl:?}");
            assert!(!out.bytes().any(|b| b.is_ascii_control()), "{ctrl:?}");
            let suffix = out
                .strip_prefix("headless-task:7:")
                .expect("expected hashed prefix for control byte");
            assert!(is_hex_64(suffix), "{out}");
            assert!(tofu_db::receipt::command_receipt_key(&out).is_ok());
        }

        // Distinct owner IDs (including u64::MAX) yield distinct IDs and distinct digests.
        let long_task = "z".repeat(MAX_RECEIPT_COMMAND_ID_BYTES);
        let o7 = headless_command_id(7, &long_task, HeadlessCommandOp::Checkpoint { version: 1 });
        let o8 = headless_command_id(8, &long_task, HeadlessCommandOp::Checkpoint { version: 1 });
        let omax = headless_command_id(
            u64::MAX,
            &long_task,
            HeadlessCommandOp::Checkpoint { version: 1 },
        );
        assert_ne!(
            o7.strip_prefix("headless-task:7:").unwrap(),
            o8.strip_prefix("headless-task:8:").unwrap()
        );
        assert!(omax.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(tofu_db::receipt::command_receipt_key(&omax).is_ok());

        // All 4 operation kinds yield distinct hashed IDs and cannot collide with
        // tofu-front-host `bounded_receipt_command_id("headless-task", ...)` preimages.
        let all_ops = [
            headless_command_id(
                7,
                &long_task,
                HeadlessCommandOp::Segment {
                    version: 1,
                    delta_digest_hex: &digest_hex,
                },
            ),
            headless_command_id(7, &long_task, HeadlessCommandOp::Checkpoint { version: 1 }),
            headless_command_id(
                7,
                &long_task,
                HeadlessCommandOp::SegmentDelete { version: 1 },
            ),
            headless_command_id(
                7,
                &long_task,
                HeadlessCommandOp::EventBatch { start_sequence: 1 },
            ),
        ];
        let unique: HashSet<&str> = all_ops.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), 4, "all 4 ops must be distinct: {all_ops:?}");

        let front_host_stop_digest = tofu_bytes_util::sha256_hex(
            &serde_json::to_vec(&json!(["headless-task", 7u64, long_task, "stop"]))
                .expect("serialize stop scope"),
        );
        let front_host_stop = format!("headless-task:7:{front_host_stop_digest}");
        assert!(!unique.contains(front_host_stop.as_str()));

        let front_host_ckpt_digest = tofu_bytes_util::sha256_hex(
            &serde_json::to_vec(&json!([
                "headless-task",
                7u64,
                long_task,
                "checkpoint",
                1u64
            ]))
            .expect("serialize ckpt scope"),
        );
        let front_host_ckpt = format!("headless-task:7:{front_host_ckpt_digest}");
        assert!(!unique.contains(front_host_ckpt.as_str()));

        // Canonical JSON array prevents separator injection across fields.
        let sep_a = headless_command_id(
            7,
            &format!("{long_task}:b"),
            HeadlessCommandOp::Segment {
                version: 1,
                delta_digest_hex: "c",
            },
        );
        let sep_b = headless_command_id(
            7,
            &long_task,
            HeadlessCommandOp::Segment {
                version: 1,
                delta_digest_hex: "b:c",
            },
        );
        assert_ne!(sep_a, sep_b);
    }
}
