//! Engine event emission through the generated events_v1 contract.
//!
//! Every event the engine emits is built as JSON and admitted through
//! `tofu_contracts::generated_events_v1::ContractedEvent` (the serde types
//! generated from `contracts/events_v1.json`): an unknown type, a missing
//! required field or a wrong field kind is refused here instead of reaching
//! the durable log. The admitted value is the re-serialised contract type, so
//! field spelling always matches the contract. `seq` is stamped per attempt
//! in emission order (`packages/tofu-core-rs/src` assigns it the same way).

use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct EventRefused {
    pub event_type: String,
    pub reason: String,
}

/// Admit one event through the generated contract and return its wire value.
pub fn admit(event: Value) -> Result<Value, EventRefused> {
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    tofu_contracts::events_v1_codec::admit_event_value(event).map_err(|error| EventRefused {
        event_type,
        reason: error.to_string(),
    })
}

/// Per-attempt emitter: admits events and stamps identity and `seq`.
#[derive(Debug, Clone)]
pub struct Emitter {
    task_id: String,
    attempt_id: String,
    next_seq: i64,
}

impl Emitter {
    pub fn new(task_id: &str, attempt_id: &str) -> Self {
        Self::starting_at(task_id, attempt_id, 1)
    }

    /// Build an emitter continuing an existing attempt's monotonically
    /// ascending sequence stream (e.g. after an external-runtime phase hands
    /// off to the native Rust loop on the same attempt).
    pub fn starting_at(task_id: &str, attempt_id: &str, next_seq: i64) -> Self {
        Self {
            task_id: task_id.to_string(),
            attempt_id: attempt_id.to_string(),
            next_seq: next_seq.max(1),
        }
    }

    pub fn next_seq(&self) -> i64 {
        self.next_seq
    }

    pub fn emit(&mut self, event_type: &str, fields: Value) -> Result<Value, EventRefused> {
        let mut object = match fields {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            other => {
                return Err(EventRefused {
                    event_type: event_type.to_string(),
                    reason: format!("event fields must be an object, got {other}"),
                });
            }
        };
        object.insert("type".into(), Value::from(event_type));
        object.insert("taskId".into(), Value::from(self.task_id.as_str()));
        object.insert("attemptId".into(), Value::from(self.attempt_id.as_str()));
        object.insert("seq".into(), Value::from(self.next_seq));
        let admitted = admit(Value::Object(object))?;
        self.next_seq += 1;
        Ok(admitted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn contracted_event_is_admitted_with_identity_and_sequence() {
        let mut emitter = Emitter::new("task-1", "attempt-1");
        let first = emitter.emit("round_start", json!({"roundNum": 1})).unwrap();
        let second = emitter
            .emit("round_end", json!({"roundNum": 1, "reason": "complete"}))
            .unwrap();
        assert_eq!(first["type"], "round_start");
        assert_eq!(first["seq"], 1);
        assert_eq!(second["seq"], 2);
        assert_eq!(second["attemptId"], "attempt-1");
    }

    #[test]
    fn event_missing_a_required_field_is_refused_before_the_log() {
        let mut emitter = Emitter::new("task-1", "attempt-1");
        let refused = emitter
            .emit("round_end", json!({"roundNum": 1}))
            .unwrap_err();
        assert_eq!(refused.event_type, "round_end");
        // A refused event does not consume a sequence number.
        assert_eq!(
            emitter.emit("round_start", json!({"roundNum": 2})).unwrap()["seq"],
            1
        );
    }

    #[test]
    fn unknown_event_type_is_refused() {
        let refused = admit(json!({"type": "not_a_contract_event"})).unwrap_err();
        assert_eq!(refused.event_type, "not_a_contract_event");
        assert!(
            refused.reason.contains("unknown variant")
                || refused.reason.contains("not_a_contract_event"),
            "unexpected refusal reason: {}",
            refused.reason
        );

        let mut emitter = Emitter::new("task-1", "attempt-1");
        let non_object = emitter.emit("round_start", json!(42)).unwrap_err();
        assert_eq!(non_object.event_type, "round_start");
        assert_eq!(non_object.reason, "event fields must be an object, got 42");
        assert_eq!(
            emitter.emit("round_start", json!({"roundNum": 1})).unwrap()["seq"],
            1,
            "refused non-object event must not advance seq"
        );
    }

    #[test]
    fn compaction_event_with_archive_id_passes_contract_validation() {
        let mut emitter = Emitter::new("task-1", "attempt-1");
        let event = emitter
            .emit(
                "compaction",
                json!({
                    "archiveId": "ledger-synthetic:conv:sync:group-1",
                    "convId": "conv-1",
                    "trigger": "reactive",
                    "roundNum": 0,
                    "tokensBefore": 0,
                    "tokensAfter": 0,
                    "tokenCountKind": "synthetic_zero",
                    "msgsBefore": 0,
                    "msgsAfter": 0,
                    "model": "test-model",
                    "taskModel": "test-model",
                    "reason": "ledger_sync_fallback",
                    "snapshotKind": "none",
                    "ts": 1,
                }),
            )
            .unwrap();
        assert_eq!(event["type"], "compaction");
        assert_eq!(event["archiveId"], "ledger-synthetic:conv:sync:group-1");
        assert_eq!(event["convId"], "conv-1");
    }

    #[test]
    fn compaction_done_event_with_archive_id_passes_contract_validation() {
        let mut emitter = Emitter::new("task-1", "attempt-1");
        let event = emitter
            .emit(
                "compaction_done",
                json!({
                    "archiveId": "ledger-synthetic:conv:sync:group-1",
                    "convId": "conv-1",
                    "trigger": "reactive",
                    "tokensBefore": 0,
                    "tokensAfter": 0,
                    "tokenCountKind": "synthetic_zero",
                    "msgsBefore": 0,
                    "msgsAfter": 0,
                    "reductionPct": 0.0,
                    "roundNum": 0,
                    "receipt": {
                        "format": "tofu.compaction-receipt/v1",
                        "status": "fallback",
                        "tokenCountKind": "synthetic_zero"
                    },
                    "taskModel": "test-model",
                }),
            )
            .unwrap();
        assert_eq!(event["type"], "compaction_done");
        assert_eq!(event["archiveId"], "ledger-synthetic:conv:sync:group-1");
    }

    #[test]
    fn compaction_event_missing_archive_id_is_refused_without_panic() {
        let mut emitter = Emitter::new("task-1", "attempt-1");
        let refused = emitter
            .emit(
                "compaction",
                json!({
                    "convId": "conv-1",
                    "trigger": "reactive",
                    "roundNum": 0,
                    "tokensBefore": 0,
                    "tokensAfter": 0,
                    "tokenCountKind": "synthetic_zero",
                    "msgsBefore": 0,
                    "msgsAfter": 0,
                    "model": "test-model",
                    "reason": "ledger_sync_fallback",
                    "snapshotKind": "none",
                    "ts": 1
                }),
            )
            .unwrap_err();
        assert_eq!(refused.event_type, "compaction");
        assert!(
            refused.reason.contains("archiveId"),
            "unexpected refusal reason: {}",
            refused.reason
        );
    }

    #[test]
    fn tool_progress_keeps_presentation_fields_instead_of_silently_dropping_them() {
        let mut emitter = Emitter::new("task-1", "attempt-1");
        let event = emitter
            .emit(
                "tool_progress",
                json!({
                    "roundNum": 1,
                    "toolCallId": "call-progress",
                    "toolName": "run_command",
                    "query": "$ echo hi",
                    "toolArgs": "{\"command\":\"echo hi\"}",
                    "title": "echo hi",
                    "status": "searching",
                    "tStart": 1.5,
                }),
            )
            .unwrap();
        assert_eq!(event["toolName"], "run_command");
        assert_eq!(event["query"], "$ echo hi");
        assert_eq!(event["toolArgs"], "{\"command\":\"echo hi\"}");
        assert_eq!(event["title"], "echo hi");
        assert_eq!(event["status"], "searching");
        assert_eq!(event["tStart"], json!(1.5));
    }
}
