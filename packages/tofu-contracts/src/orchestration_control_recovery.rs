//! Storage evidence for a recovery that needs no model or tool execution.

use serde::Deserialize;
use serde_json::{json, Value};

pub const FIELD: &str = "native_control_recovery";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlRecovery {
    pub successor_run_id: String,
    pub source_created_at: u64,
    pub source_cursor: u64,
    pub final_text: String,
    pub events: [Value; 4],
}

impl ControlRecovery {
    pub fn matches_successor(&self, source_id: &str, expected_id: &str) -> bool {
        self.successor_run_id == expected_id
            && self.events[0]["parent_run_id"] == source_id
            && self.events[0]["continuation"] == false
            && self.events[1]["seed_count"] == 0
    }

    pub fn matches_source_journal(&self, page: &Value) -> bool {
        let start = &page["events"][0];
        ["version", "definition_hash", "input_hash"]
            .into_iter()
            .all(|field| {
                start
                    .get(field)
                    .is_some_and(|value| self.events[0].get(field) == Some(value))
            })
            && page["events"][1]
                .get("seed_hash")
                .is_some_and(|value| self.events[1].get("seed_hash") == Some(value))
    }

    pub fn completion(&self, definition: &Value) -> Value {
        json!({"definition":definition,"final":self.final_text,"events":self.events})
    }
}

pub fn is_interrupted(status: &str, error: &Value, created_by: &str) -> bool {
    !matches!(created_by, "goal_run" | "chat_goal_mode")
        && status == "error"
        && error["kind"] == "worker_lost"
        && matches!(
            error["source"].as_str(),
            Some("orchestration.startup_recovery" | "orchestration.continuation")
        )
}

pub enum ControlSourceHistory<'a> {
    Ready,
    Claimed(&'a str),
}

/// These are the only events a fresh deterministic control run can have
/// written before its completion. Refuse any prepared or entered effect.
pub fn original_control_history(events: &[Value]) -> Option<ControlSourceHistory<'_>> {
    let [start, ready, remaining @ ..] = events else {
        return None;
    };
    if start["type"] != "execution_journal_start"
        || start["parent_run_id"] != ""
        || start["continuation"] != false
        || start.get("launch_metadata").is_some()
        || start.get("launch_metadata_hash").is_some()
        || ready["type"] != "execution_journal_ready"
        || ready["seed_count"] != 0
    {
        return None;
    }
    let tail = match remaining {
        [first, rest @ ..] if first["type"] == "flow_start" => rest,
        rest => rest,
    };
    match tail {
        [] => Some(ControlSourceHistory::Ready),
        [claim] if claim["type"] == "execution_recovery_claim" => claim["successor_run_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(ControlSourceHistory::Claimed),
        _ => None,
    }
}

pub fn source_history(page: &Value, cursor: u64) -> Option<ControlSourceHistory<'_>> {
    if page["caught_up"] != true
        || page["cursor_reset"] != false
        || page["next_cursor"].as_u64() != Some(cursor)
    {
        return None;
    }
    original_control_history(page["events"].as_array()?)
}

pub fn claim_event(successor: &str) -> Value {
    json!({"type":"execution_recovery_claim","successor_run_id":successor})
}
