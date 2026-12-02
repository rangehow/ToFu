//! Canonical runtime-event contract, human-gate event constructors,
//! run-header projection state machine, and bounded per-node trace
//! activity/entry capture.

use std::collections::HashSet;

use chrono::Local;
use serde_json::{json, Map, Value};

use crate::contracts::contract_snapshot_schema;

pub const EVENT_SCHEMA: &str = "tofu.orchestration.events/v1";
pub const TRACE_CONTRACT_FORMAT: &str = "tofu.orchestration.trace/v1";

pub const EVENT_PREVIEW_CHARS: usize = 200;
pub const EVENT_TIMELINE_PREVIEW_CHARS: usize = 120;

pub const TRACE_INPUT_CHARS: usize = 8000;
pub const TRACE_OUTPUT_CHARS: usize = 16000;
pub const TRACE_ERROR_CHARS: usize = 4000;
pub const TRACE_HISTORY_ENTRIES: usize = 12;

pub const CONTINUITY_EVENT_TYPES: &[&str] = &[
    "continuity_resumed",
    "continuity_refused",
    "continuity_deferred",
    "continuity_exhausted",
];

pub const EXECUTION_JOURNAL_EVENT_TYPES: &[&str] = &[
    "execution_journal_start",
    "execution_journal_ready",
    "execution_effect_prepared",
    "execution_effect_started",
    "execution_effect_completed",
    "execution_account_frontier",
];

pub fn event_specs_map() -> Map<String, Value> {
    let mut map = Map::new();
    for &name in EXECUTION_JOURNAL_EVENT_TYPES {
        map.insert(
            name.into(),
            json!({"durable": true, "reduce": false, "timeline": false}),
        );
    }
    for name in ["execution_recovery_claim", "execution_recovery_consumed"] {
        map.insert(
            name.into(),
            json!({"durable": true, "reduce": false, "timeline": false}),
        );
    }
    for &name in CONTINUITY_EVENT_TYPES {
        map.insert(
            name.into(),
            json!({"durable": true, "reduce": false, "timeline": false}),
        );
    }
    map.insert(
        "fanout_expanded".into(),
        json!({"durable": true, "reduce": true, "timeline": true}),
    );
    map.insert(
        "fanout_complete".into(),
        json!({"durable": true, "reduce": true, "timeline": true}),
    );
    map.insert(
        "flow_start".into(),
        json!({"durable": true, "reduce": true, "timeline": true, "runStatus": "running"}),
    );
    map.insert(
        "flow_complete".into(),
        json!({"durable": true, "reduce": true, "timeline": true}),
    );
    map.insert(
        "step_start".into(),
        json!({"durable": true, "reduce": true, "timeline": true}),
    );
    map.insert(
        "step_complete".into(),
        json!({"durable": true, "reduce": true, "timeline": true}),
    );
    map.insert(
        "error".into(),
        json!({"durable": true, "reduce": true, "timeline": true}),
    );
    map.insert(
        "loop_start".into(),
        json!({"durable": true, "reduce": true, "timeline": true}),
    );
    map.insert(
        "loop_iteration".into(),
        json!({"durable": true, "reduce": true, "timeline": true}),
    );
    map.insert(
        "zero_deliverable_guard".into(),
        json!({"durable": true, "reduce": false, "timeline": true}),
    );
    map.insert(
        "goal_completion_evidence_missing".into(),
        json!({"durable": true, "reduce": false, "timeline": false}),
    );
    map.insert(
        "goal_stop_rejected".into(),
        json!({"durable": true, "reduce": false, "timeline": false}),
    );
    map.insert(
        "goal_budget_checkpoint".into(),
        json!({"durable": true, "reduce": false, "timeline": false}),
    );
    map.insert(
        "goal_blocked_rejected".into(),
        json!({"durable": true, "reduce": false, "timeline": false}),
    );
    map.insert(
        "stuck_detected".into(),
        json!({"durable": true, "reduce": false, "timeline": true}),
    );
    map.insert(
        "no_progress".into(),
        json!({"durable": true, "reduce": true, "timeline": true}),
    );
    map.insert(
        "replan".into(),
        json!({"durable": true, "reduce": false, "timeline": true}),
    );
    map.insert(
        "parallel_start".into(),
        json!({"durable": true, "reduce": false, "timeline": true}),
    );
    map.insert(
        "branch_pick".into(),
        json!({"durable": true, "reduce": false, "timeline": true}),
    );
    map.insert(
        "artifact_declared".into(),
        json!({"durable": true, "reduce": false, "timeline": true}),
    );
    map.insert(
        "human_notify".into(),
        json!({"durable": true, "reduce": false, "timeline": true}),
    );
    map.insert(
        "human_request".into(),
        json!({"durable": true, "reduce": true, "timeline": true, "runStatus": "paused", "gateEffect": "open"}),
    );
    map.insert(
        "human_resolved".into(),
        json!({"durable": true, "reduce": true, "timeline": true, "runStatus": "running", "gateEffect": "close"}),
    );
    map.insert(
        "step_phase".into(),
        json!({"durable": false, "reduce": true, "timeline": false}),
    );
    map.insert(
        "step_delta".into(),
        json!({"durable": false, "reduce": true, "timeline": false}),
    );
    map.insert(
        "step_event".into(),
        json!({"durable": false, "reduce": false, "timeline": false}),
    );
    map.insert(
        "step_tool_event".into(),
        json!({"durable": false, "reduce": true, "timeline": false}),
    );
    map.insert(
        "step_trace".into(),
        json!({"durable": true, "reduce": true, "timeline": false}),
    );
    map
}

pub fn runtime_event_contract() -> Value {
    json!({
        "schema": EVENT_SCHEMA,
        "previewLimits": {
            "wire": EVENT_PREVIEW_CHARS,
            "timeline": EVENT_TIMELINE_PREVIEW_CHARS,
        },
        "types": Value::Object(event_specs_map()),
    })
}

pub fn runtime_event_contract_schema() -> Value {
    contract_snapshot_schema(&runtime_event_contract(), &[&["types"]])
}

pub fn event_preview(value: &Value) -> String {
    let s = match value {
        Value::Null => String::new(),
        Value::String(st) => st.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    };
    s.chars().take(EVENT_PREVIEW_CHARS).collect()
}

pub fn event_spec(event_type: &str) -> Option<Value> {
    event_specs_map().get(event_type).cloned()
}

pub fn is_durable_event(event_type: &str) -> bool {
    match event_spec(event_type) {
        None => true,
        Some(spec) => spec
            .get("durable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

pub fn event_run_status(event_type: &str) -> String {
    event_spec(event_type)
        .and_then(|s| {
            s.get("runStatus")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .unwrap_or_default()
}

pub fn event_gate_effect(event_type: &str) -> String {
    let effect = event_spec(event_type)
        .and_then(|s| {
            s.get("gateEffect")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .unwrap_or_default();
    if effect == "open" || effect == "close" {
        effect
    } else {
        String::new()
    }
}

pub fn live_event_projection(event: &Value) -> Value {
    let Some(obj) = event.as_object() else {
        return event.clone();
    };
    let ev_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    if ev_type == "execution_effect_completed" {
        let mut filtered = Map::new();
        for (k, v) in obj {
            if k != "result" {
                filtered.insert(k.clone(), v.clone());
            }
        }
        return Value::Object(filtered);
    }
    if ev_type == "execution_account_frontier" {
        let mut filtered = Map::new();
        for (k, v) in obj {
            if k != "frontier" {
                filtered.insert(k.clone(), v.clone());
            }
        }
        return Value::Object(filtered);
    }
    event.clone()
}

// ── Human-gate event constructors (human_gate_events.py) ────────────────

fn str_or(v: &Value, default: &str) -> String {
    match v {
        Value::Null => default.to_string(),
        Value::String(s) if s.is_empty() => default.to_string(),
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

pub fn human_gate_notify_event(node_id: &Value, name: &Value, prompt: &Value) -> Value {
    json!({
        "type": "human_notify",
        "node_id": node_id,
        "name": str_or(name, "Human"),
        "prompt": str_or(prompt, ""),
    })
}

pub fn human_gate_request_event(
    node_id: &Value,
    name: &Value,
    mode: &Value,
    prompt: &Value,
    request_id: &Value,
) -> Value {
    json!({
        "type": "human_request",
        "node_id": node_id,
        "name": str_or(name, "Human"),
        "mode": str_or(mode, ""),
        "prompt": str_or(prompt, ""),
        "request_id": str_or(request_id, ""),
    })
}

pub fn human_gate_resolved_event(
    node_id: &Value,
    mode: &Value,
    request_id: &Value,
    resolution: &str,
    approved: Option<bool>,
    answer: Option<&Value>,
) -> Value {
    let mut ev = Map::new();
    ev.insert("type".into(), json!("human_resolved"));
    ev.insert("node_id".into(), node_id.clone());
    ev.insert("mode".into(), json!(str_or(mode, "")));
    ev.insert("request_id".into(), json!(str_or(request_id, "")));
    ev.insert("resolution".into(), json!(resolution));
    if let Some(app) = approved {
        ev.insert("approved".into(), json!(app));
    }
    if let Some(ans) = answer {
        ev.insert("preview".into(), json!(event_preview(ans)));
    }
    Value::Object(ev)
}

// ── Run-header projection state machine (runtime_header_projection.py) ──

#[derive(Debug, Clone)]
pub struct RuntimeHeaderProjectionState {
    pub status: String,
    pub gate_ids: HashSet<String>,
    pub anonymous_gate_count: usize,
}

impl Default for RuntimeHeaderProjectionState {
    fn default() -> Self {
        Self {
            status: "pending".to_string(),
            gate_ids: HashSet::new(),
            anonymous_gate_count: 0,
        }
    }
}

impl RuntimeHeaderProjectionState {
    pub fn consume(&mut self, event_type: &str, event: &Value) -> String {
        let mut status = event_run_status(event_type);
        let effect = event_gate_effect(event_type);
        let request_id = event
            .as_object()
            .and_then(|o| o.get("request_id"))
            .map(|v| str_or(v, ""))
            .unwrap_or_default();

        if effect == "open" {
            if !request_id.is_empty() {
                self.gate_ids.insert(request_id);
            } else {
                self.anonymous_gate_count += 1;
            }
        } else if effect == "close" {
            let mut closed = false;
            if !request_id.is_empty() && self.gate_ids.remove(&request_id) {
                closed = true;
            } else if request_id.is_empty() && self.anonymous_gate_count > 0 {
                self.anonymous_gate_count -= 1;
                closed = true;
            }
            if !closed || !self.gate_ids.is_empty() || self.anonymous_gate_count > 0 {
                status.clear();
            }
        }

        if status.is_empty() || status == self.status {
            return String::new();
        }
        self.status = status.clone();
        status
    }

    pub fn from_value(val: &Value) -> Self {
        let Some(obj) = val.as_object() else {
            return Self::default();
        };
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("pending")
            .to_string();
        let gate_ids = obj
            .get("gate_ids")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let anonymous_gate_count = obj
            .get("anonymous_gate_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        Self {
            status,
            gate_ids,
            anonymous_gate_count,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut gates: Vec<&str> = self.gate_ids.iter().map(String::as_str).collect();
        gates.sort_unstable();
        json!({
            "status": self.status,
            "gate_ids": gates,
            "anonymous_gate_count": self.anonymous_gate_count,
        })
    }
}

pub fn header_state_step(state_val: &Value, event_type: &str, event: &Value) -> Value {
    let mut state = RuntimeHeaderProjectionState::from_value(state_val);
    let transition = state.consume(event_type, event);
    json!({
        "state": state.to_value(),
        "transition": transition,
    })
}

// ── Trace activity, contract, and entry capture (trace.py) ──────────────

fn non_neg_int(val: &Value) -> i64 {
    match val {
        Value::Bool(b) => i64::from(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.max(0)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(i64::MAX)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    (f.trunc() as i64).max(0)
                } else {
                    0
                }
            } else {
                0
            }
        }
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        _ => 0,
    }
}

pub fn trace_activity_snapshot(
    state_changing: &Value,
    exploratory: &Value,
    state_changing_tools: &Value,
) -> Value {
    let mut tools: Vec<String> = Vec::new();
    if let Some(arr) = state_changing_tools.as_array() {
        for item in arr {
            let name = str_or(item, "").trim().to_string();
            if !name.is_empty() {
                tools.push(name);
            }
        }
    }
    json!({
        "state_changing": non_neg_int(state_changing),
        "exploratory": non_neg_int(exploratory),
        "state_changing_tools": tools,
    })
}

pub fn trace_contract() -> Value {
    let mut status_map = Map::new();
    status_map.insert("running".into(), json!("running"));
    status_map.insert("completed".into(), json!("done"));
    status_map.insert("failed".into(), json!("error"));
    status_map.insert("done".into(), json!("done"));
    status_map.insert("error".into(), json!("error"));

    let mut activity_fields = Map::new();
    activity_fields.insert("stateChanging".into(), json!("state_changing"));
    activity_fields.insert("exploratory".into(), json!("exploratory"));
    activity_fields.insert("stateChangingTools".into(), json!("state_changing_tools"));

    let mut limits = Map::new();
    limits.insert("brief".into(), json!(TRACE_INPUT_CHARS));
    limits.insert("input".into(), json!(TRACE_INPUT_CHARS));
    limits.insert("output".into(), json!(TRACE_OUTPUT_CHARS));
    limits.insert("thinking".into(), json!(TRACE_OUTPUT_CHARS));
    limits.insert("error".into(), json!(TRACE_ERROR_CHARS));

    let mut trunc_flags = Map::new();
    for field in ["brief", "input", "output", "thinking", "error"] {
        trunc_flags.insert(field.into(), json!(format!("{field}_truncated")));
    }

    json!({
        "format": TRACE_CONTRACT_FORMAT,
        "historyLimit": TRACE_HISTORY_ENTRIES,
        "statusMap": Value::Object(status_map),
        "activityFields": Value::Object(activity_fields),
        "textLimits": Value::Object(limits),
        "truncationFlags": Value::Object(trunc_flags),
    })
}

pub fn trace_contract_schema() -> Value {
    contract_snapshot_schema(&trace_contract(), &[])
}

fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    let count = text.chars().count();
    if count > max_chars {
        (text.chars().take(max_chars).collect(), true)
    } else {
        (text.to_string(), false)
    }
}

pub fn py_round_2(value: f64) -> f64 {
    // Python round(x, 2): round half to even for typical finite floats.
    if !value.is_finite() {
        return value;
    }
    let scaled = value * 100.0;
    let rounded = scaled.round_ties_even();
    let res = rounded / 100.0;
    if res == 0.0 {
        0.0
    } else {
        res
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_trace_entry(
    seq: i64,
    node: &Value,
    iteration: i64,
    brief: &str,
    input_context: &str,
    output: &str,
    status: &str,
    error: &str,
    elapsed: f64,
    emits: &str,
    isolation: &str,
    state_changing: &Value,
    exploratory: &Value,
    state_changing_tools: &Value,
    subflow: bool,
    thinking: &str,
    input_chars: usize,
    output_chars: usize,
    error_chars: usize,
    ts_override: Option<&str>,
) -> Value {
    let (brief_t, brief_trunc) = truncate_chars(brief, input_chars);
    let (input_t, input_trunc) = truncate_chars(input_context, input_chars);
    let (output_t, output_trunc) = truncate_chars(output, output_chars);
    let (thinking_t, thinking_trunc) = truncate_chars(thinking, output_chars);
    let (error_t, error_trunc) = truncate_chars(error, error_chars);
    let activity = trace_activity_snapshot(state_changing, exploratory, state_changing_tools);
    let ts = ts_override
        .map(ToString::to_string)
        .unwrap_or_else(|| Local::now().format("%Y-%m-%dT%H:%M:%S").to_string());

    let node_obj = node.as_object();
    let node_id = node_obj
        .and_then(|o| o.get("id"))
        .cloned()
        .unwrap_or(Value::Null);
    let role = node_obj
        .and_then(|o| o.get("role"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let name = node_obj
        .and_then(|o| o.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let kind = node_obj
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut entry = Map::new();
    entry.insert("seq".into(), json!(seq));
    entry.insert("node_id".into(), node_id);
    entry.insert("role".into(), json!(role));
    entry.insert("name".into(), json!(name));
    entry.insert("kind".into(), json!(kind));
    entry.insert("iteration".into(), json!(iteration));
    entry.insert("emits".into(), json!(emits));
    entry.insert("isolation".into(), json!(isolation));
    entry.insert("subflow".into(), json!(subflow));
    entry.insert("brief".into(), json!(brief_t));
    entry.insert("brief_truncated".into(), json!(brief_trunc));
    entry.insert("input".into(), json!(input_t));
    entry.insert("input_truncated".into(), json!(input_trunc));
    entry.insert("output".into(), json!(output_t));
    entry.insert("output_truncated".into(), json!(output_trunc));
    entry.insert("thinking".into(), json!(thinking_t));
    entry.insert("thinking_truncated".into(), json!(thinking_trunc));
    entry.insert("status".into(), json!(status));
    entry.insert("error".into(), json!(error_t));
    entry.insert("error_truncated".into(), json!(error_trunc));
    entry.insert("elapsed".into(), json!(py_round_2(elapsed)));
    if let Some(act_obj) = activity.as_object() {
        for (k, v) in act_obj {
            entry.insert(k.clone(), v.clone());
        }
    }
    entry.insert("ts".into(), json!(ts));
    Value::Object(entry)
}
