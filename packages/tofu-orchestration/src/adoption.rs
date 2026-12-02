//! Runtime evidence contract for explainable orchestration decisions
//! (`lib/orchestration/adoption.py`).

use std::collections::{BTreeMap, HashSet};

use serde_json::{json, Map, Value};

pub const ORCHESTRATION_DECISION_VERSION: &str = "tofu.orchestration-decision/v2";
pub const ORCHESTRATION_POLICY_V2: &str = "tool-orchestration/v2";
pub const MAX_EVIDENCE_PER_DECISION: usize = 32;

const AGENT_SHAPES: &[&str] = &[
    "independent_read_only_agents",
    "independent_full_authority_agents",
];
const ORCHESTRATION_SHAPES: &[&str] = &[
    "direct_execution",
    "ptc_bounded_reduction",
    "verified_loop",
    "independent_read_only_agents",
    "independent_full_authority_agents",
];
const PROGRAM_EVIDENCE_KINDS: &[&str] = &["program_run"];
const AGENT_EVIDENCE_KINDS: &[&str] = &["agent_wave", "native_multi_agent_call"];
const RUNNER_EVIDENCE_KINDS: &[&str] = &["model_round"];
const ACTUAL_EVIDENCE_KINDS: &[&str] = &[
    "program_run",
    "agent_wave",
    "native_multi_agent_call",
    "model_round",
];

const PUBLIC_DECISION_FIELDS: &[&str] = &[
    "policyVersion",
    "compositionMode",
    "shape",
    "round",
    "programmaticCalling",
    "programmaticReason",
    "programmaticTier",
    "programmaticBackend",
    "programmaticExposurePolicy",
    "programmaticExposure",
    "programmaticExposureReason",
    "programmaticSerialChainLength",
    "programmaticHiddenDirectToolCount",
    "multiAgent",
    "multiAgentReason",
    "multiAgentBackend",
    "expectedSavings",
];
const PUBLIC_EVIDENCE_FIELDS: &[&str] = &[
    "kind",
    "lane",
    "backend",
    "callId",
    "status",
    "agentCount",
    "childCallCount",
    "round",
    "outputPosition",
];

fn value_as_nonneg_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i.max(0))
            } else if let Some(u) = n.as_u64() {
                Some(i64::try_from(u).unwrap_or(i64::MAX))
            } else {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| (f.trunc() as i64).max(0))
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok().map(|i| i.max(0)),
        _ => None,
    }
}

fn value_as_int_or_zero(v: Option<&Value>) -> i64 {
    match v {
        None | Some(Value::Null) => 0,
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn val_to_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

pub fn bounded_public_evidence(evidence: &Map<String, Value>) -> Map<String, Value> {
    let mut public = Map::new();
    for &key in PUBLIC_EVIDENCE_FIELDS {
        if let Some(v) = evidence.get(key) {
            if !v.is_null() && v.as_str() != Some("") {
                public.insert(key.to_string(), v.clone());
            }
        }
    }
    for field in ["agentCount", "childCallCount", "round", "outputPosition"] {
        if let Some(v) = public.get(field).cloned() {
            if let Some(n) = value_as_nonneg_int(&v) {
                public.insert(field.to_string(), json!(n));
            } else {
                public.shift_remove(field);
            }
        }
    }
    if let Some(v) = public.get("callId").cloned() {
        public.insert(
            "callId".to_string(),
            json!(truncate_chars(&val_to_str(&v), 256)),
        );
    }
    for field in ["kind", "lane", "backend", "status"] {
        if let Some(v) = public.get(field).cloned() {
            public.insert(
                field.to_string(),
                json!(truncate_chars(&val_to_str(&v), 128)),
            );
        }
    }
    public
}

fn append_unique(row: &mut Map<String, Value>, field: &str, evidence: &Map<String, Value>) {
    let public = Value::Object(bounded_public_evidence(evidence));
    if public.as_object().is_none_or(Map::is_empty) {
        return;
    }
    let needs_reset = !row.get(field).is_some_and(Value::is_array);
    if needs_reset {
        row.insert(field.to_string(), Value::Array(Vec::new()));
    }
    let rows = row.get_mut(field).and_then(Value::as_array_mut).unwrap();
    if rows.contains(&public) {
        return;
    }
    rows.push(public);
    if rows.len() > MAX_EVIDENCE_PER_DECISION {
        let excess = rows.len() - MAX_EVIDENCE_PER_DECISION;
        rows.drain(0..excess);
    }
}

pub fn record_orchestration_projection(decision: &mut Value, lane: &str, backend: &str) -> bool {
    let Some(obj) = decision.as_object_mut() else {
        return false;
    };
    if obj.get("policyVersion").and_then(Value::as_str) != Some(ORCHESTRATION_POLICY_V2) {
        return false;
    }
    let round_val = obj.get("round").cloned().unwrap_or(Value::Null);
    let mut ev = Map::new();
    ev.insert("kind".into(), json!("wire_projection"));
    ev.insert("lane".into(), json!(lane));
    ev.insert("backend".into(), json!(backend));
    ev.insert("round".into(), round_val);
    append_unique(obj, "projectionEvidence", &ev);
    true
}

fn decision_index_for_lane(rows: &[Value], lane: &str, round_index: Option<i64>) -> Option<usize> {
    let wanted: Option<&[&str]> = match lane {
        "programmatic" => Some(&["ptc_bounded_reduction"]),
        "multi_agent" => Some(AGENT_SHAPES),
        _ => None,
    };
    let v2_indices: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            r.as_object()
                .and_then(|o| o.get("policyVersion"))
                .and_then(Value::as_str)
                == Some(ORCHESTRATION_POLICY_V2)
        })
        .map(|(i, _)| i)
        .collect();
    if let Some(ri) = round_index {
        let target_round = ri + 1;
        for &idx in v2_indices.iter().rev() {
            let row = rows[idx].as_object().unwrap();
            let row_round = value_as_int_or_zero(row.get("round"));
            let shape = row.get("shape").and_then(Value::as_str).unwrap_or("");
            if row_round == target_round && wanted.is_none_or(|w| w.contains(&shape)) {
                return Some(idx);
            }
        }
    }
    if let Some(w) = wanted {
        for &idx in v2_indices.iter().rev() {
            let row = rows[idx].as_object().unwrap();
            let shape = row.get("shape").and_then(Value::as_str).unwrap_or("");
            if w.contains(&shape) {
                return Some(idx);
            }
        }
    }
    v2_indices.last().copied()
}

#[allow(clippy::too_many_arguments)]
pub fn record_orchestration_execution(
    decisions: &mut Value,
    lane: &str,
    kind: &str,
    backend: &str,
    call_id: &str,
    status: &str,
    agent_count: Option<&Value>,
    child_call_count: Option<&Value>,
    round_index: Option<i64>,
    output_position: Option<&Value>,
) -> Result<(), String> {
    if !ACTUAL_EVIDENCE_KINDS.contains(&kind) {
        return Err(format!("unsupported orchestration evidence kind: {kind}"));
    }
    if matches!(kind, "program_run" | "native_multi_agent_call") && call_id.is_empty() {
        return Ok(());
    }
    if kind == "agent_wave" {
        let count = match agent_count {
            None | Some(Value::Null) => 0,
            Some(v) => match value_as_nonneg_int(v) {
                Some(n) => {
                    // Negative numbers rejected too.
                    if v.as_i64().is_some_and(|i| i <= 0) {
                        0
                    } else {
                        n
                    }
                }
                None => return Ok(()),
            },
        };
        if count <= 0 {
            return Ok(());
        }
    }
    let Some(rows) = decisions.as_array_mut() else {
        return Ok(());
    };
    let Some(idx) = decision_index_for_lane(rows, lane, round_index) else {
        return Ok(());
    };
    let row = rows[idx].as_object_mut().unwrap();
    let mut ev = Map::new();
    ev.insert("kind".into(), json!(kind));
    ev.insert("lane".into(), json!(lane));
    ev.insert("backend".into(), json!(backend));
    ev.insert("callId".into(), json!(call_id));
    ev.insert("status".into(), json!(status));
    let round_val = match round_index {
        Some(ri) => json!(ri + 1),
        None => row.get("round").cloned().unwrap_or(Value::Null),
    };
    ev.insert("round".into(), round_val);
    if let Some(ac) = agent_count.filter(|v| !v.is_null()) {
        ev.insert("agentCount".into(), ac.clone());
    }
    if let Some(cc) = child_call_count.filter(|v| !v.is_null()) {
        ev.insert("childCallCount".into(), cc.clone());
    }
    if let Some(op) = output_position.filter(|v| !v.is_null()) {
        ev.insert("outputPosition".into(), op.clone());
    }
    append_unique(row, "adoptionEvidence", &ev);
    Ok(())
}

pub fn reconcile_response_orchestration(
    decisions: &mut Value,
    assistant_message: &Value,
    round_index: i64,
) -> Result<(), String> {
    record_orchestration_execution(
        decisions,
        "runner",
        "model_round",
        "model",
        "",
        "completed",
        None,
        None,
        Some(round_index),
        None,
    )?;
    let Some(msg_obj) = assistant_message.as_object() else {
        return Ok(());
    };
    let Some(items) = msg_obj.get("_responses_items").and_then(Value::as_array) else {
        return Ok(());
    };
    for (output_position, item) in items.iter().enumerate() {
        let Some(item_obj) = item.as_object() else {
            continue;
        };
        if item_obj.get("type").and_then(Value::as_str) != Some("multi_agent_call") {
            continue;
        }
        let call_id = item_obj
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                item_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");
        let status = item_obj
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("started");
        let pos_val = json!(output_position as i64);
        record_orchestration_execution(
            decisions,
            "multi_agent",
            "native_multi_agent_call",
            "native_openai",
            call_id,
            status,
            None,
            None,
            Some(round_index),
            Some(&pos_val),
        )?;
    }
    Ok(())
}

fn actual_kinds(row: &Map<String, Value>) -> HashSet<String> {
    let mut set = HashSet::new();
    if let Some(arr) = row.get("adoptionEvidence").and_then(Value::as_array) {
        for ev in arr {
            if let Some(kind) = ev.get("kind").and_then(Value::as_str) {
                if ACTUAL_EVIDENCE_KINDS.contains(&kind) {
                    set.insert(kind.to_string());
                }
            }
        }
    }
    set
}

fn shape_was_adopted(row: &Map<String, Value>) -> bool {
    let kinds = actual_kinds(row);
    let shape = row.get("shape").and_then(Value::as_str).unwrap_or("");
    if shape == "ptc_bounded_reduction" {
        return PROGRAM_EVIDENCE_KINDS.iter().any(|k| kinds.contains(*k));
    }
    if AGENT_SHAPES.contains(&shape) {
        return AGENT_EVIDENCE_KINDS.iter().any(|k| kinds.contains(*k));
    }
    RUNNER_EVIDENCE_KINDS.iter().any(|k| kinds.contains(*k))
}

fn copy_public_decision(row: &Map<String, Value>) -> Map<String, Value> {
    let mut public = Map::new();
    for &key in PUBLIC_DECISION_FIELDS {
        if let Some(v) = row.get(key) {
            public.insert(key.to_string(), v.clone());
        }
    }
    public.insert(
        "contractVersion".into(),
        json!(ORCHESTRATION_DECISION_VERSION),
    );
    let mut proj: Vec<Value> = row
        .get("projectionEvidence")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|e| e.get("kind").and_then(Value::as_str) == Some("wire_projection"))
                .map(|e| Value::Object(bounded_public_evidence(e)))
                .collect()
        })
        .unwrap_or_default();
    if proj.len() > MAX_EVIDENCE_PER_DECISION {
        proj.drain(0..(proj.len() - MAX_EVIDENCE_PER_DECISION));
    }
    public.insert("projectionEvidence".into(), Value::Array(proj));

    let mut adopt: Vec<Value> = row
        .get("adoptionEvidence")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|e| {
                    e.get("kind")
                        .and_then(Value::as_str)
                        .is_some_and(|k| ACTUAL_EVIDENCE_KINDS.contains(&k))
                })
                .map(|e| Value::Object(bounded_public_evidence(e)))
                .collect()
        })
        .unwrap_or_default();
    if adopt.len() > MAX_EVIDENCE_PER_DECISION {
        adopt.drain(0..(adopt.len() - MAX_EVIDENCE_PER_DECISION));
    }
    public.insert("adoptionEvidence".into(), Value::Array(adopt));
    public
}

fn program_backend(run: &Map<String, Value>) -> &'static str {
    if let Some(declared) = run.get("backend").and_then(Value::as_str) {
        match declared {
            "native_openai" => return "native_openai",
            "local_javascript" => return "local_javascript",
            "local_toolscript" => return "local_toolscript",
            _ => {}
        }
    }
    match run.get("source").and_then(Value::as_str) {
        Some("execute_program" | "local_toolscript") => "local_toolscript",
        _ => "native_openai",
    }
}

pub fn public_orchestration_decisions(task: &Value) -> Vec<Value> {
    let Some(task_obj) = task.as_object() else {
        return Vec::new();
    };
    let Some(raw_rows) = task_obj
        .get("_toolOrchestrationDecisions")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let start = raw_rows.len().saturating_sub(64);
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    for raw in &raw_rows[start..] {
        let Some(raw_obj) = raw.as_object() else {
            continue;
        };
        if raw_obj.get("policyVersion").and_then(Value::as_str) == Some(ORCHESTRATION_POLICY_V2) {
            rows.push(copy_public_decision(raw_obj));
        } else {
            let mut compact = Map::new();
            for &key in PUBLIC_DECISION_FIELDS {
                if let Some(v) = raw_obj.get(key) {
                    compact.insert(key.to_string(), v.clone());
                }
            }
            rows.push(compact);
        }
    }

    let v2_indices: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            r.get("policyVersion").and_then(Value::as_str) == Some(ORCHESTRATION_POLICY_V2)
        })
        .map(|(i, _)| i)
        .collect();
    if v2_indices.is_empty() {
        return rows.into_iter().map(Value::Object).collect();
    }

    if let Some(prog_runs) = task_obj.get("programRuns").and_then(Value::as_array) {
        for run in prog_runs {
            let Some(run_obj) = run.as_object() else {
                continue;
            };
            let call_id = run_obj.get("callId").map(val_to_str).unwrap_or_default();
            if call_id.is_empty() {
                continue;
            }
            let backend = program_backend(run_obj);
            let target = match run_obj.get("llmRound") {
                Some(v) if !v.is_null() => value_as_nonneg_int(v).map(|n| n + 1).unwrap_or(0),
                _ => 0,
            };
            let candidates: Vec<usize> = v2_indices
                .iter()
                .copied()
                .filter(|&i| {
                    rows[i].get("shape").and_then(Value::as_str) == Some("ptc_bounded_reduction")
                })
                .collect();
            let chosen = candidates
                .iter()
                .rev()
                .copied()
                .find(|&i| target != 0 && value_as_int_or_zero(rows[i].get("round")) == target)
                .or_else(|| candidates.last().copied());
            if let Some(ci) = chosen {
                let status = run_obj
                    .get("status")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("running");
                let child_count = run_obj
                    .get("childCalls")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                let mut ev = Map::new();
                ev.insert("kind".into(), json!("program_run"));
                ev.insert("lane".into(), json!("programmatic"));
                ev.insert("backend".into(), json!(backend));
                ev.insert("callId".into(), json!(call_id));
                ev.insert("status".into(), json!(status));
                ev.insert("childCallCount".into(), json!(child_count as i64));
                append_unique(&mut rows[ci], "adoptionEvidence", &ev);
            }
        }
    }

    if let Some(api_rounds) = task_obj.get("apiRounds").and_then(Value::as_array) {
        for api_round in api_rounds {
            let Some(ar_obj) = api_round.as_object() else {
                continue;
            };
            let target = match ar_obj.get("round") {
                None | Some(Value::Null) => 0,
                Some(v) => match value_as_nonneg_int(v) {
                    Some(n) => n,
                    None => continue,
                },
            };
            let chosen = v2_indices
                .iter()
                .copied()
                .find(|&i| value_as_int_or_zero(rows[i].get("round")) == target);
            if let Some(ci) = chosen {
                let mut ev = Map::new();
                ev.insert("kind".into(), json!("model_round"));
                ev.insert("lane".into(), json!("runner"));
                ev.insert("backend".into(), json!("model"));
                ev.insert("status".into(), json!("completed"));
                ev.insert("round".into(), json!(target));
                append_unique(&mut rows[ci], "adoptionEvidence", &ev);
            }
        }
    }

    for &i in &v2_indices {
        let adopted = shape_was_adopted(&rows[i]);
        let shape_val = rows[i].get("shape").cloned().unwrap_or(Value::Null);
        rows[i].insert(
            "adoptionStatus".into(),
            json!(if adopted { "adopted" } else { "not_adopted" }),
        );
        rows[i].insert(
            "actualShape".into(),
            if adopted {
                shape_val
            } else {
                json!("not_adopted")
            },
        );
    }

    rows.into_iter().map(Value::Object).collect()
}

pub fn validate_public_orchestration_decision(row: &Value) -> Result<(), String> {
    let Some(obj) = row.as_object() else {
        return Err("orchestration decision must be an object".to_string());
    };
    if obj.get("contractVersion").and_then(Value::as_str) != Some(ORCHESTRATION_DECISION_VERSION)
        || obj.get("policyVersion").and_then(Value::as_str) != Some(ORCHESTRATION_POLICY_V2)
    {
        return Err("orchestration decision version mismatch".to_string());
    }
    let shape = obj.get("shape").and_then(Value::as_str).unwrap_or("");
    if !ORCHESTRATION_SHAPES.contains(&shape) {
        return Err("orchestration decision shape is invalid".to_string());
    }
    let round_ok = obj
        .get("round")
        .and_then(Value::as_i64)
        .is_some_and(|r| r > 0);
    if !round_ok {
        return Err("orchestration decision round must be positive".to_string());
    }
    let expected_ok = obj
        .get("expectedSavings")
        .and_then(Value::as_object)
        .and_then(|e| e.get("basis"))
        .is_some_and(|v| !val_to_str(v).is_empty());
    if !expected_ok {
        return Err("orchestration decision expectedSavings is required".to_string());
    }
    for field in ["programmaticReason", "multiAgentReason"] {
        let ok = obj.get(field).is_some_and(|v| !val_to_str(v).is_empty());
        if !ok {
            return Err(format!("orchestration decision {field} is required"));
        }
    }
    for field in ["projectionEvidence", "adoptionEvidence"] {
        let ok = obj
            .get(field)
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().all(Value::is_object));
        if !ok {
            return Err(format!("orchestration decision {field} must be a list"));
        }
    }
    let adopt_arr = obj
        .get("adoptionEvidence")
        .and_then(Value::as_array)
        .unwrap();
    for ev in adopt_arr {
        let ev_obj = ev.as_object().unwrap();
        let kind = ev_obj.get("kind").and_then(Value::as_str).unwrap_or("");
        if !ACTUAL_EVIDENCE_KINDS.contains(&kind) {
            return Err("wire projection cannot prove orchestration adoption".to_string());
        }
        if kind == "program_run"
            && ev_obj
                .get("callId")
                .map(val_to_str)
                .unwrap_or_default()
                .is_empty()
        {
            return Err("program adoption requires a real call id".to_string());
        }
        if kind == "agent_wave" && value_as_int_or_zero(ev_obj.get("agentCount")) <= 0 {
            return Err("agent adoption requires a non-empty wave".to_string());
        }
        if kind == "native_multi_agent_call"
            && ev_obj
                .get("callId")
                .map(val_to_str)
                .unwrap_or_default()
                .is_empty()
        {
            return Err("native agent adoption requires a real call id".to_string());
        }
    }
    let adopted = shape_was_adopted(obj);
    let expected_status = if adopted { "adopted" } else { "not_adopted" };
    if obj.get("adoptionStatus").and_then(Value::as_str) != Some(expected_status) {
        return Err("orchestration adoptionStatus contradicts evidence".to_string());
    }
    let expected_shape = if adopted { shape } else { "not_adopted" };
    if obj.get("actualShape").and_then(Value::as_str) != Some(expected_shape) {
        return Err("orchestration actualShape contradicts evidence".to_string());
    }
    Ok(())
}

pub fn orchestration_adoption_summary(task_records: &[Value]) -> Result<Value, String> {
    let mut tasks: usize = 0;
    let mut tasks_with_v2: usize = 0;
    let mut decisions: usize = 0;
    let mut program_trajectories: HashSet<(String, String)> = HashSet::new();
    let mut agent_trajectories: HashSet<(String, String)> = HashSet::new();
    let mut adopted_shapes: BTreeMap<String, usize> = BTreeMap::new();

    for record in task_records {
        let Some(rec_obj) = record.as_object() else {
            continue;
        };
        if rec_obj.get("recordType").and_then(Value::as_str) != Some("task") {
            continue;
        }
        tasks += 1;
        let task_id = rec_obj
            .get("taskId")
            .map(val_to_str)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| tasks.to_string());
        let task_decisions = rec_obj
            .get("orchestrationDecisions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !task_decisions.is_empty() {
            tasks_with_v2 += 1;
        }
        for (index, row) in task_decisions.iter().enumerate() {
            validate_public_orchestration_decision(row)?;
            decisions += 1;
            let row_obj = row.as_object().unwrap();
            if row_obj.get("adoptionStatus").and_then(Value::as_str) == Some("adopted") {
                let shape = row_obj
                    .get("shape")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                *adopted_shapes.entry(shape).or_insert(0) += 1;
            }
            if let Some(evs) = row_obj.get("adoptionEvidence").and_then(Value::as_array) {
                for (ev_index, ev) in evs.iter().enumerate() {
                    let Some(ev_obj) = ev.as_object() else {
                        continue;
                    };
                    let kind = ev_obj.get("kind").and_then(Value::as_str).unwrap_or("");
                    let identity = ev_obj
                        .get("callId")
                        .map(val_to_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("{index}:{ev_index}"));
                    if kind == "program_run" {
                        program_trajectories.insert((task_id.clone(), identity));
                    } else if AGENT_EVIDENCE_KINDS.contains(&kind) {
                        agent_trajectories.insert((task_id.clone(), identity));
                    }
                }
            }
        }
    }

    let mut shapes_map = Map::new();
    for (k, v) in adopted_shapes {
        shapes_map.insert(k, json!(v));
    }

    Ok(json!({
        "contractVersion": "tofu.orchestration-adoption-summary/v1",
        "taskRecords": tasks,
        "tasksWithV2Decisions": tasks_with_v2,
        "v2Decisions": decisions,
        "programTrajectories": program_trajectories.len(),
        "agentTrajectories": agent_trajectories.len(),
        "adoptedShapes": Value::Object(shapes_map),
        "falseAdoptionClaims": 0,
    }))
}
