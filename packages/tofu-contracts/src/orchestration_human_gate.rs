//! Evidence for settling one durable human effect on its original Run.

use crate::orchestration_control_recovery::{original_control_history, ControlSourceHistory};
use crate::orchestration_role_chain::human_gate_branch_path;
use serde::Deserialize;
use serde_json::{Map, Value};

pub const FIELD: &str = "native_human_gate_decision";
pub const OPEN_FIELD: &str = "native_human_gate_open";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanGateOpening {
    pub definition: Map<String, Value>,
    pub events: Vec<Value>,
    #[serde(default)]
    pub first_edge_branch: bool,
}

impl HumanGateOpening {
    pub fn request_id(
        &self,
        run_id: &str,
        input: &str,
        digest: impl Fn(&[u8]) -> String,
    ) -> Option<&str> {
        let request = pause(&self.events)?;
        let id = request["request_id"].as_str()?;
        let (source, effect) = id.strip_prefix("dg.")?.rsplit_once('.')?;
        let node_id = request["node_id"].as_str()?;
        let [before, _] = branch_events(&self.definition, node_id, self.first_edge_branch)?;
        if !same_branch_events(&before, &self.events[3..self.events.len() - 2]) {
            return None;
        }
        let deadline = request["continuation"]["expires_at"].as_f64()?;
        let gate = self
            .definition
            .get("nodes")?
            .as_array()?
            .iter()
            .find(|node| {
                node["id"] == node_id && node["type"] == "control" && node["kind"] == "human"
            })?;
        if source != run_id
            || effect.len() != 32
            || !effect.bytes().all(|byte| byte.is_ascii_hexdigit())
            || (request["mode"] == "approve" && deadline <= 0.0)
            || (request["mode"] == "input" && deadline != 0.0)
            || !request["continuation"]["context"].is_string()
        {
            return None;
        }
        // The write redactor may have changed values after the planner hashed
        // them. A pause that could never match its own journal must not commit.
        for (stored, mut value) in [
            (
                &self.events[0]["definition_hash"],
                Value::Object(self.definition.clone()),
            ),
            (
                &self.events[0]["input_hash"],
                Value::String(input.to_owned()),
            ),
            (
                &self.events[self.events.len() - 2]["input_hash"],
                serde_json::json!([gate, request["continuation"]["context"]]),
            ),
        ] {
            value.sort_all_objects();
            if stored.as_str() != Some(digest(&serde_json::to_vec(&value).ok()?).as_str()) {
                return None;
            }
        }
        Some(id)
    }
}

fn branch_events(
    definition: &Map<String, Value>,
    node_id: &str,
    first_edge_branch: bool,
) -> Option<[Vec<Value>; 2]> {
    if first_edge_branch {
        return human_gate_branch_path(definition, node_id);
    }
    let nodes = definition.get("nodes")?.as_array()?;
    (!nodes.iter().any(|node| node["kind"] == "branch")).then(|| [Vec::new(), Vec::new()])
}

pub fn same_branch_events(expected: &[Value], actual: &[Value]) -> bool {
    expected.len() == actual.len()
        && expected.iter().zip(actual).all(|(expected, actual)| {
            let mut actual = actual.clone();
            if let Some(object) = actual.as_object_mut() {
                object.remove("seq");
            }
            *expected == actual
        })
}

/// A run that has entered exactly one human effect and no other effects.
pub fn pause(events: &[Value]) -> Option<&Value> {
    let [start, ready, flow, picks @ .., entered, request] = events else {
        return None;
    };
    if !matches!(
        original_control_history(&events[..3]),
        Some(ControlSourceHistory::Ready)
    ) || start["type"] != "execution_journal_start"
        || ready["type"] != "execution_journal_ready"
        || flow["type"] != "flow_start"
        || picks.iter().any(|event| event["type"] != "branch_pick")
        || entered["type"] != "execution_effect_started"
        || entered["kind"] != "human"
        || entered.get("invocation_id").is_some()
        || entered.get("invocation_completion").is_some()
        || request["type"] != "human_request"
        || !matches!(request["mode"].as_str(), Some("approve" | "input"))
        || !entered["key"].as_str().is_some_and(|key| !key.is_empty())
        || !entered["input_hash"]
            .as_str()
            .is_some_and(|hash| !hash.is_empty())
        || entered["key"] != request["continuation"]["key"]
        || entered["input_hash"] != request["continuation"]["input_hash"]
    {
        return None;
    }
    Some(request)
}

/// The sole extra event allowed for a legacy two-write expiry.
pub fn legacy_expiry_pause(events: &[Value]) -> Option<&Value> {
    let (marker, opening) = events.split_last()?;
    let request = pause(opening)?;
    if marker["type"] != "human_resolved"
        || marker["continuation_expired"] != true
        || marker["resolution"] != "cancelled"
        || marker["mode"] != "approve"
        || request["mode"] != "approve"
        || marker["request_id"] != request["request_id"]
        || marker["node_id"] != request["node_id"]
    {
        return None;
    }
    Some(request)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanGateDecision {
    pub source_created_at: u64,
    pub source_cursor: u64,
    pub request_id: String,
    pub mode: String,
    pub answer: Value,
    pub events: Vec<Value>,
    #[serde(default)]
    pub first_edge_branch: bool,
    #[serde(default)]
    pub legacy_expiry: bool,
    #[serde(default)]
    pub owner_cancel: bool,
}

impl HumanGateDecision {
    pub fn final_text(&self) -> Option<&str> {
        self.events.first()?["result"]["context"].as_str()
    }

    pub fn into_new_events(self) -> impl Iterator<Item = Value> {
        let reuse_resolution = self.legacy_expiry;
        self.events
            .into_iter()
            .enumerate()
            .filter_map(move |(index, event)| (index != 1 || !reuse_resolution).then_some(event))
    }

    pub fn terminal_status(
        &self,
        definition: &Value,
        page: &Value,
        now_seconds: f64,
    ) -> Option<&'static str> {
        if page["caught_up"] != true
            || page["cursor_reset"] != false
            || page["next_cursor"].as_u64() != Some(self.source_cursor)
        {
            return None;
        }
        let events = page["events"].as_array()?;
        let (request, opening) = if self.legacy_expiry {
            if !self.answer.is_null() || self.owner_cancel {
                return None;
            }
            (legacy_expiry_pause(events)?, events.split_last()?.1)
        } else {
            (pause(events)?, events.as_slice())
        };
        if request["request_id"] != self.request_id || request["mode"] != self.mode {
            return None;
        }
        let [before, after] = branch_events(
            definition.as_object()?,
            request["node_id"].as_str()?,
            self.first_edge_branch,
        )?;
        if !same_branch_events(&before, &opening[3..opening.len() - 2]) {
            return None;
        }
        let deadline = request["continuation"]["expires_at"].as_f64()?;
        if self.owner_cancel && !self.answer.is_null() {
            return None;
        }
        let automatic_expiry = self.answer.is_null() && !self.owner_cancel;
        let resolution = match self.mode.as_str() {
            "approve" if self.owner_cancel && deadline > now_seconds => "cancelled",
            "input" if self.owner_cancel && deadline == 0.0 => "cancelled",
            "approve" if automatic_expiry && deadline > 0.0 && now_seconds >= deadline => {
                "cancelled"
            }
            "approve" if deadline > 0.0 && self.answer.is_boolean() => {
                if now_seconds >= deadline {
                    "cancelled"
                } else if self.answer == true {
                    "approved"
                } else {
                    "rejected"
                }
            }
            "input"
                if deadline == 0.0
                    && self
                        .answer
                        .as_str()
                        .is_some_and(|text| !text.trim().is_empty()) =>
            {
                "answered"
            }
            _ => return None,
        };
        let aborted = matches!(resolution, "cancelled" | "rejected");
        let terminal = if aborted { "aborted" } else { "done" };
        let [claim, resolved, picks @ .., complete] = self.events.as_slice() else {
            return None;
        };
        let expected = if aborted { &[][..] } else { after.as_slice() };
        if !same_branch_events(expected, picks) {
            return None;
        }
        if claim["type"] != "execution_effect_completed"
            || claim["kind"] != "human"
            || claim["key"] != request["continuation"]["key"]
            || claim["input_hash"] != request["continuation"]["input_hash"]
            || claim["decision_request_id"] != self.request_id
            || claim.get("decision_answer") != Some(&self.answer)
            || claim["result"]["aborted"] != aborted
            || claim["continuation_claim"]
                .as_str()
                .is_none_or(str::is_empty)
            || resolved["type"] != "human_resolved"
            || resolved["request_id"] != self.request_id
            || resolved["node_id"] != request["node_id"]
            || resolved["mode"] != self.mode
            || resolved["resolution"] != resolution
            || (resolved["continuation_expired"] == true) != automatic_expiry
            || (resolved["cancelled_by_owner"] == true) != self.owner_cancel
            || (self.answer.is_null()
                && self.final_text() != request["continuation"]["context"].as_str())
            || complete["type"] != "flow_complete"
            || complete["lifecycle_status"] != terminal
            || complete["ok"].as_bool() != Some(!aborted)
        {
            return None;
        }
        self.final_text().map(|_| terminal)
    }
}
