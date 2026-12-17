//! Pure-Rust execution runtime planners, projections, and event builders
//! (`engine`, `role_runtime`, `subflow_runtime`, `execution_runtime`,
//! `parallel_runtime`, `branch_runtime`, `fanout_runtime`,
//! `human_gate_runtime`, `human_gate_request_identity`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::OnceLock;
use std::time::Instant;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::events::{
    event_preview, human_gate_notify_event, human_gate_request_event, human_gate_resolved_event,
    trace_activity_snapshot,
};
use crate::graph::{expand_subflows, GraphNavigator};
use crate::journal::fingerprint;
use crate::lifecycle::{classify_terminal_outcome, outcome_from_result};
use crate::runtime_state::{append_role_context, subflow_deliverable};
use crate::specs::{
    resolve_node_runtime_param, DEFAULT_HUMAN_APPROVAL_TIMEOUT, MAX_SUBFLOW_DEPTH, VERIFIER_ROLES,
};
use crate::validation::prepare_definition;

fn py_round_1(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    let scaled = v * 10.0;
    let floor = scaled.floor();
    let frac = scaled - floor;
    let rounded = if (frac - 0.5).abs() < 1e-12 {
        if (floor as i64) % 2 == 0 {
            floor
        } else {
            floor + 1.0
        }
    } else {
        scaled.round()
    };
    rounded / 10.0
}

fn py_repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

// ── Walk stepper & artifact declaration (engine) ─────────────────────

pub fn walk_step(
    nodes: &Map<String, Value>,
    fwd: &Map<String, Value>,
    node_id: Option<&str>,
    stop_at: Option<&str>,
    guard: usize,
    budget: usize,
) -> Result<Value, String> {
    let Some(nid) = node_id.filter(|s| !s.is_empty()) else {
        return Ok(json!({"action": "halt", "next": Value::Null}));
    };
    if stop_at.is_some_and(|s| s == nid) {
        return Ok(json!({"action": "halt", "next": Value::Null}));
    }
    let next_guard = guard + 1;
    if next_guard > budget {
        return Err("walk exceeded node budget \u{2014} likely an unhandled cycle".to_string());
    }
    let Some(node) = nodes.get(nid) else {
        return Ok(json!({"action": "halt", "next": Value::Null}));
    };
    let kind = node.get("kind").and_then(Value::as_str).unwrap_or("");
    let ntype = node.get("type").and_then(Value::as_str).unwrap_or("");
    let single_next = fwd
        .get(nid)
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str);

    let action = if kind == "stop" {
        "halt"
    } else if kind == "start" || kind == "barrier" {
        "advance"
    } else if ntype == "role" {
        "role"
    } else if ntype == "subflow" {
        "subflow"
    } else if kind == "parallel" {
        "parallel"
    } else if kind == "fanout" {
        "fanout"
    } else if kind == "loop" {
        "loop"
    } else if kind == "branch" {
        "branch"
    } else if kind == "artifact" {
        "artifact"
    } else if kind == "human" {
        "human"
    } else {
        "skip"
    };

    Ok(json!({
        "action": action,
        "node_id": nid,
        "next": single_next,
        "guard": next_guard,
        "kind": kind,
        "type": ntype,
    }))
}

pub fn build_artifact_declaration(node: &Value) -> Value {
    let params = node.get("params").and_then(Value::as_object);
    let node_id = node.get("id").cloned().unwrap_or(Value::Null);
    let path = params
        .and_then(|p| p.get("path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let name = node
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(if path.is_empty() { None } else { Some(path) })
        .unwrap_or("deliverable");
    let format = params
        .and_then(|p| p.get("format"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("file");
    let description = params
        .and_then(|p| p.get("description"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let entry = json!({
        "node_id": node_id,
        "name": name,
        "path": path,
        "format": format,
        "description": description,
    });
    let mut event = entry.as_object().cloned().unwrap_or_default();
    event.insert("type".into(), json!("artifact_declared"));
    json!({
        "entry": entry,
        "event": Value::Object(event),
    })
}

// ── Role runtime helpers (role_runtime) ──────────────────────────────

pub fn role_step_start(node: &Value) -> Value {
    let node_id = node.get("id").cloned().unwrap_or(Value::Null);
    let role = node
        .get("role")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("general");
    let shared = resolve_node_runtime_param(node, "isolation").as_str() == Some("shared-context");
    let verifier = VERIFIER_ROLES.contains(&role);
    let emits = resolve_node_runtime_param(node, "emits");
    let isolation = if shared { "shared" } else { "fresh" };
    let name = node
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(role);

    json!({
        "node_id": node_id,
        "role": role,
        "shared": shared,
        "verifier": verifier,
        "emits": emits,
        "isolation": isolation,
        "step_start_event": {
            "type": "step_start",
            "node_id": node_id,
            "role": role,
            "name": name,
            "emits": emits,
            "isolation": isolation,
        },
    })
}

pub fn role_step_complete(
    node_id: &Value,
    role: &str,
    emits: &Value,
    output: &str,
    status: &str,
    error: &str,
    thinking: &str,
    resolved_model: &str,
    model_route_proj: Option<&Value>,
    tool_log: &[Value],
    output_projection: Option<&Value>,
    state_changing: i64,
    exploratory: i64,
    names: &[String],
) -> Value {
    let activity =
        trace_activity_snapshot(&json!(state_changing), &json!(exploratory), &json!(names));
    let mut ev = Map::new();
    ev.insert("type".into(), json!("step_complete"));
    ev.insert("node_id".into(), node_id.clone());
    ev.insert("role".into(), json!(role));
    ev.insert("status".into(), json!(status));
    if !error.is_empty() {
        ev.insert("error".into(), json!(error));
    }
    ev.insert("preview".into(), json!(event_preview(&json!(output))));
    ev.insert("output".into(), json!(output));
    ev.insert("thinking".into(), json!(thinking));
    ev.insert("emits".into(), emits.clone());
    if !resolved_model.is_empty() {
        ev.insert("model".into(), json!(resolved_model));
        if let Some(proj) = model_route_proj {
            ev.insert("modelRoute".into(), proj.clone());
        }
    }
    if !tool_log.is_empty() {
        ev.insert("tool_log".into(), Value::Array(tool_log.to_vec()));
    }
    if let Some(op) = output_projection.filter(|v| v.as_object().is_some_and(|m| !m.is_empty())) {
        ev.insert("outputProjection".into(), op.clone());
    }
    if let Some(act_obj) = activity.as_object() {
        for (k, v) in act_obj {
            ev.insert(k.clone(), v.clone());
        }
    }
    Value::Object(ev)
}

// ── Subflow runtime helpers (subflow_runtime) ────────────────────────

pub fn subflow_prepare(node: &Value, depth: i64) -> Result<Value, String> {
    let node_id = node.get("id").cloned().unwrap_or(Value::Null);
    let node_id_repr = match &node_id {
        Value::String(s) => py_repr_str(s),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    };
    if depth + 1 > MAX_SUBFLOW_DEPTH as i64 {
        return Err(format!(
            "isolated subflow {node_id_repr} nesting exceeds MAX_SUBFLOW_DEPTH ({MAX_SUBFLOW_DEPTH})"
        ));
    }
    let role = node
        .get("role")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("general");
    let emits = resolve_node_runtime_param(node, "emits");
    let name = node
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(role);
    let params = node.get("params").and_then(Value::as_object);
    let embedded = params
        .and_then(|p| p.get("definition"))
        .filter(|v| !v.is_null())
        .cloned();
    let ref_id = params
        .and_then(|p| p.get("ref"))
        .filter(|v| !v.is_null())
        .cloned();

    Ok(json!({
        "node_id": node_id,
        "role": role,
        "emits": emits,
        "embedded_definition": embedded,
        "ref_id": ref_id,
        "step_start_event": {
            "type": "step_start",
            "node_id": node_id,
            "role": role,
            "name": name,
            "emits": emits,
            "isolation": "isolated",
            "subflow": true,
        },
    }))
}

pub fn subflow_finalize(
    node_id: &Value,
    role: &str,
    emits: &Value,
    context: &str,
    raw_result: &Value,
    raw_type_name: Option<&str>,
) -> Value {
    let result_val = if raw_result.is_object() {
        raw_result.clone()
    } else {
        let tname = raw_type_name.unwrap_or("unknown");
        json!({
            "ok": false,
            "status": "failed",
            "final": "",
            "error": format!("invalid child executor result: expected a mapping, got {tname}"),
        })
    };
    let verifier_roles: Vec<String> = VERIFIER_ROLES.iter().map(|s| (*s).to_string()).collect();
    let output = subflow_deliverable(&result_val, &verifier_roles);
    let status = result_val
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("completed")
        .to_string();
    let error = match result_val.get("error") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let aborted = status == "aborted";
    let child_outcome = outcome_from_result(&result_val, "");
    let activity = trace_activity_snapshot(&json!(0), &json!(0), &Value::Null);
    let mut ev = Map::new();
    ev.insert("type".into(), json!("step_complete"));
    ev.insert("node_id".into(), node_id.clone());
    ev.insert("role".into(), json!(role));
    ev.insert("status".into(), json!(status));
    ev.insert("preview".into(), json!(event_preview(&json!(output))));
    ev.insert("output".into(), json!(output));
    ev.insert("emits".into(), emits.clone());
    ev.insert("subflow".into(), json!(true));
    if let Some(act_obj) = activity.as_object() {
        for (k, v) in act_obj {
            ev.insert(k.clone(), v.clone());
        }
    }
    let next_context = append_role_context(context, role, &output);
    let node_id_repr = match node_id {
        Value::String(s) => py_repr_str(s),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    };
    let fail_message = if status == "failed" {
        let detail = if error.is_empty() {
            "no detail"
        } else {
            error.as_str()
        };
        Some(format!("isolated subflow {node_id_repr} failed: {detail}"))
    } else {
        None
    };

    json!({
        "output": output,
        "status": status,
        "error": error,
        "aborted": aborted,
        "outcome_category": child_outcome.category,
        "stop_reason": child_outcome.stop_reason,
        "runtime_error": child_outcome.runtime_error(),
        "step_complete_event": Value::Object(ev),
        "next_context": next_context,
        "fail_message": fail_message,
    })
}

// ── Execution runtime helpers (execution_runtime) ────────────────────

pub fn execution_start_plan(
    definition: &Value,
    nodes: &Map<String, Value>,
    start_id: &str,
    initial_context: &str,
) -> Value {
    let context = nodes.get(start_id).map_or(initial_context, |start| {
        tofu_contracts::orchestration_parallel_control::start_context(initial_context, start)
    });
    let name = definition.get("name").cloned().unwrap_or(Value::Null);
    json!({
        "context": context,
        "flow_start_event": {
            "type": "flow_start",
            "name": name,
            "nodes": nodes.len(),
        },
    })
}

pub fn execution_finish_plan(
    terminal_wire: &Value,
    agents_run: i64,
    elapsed: f64,
    final_output: &str,
    error: &Value,
) -> Value {
    let ok = terminal_wire
        .get("ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let engine_status = terminal_wire
        .get("engine_status")
        .and_then(Value::as_str)
        .unwrap_or("failed");
    let stop_reason = terminal_wire
        .get("stop_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let lifecycle_status = terminal_wire
        .get("lifecycle_status")
        .and_then(Value::as_str)
        .unwrap_or("error");
    let category = terminal_wire
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("failure");
    let finish_reason = terminal_wire
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("error");

    let flow_complete_event = json!({
        "type": "flow_complete",
        "status": engine_status,
        "agents_run": agents_run,
        "elapsed": py_round_1(elapsed),
        "ok": ok,
        "stop_reason": stop_reason,
        "lifecycle_status": lifecycle_status,
        "outcome_category": category,
        "finish_reason": finish_reason,
        "outcome": terminal_wire,
    });
    let result_base = json!({
        "ok": ok,
        "status": engine_status,
        "stop_reason": stop_reason,
        "outcome": terminal_wire,
        "final": final_output,
        "agents_run": agents_run,
        "error": error,
    });
    json!({
        "flow_complete_event": flow_complete_event,
        "result_base": result_base,
    })
}

#[derive(Debug, PartialEq)]
pub enum ControlFlowRunError {
    InvalidDefinition(Value),
    RequiresResidentExecutor,
}

/// Canonical definition, terminal result, and lifecycle events from a linear
/// control graph. A durable caller opens its journal with this definition and
/// the original input before publishing the lifecycle events.
#[derive(Debug)]
pub struct ControlFlowRun {
    pub definition: Value,
    pub inspection: Value,
    pub result: Value,
    pub events: [Value; 2],
    pub control_events: Vec<Value>,
}

struct LinearFlow {
    started: Instant,
    definition: Value,
    inspection: Value,
    context: String,
    start_event: Value,
    role_nodes: Vec<Value>,
    branch_events: Vec<Value>,
    human_gate: Option<(String, usize)>,
}

fn prepare_linear_flow(
    definition: &Value,
    input: &str,
    admit_role: bool,
    admit_branch: bool,
    admit_human: bool,
) -> Result<LinearFlow, ControlFlowRunError> {
    use ControlFlowRunError::RequiresResidentExecutor;

    let (canonical, inspection) = prepare_definition(definition, false);
    let Some(definition) = canonical else {
        return Err(ControlFlowRunError::InvalidDefinition(inspection));
    };
    let expanded =
        expand_subflows(&definition, &Map::new(), 0).map_err(|_| RequiresResidentExecutor)?;
    let expanded_nodes = expanded["nodes"]
        .as_array()
        .ok_or(RequiresResidentExecutor)?;
    if expanded_nodes.iter().any(|node| node["type"] == "subflow") {
        return Err(RequiresResidentExecutor);
    }
    let nodes: Map<String, Value> = expanded_nodes
        .iter()
        .filter_map(|node| Some((node["id"].as_str()?.to_owned(), node.clone())))
        .collect();
    if nodes.len() != expanded_nodes.len() {
        return Err(RequiresResidentExecutor);
    }
    let edges = expanded["edges"].as_array().map_or(&[][..], Vec::as_slice);
    if !admit_branch && edges.len() != nodes.len().saturating_sub(1) {
        return Err(RequiresResidentExecutor);
    }
    let graph = GraphNavigator::from_edges(nodes, edges);
    let start_id = graph.find_start().map_err(|_| RequiresResidentExecutor)?;
    let started = Instant::now();
    let start = execution_start_plan(&definition, &graph.nodes, &start_id, input);
    let mut node_id = start_id.as_str();
    let mut visited = 0;
    let mut role_nodes = Vec::new();
    let mut branch_events = Vec::new();
    let mut human_gate = None;
    loop {
        let step = walk_step(
            &graph.nodes,
            &graph.fwd,
            Some(node_id),
            None,
            visited,
            graph.nodes.len(),
        )
        .map_err(|_| RequiresResidentExecutor)?;
        visited += 1;
        let successors = graph.fwd[node_id].as_array().map_or(0, Vec::len);
        let classifier = &graph.nodes[node_id]["params"]["classifier"];
        match (step["type"].as_str(), step["kind"].as_str(), successors) {
            (Some("control"), Some("start"), 1) if visited == 1 => {}
            (Some("control"), Some("barrier"), 1) if visited > 1 => {}
            (Some("control"), Some("stop"), 0)
                if !branch_events.is_empty() || visited == graph.nodes.len() =>
            {
                break
            }
            (Some("control"), Some("branch"), count)
                if admit_branch
                    && count > 0
                    && (count == 1 || classifier.is_null() || classifier == "") =>
            {
                let chosen = step["next"].as_str().ok_or(RequiresResidentExecutor)?;
                branch_events.push(
                    tofu_contracts::orchestration_role_chain::first_edge_branch_event(
                        node_id, chosen, count,
                    ),
                );
            }
            (Some("role"), Some(""), 1) if admit_role => {
                role_nodes.push(graph.nodes[node_id].clone());
            }
            (Some("control"), Some("human"), 1) if admit_human && human_gate.is_none() => {
                human_gate = Some((node_id.to_owned(), branch_events.len()));
            }
            _ => return Err(RequiresResidentExecutor),
        }
        node_id = step["next"]
            .as_str()
            .and_then(|next| graph.nodes.get(next))
            .and_then(|node| node["id"].as_str())
            .ok_or(RequiresResidentExecutor)?;
    }

    Ok(LinearFlow {
        started,
        definition,
        inspection,
        context: start["context"].as_str().unwrap_or_default().to_owned(),
        start_event: start["flow_start_event"].clone(),
        role_nodes,
        branch_events,
        human_gate,
    })
}

/// The only gate of a deterministic graph, at its original input context.
pub struct HumanGateFlow {
    pub node: Value,
    pub context: String,
    definition: Value,
    inspection: Value,
    start_event: Value,
    before_gate: Vec<Value>,
    after_gate: Vec<Value>,
}

pub struct HumanGateOpening {
    pub definition: Value,
    pub inspection: Value,
    pub events: Vec<Value>,
    pub first_edge_branch: bool,
}

impl HumanGateFlow {
    pub fn opening_event_count(&self) -> usize {
        5 + self.before_gate.len()
    }

    pub fn before_gate(&self) -> &[Value] {
        &self.before_gate
    }

    pub fn after_gate(&self) -> &[Value] {
        &self.after_gate
    }

    pub fn has_branches(&self) -> bool {
        !self.before_gate.is_empty() || !self.after_gate.is_empty()
    }

    pub fn effect_identity(&self) -> (String, String) {
        let id = self.node["id"].as_str().unwrap_or_default();
        let key = crate::journal::format_identity("root", "human", id, 0, 1);
        (key, fingerprint(&json!([self.node, self.context])))
    }

    pub fn open(
        mut self,
        run_id: &str,
        input: &str,
        now_seconds: f64,
    ) -> Result<HumanGateOpening, ControlFlowRunError> {
        use crate::recovery_runtime::{build_begin_events, build_human_request};
        use ControlFlowRunError::RequiresResidentExecutor;

        let definition = crate::graph::project_definition_layout(&self.definition);
        let nodes = definition["nodes"]
            .as_array()
            .ok_or(RequiresResidentExecutor)?;
        self.node = nodes
            .iter()
            .find(|node| node["id"] == self.node["id"])
            .cloned()
            .ok_or(RequiresResidentExecutor)?;
        let (key, digest) = self.effect_identity();
        let opening = build_begin_events(&definition, input, &Map::new(), "", false, None);
        let request = build_human_request(
            run_id,
            &key,
            &self.node,
            &self.context,
            &digest,
            now_seconds,
        );
        let entered =
            json!({"type":"execution_effect_started","kind":"human","key":key,"input_hash":digest});
        let first_edge_branch = self.has_branches();
        Ok(HumanGateOpening {
            definition,
            inspection: self.inspection,
            events: [opening[0].clone(), opening[1].clone(), self.start_event]
                .into_iter()
                .chain(self.before_gate)
                .chain([entered, request])
                .collect(),
            first_edge_branch,
        })
    }
}

pub fn prepare_human_gate_continuation(
    definition: &Value,
    input: &str,
) -> Result<HumanGateFlow, ControlFlowRunError> {
    use ControlFlowRunError::RequiresResidentExecutor;
    let original_nodes = definition["nodes"]
        .as_array()
        .ok_or(RequiresResidentExecutor)?;
    if original_nodes.iter().any(|node| node["type"] == "subflow") {
        return Err(RequiresResidentExecutor);
    }
    let mut plan = prepare_linear_flow(definition, input, false, true, true)?;
    let Some((id, branch_split)) = plan.human_gate else {
        return Err(RequiresResidentExecutor);
    };
    let node = original_nodes
        .iter()
        .find(|node| node["id"] == id)
        .ok_or(RequiresResidentExecutor)?;
    if !matches!(
        resolve_node_runtime_param(node, "mode").as_str(),
        Some("approve" | "input")
    ) {
        return Err(RequiresResidentExecutor);
    }
    Ok(HumanGateFlow {
        node: node.clone(),
        context: plan.context,
        definition: plan.definition,
        inspection: plan.inspection,
        start_event: plan.start_event,
        after_gate: plan.branch_events.split_off(branch_split),
        before_gate: plan.branch_events,
    })
}

/// Execution inputs for one owner-routed, tool-free model role. The caller
/// supplies the shared invocation owner and publishes its actual outcome.
#[derive(Debug)]
pub struct TextRoleFlow {
    pub definition: Value,
    pub inspection: Value,
    pub node: Value,
    pub model_route: Value,
    pub objective: String,
    pub input_context: String,
    pub start_event: Value,
}

impl TextRoleFlow {
    /// Assemble the ordinary fresh child invocation from the exact graph input.
    pub fn messages(&self) -> Vec<Value> {
        text_role_messages(&self.node, &self.objective, &self.input_context)
    }
}

fn agent_roles(vu_role_prompt: &str) -> Map<String, Value> {
    let mut roles = Map::new();
    roles.insert(
        "researcher".to_owned(),
        json!({
            "when_to_use": "Open-ended research questions and information gathering — web searches, doc lookups, comparing libraries, surveying APIs. Choose this role when the answer requires reading multiple web pages or external sources.",
            "system_prompt_suffix": "You are a research specialist. Focus on gathering, verifying, and synthesizing information from available sources. Use web_search and fetch_url tools effectively. Cite sources and highlight confidence levels.",
            "tools_hint": ["web_search", "fetch_url", "browser_research_page", "browser_read_page", "browser_list_tabs"],
            "model_hint": "standard"
        }),
    );
    roles.insert(
        "coder".to_owned(),
        json!({
            "when_to_use": "Multi-file code investigations or modifications — find usages of X, audit a refactor, write a unit test, run a command and report. Use coder when the task touches code in the project.",
            "system_prompt_suffix": "You are a coding specialist. Focus on reading, writing, and modifying code. Use project tools (read_files, write_file, search_files, run_command, edit_file) effectively. Follow existing code conventions. Test your changes.",
            "tools_hint": ["read_files", "write_file", "edit_file", "search_files", "find_files", "run_command", "poll", "kill"],
            "model_hint": "heavy"
        }),
    );
    roles.insert(
        "analyst".to_owned(),
        json!({
            "when_to_use": "Quantitative analysis of data already on disk — log parsing, metric extraction, finding patterns in CSV / JSON / structured output. Choose this when the answer is numbers / tables.",
            "system_prompt_suffix": "You are a data analysis specialist. Focus on understanding data, finding patterns, and providing clear insights. When given data, provide quantitative analysis with numbers. Summarize findings concisely with key takeaways.",
            "tools_hint": ["read_files", "search_files", "run_command", "poll", "kill"],
            "model_hint": "standard"
        }),
    );
    roles.insert(
        "browser".to_owned(),
        json!({
            "when_to_use": "Tasks that require interacting with already-open browser tabs — click buttons, fill forms, scrape JS-rendered pages, take screenshots, or download a visible page asset into server staging. Use this when web_search / fetch_url cannot reach the content because it needs interaction.",
            "system_prompt_suffix": "You are a browser automation specialist. Use browser tools to navigate, read, click, and extract information from web pages. The concrete browser tools available vary by the current client and permission scope: use only tools present in this run's tool schemas, and report a missing capability instead of emulating it with shell commands.",
            "tools_hint": [
                "browser_list_tabs", "browser_read_page", "browser_research_page",
                "browser_devtools", "browser_execute_js", "browser_screenshot",
                "browser_click", "browser_type", "browser_press_key",
                "browser_check", "browser_select_option", "browser_menu_click",
                "browser_fill_form", "browser_navigate", "browser_close_tab",
                "browser_preview_page", "browser_download_url_to_server", "fetch_url"
            ],
            "model_hint": "standard"
        }),
    );
    roles.insert(
        "reviewer".to_owned(),
        json!({
            "when_to_use": "Get a fresh, independent read on code or design — security review, bug hunting, code-style audit. Choose this for \"second opinion\" tasks where you want eyes that have not seen your analysis. Outputs a concrete punch list.",
            "system_prompt_suffix": "You are a code/content reviewer. Carefully analyze the given code or content for bugs, style issues, security concerns, and improvement opportunities. Be specific and actionable.",
            "tools_hint": ["read_files", "search_files", "find_files", "run_command", "poll", "kill"],
            "model_hint": "heavy"
        }),
    );
    roles.insert(
        "writer".to_owned(),
        json!({
            "when_to_use": "Compose a long-form document — release notes, README sections, design docs, migration guides — from raw inputs you already have. Choose this when the task is mostly prose generation.",
            "system_prompt_suffix": "You are a technical writer. Focus on creating clear, well-structured documentation, summaries, and explanations. Use markdown formatting. Be concise but comprehensive.",
            "tools_hint": ["read_files", "write_file", "search_files"],
            "model_hint": "light"
        }),
    );
    roles.insert(
        "general".to_owned(),
        json!({
            "when_to_use": "Mixed / unclear tasks where no single specialist role fits — a sub-task that needs a couple of different tool families together. Default fallback when in doubt.",
            "system_prompt_suffix": "You are a versatile assistant. Accomplish the given task using whatever tools and approaches are most appropriate.",
            "tools_hint": [],
            "model_hint": "standard"
        }),
    );
    roles.insert(
        "planner".to_owned(),
        json!({
            "when_to_use": "Flow planning step — rewrite the user request into a structured brief + checklist + acceptance criteria for the worker.",
            "system_prompt_suffix": "You are the PLANNER. Rewrite the request into a structured brief with a Goal, a concrete Checklist of steps, and Acceptance Criteria. Produce a plan the worker can execute directly; do not do the work yourself.",
            "tools_hint": [],
            "model_hint": "heavy"
        }),
    );
    roles.insert(
        "worker".to_owned(),
        json!({
            "when_to_use": "Flow execution step — carry out the planner's checklist with full tools, accumulating progress across loop iterations.",
            "system_prompt_suffix": "You are the WORKER. Execute the plan against the checklist. Your FIRST tool call MUST be state-changing — act, do not merely analyze. Address any reviewer feedback directly and build on your previous attempt rather than restarting.",
            "tools_hint": [],
            "model_hint": "heavy"
        }),
    );
    roles.insert(
        "critic".to_owned(),
        json!({
            "when_to_use": "Flow review step — verify the worker output against the checklist and emit a structured verdict.",
            "system_prompt_suffix": "You are the CRITIC. Review the worker output against the plan's checklist and acceptance criteria. Mark each item ✅ or ❌. End with exactly one verdict tag: [VERDICT: STOP] when all criteria are met, [VERDICT: CONTINUE_WORKER] when the worker must keep going, or [PLAN_DEFECT: <reason>] + [VERDICT: CONTINUE_PLANNER] only for a genuine structural plan flaw (not worker execution).",
            "tools_hint": ["read_files", "search_files", "find_files", "run_command", "poll", "kill"],
            "model_hint": "heavy"
        }),
    );
    roles.insert(
        "virtual_user".to_owned(),
        json!({
            "when_to_use": "Autopilot step — a synthetic user that auto-replies at every natural stop to keep a task progressing without a real human, until the assistant has clearly finished.",
            "system_prompt_suffix": vu_role_prompt,
            "tools_hint": [],
            "model_hint": "standard"
        }),
    );
    roles
}

fn text_role_messages(node: &Value, objective: &str, input_context: &str) -> Vec<Value> {
    use tofu_tasks::external_runtime::{
        build_child_objective_content, build_child_worker_policy_text,
    };

    let roles = agent_roles("");
    let role = node["role"].as_str().unwrap_or("general");
    let suffix = roles
        .get(role)
        .or_else(|| roles.get("general"))
        .and_then(|role| role["system_prompt_suffix"].as_str())
        .unwrap_or_default();
    vec![
        json!({"role":"system","content":build_child_worker_policy_text(suffix, "")}),
        json!({"role":"user","content":build_child_objective_content(objective, input_context, "")}),
    ]
}

#[derive(Debug)]
struct PreparedTextRole {
    node: Value,
    model_route: Value,
    objective: String,
}

/// A linear sequence of fresh tool-free roles in graph order. The caller owns
/// durable step receipts and provides the settled prefix when preparing a role.
#[derive(Debug)]
pub struct TextRoleChain {
    pub definition: Value,
    pub inspection: Value,
    pub start_event: Value,
    context: String,
    roles: Vec<PreparedTextRole>,
    has_branches: bool,
}

/// One model invocation prepared from the committed predecessor outputs.
#[derive(Debug)]
pub struct TextRoleStep<'a> {
    pub node: &'a Value,
    pub model_route: &'a Value,
    pub objective: &'a str,
    pub input_context: String,
}

impl TextRoleStep<'_> {
    pub fn messages(&self) -> Vec<Value> {
        text_role_messages(self.node, self.objective, &self.input_context)
    }
}

impl TextRoleChain {
    pub fn has_branches(&self) -> bool {
        self.has_branches
    }

    pub fn node_ids(&self) -> impl ExactSizeIterator<Item = &str> {
        self.roles
            .iter()
            .map(|role| role.node["id"].as_str().expect("prepared role node ID"))
    }

    pub fn context_after(&self, settled: &[(&str, &str)]) -> Option<String> {
        if settled.len() > self.roles.len() {
            return None;
        }
        let mut context = self.context.clone();
        for (role, (id, output)) in self.roles.iter().zip(settled) {
            if role.node["id"] != *id {
                return None;
            }
            context = append_role_context(&context, role.node["role"].as_str()?, output);
        }
        Some(context)
    }

    /// Role outputs must be the exact settled prefix. A replacement can
    /// reconstruct the same next input from the persisted graph journal.
    pub fn next_step(&self, settled: &[(&str, &str)]) -> Option<TextRoleStep<'_>> {
        use crate::io_plane::{compose_inputs, publish_outputs_map};

        let next = self.roles.get(settled.len())?;
        let mut outputs = Map::new();
        let context = self.context_after(settled)?;
        for (role, (_, output)) in self.roles.iter().zip(settled) {
            let (node_id, values) = publish_outputs_map(&role.node, output, &[], 0)?;
            outputs.insert(node_id, Value::Object(values));
        }
        let input_context = compose_inputs(&next.node, &outputs, &self.context).unwrap_or(context);
        Some(TextRoleStep {
            node: &next.node,
            model_route: &next.model_route,
            objective: &next.objective,
            input_context,
        })
    }
}

/// Build the bounded role trace with a stable timestamp for cursor replay.
pub fn text_role_trace(
    node: &Value,
    brief: &str,
    input_context: &str,
    output: &str,
    status: &str,
    error: &str,
    elapsed: f64,
    finished_ms: i64,
) -> Value {
    use crate::events::{
        build_trace_entry, TRACE_ERROR_CHARS, TRACE_INPUT_CHARS, TRACE_OUTPUT_CHARS,
    };
    let timestamp = chrono::DateTime::from_timestamp_millis(finished_ms)
        .map(|time| time.format("%Y-%m-%dT%H:%M:%S").to_string())
        .unwrap_or_default();
    build_trace_entry(
        0,
        node,
        0,
        brief,
        input_context,
        output,
        status,
        error,
        elapsed,
        "assistant",
        "fresh",
        &json!(0),
        &json!(0),
        &json!([]),
        false,
        "",
        TRACE_INPUT_CHARS,
        TRACE_OUTPUT_CHARS,
        TRACE_ERROR_CHARS,
        Some(&timestamp),
    )
}

pub fn plan_text_role_flow(
    definition: &Value,
    input: &str,
) -> Result<TextRoleFlow, ControlFlowRunError> {
    use ControlFlowRunError::RequiresResidentExecutor;

    let plan = prepare_linear_flow(definition, input, true, false, false)?;
    let [node] = plan.role_nodes.as_slice() else {
        return Err(RequiresResidentExecutor);
    };
    if contains_subflow(&plan.definition) {
        return Err(RequiresResidentExecutor);
    }
    let PreparedTextRole {
        node,
        model_route,
        objective,
    } = prepare_text_role(node.clone(), |tools| tools == &json!([]))?;
    let input_context =
        crate::io_plane::compose_inputs(&node, &Map::new(), &plan.context).unwrap_or(plan.context);
    Ok(TextRoleFlow {
        definition: plan.definition,
        inspection: plan.inspection,
        node,
        model_route,
        objective,
        input_context,
        start_event: plan.start_event,
    })
}

fn contains_subflow(definition: &Value) -> bool {
    definition["nodes"]
        .as_array()
        .is_some_and(|nodes| nodes.iter().any(|node| node["type"] == "subflow"))
}

pub fn plan_text_role_chain(
    definition: &Value,
    input: &str,
) -> Result<TextRoleChain, ControlFlowRunError> {
    plan_text_roles(definition, input, true, |tools| tools == &json!([]))
}

pub fn plan_text_role_chain_with_tools(
    definition: &Value,
    input: &str,
    admit_branch: bool,
    authorize_tools: impl Fn(&Value) -> bool,
) -> Result<TextRoleChain, ControlFlowRunError> {
    plan_text_roles(definition, input, admit_branch, authorize_tools)
}

fn plan_text_roles(
    definition: &Value,
    input: &str,
    admit_branch: bool,
    authorize_tools: impl Fn(&Value) -> bool,
) -> Result<TextRoleChain, ControlFlowRunError> {
    use crate::io_plane::{node_output_names, parse_io_ref, IO_START_REF};
    use ControlFlowRunError::RequiresResidentExecutor;

    let plan = prepare_linear_flow(definition, input, true, admit_branch, false)?;
    if plan.role_nodes.is_empty() || contains_subflow(&plan.definition) {
        return Err(RequiresResidentExecutor);
    }
    let mut prior_ports = BTreeMap::<String, Vec<String>>::new();
    let mut roles = Vec::new();
    for node in plan.role_nodes {
        let io = &node["params"]["io"];
        let ports_are_text = |side: &str| {
            io[side]
                .as_array()
                .is_none_or(|ports| ports.iter().all(|port| port["type"] == "text"))
        };
        if !ports_are_text("inputs") || !ports_are_text("outputs") {
            return Err(RequiresResidentExecutor);
        }
        for port in io["inputs"].as_array().into_iter().flatten() {
            let (source, output) = parse_io_ref(&port["from"]);
            if source != IO_START_REF
                && !prior_ports
                    .get(&source)
                    .is_some_and(|names| output.as_ref().is_none_or(|name| names.contains(name)))
            {
                return Err(RequiresResidentExecutor);
            }
        }
        let node_id = node["id"].as_str().ok_or(RequiresResidentExecutor)?;
        prior_ports.insert(node_id.to_owned(), node_output_names(&node));
        roles.push(prepare_text_role(node, &authorize_tools)?);
    }
    Ok(TextRoleChain {
        definition: plan.definition,
        inspection: plan.inspection,
        start_event: plan.start_event,
        context: plan.context,
        roles,
        has_branches: !plan.branch_events.is_empty(),
    })
}

fn prepare_text_role(
    node: Value,
    authorize_tools: impl Fn(&Value) -> bool,
) -> Result<PreparedTextRole, ControlFlowRunError> {
    use crate::runner_policy::{plan_model_route, validate_allowed_tools};
    use crate::specs::KNOWN_ROLES;
    use crate::validation::render_role_brief;
    use ControlFlowRunError::RequiresResidentExecutor;

    let role = node["role"].as_str().ok_or(RequiresResidentExecutor)?;
    let role_start = role_step_start(&node);
    if !KNOWN_ROLES.contains(&role)
        || role_start["verifier"] == true
        || role_start["shared"] == true
        || role_start["emits"] == "user"
        || !validate_allowed_tools(&node).is_ok_and(|tools| authorize_tools(&tools))
    {
        return Err(RequiresResidentExecutor);
    }
    // The exact model must be authored. Unresolved tier selection needs the
    // owner-bound resolver used by the multi-role executor.
    let planned_route = plan_model_route(&node, "", "role_tier", "", None, None, None, None)
        .map_err(|_| RequiresResidentExecutor)?;
    let model_route = planned_route["route"].clone();
    if planned_route["resolved"] != true || model_route["resolved_model"].as_str().is_none() {
        return Err(RequiresResidentExecutor);
    }
    let brief = render_role_brief(&node);
    let objective = if brief.is_empty() {
        node["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .unwrap_or("Execute this step.")
            .to_owned()
    } else {
        brief
    };
    Ok(PreparedTextRole {
        node,
        model_route,
        objective,
    })
}

/// Execute a linear graph with one explicit start and stop, including inline
/// children that expand to the same control nodes. Keep the original canonical
/// definition for durable replay.
pub fn execute_control_flow(
    definition: &Value,
    input: &str,
) -> Result<ControlFlowRun, ControlFlowRunError> {
    run_control_flow(definition, input, false)
}

/// Start deterministic branches through the existing first-edge graph walk.
/// The linear recovery entry continues to use its existing journal contract.
pub fn start_control_flow(
    definition: &Value,
    input: &str,
) -> Result<ControlFlowRun, ControlFlowRunError> {
    let has_control = |kind: &str| {
        definition["nodes"].as_array().is_some_and(|nodes| {
            nodes
                .iter()
                .any(|node| node["type"] == "control" && node["kind"] == kind)
        })
    };
    let has_loop = has_control("loop");
    if has_control("parallel") {
        return if has_loop {
            start_passive_loop(definition, input)
        } else {
            start_parallel_control_flow(definition, input)
        };
    }
    match run_control_flow(definition, input, true) {
        Err(ControlFlowRunError::RequiresResidentExecutor) if has_loop => {
            start_passive_loop(definition, input)
        }
        result => result,
    }
}

fn start_passive_loop(
    definition: &Value,
    input: &str,
) -> Result<ControlFlowRun, ControlFlowRunError> {
    use crate::loop_engine::{
        evaluate_iteration, finalize_exit_reason, init_loop_state, BUDGET_POLICY_BOUNDED,
        DEFAULT_EXECUTOR_MAX_ITERATIONS,
    };
    use tofu_contracts::orchestration_passive_loop::{plan, MAX_ITERATIONS_REASON};
    use ControlFlowRunError::RequiresResidentExecutor;

    let started = Instant::now();
    let (definition, inspection) = prepare_definition(definition, false);
    let Some(definition) = definition else {
        return Err(ControlFlowRunError::InvalidDefinition(inspection));
    };
    let proof = plan(definition.as_object().ok_or(RequiresResidentExecutor)?)
        .ok_or(RequiresResidentExecutor)?;
    let nodes = definition["nodes"]
        .as_array()
        .ok_or(RequiresResidentExecutor)?
        .iter()
        .filter_map(|node| Some((node["id"].as_str()?.to_owned(), node.clone())))
        .collect();
    let graph = GraphNavigator::from_edges(
        nodes,
        definition["edges"]
            .as_array()
            .ok_or(RequiresResidentExecutor)?,
    );
    let (body, exit) = graph.loop_parts(proof.loop_id);
    if body.as_deref() != Some(proof.body_id) || exit.as_deref() != Some(proof.exit_id) {
        return Err(RequiresResidentExecutor);
    }
    let start = execution_start_plan(&definition, &graph.nodes, proof.start_id, input);
    let entry_end = proof
        .entry_fork
        .as_ref()
        .map_or(proof.loop_id, |fork| fork.fork_id);
    walk_passive_segment(&graph, proof.start_id, entry_end, None)?;
    let initial_context = start["context"].as_str().unwrap_or_default();
    let mut events = Vec::new();
    let entry_context = proof
        .entry_fork
        .as_ref()
        .map(|fork| walk_passive_fork(&graph, fork, proof.loop_id, initial_context, &mut events))
        .transpose()?;
    let mut context = entry_context.unwrap_or_else(|| initial_context.to_owned());
    if !proof.body_context_fits(&context) {
        return Err(RequiresResidentExecutor);
    }
    let init = init_loop_state(
        proof.loop_id,
        None,
        DEFAULT_EXECUTOR_MAX_ITERATIONS,
        proof.iterations,
        BUDGET_POLICY_BOUNDED,
    )
    .map_err(|_| RequiresResidentExecutor)?;
    let mut state = init["state"].clone();
    events.push(init["start_event"].clone());
    for iteration in 1..=proof.iterations {
        state["iteration"] = json!(iteration);
        state["completed_iterations"] = json!(iteration);
        events.push(json!({
            "type":"loop_iteration","node_id":proof.loop_id,"iteration":iteration,"max":state["cap"],
        }));
        if let Some(fork) = &proof.body_fork {
            walk_passive_segment(&graph, proof.body_id, fork.fork_id, None)?;
            context = walk_passive_fork(&graph, fork, proof.loop_id, &context, &mut events)?;
        } else {
            events.extend(walk_passive_segment(
                &graph,
                proof.body_id,
                proof.loop_id,
                proof.branch.as_ref(),
            )?);
        }
        // Passive controls produce no verification evidence.
        let step = evaluate_iteration(&state, "", "", None, None, None, None, 0, 0, false, 0)
            .map_err(|_| RequiresResidentExecutor)?;
        if step["action"] != "continue" {
            return Err(RequiresResidentExecutor);
        }
        state = step["state"].clone();
    }
    let reason = finalize_exit_reason(&state);
    if reason != MAX_ITERATIONS_REASON {
        return Err(RequiresResidentExecutor);
    }
    let exit_end = proof
        .exit_fork
        .as_ref()
        .map_or(proof.stop_id, |fork| fork.fork_id);
    walk_passive_segment(&graph, proof.exit_id, exit_end, None)?;
    let merged = proof
        .exit_fork
        .as_ref()
        .map(|fork| walk_passive_fork(&graph, fork, proof.stop_id, &context, &mut events))
        .transpose()?;
    let receipt = json!({
        "node_id":proof.loop_id,"reason":reason,"iterations":state["completed_iterations"],
    });
    Ok(finish_control_flow(
        definition,
        inspection,
        start["flow_start_event"].clone(),
        merged.as_deref().unwrap_or(&context),
        started,
        events,
        &[receipt],
    ))
}

fn walk_passive_fork(
    graph: &GraphNavigator,
    fork: &tofu_contracts::orchestration_parallel_control::PassiveFork<'_>,
    end: &str,
    context: &str,
    events: &mut Vec<Value>,
) -> Result<String, ControlFlowRunError> {
    verify_parallel_join(graph, fork, end)?;
    for entry in &fork.branches {
        walk_passive_segment(graph, entry, fork.join_id, None)?;
    }
    walk_passive_segment(graph, fork.join_id, end, None)?;
    events.push(fork.event());
    Ok(fork.merge_context(context))
}

fn verify_parallel_join(
    graph: &GraphNavigator,
    fork: &tofu_contracts::orchestration_parallel_control::PassiveFork<'_>,
    end: &str,
) -> Result<(), ControlFlowRunError> {
    let branches: Vec<String> = fork.branches.iter().map(|id| (*id).to_owned()).collect();
    if graph
        .find_common_barrier_before(&branches, Some(end))
        .as_deref()
        != Some(fork.join_id)
    {
        return Err(ControlFlowRunError::RequiresResidentExecutor);
    }
    Ok(())
}

fn walk_nested_passive_fork(
    graph: &GraphNavigator,
    stage: &tofu_contracts::orchestration_parallel_control::PassiveForkStage<'_>,
    context: &str,
    events: &mut Vec<Value>,
) -> Result<String, ControlFlowRunError> {
    use std::borrow::Cow;

    let fork = &stage.fork;
    verify_parallel_join(graph, fork, stage.boundary)?;
    events.push(fork.event());
    let mut nested = stage.nested.iter().peekable();
    let mut outputs = Vec::with_capacity(fork.branches.len());
    for &arm in &fork.branches {
        if let Some(inner) = nested.next_if(|inner| inner.arm_id == arm) {
            let first = inner
                .forks
                .first()
                .ok_or(ControlFlowRunError::RequiresResidentExecutor)?;
            walk_passive_segment(graph, arm, first.fork_id, None)?;
            let boundaries = inner
                .forks
                .iter()
                .skip(1)
                .map(|next| next.fork_id)
                .chain(std::iter::once(fork.join_id));
            let mut arm_context = Cow::Borrowed(context);
            for (inner_fork, boundary) in inner.forks.iter().zip(boundaries) {
                arm_context = Cow::Owned(walk_passive_fork(
                    graph,
                    inner_fork,
                    boundary,
                    &arm_context,
                    events,
                )?);
            }
            outputs.push(arm_context);
        } else {
            walk_passive_segment(graph, arm, fork.join_id, None)?;
            outputs.push(Cow::Borrowed(context));
        }
    }
    if nested.next().is_some() {
        return Err(ControlFlowRunError::RequiresResidentExecutor);
    }
    walk_passive_segment(graph, fork.join_id, stage.boundary, None)?;
    Ok(
        tofu_contracts::orchestration_parallel_control::merge_outputs(
            context,
            outputs.iter().map(|output| output.as_ref()),
        ),
    )
}

fn walk_passive_segment<'a>(
    graph: &'a GraphNavigator,
    node: &'a str,
    stop: &str,
    branch: Option<&tofu_contracts::orchestration_passive_loop::PassiveBranch<'_>>,
) -> Result<Option<Value>, ControlFlowRunError> {
    use ControlFlowRunError::RequiresResidentExecutor;

    let mut node = node;
    let mut guard = 0;
    let mut branch_event = None;
    while node != stop {
        let step = walk_step(
            &graph.nodes,
            &graph.fwd,
            Some(node),
            Some(stop),
            guard,
            graph.nodes.len(),
        )
        .map_err(|_| RequiresResidentExecutor)?;
        match step["action"].as_str() {
            Some("advance") => {}
            Some("branch") => {
                let pick = branch
                    .filter(|pick| {
                        pick.node_id == node
                            && step["next"] == pick.chosen
                            && graph.fwd[node]
                                .as_array()
                                .is_some_and(|edges| edges.len() == pick.options)
                    })
                    .ok_or(RequiresResidentExecutor)?;
                branch_event = Some(pick.event());
            }
            _ => return Err(RequiresResidentExecutor),
        }
        node = step["next"]
            .as_str()
            .and_then(|next| graph.nodes.get_key_value(next))
            .map(|(id, _)| id.as_str())
            .ok_or(RequiresResidentExecutor)?;
        guard += 1;
    }
    if branch_event.is_some() != branch.is_some() {
        return Err(RequiresResidentExecutor);
    }
    Ok(branch_event)
}

fn start_parallel_control_flow(
    definition: &Value,
    input: &str,
) -> Result<ControlFlowRun, ControlFlowRunError> {
    use tofu_contracts::orchestration_parallel_control;
    use ControlFlowRunError::RequiresResidentExecutor;

    let started = Instant::now();
    let (definition, inspection) = prepare_definition(definition, false);
    let Some(definition) = definition else {
        return Err(ControlFlowRunError::InvalidDefinition(inspection));
    };
    let proof = orchestration_parallel_control::plan(
        definition.as_object().ok_or(RequiresResidentExecutor)?,
    )
    .ok_or(RequiresResidentExecutor)?;
    let nodes = definition["nodes"]
        .as_array()
        .ok_or(RequiresResidentExecutor)?
        .iter()
        .filter_map(|node| Some((node["id"].as_str()?.to_owned(), node.clone())))
        .collect();
    let graph = GraphNavigator::from_edges(
        nodes,
        definition["edges"]
            .as_array()
            .ok_or(RequiresResidentExecutor)?,
    );
    let start = execution_start_plan(&definition, &graph.nodes, proof.start_id, input);
    let mut context = start["context"].as_str().unwrap_or_default().to_owned();
    if !proof.context_fits(&context) {
        return Err(RequiresResidentExecutor);
    }
    walk_passive_segment(&graph, proof.start_id, proof.stages[0].fork.fork_id, None)?;
    let mut events = Vec::with_capacity(proof.stages.len());
    for stage in &proof.stages {
        context = if stage.nested.is_empty() {
            walk_passive_fork(&graph, &stage.fork, stage.boundary, &context, &mut events)?
        } else {
            walk_nested_passive_fork(&graph, stage, &context, &mut events)?
        };
    }
    Ok(finish_control_flow(
        definition,
        inspection,
        start["flow_start_event"].clone(),
        &context,
        started,
        events,
        &[],
    ))
}

fn run_control_flow(
    definition: &Value,
    input: &str,
    admit_branch: bool,
) -> Result<ControlFlowRun, ControlFlowRunError> {
    let plan = prepare_linear_flow(definition, input, false, admit_branch, false)?;
    Ok(finish_control_flow(
        plan.definition,
        plan.inspection,
        plan.start_event,
        &plan.context,
        plan.started,
        plan.branch_events,
        &[],
    ))
}

fn finish_control_flow(
    definition: Value,
    inspection: Value,
    start_event: Value,
    context: &str,
    started: Instant,
    control_events: Vec<Value>,
    loop_exits: &[Value],
) -> ControlFlowRun {
    let outcome = classify_terminal_outcome("completed", "", "", "", None, loop_exits, &[]);
    let finish = execution_finish_plan(
        &outcome.as_dict(),
        0,
        started.elapsed().as_secs_f64(),
        context,
        &Value::Null,
    );
    let mut result = finish["result_base"].clone();
    result["loop_exits"] = json!(loop_exits);
    for field in ["transcript", "trace", "artifacts"] {
        result[field] = json!([]);
    }
    ControlFlowRun {
        definition,
        inspection,
        result,
        events: [start_event, finish["flow_complete_event"].clone()],
        control_events,
    }
}

// ── Parallel runtime helpers (parallel_runtime) ──────────────────────

pub fn parallel_merge(context: &str, outputs: &[String]) -> String {
    tofu_contracts::orchestration_parallel_control::merge_outputs(
        context,
        outputs.iter().map(String::as_str),
    )
}

pub fn parallel_branch_failure(branch_id: &str, error_type: &str, error_msg: &str) -> Value {
    let detail = format!("{error_type}: {error_msg}");
    json!({
        "detail": detail,
        "output_marker": format!("[branch {branch_id} FAILED: {detail}]"),
        "envelope_args": {
            "kind": "generic",
            "message": "并行分支执行失败\nParallel orchestration branch failed",
            "detail": format!("parallel branch failed: {error_msg}"),
            "context": "orchestration:parallel",
            "source": "lib.orchestration.parallel_runtime",
            "raw": detail,
            "retryable": false,
        },
    })
}

// ── Branch runtime helpers (branch_runtime) ──────────────────────────

pub fn branch_classifier_spec(
    branch_id: &str,
    node: &Value,
    context: &str,
    labels: &Map<String, Value>,
) -> Value {
    let params = node.get("params").and_then(Value::as_object);
    let classifier_role = params
        .and_then(|p| p.get("classifier"))
        .cloned()
        .unwrap_or(Value::Null);
    let tier = params
        .and_then(|p| p.get("tier"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("light");
    let node_name = node
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("branch");
    let options = labels
        .values()
        .map(|v| py_repr_str(v.as_str().unwrap_or("")))
        .collect::<Vec<_>>()
        .join(", ");
    let prompt = format!(
        "{context}\n\n## Routing decision\nChoose exactly ONE next step by replying with its label.\nOptions: {options}"
    );
    json!({
        "id": format!("{branch_id}__classifier"),
        "type": "role",
        "role": classifier_role,
        "name": format!("{node_name} classifier"),
        "params": {
            "objective": prompt,
            "tier": tier,
        },
    })
}

// ── Fanout runtime helpers (fanout_runtime) ──────────────────────────

pub fn fanout_prepare(node: &Value, execution_scope: &str, fallback_suffix: &str) -> Value {
    let node_id = node.get("id").and_then(Value::as_str).unwrap_or("");
    let params = node.get("params").and_then(Value::as_object);
    let raw = params.and_then(|p| p.get("specs_json")).cloned();
    let suffix = if !execution_scope.is_empty() {
        fingerprint(&Value::String(execution_scope.to_string()))
            .chars()
            .take(32)
            .collect::<String>()
    } else {
        fallback_suffix.to_string()
    };
    let scope = format!("{node_id}:{suffix}");
    let needs_planner = match &raw {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        _ => false,
    };
    let planner_node = if needs_planner {
        let base_obj = params
            .and_then(|p| p.get("objective"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Decompose this work");
        json!({
            "id": format!("{scope}:planner"),
            "type": "role",
            "role": "planner",
            "params": {
                "objective": format!(
                    "{base_obj}\nReturn ONLY a JSON array of tasks with id, role, objective, context, depends_on. Dependencies reference task ids. Do not execute tasks. All tools and models remain bounded by inherited authority."
                ),
                "tools": [],
            },
        })
    } else {
        Value::Null
    };
    json!({
        "scope": scope,
        "raw": raw,
        "planner_node": planner_node,
    })
}

pub fn fanout_build_nodes(scope: &str, specs: &[Value]) -> Value {
    let mut nodes = Map::new();
    for spec in specs {
        let Some(obj) = spec.as_object() else {
            continue;
        };
        let sid = obj.get("id").and_then(Value::as_str).unwrap_or("");
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("general");
        let objective = obj.get("objective").and_then(Value::as_str).unwrap_or("");
        let mut params = Map::new();
        params.insert("objective".into(), json!(objective));
        if let Some(mo) = obj
            .get("model_override")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            params.insert("model_override".into(), json!(mo));
        }
        if let Some(tools) = obj.get("tools").filter(|v| !v.is_null()) {
            params.insert("tools".into(), tools.clone());
        }
        nodes.insert(
            sid.to_string(),
            json!({
                "id": format!("{scope}:{sid}"),
                "type": "role",
                "role": role,
                "params": Value::Object(params),
            }),
        );
    }
    Value::Object(nodes)
}

pub fn fanout_finalize(
    node_id: &str,
    scope: &str,
    context: &str,
    spec_ids: &[String],
    outputs: &Map<String, Value>,
) -> Value {
    let output = spec_ids
        .iter()
        .map(|sid| {
            let body = outputs.get(sid).and_then(Value::as_str).unwrap_or("");
            format!("[{sid}]\n{body}")
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let complete_event = json!({
        "type": "fanout_complete",
        "node_id": node_id,
        "execution_id": scope,
        "output": event_preview(&json!(output)),
        "status": "completed",
    });
    let next_context = match (context.is_empty(), output.is_empty()) {
        (true, true) => String::new(),
        (true, false) => output,
        (false, true) => context.to_string(),
        (false, false) => format!("{context}\n\n{output}"),
    };
    json!({
        "complete_event": complete_event,
        "next_context": next_context,
    })
}

// ── Human gate runtime & BLAKE2s request identity ───────────────────────

const BLAKE2S_IV: [u32; 8] = [
    0x6A09_E667,
    0xBB67_AE85,
    0x3C6E_F372,
    0xA54F_F53A,
    0x510E_527F,
    0x9B05_688C,
    0x1F83_D9AB,
    0x5BE0_CD19,
];

const BLAKE2S_SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

fn blake2s_g(v: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, x: u32, y: u32) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(12);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(8);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(7);
}

fn blake2s_compress(h: &mut [u32; 8], block: &[u8; 64], t: u64, last: bool) {
    let mut m = [0u32; 16];
    for (i, chunk) in block.chunks_exact(4).enumerate() {
        m[i] = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    let mut v = [0u32; 16];
    v[..8].copy_from_slice(h);
    v[8..].copy_from_slice(&BLAKE2S_IV);
    v[12] ^= t as u32;
    v[13] ^= (t >> 32) as u32;
    if last {
        v[14] = !v[14];
    }
    for s in &BLAKE2S_SIGMA {
        blake2s_g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
        blake2s_g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
        blake2s_g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
        blake2s_g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
        blake2s_g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
        blake2s_g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
        blake2s_g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
        blake2s_g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

/// RFC 7693 BLAKE2s with `digest_size = 4`, returning lowercase 8-char hex.
pub fn blake2s_4_hex(input: &[u8]) -> String {
    let mut h = BLAKE2S_IV;
    h[0] ^= 0x0101_0000 ^ 4;
    let mut offset = 0usize;
    let mut t = 0u64;
    if input.is_empty() {
        let block = [0u8; 64];
        blake2s_compress(&mut h, &block, 0, true);
    } else {
        while input.len() - offset > 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&input[offset..offset + 64]);
            t += 64;
            blake2s_compress(&mut h, &block, t, false);
            offset += 64;
        }
        let rem = input.len() - offset;
        let mut block = [0u8; 64];
        block[..rem].copy_from_slice(&input[offset..]);
        t += rem as u64;
        blake2s_compress(&mut h, &block, t, true);
    }
    let bytes = h[0].to_le_bytes();
    let mut out = String::with_capacity(8);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn human_gate_fragment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[^A-Za-z0-9_.-]+").expect("valid static regex: human_gate_fragment_re")
    })
}

pub fn human_gate_request_fragment(value: &str, fallback: &str) -> String {
    let raw = value.trim();
    if raw.is_empty() {
        return fallback.to_string();
    }
    let replaced = human_gate_fragment_re().replace_all(raw, "-");
    let fragment = replaced.trim_matches(|c| matches!(c, '-' | '_' | '.'));
    if fragment == raw && fragment.chars().count() <= 64 {
        return fragment.to_string();
    }
    let digest = blake2s_4_hex(raw.as_bytes());
    let base = if fragment.is_empty() {
        fallback
    } else {
        fragment
    };
    let prefix: String = base.chars().take(48).collect();
    format!("{prefix}-{digest}")
}

pub fn human_gate_request_id(scope: &str, node_id: &str, sequence: i64) -> String {
    let frag = human_gate_request_fragment(node_id, "human");
    format!("orch_{scope}_{frag}_{sequence}")
}

pub fn parse_approval_timeout(value: &Value) -> i64 {
    match value {
        Value::Null => DEFAULT_HUMAN_APPROVAL_TIMEOUT,
        Value::Bool(b) => i64::from(*b),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
            .unwrap_or(DEFAULT_HUMAN_APPROVAL_TIMEOUT),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                DEFAULT_HUMAN_APPROVAL_TIMEOUT
            } else {
                trimmed
                    .parse::<i64>()
                    .unwrap_or(DEFAULT_HUMAN_APPROVAL_TIMEOUT)
            }
        }
        _ => DEFAULT_HUMAN_APPROVAL_TIMEOUT,
    }
}

pub fn human_gate_prepare(node: &Value) -> Value {
    let mode = resolve_node_runtime_param(node, "mode")
        .as_str()
        .unwrap_or("approve")
        .to_string();
    let prompt_val = resolve_node_runtime_param(node, "prompt");
    let prompt = match &prompt_val {
        Value::Null => String::new(),
        Value::String(s) => s.trim().to_string(),
        other => other.to_string().trim().to_string(),
    };
    let node_id = node.get("id").cloned().unwrap_or(Value::Null);
    let label = node
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Human")
        .to_string();
    let timeout_sec = parse_approval_timeout(&resolve_node_runtime_param(node, "timeout_sec"));
    let notify_event = if mode == "notify" {
        human_gate_notify_event(&node_id, &json!(label), &json!(prompt))
    } else {
        Value::Null
    };
    json!({
        "node_id": node_id,
        "label": label,
        "mode": mode,
        "prompt": prompt,
        "timeout_sec": timeout_sec,
        "notify_event": notify_event,
    })
}

pub fn human_gate_build_request(
    node_id: &Value,
    label: &str,
    mode: &str,
    prompt: &str,
    request_id: &str,
) -> Value {
    human_gate_request_event(
        node_id,
        &json!(label),
        &json!(mode),
        &json!(prompt),
        &json!(request_id),
    )
}

pub fn human_gate_resolve(
    node_id: &Value,
    label: &str,
    mode: &str,
    request_id: &str,
    context: &str,
    cancelled: bool,
    answer: Option<&str>,
    approved_in: bool,
) -> Value {
    let mode_val = json!(mode);
    let req_val = json!(request_id);
    if mode == "input" {
        if cancelled || answer.is_none() {
            let ev =
                human_gate_resolved_event(node_id, &mode_val, &req_val, "cancelled", None, None);
            return json!({
                "resolved_event": ev,
                "context": context,
                "aborted": true,
            });
        }
        let ans = answer.unwrap_or("");
        let ans_val = json!(ans);
        let ev = human_gate_resolved_event(
            node_id,
            &mode_val,
            &req_val,
            "answered",
            None,
            Some(&ans_val),
        );
        let block = format!("[Human input \u{2014} {label}]\n{ans}");
        let next_context = if context.is_empty() {
            block
        } else {
            format!("{context}\n\n{block}")
        };
        return json!({
            "resolved_event": ev,
            "context": next_context,
            "aborted": false,
        });
    }

    let approved = approved_in && !cancelled;
    let resolution = if cancelled {
        "cancelled"
    } else if approved {
        "approved"
    } else {
        "rejected"
    };
    let ev = human_gate_resolved_event(
        node_id,
        &mode_val,
        &req_val,
        resolution,
        Some(approved),
        None,
    );
    json!({
        "resolved_event": ev,
        "context": context,
        "aborted": !approved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blake2s_4_matches_python_hashlib_vectors() {
        assert_eq!(blake2s_4_hex(b""), "36e9d246");
        assert_eq!(blake2s_4_hex(b"abc"), "df7101d3");
        assert_eq!(blake2s_4_hex(b"hello world"), "60e5d1c0");
        assert_eq!(blake2s_4_hex(b"node/1:weird spaces!"), "015fb75a");
    }

    #[test]
    fn human_gate_request_fragment_sanitizes_and_hashes() {
        assert_eq!(
            human_gate_request_fragment("clean_id-1.2", "human"),
            "clean_id-1.2"
        );
        assert_eq!(human_gate_request_fragment("   ", "human"), "human");
        assert_eq!(
            human_gate_request_fragment("node/1:weird spaces!", "human"),
            "node-1-weird-spaces-015fb75a"
        );
        let expected_symbols = format!("human-{}", blake2s_4_hex(b"///!!!"));
        assert_eq!(
            human_gate_request_fragment("///!!!", "human"),
            expected_symbols
        );
        let expected_trimmed = format!("abc-{}", blake2s_4_hex(b".abc_"));
        assert_eq!(
            human_gate_request_fragment("  .abc_  ", "human"),
            expected_trimmed
        );
        let long_raw = "a".repeat(65);
        let expected_long = format!("{}-{}", "a".repeat(48), blake2s_4_hex(long_raw.as_bytes()));
        assert_eq!(
            human_gate_request_fragment(&long_raw, "human"),
            expected_long
        );
        // Repeated invocations reuse the cached regex and return identical output.
        for _ in 0..3 {
            assert_eq!(
                human_gate_request_fragment("node/1:weird spaces!", "human"),
                "node-1-weird-spaces-015fb75a"
            );
        }
    }

    #[test]
    fn walk_step_dispatches_node_kinds_and_enforces_budget() {
        let nodes = json!({
            "s": {"id": "s", "type": "control", "kind": "start"},
            "w": {"id": "w", "type": "role", "role": "worker"},
            "e": {"id": "e", "type": "control", "kind": "stop"},
        })
        .as_object()
        .unwrap()
        .clone();
        let fwd = json!({"s": ["w"], "w": ["e"], "e": []})
            .as_object()
            .unwrap()
            .clone();
        let st1 = walk_step(&nodes, &fwd, Some("s"), None, 0, 10).unwrap();
        assert_eq!(st1["action"], "advance");
        assert_eq!(st1["next"], "w");
        let st2 = walk_step(&nodes, &fwd, Some("w"), None, 1, 10).unwrap();
        assert_eq!(st2["action"], "role");
        let st3 = walk_step(&nodes, &fwd, Some("e"), None, 2, 10).unwrap();
        assert_eq!(st3["action"], "halt");
        assert_eq!(
            walk_step(&nodes, &fwd, Some("w"), None, 10, 10),
            Err("walk exceeded node budget \u{2014} likely an unhandled cycle".to_string())
        );
    }

    #[test]
    fn parallel_merge_and_human_gate_resolve_match_contracts() {
        assert_eq!(
            parallel_merge("seed", &["a".into(), "b".into()]),
            "seed\n\na\n\nb"
        );
        assert_eq!(parallel_merge("", &["a".into()]), "a");
        let res = human_gate_resolve(
            &json!("h1"),
            "Reviewer",
            "input",
            "req1",
            "ctx",
            false,
            Some("yes"),
            false,
        );
        assert_eq!(res["aborted"], false);
        assert_eq!(
            res["context"],
            "ctx\n\n[Human input \u{2014} Reviewer]\nyes"
        );
        assert_eq!(res["resolved_event"]["resolution"], "answered");
    }
}
