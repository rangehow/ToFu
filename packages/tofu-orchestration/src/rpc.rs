//! JSON-lines RPC dispatcher for `tofu-orchestration-cli`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::{
    adoption, chat_projection, contracts, engine_runtime, events, graph, io_plane, journal,
    lifecycle, loop_engine, recovery_runtime, runner_policy, runtime_state, service_plane, specs,
    usage_accounting, validation,
};

#[derive(Debug, Clone)]
pub struct RpcError {
    pub kind: String,
    pub message: String,
    pub field: Option<String>,
}

impl RpcError {
    pub fn value(msg: impl Into<String>) -> Self {
        Self {
            kind: "value_error".into(),
            message: msg.into(),
            field: None,
        }
    }

    pub fn bad_request(msg: impl Into<String>, field: Option<String>) -> Self {
        Self {
            kind: "bad_request".into(),
            message: msg.into(),
            field,
        }
    }

    pub fn flow_execution(msg: impl Into<String>) -> Self {
        Self {
            kind: "flow_execution_error".into(),
            message: msg.into(),
            field: None,
        }
    }

    pub fn flow_event_delivery(msg: impl Into<String>) -> Self {
        Self {
            kind: "flow_event_delivery_error".into(),
            message: msg.into(),
            field: None,
        }
    }

    pub fn recovery_refused(msg: impl Into<String>) -> Self {
        Self {
            kind: "recovery_refused".into(),
            message: msg.into(),
            field: None,
        }
    }

    pub fn run_recovery(msg: impl Into<String>) -> Self {
        Self {
            kind: "run_recovery_error".into(),
            message: msg.into(),
            field: None,
        }
    }

    pub fn storage_protocol(msg: impl Into<String>) -> Self {
        Self {
            kind: "storage_protocol_error".into(),
            message: msg.into(),
            field: None,
        }
    }

    pub fn runtime(msg: impl Into<String>) -> Self {
        Self {
            kind: "runtime_error".into(),
            message: msg.into(),
            field: None,
        }
    }

    pub fn to_response_json(&self, id: Option<&Value>) -> Value {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error_kind".into(), json!(self.kind));
        obj.insert("error".into(), json!(self.message));
        if let Some(ref f) = self.field {
            obj.insert("field".into(), json!(f));
        }
        if let Some(id_val) = id {
            obj.insert("id".into(), id_val.clone());
        }
        Value::Object(obj)
    }
}

fn str_arg<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or("")
}

fn bool_arg(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn i64_arg(payload: &Value, key: &str, default: i64) -> i64 {
    payload.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn usize_arg(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(default)
}

fn f64_arg(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn string_vec_arg(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn map_arg(payload: &Value, key: &str) -> Map<String, Value> {
    payload
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn array_arg(payload: &Value, key: &str) -> Vec<Value> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn parse_navigator(payload: &Value) -> graph::GraphNavigator {
    let nodes = map_arg(payload, "nodes");
    if let Some(edges) = payload.get("edges").and_then(Value::as_array) {
        graph::GraphNavigator::from_edges(nodes, edges)
    } else {
        let fwd = map_arg(payload, "fwd");
        let rev = map_arg(payload, "rev");
        graph::GraphNavigator::from_adjacency(nodes, fwd, rev)
    }
}

fn parse_mutation(val: &Value) -> lifecycle::MutationResult {
    let empty = Map::new();
    let obj = val.as_object().unwrap_or(&empty);
    lifecycle::MutationResult {
        ok: obj.get("ok").and_then(Value::as_bool).unwrap_or(false),
        reason: obj
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        run_status: obj
            .get("run_status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        action: obj
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        target_id: obj
            .get("target_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    }
}

fn parse_outcome(val: &Value) -> lifecycle::TerminalOutcome {
    let empty = Map::new();
    let obj = val.as_object().unwrap_or(&empty);
    lifecycle::TerminalOutcome {
        category: obj
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or("failure")
            .to_string(),
        engine_status: obj
            .get("engine_status")
            .and_then(Value::as_str)
            .unwrap_or("failed")
            .to_string(),
        lifecycle_status: obj
            .get("lifecycle_status")
            .and_then(Value::as_str)
            .unwrap_or("error")
            .to_string(),
        chat_status: obj
            .get("chat_status")
            .and_then(Value::as_str)
            .unwrap_or("error")
            .to_string(),
        ok: obj.get("ok").and_then(Value::as_bool).unwrap_or(false),
        stop_reason: obj
            .get("stop_reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        finish_reason: obj
            .get("finish_reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        error: obj
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    }
}

#[derive(Default)]
pub struct RpcEngine {
    header_states: BTreeMap<u64, events::RuntimeHeaderProjectionState>,
    next_handle: u64,
}

impl RpcEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn dispatch(&mut self, op: &str, payload: &Value) -> Result<Value, RpcError> {
        match op {
            "ping" => Ok(json!({
                "ok": true,
                "engine": "tofu-orchestration",
                "version": env!("CARGO_PKG_VERSION"),
            })),

            // ── specs ───────────────────────────────────────────────
            "specs.bootstrap" => Ok(specs::bootstrap_tables()),
            "specs.resolve_emits" => {
                let node = payload.get("node").unwrap_or(&Value::Null);
                Ok(json!(specs::resolve_emits(node)))
            }
            "specs.resolve_tier" => {
                let node = payload.get("node").unwrap_or(&Value::Null);
                Ok(json!(specs::resolve_tier(node)))
            }
            "specs.resolve_isolation" => {
                let node = payload.get("node").unwrap_or(&Value::Null);
                Ok(json!(specs::resolve_isolation(node)))
            }
            "specs.resolve_scope" => {
                let node = payload.get("node").unwrap_or(&Value::Null);
                Ok(json!(specs::resolve_scope(node)))
            }
            "specs.role_param_schema" => {
                let role = str_arg(payload, "role");
                Ok(Value::Array(specs::role_param_schema(role)))
            }
            "specs.control_param_schema" => {
                let kind = str_arg(payload, "kind");
                Ok(Value::Array(specs::control_param_schema(kind)))
            }
            "specs.resolve_control_param" => {
                let node = payload.get("node").unwrap_or(&Value::Null);
                let key = str_arg(payload, "key");
                let kind = str_arg(payload, "kind");
                Ok(specs::resolve_control_param(node, key, kind))
            }
            "specs.resolve_node_runtime_param" => {
                let node = payload.get("node").unwrap_or(&Value::Null);
                let key = str_arg(payload, "key");
                Ok(specs::resolve_node_runtime_param(node, key))
            }
            "specs.node_runtime_defaults" => Ok(specs::node_runtime_defaults()),
            "specs.node_authoring_params" => {
                let node_type = str_arg(payload, "node_type");
                let kind = str_arg(payload, "kind");
                let overrides = map_arg(payload, "overrides");
                specs::node_authoring_params(node_type, kind, &overrides).map_err(RpcError::value)
            }
            "specs.all_control_node_params" => Ok(specs::all_control_node_params()),
            "specs.field_spec" => {
                let key = str_arg(payload, "key");
                let kind = str_arg(payload, "kind");
                let label = str_arg(payload, "label");
                let meta = map_arg(payload, "metadata");
                Ok(specs::field_spec(key, kind, label, &meta))
            }
            "specs.field_spec_schema" => Ok(specs::field_spec_schema()),
            "specs.field_spec_list_schema" => Ok(specs::field_spec_list_schema()),
            "specs.field_spec_registry_schema" => {
                let names = string_vec_arg(payload, "names");
                Ok(specs::field_spec_registry_schema(&names))
            }
            "specs.field_client_failure_codes" => Ok(specs::field_client_failure_codes()),
            "specs.validate_field_specs" => {
                let schema = array_arg(payload, "schema");
                let where_label = str_arg(payload, "where");
                let params = map_arg(payload, "params");
                let owner_kind = str_arg(payload, "owner_kind");
                let owner_name = str_arg(payload, "owner_name");
                let infra_owned = string_vec_arg(payload, "infra_keys");
                let infra_refs: Vec<&str> = infra_owned.iter().map(String::as_str).collect();
                let max_text_length =
                    usize_arg(payload, "max_text_length", specs::MAX_OBJECTIVE_LEN);
                let max_list_items = payload
                    .get("max_list_items")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                let max_list_item_length = payload
                    .get("max_list_item_length")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                let path_prefix = str_arg(payload, "path_prefix");
                let mut errors = Vec::new();
                let mut warnings = Vec::new();
                specs::validate_field_specs(
                    &schema,
                    where_label,
                    &params,
                    owner_kind,
                    owner_name,
                    &infra_refs,
                    max_text_length,
                    max_list_items,
                    max_list_item_length,
                    path_prefix,
                    &mut errors,
                    &mut warnings,
                );
                Ok(json!({
                    "errors": errors.iter().map(specs::Diagnostic::to_value).collect::<Vec<_>>(),
                    "warnings": warnings.iter().map(specs::Diagnostic::to_value).collect::<Vec<_>>(),
                }))
            }
            "specs.field_value_contract" => Ok(specs::field_value_contract()),
            "specs.field_value_contract_schema" => Ok(contracts::contract_snapshot_schema(
                &specs::field_value_contract(),
                &[],
            )),
            "specs.canonicalize_field_params" => {
                let schema = array_arg(payload, "schema");
                let params = payload.get("params").unwrap_or(&Value::Null);
                Ok(specs::canonicalize_field_params(&schema, params))
            }
            "specs.canonicalize_definition_field_values" => {
                let defn = payload.get("definition").unwrap_or(&Value::Null);
                Ok(specs::canonicalize_definition_field_values(defn))
            }
            "specs.build_blank_definition" => {
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("Untitled Flow");
                Ok(specs::build_blank_definition(name))
            }
            "specs.build_autopilot_definition" => {
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("Autopilot");
                let max_iter = i64_arg(
                    payload,
                    "max_iterations",
                    specs::DEFAULT_GOAL_MAX_ITERATIONS,
                );
                let worker = payload
                    .get("worker")
                    .and_then(Value::as_str)
                    .unwrap_or("worker");
                let worker_tier = str_arg(payload, "worker_tier");
                let vu_tier = str_arg(payload, "vu_tier");
                Ok(specs::build_autopilot_definition(
                    name,
                    max_iter,
                    worker,
                    worker_tier,
                    vu_tier,
                ))
            }
            "specs.build_fanout_definition" => {
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("Fan-out → Synthesize");
                let researcher_tier = str_arg(payload, "researcher_tier");
                let synth_tier = str_arg(payload, "synth_tier");
                Ok(specs::build_fanout_definition(
                    name,
                    researcher_tier,
                    synth_tier,
                ))
            }
            "specs.build_adversarial_definition" => {
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("Adversarial Verify");
                let coder_tier = str_arg(payload, "coder_tier");
                let reviewer_tier = str_arg(payload, "reviewer_tier");
                let synth_tier = str_arg(payload, "synth_tier");
                Ok(specs::build_adversarial_definition(
                    name,
                    coder_tier,
                    reviewer_tier,
                    synth_tier,
                ))
            }
            "specs.composer_catalogue" => {
                let (roles, controls) = specs::composer_catalogue();
                Ok(json!({"roles": roles, "controls": controls}))
            }
            "specs.normalize_compose_history" => {
                let history = payload.get("history").unwrap_or(&Value::Null);
                Ok(Value::Array(specs::normalize_compose_history(history)))
            }
            "specs.build_composer_messages" => {
                let req = str_arg(payload, "requirement");
                let current = payload.get("current").filter(|v| !v.is_null());
                let history = payload.get("history").unwrap_or(&Value::Null);
                Ok(Value::Array(specs::build_composer_messages(
                    req, current, history,
                )))
            }

            // ── io ──────────────────────────────────────────────────
            "io.client_failure_codes" => Ok(io_plane::io_client_failure_codes()),
            "io.contract_schema" => Ok(io_plane::io_contract_schema()),
            "io.contract_document_schema" => Ok(contracts::contract_snapshot_schema(
                &io_plane::io_contract_schema(),
                &[],
            )),
            "io.coerce_list" => {
                let v = payload.get("value").unwrap_or(&Value::Null);
                Ok(json!(io_plane::coerce_list(v)))
            }
            "io.node_output_names" => {
                let node = payload.get("node").unwrap_or(&Value::Null);
                Ok(json!(io_plane::node_output_names(node)))
            }
            "io.parse_ref" => {
                let v = payload.get("ref").unwrap_or(&Value::Null);
                let (nid, out) = io_plane::parse_io_ref(v);
                Ok(json!({"node_id": nid, "output": out}))
            }
            "io.validate_node_io" => {
                let where_label = str_arg(payload, "where");
                let params = map_arg(payload, "params");
                let ids: BTreeSet<String> = string_vec_arg(payload, "ids").into_iter().collect();
                let id_to_node_map = map_arg(payload, "id_to_node");
                let id_to_node: BTreeMap<String, Value> = id_to_node_map.into_iter().collect();
                let path = str_arg(payload, "path");
                let mut errors = Vec::new();
                let mut warnings = Vec::new();
                io_plane::validate_node_io(
                    where_label,
                    &params,
                    &ids,
                    &id_to_node,
                    path,
                    &mut errors,
                    &mut warnings,
                );
                Ok(json!({
                    "errors": errors.iter().map(specs::Diagnostic::to_value).collect::<Vec<_>>(),
                    "warnings": warnings.iter().map(specs::Diagnostic::to_value).collect::<Vec<_>>(),
                }))
            }
            "io.build_change_manifest" => {
                let names = string_vec_arg(payload, "state_changing_names");
                let exploratory = i64_arg(payload, "exploratory_count", 0);
                Ok(json!(io_plane::build_change_manifest(&names, exploratory)))
            }
            "io.publish_outputs" => {
                let node = payload.get("node").unwrap_or(&Value::Null);
                let output = str_arg(payload, "output");
                let names = string_vec_arg(payload, "state_changing_names");
                let exploratory = i64_arg(payload, "exploratory_count", 0);
                match io_plane::publish_outputs_map(node, output, &names, exploratory) {
                    Some((nid, vals)) => Ok(json!({"node_id": nid, "values": Value::Object(vals)})),
                    None => Ok(Value::Null),
                }
            }
            "io.compose_inputs" => {
                let node = payload.get("node").unwrap_or(&Value::Null);
                let store = map_arg(payload, "output_store");
                let seed = str_arg(payload, "seed");
                Ok(match io_plane::compose_inputs(node, &store, seed) {
                    Some(s) => json!(s),
                    None => Value::Null,
                })
            }

            // ── graph ───────────────────────────────────────────────
            "graph.from_edges" => {
                let nav = parse_navigator(payload);
                Ok(json!({
                    "fwd": Value::Object(nav.fwd),
                    "rev": Value::Object(nav.rev),
                }))
            }
            "graph.node_label" => {
                let nav = parse_navigator(payload);
                let node_id = str_arg(payload, "node_id");
                Ok(json!(nav.node_label(node_id)))
            }
            "graph.single_next" => {
                let nav = parse_navigator(payload);
                let node_id = str_arg(payload, "node_id");
                Ok(json!(nav.single_next(node_id)))
            }
            "graph.find_start" => {
                let nav = parse_navigator(payload);
                nav.find_start()
                    .map(|s| json!(s))
                    .map_err(RpcError::flow_execution)
            }
            "graph.loop_parts" => {
                let nav = parse_navigator(payload);
                let loop_id = str_arg(payload, "loop_id");
                let (body, exit_node) = nav.loop_parts(loop_id);
                Ok(json!({"body": body, "exit": exit_node}))
            }
            "graph.find_loop_planner" => {
                let nav = parse_navigator(payload);
                let loop_id = str_arg(payload, "loop_id");
                let body_entry = payload.get("body_entry").and_then(Value::as_str);
                Ok(json!(nav.find_loop_planner(loop_id, body_entry)))
            }
            "graph.find_common_barrier" => {
                let nav = parse_navigator(payload);
                let branches = string_vec_arg(payload, "branches");
                Ok(json!(nav.find_common_barrier(&branches)))
            }
            "graph.reachable" => {
                let nav = parse_navigator(payload);
                let start = str_arg(payload, "start");
                let reached: Vec<String> = nav.reachable(start).into_iter().collect();
                Ok(json!(reached))
            }
            "graph.can_reach" => {
                let nav = parse_navigator(payload);
                let start = str_arg(payload, "start");
                let target = str_arg(payload, "target");
                let avoid = str_arg(payload, "avoid");
                Ok(json!(nav.can_reach(start, target, avoid)))
            }
            "graph.distance" => {
                let nav = parse_navigator(payload);
                let start = str_arg(payload, "start");
                let target = str_arg(payload, "target");
                Ok(json!(nav.distance(start, target)))
            }
            "graph.has_layout" => {
                let defn = payload.get("definition").unwrap_or(&Value::Null);
                Ok(json!(graph::has_definition_layout(defn)))
            }
            "graph.layout" => {
                let mut defn = payload.get("definition").cloned().unwrap_or(Value::Null);
                let x_gap = i64_arg(payload, "x_gap", 230);
                let y_gap = i64_arg(payload, "y_gap", 150);
                let x0 = i64_arg(payload, "x0", 40);
                let y0 = i64_arg(payload, "y0", 30);
                graph::layout_definition_in_place(&mut defn, x_gap, y_gap, x0, y0);
                Ok(defn)
            }
            "graph.project_layout" => {
                let defn = payload.get("definition").unwrap_or(&Value::Null);
                Ok(graph::project_definition_layout(defn))
            }
            "graph.expand_subflows" => {
                let defn = payload.get("definition").unwrap_or(&Value::Null);
                let resolved_refs = map_arg(payload, "resolved_refs");
                let depth = usize_arg(payload, "depth", 0);
                graph::expand_subflows(defn, &resolved_refs, depth).map_err(RpcError::value)
            }
            "graph.compile_plan" => {
                let defn = payload.get("definition").unwrap_or(&Value::Null);
                Ok(graph::compile_plan(defn))
            }

            // ── validate ────────────────────────────────────────────
            "validate.definition" => {
                let defn = payload.get("definition").unwrap_or(&Value::Null);
                let depth = usize_arg(payload, "depth", 0);
                let seen_refs: BTreeSet<String> =
                    string_vec_arg(payload, "seen_refs").into_iter().collect();
                Ok(validation::validate_definition(defn, depth, &seen_refs))
            }
            "validate.nodes" => {
                let nodes = array_arg(payload, "nodes");
                let depth = usize_arg(payload, "depth", 0);
                let seen_refs: BTreeSet<String> =
                    string_vec_arg(payload, "seen_refs").into_iter().collect();
                let mut errors = Vec::new();
                let mut warnings = Vec::new();
                let res = validation::validate_nodes_impl(
                    &nodes,
                    depth,
                    &seen_refs,
                    &mut errors,
                    &mut warnings,
                );
                Ok(json!({
                    "ids": res.ids.into_iter().collect::<Vec<_>>(),
                    "kind_counts": res.kind_counts,
                    "role_count": res.role_count,
                    "id_to_node": res.id_to_node,
                    "errors": errors.iter().map(specs::Diagnostic::to_value).collect::<Vec<_>>(),
                    "warnings": warnings.iter().map(specs::Diagnostic::to_value).collect::<Vec<_>>(),
                }))
            }
            "validate.edges" => {
                let edges = array_arg(payload, "edges");
                let ids: BTreeSet<String> = string_vec_arg(payload, "ids").into_iter().collect();
                let id_to_node: BTreeMap<String, Value> =
                    map_arg(payload, "id_to_node").into_iter().collect();
                let mut errors = Vec::new();
                let mut warnings = Vec::new();
                validation::validate_edges_impl(
                    &edges,
                    &ids,
                    &id_to_node,
                    &mut errors,
                    &mut warnings,
                );
                Ok(json!({
                    "errors": errors.iter().map(specs::Diagnostic::to_value).collect::<Vec<_>>(),
                    "warnings": warnings.iter().map(specs::Diagnostic::to_value).collect::<Vec<_>>(),
                }))
            }
            "validate.parallel_verdict_channel_issues" => {
                let nodes = array_arg(payload, "nodes");
                let edges = array_arg(payload, "edges");
                let id_to_node = map_arg(payload, "id_to_node");
                Ok(Value::Array(validation::parallel_verdict_channel_issues(
                    &nodes,
                    &edges,
                    &id_to_node,
                )))
            }
            "validate.inspect_definition" => {
                let defn = payload.get("definition").unwrap_or(&Value::Null);
                let include_plan = bool_arg(payload, "include_plan", false);
                Ok(validation::inspect_definition(defn, include_plan))
            }
            "validate.prepare_definition" => {
                let defn = payload.get("definition").unwrap_or(&Value::Null);
                let include_plan = bool_arg(payload, "include_plan", false);
                let (canonical, inspection) = validation::prepare_definition(defn, include_plan);
                Ok(json!({
                    "definition": canonical,
                    "inspection": inspection,
                }))
            }
            "validate.render_role_brief" => {
                let node = payload.get("node").unwrap_or(&Value::Null);
                Ok(json!(validation::render_role_brief(node)))
            }
            "validate.first_executed_role" => {
                let defn = payload.get("definition").unwrap_or(&Value::Null);
                Ok(validation::first_executed_role(defn).unwrap_or(Value::Null))
            }
            "validate.initial_phase_for_flow" => {
                let defn = payload.get("definition").unwrap_or(&Value::Null);
                Ok(json!(validation::initial_phase_for_flow(defn)))
            }
            "validate.chat_projection_for_flow" => {
                let defn = payload.get("definition").unwrap_or(&Value::Null);
                Ok(json!(validation::chat_projection_for_flow(defn)))
            }
            "validate.json_pointer_token" => {
                Ok(json!(specs::json_pointer_token(str_arg(payload, "value"))))
            }
            "validate.join_json_pointer" => Ok(json!(specs::join_json_pointer(
                str_arg(payload, "prefix"),
                str_arg(payload, "child")
            ))),
            "validate.json_pointer_path" => {
                let prefix = str_arg(payload, "prefix");
                let tokens = string_vec_arg(payload, "tokens");
                let refs: Vec<&str> = tokens.iter().map(String::as_str).collect();
                Ok(json!(specs::json_pointer_path(prefix, &refs)))
            }

            // ── contracts ───────────────────────────────────────────
            "contracts.inspection_contract" => Ok(contracts::inspection_contract()),
            "contracts.inspection_response_schema" => Ok(contracts::inspection_response_schema()),
            "contracts.inspection_contract_schema" => Ok(contracts::inspection_contract_schema()),
            "contracts.inspection_response_fields" => {
                let insp = payload.get("inspection").unwrap_or(&Value::Null);
                let inc = bool_arg(payload, "include_errors", false);
                Ok(contracts::inspection_response_fields(insp, inc))
            }
            "contracts.definition_request_schema" => Ok(contracts::definition_request_schema()),
            "contracts.definition_layout_schema" => Ok(contracts::definition_layout_schema()),
            "contracts.definition_candidate_schema" => Ok(contracts::definition_candidate_schema()),
            "contracts.definition_list_contract_schema" => {
                Ok(contracts::definition_list_contract_schema())
            }
            "contracts.definition_entry_contract_schema" => {
                Ok(contracts::definition_entry_contract_schema())
            }
            "contracts.definition_write_contract_schema" => {
                Ok(contracts::definition_write_contract_schema())
            }
            "contracts.definition_list_response_schema" => {
                Ok(contracts::definition_list_response_schema())
            }
            "contracts.definition_entry_response_schema" => {
                let written = bool_arg(payload, "written", false);
                Ok(contracts::definition_entry_response_schema(written))
            }
            "contracts.definition_delete_response_schema" => {
                Ok(contracts::definition_delete_response_schema())
            }
            "contracts.definition_conflict_response_schema" => {
                Ok(contracts::definition_conflict_response_schema())
            }
            "contracts.definition_entry_summary" => {
                let entry = payload.get("entry").unwrap_or(&Value::Null);
                Ok(contracts::definition_entry_summary(entry))
            }
            "contracts.project_definition_list" => {
                let items = payload.get("items").unwrap_or(&Value::Null);
                Ok(contracts::project_definition_list(items))
            }
            "contracts.project_definition_entry" => {
                let entry = payload.get("entry").unwrap_or(&Value::Null);
                let insp = payload.get("inspection");
                Ok(contracts::project_definition_entry(entry, insp))
            }
            "contracts.parse_definition_write_precondition" => {
                let raw = payload.get("raw_value");
                contracts::parse_definition_write_precondition(raw)
                    .map(|v| json!(v))
                    .map_err(|(msg, field)| RpcError::bad_request(msg, Some(field)))
            }
            "contracts.definition_write_version_token" => {
                let v = payload.get("version").unwrap_or(&Value::Null);
                contracts::definition_write_version_token(v)
                    .map(|s| json!(s))
                    .map_err(RpcError::value)
            }
            "contracts.definition_write_conflict" => {
                let exp = payload.get("expected_updated_at").unwrap_or(&Value::Null);
                let cur = payload.get("current_updated_at").unwrap_or(&Value::Null);
                let op_name = payload
                    .get("operation")
                    .and_then(Value::as_str)
                    .unwrap_or("replace");
                contracts::definition_write_conflict(exp, cur, op_name).map_err(RpcError::value)
            }
            "contracts.is_definition_version" => {
                let v = payload.get("value").unwrap_or(&Value::Null);
                Ok(json!(contracts::is_definition_version(v)))
            }
            "contracts.require_definition_version" => {
                let v = payload.get("value").unwrap_or(&Value::Null);
                let field = payload
                    .get("field")
                    .and_then(Value::as_str)
                    .unwrap_or("definition version");
                let nullable = bool_arg(payload, "nullable", false);
                contracts::require_definition_version(v, field, nullable)
                    .map(|opt| json!(opt))
                    .map_err(RpcError::value)
            }
            "contracts.definition_version_schema" => {
                let nullable = bool_arg(payload, "nullable", false);
                Ok(contracts::definition_version_schema(nullable))
            }
            "contracts.durable_run_list_envelope_contract" => {
                Ok(contracts::durable_run_list_envelope_contract())
            }
            "contracts.project_durable_run_snapshot" => {
                let values = payload.get("values").unwrap_or(&Value::Null);
                let detail = bool_arg(payload, "detail", false);
                contracts::project_durable_run_snapshot(values, detail).map_err(RpcError::value)
            }
            "contracts.durable_run_contract" => Ok(contracts::durable_run_contract()),
            "contracts.durable_run_contract_schema" => Ok(contracts::durable_run_contract_schema()),
            "contracts.durable_run_schema" => {
                let detail = bool_arg(payload, "detail", false);
                Ok(contracts::durable_run_schema(detail))
            }
            "contracts.durable_run_list_response_schema" => {
                Ok(contracts::durable_run_list_response_schema())
            }
            "contracts.durable_run_read_response_schema" => {
                Ok(contracts::durable_run_read_response_schema())
            }
            "contracts.runtime_start_contract" => Ok(contracts::runtime_start_contract()),
            "contracts.runtime_start_contract_schema" => {
                Ok(contracts::runtime_start_contract_schema())
            }
            "contracts.runtime_start_identity_schema" => {
                let kind = str_arg(payload, "kind");
                contracts::runtime_start_identity_schema(kind).map_err(RpcError::value)
            }
            "contracts.run_start_response_schema" => {
                let kind = str_arg(payload, "kind");
                contracts::run_start_response_schema(kind).map_err(RpcError::value)
            }
            "contracts.project_runtime_start" => {
                let runtime_id = str_arg(payload, "runtime_id");
                let kind = str_arg(payload, "kind");
                contracts::project_runtime_start(runtime_id, kind).map_err(RpcError::value)
            }
            "contracts.definition_action_response_schema" => {
                Ok(contracts::definition_action_response_schema(
                    bool_arg(payload, "inspection", false),
                    bool_arg(payload, "definition_source", false),
                    bool_arg(payload, "layout", false),
                ))
            }
            "contracts.compose_response_schema" => Ok(contracts::compose_response_schema()),
            "contracts.plan_response_schema" => Ok(contracts::plan_response_schema()),
            "contracts.request_limits_contract" => Ok(contracts::request_limits_contract()),
            "contracts.request_limits_contract_schema" => {
                Ok(contracts::request_limits_contract_schema())
            }
            "contracts.compose_request_contract" => Ok(contracts::compose_request_contract()),
            "contracts.compose_request_schema" => Ok(contracts::compose_request_schema()),
            "contracts.human_gate_request_contract" => Ok(contracts::human_gate_request_contract()),
            "contracts.human_approval_request_schema" => {
                Ok(contracts::human_approval_request_schema())
            }
            "contracts.human_input_request_schema" => Ok(contracts::human_input_request_schema()),
            "contracts.definition_selection_contract" => {
                Ok(contracts::definition_selection_contract())
            }
            "contracts.definition_selection_request_schema" => {
                let inc = bool_arg(payload, "include_input", false);
                Ok(contracts::definition_selection_request_schema(inc))
            }
            "contracts.rolling_optional_section_fields" => {
                Ok(contracts::rolling_optional_section_fields())
            }
            "contracts.contract_section_registry" => Ok(contracts::contract_section_registry()),
            "contracts.contract_section_registry_schema" => {
                Ok(contracts::contract_section_registry_schema())
            }
            "contracts.default_emits_contract" => Ok(contracts::default_emits_contract()),
            "contracts.role_schema_registry" => Ok(contracts::role_schema_registry()),
            "contracts.node_authoring_defaults" => {
                let personas = map_arg(payload, "personas");
                Ok(contracts::node_authoring_defaults(&personas))
            }
            "contracts.node_authoring_defaults_schema" => {
                let personas = map_arg(payload, "personas");
                Ok(contracts::node_authoring_defaults_schema(&personas))
            }
            "contracts.authoring_object_sections" => {
                let personas = map_arg(payload, "personas");
                let replay = payload.get("replay_contract").unwrap_or(&Value::Null);
                Ok(contracts::authoring_object_sections(&personas, replay))
            }
            "contracts.authoring_object_section_schemas" => {
                let personas = map_arg(payload, "personas");
                let replay_schema = payload
                    .get("replay_contract_schema")
                    .unwrap_or(&Value::Null);
                Ok(contracts::authoring_object_section_schemas(
                    &personas,
                    replay_schema,
                ))
            }
            "contracts.authoring_contract_response_schema" => {
                let personas = map_arg(payload, "personas");
                let replay_schema = payload
                    .get("replay_contract_schema")
                    .unwrap_or(&Value::Null);
                let builtins = string_vec_arg(payload, "builtins");
                Ok(contracts::authoring_contract_response_schema(
                    &personas,
                    replay_schema,
                    &builtins,
                ))
            }
            "contracts.authoring_contract_full" => {
                let personas = map_arg(payload, "personas");
                let replay = payload.get("replay_contract").unwrap_or(&Value::Null);
                let builtins = string_vec_arg(payload, "builtins");
                Ok(contracts::authoring_contract_full(
                    &personas, replay, &builtins,
                ))
            }
            "contracts.validate_http_endpoints" => {
                let endpoints = map_arg(payload, "endpoints");
                contracts::validate_http_endpoints(&endpoints)
                    .map(|()| json!(true))
                    .map_err(RpcError::value)
            }
            "contracts.validate_browser_endpoint_policy" => {
                let endpoints = map_arg(payload, "endpoints");
                let response_options = map_arg(payload, "response_options");
                let client_methods = map_arg(payload, "client_methods");
                let req_fields = payload
                    .get("response_required_fields")
                    .and_then(Value::as_object);
                contracts::validate_browser_endpoint_policy(
                    &endpoints,
                    &response_options,
                    &client_methods,
                    req_fields,
                )
                .map(|()| json!(true))
                .map_err(RpcError::value)
            }
            "contracts.response_required_fields" => {
                let run_poll = string_vec_arg(payload, "run_poll_required");
                let task_events = string_vec_arg(payload, "task_events_required");
                let authoring = string_vec_arg(payload, "authoring_contract_required");
                Ok(contracts::response_required_fields_map(
                    &run_poll,
                    &task_events,
                    &authoring,
                ))
            }

            // ── events & trace ──────────────────────────────────────
            "events.runtime_event_contract" => Ok(events::runtime_event_contract()),
            "events.runtime_event_contract_schema" => Ok(events::runtime_event_contract_schema()),
            "events.event_preview" => {
                let v = payload.get("value").unwrap_or(&Value::Null);
                Ok(json!(events::event_preview(v)))
            }
            "events.event_spec" => {
                let t = str_arg(payload, "event_type");
                Ok(events::event_spec(t).unwrap_or(Value::Null))
            }
            "events.is_durable_event" => {
                let t = str_arg(payload, "event_type");
                Ok(json!(events::is_durable_event(t)))
            }
            "events.event_run_status" => {
                let t = str_arg(payload, "event_type");
                Ok(json!(events::event_run_status(t)))
            }
            "events.event_gate_effect" => {
                let t = str_arg(payload, "event_type");
                Ok(json!(events::event_gate_effect(t)))
            }
            "events.live_event_projection" => {
                let ev = payload.get("event").unwrap_or(&Value::Null);
                Ok(events::live_event_projection(ev))
            }
            "events.human_gate_notify" => Ok(events::human_gate_notify_event(
                payload.get("node_id").unwrap_or(&Value::Null),
                payload.get("name").unwrap_or(&Value::Null),
                payload.get("prompt").unwrap_or(&Value::Null),
            )),
            "events.human_gate_request" => Ok(events::human_gate_request_event(
                payload.get("node_id").unwrap_or(&Value::Null),
                payload.get("name").unwrap_or(&Value::Null),
                payload.get("mode").unwrap_or(&Value::Null),
                payload.get("prompt").unwrap_or(&Value::Null),
                payload.get("request_id").unwrap_or(&Value::Null),
            )),
            "events.human_gate_resolved" => {
                let approved = payload.get("approved").and_then(Value::as_bool);
                let answer = payload.get("answer").filter(|v| !v.is_null());
                Ok(events::human_gate_resolved_event(
                    payload.get("node_id").unwrap_or(&Value::Null),
                    payload.get("mode").unwrap_or(&Value::Null),
                    payload.get("request_id").unwrap_or(&Value::Null),
                    str_arg(payload, "resolution"),
                    approved,
                    answer,
                ))
            }
            "events.header_state_step" => {
                let state = payload.get("state").unwrap_or(&Value::Null);
                let event_type = str_arg(payload, "event_type");
                let ev = payload.get("event").unwrap_or(&Value::Null);
                Ok(events::header_state_step(state, event_type, ev))
            }
            "events.header_state_new" => {
                self.next_handle += 1;
                let h = self.next_handle;
                self.header_states
                    .insert(h, events::RuntimeHeaderProjectionState::default());
                Ok(json!(h))
            }
            "events.header_state_consume" => {
                let h = payload
                    .get("handle")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| RpcError::value("missing header state handle"))?;
                let st = self
                    .header_states
                    .get_mut(&h)
                    .ok_or_else(|| RpcError::value("unknown header state handle"))?;
                let ev_type = str_arg(payload, "event_type");
                let ev = payload.get("event").unwrap_or(&Value::Null);
                Ok(json!(st.consume(ev_type, ev)))
            }
            "events.header_state_drop" => {
                if let Some(h) = payload.get("handle").and_then(Value::as_u64) {
                    self.header_states.remove(&h);
                }
                Ok(json!(true))
            }
            "events.trace_activity_snapshot" => Ok(events::trace_activity_snapshot(
                payload.get("state_changing").unwrap_or(&Value::Null),
                payload.get("exploratory").unwrap_or(&Value::Null),
                payload.get("state_changing_tools").unwrap_or(&Value::Null),
            )),
            "events.trace_contract" => Ok(events::trace_contract()),
            "events.trace_contract_schema" => Ok(events::trace_contract_schema()),
            "events.build_trace_entry" => Ok(events::build_trace_entry(
                i64_arg(payload, "seq", 0),
                payload.get("node").unwrap_or(&Value::Null),
                i64_arg(payload, "iteration", 0),
                str_arg(payload, "brief"),
                str_arg(payload, "input_context"),
                str_arg(payload, "output"),
                str_arg(payload, "status"),
                str_arg(payload, "error"),
                f64_arg(payload, "elapsed", 0.0),
                str_arg(payload, "emits"),
                str_arg(payload, "isolation"),
                payload.get("state_changing").unwrap_or(&json!(0)),
                payload.get("exploratory").unwrap_or(&json!(0)),
                payload.get("state_changing_tools").unwrap_or(&Value::Null),
                bool_arg(payload, "subflow", false),
                str_arg(payload, "thinking"),
                usize_arg(payload, "input_chars", events::TRACE_INPUT_CHARS),
                usize_arg(payload, "output_chars", events::TRACE_OUTPUT_CHARS),
                usize_arg(payload, "error_chars", events::TRACE_ERROR_CHARS),
                payload.get("ts").and_then(Value::as_str),
            )),

            // ── lifecycle ───────────────────────────────────────────
            "lifecycle.classify_terminal_outcome" => {
                let outcome = lifecycle::classify_terminal_outcome(
                    str_arg(payload, "engine_status"),
                    str_arg(payload, "error"),
                    str_arg(payload, "failure_kind"),
                    str_arg(payload, "reported_stop_reason"),
                    payload.get("reported_ok").and_then(Value::as_bool),
                    &array_arg(payload, "loop_exits"),
                    &array_arg(payload, "node_failures"),
                );
                Ok(outcome.to_wire())
            }
            "lifecycle.outcome_from_result" => {
                let res = payload.get("result").unwrap_or(&Value::Null);
                let fk = str_arg(payload, "failure_kind");
                Ok(lifecycle::outcome_from_result(res, fk).to_wire())
            }
            "lifecycle.outcome_from_run_header" => {
                let run = payload.get("run").unwrap_or(&Value::Null);
                Ok(match lifecycle::outcome_from_run_header(run) {
                    Some(o) => o.to_wire(),
                    None => Value::Null,
                })
            }
            "lifecycle.project_run_header_outcome" => {
                let run = payload.get("run").unwrap_or(&Value::Null);
                Ok(lifecycle::project_run_header_outcome(run))
            }
            "lifecycle.project_terminal_result" => {
                let res = payload.get("result").unwrap_or(&Value::Null);
                let out = parse_outcome(payload.get("outcome").unwrap_or(&Value::Null));
                Ok(lifecycle::project_terminal_result(res, &out))
            }
            "lifecycle.failure_result" => {
                let detail = str_arg(payload, "detail");
                let fk = str_arg(payload, "failure_kind");
                Ok(lifecycle::failure_result_from_detail(detail, fk))
            }
            "lifecycle.aborted_result" => {
                let res = payload.get("result").unwrap_or(&Value::Null);
                Ok(lifecycle::aborted_result(res))
            }
            "lifecycle.outcome_contract" => Ok(lifecycle::outcome_contract()),
            "lifecycle.outcome_contract_schema" => Ok(lifecycle::outcome_contract_schema()),
            "lifecycle.outcome_payload_schema" => Ok(lifecycle::outcome_payload_schema()),
            "lifecycle.mutation_payload" => {
                let m = parse_mutation(payload.get("mutation").unwrap_or(payload));
                Ok(m.payload())
            }
            "lifecycle.mutation_reason_http_status" => Ok(json!(
                lifecycle::mutation_reason_http_status(str_arg(payload, "reason"))
            )),
            "lifecycle.mutation_response" => {
                let m = parse_mutation(payload.get("mutation").unwrap_or(payload));
                let (body, status) = lifecycle::mutation_response(&m);
                Ok(json!({"payload": body, "status": status}))
            }
            "lifecycle.mutation_error_message" => {
                let m = parse_mutation(payload.get("mutation").unwrap_or(payload));
                Ok(json!(lifecycle::mutation_error_message(&m)))
            }
            "lifecycle.mutation_contract" => Ok(lifecycle::mutation_contract()),
            "lifecycle.mutation_contract_schema" => Ok(lifecycle::mutation_contract_schema()),
            "lifecycle.mutation_payload_schema" => {
                let action = payload.get("action").and_then(Value::as_str);
                let reasons = payload.get("reasons").and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                });
                Ok(lifecycle::mutation_payload_schema(
                    action,
                    reasons.as_deref(),
                ))
            }
            "lifecycle.mutation_response_schema" => {
                let action = str_arg(payload, "action");
                let reasons = string_vec_arg(payload, "reasons");
                Ok(lifecycle::mutation_response_schema(action, &reasons))
            }
            "lifecycle.mutation_endpoint_contract" => {
                let ep = str_arg(payload, "endpoint");
                lifecycle::mutation_endpoint_contract(ep).map_err(RpcError::value)
            }
            "lifecycle.mutation_endpoint_contracts" => {
                Ok(Value::Object(lifecycle::mutation_endpoint_contracts_map()))
            }
            "lifecycle.classify_transition" => {
                let res = lifecycle::classify_transition(
                    str_arg(payload, "run_id"),
                    str_arg(payload, "requested_status"),
                    bool_arg(payload, "committed", false),
                    payload.get("current"),
                    payload.get("final"),
                    payload.get("error"),
                );
                Ok(res.to_wire())
            }
            "lifecycle.abort_precondition" => {
                let res = lifecycle::abort_precondition(
                    str_arg(payload, "run_id"),
                    payload.get("current"),
                );
                Ok(res.map(|m| m.to_wire()).unwrap_or(Value::Null))
            }
            "lifecycle.abort_runtime_conflict" => {
                let res = lifecycle::abort_runtime_conflict(
                    str_arg(payload, "run_id"),
                    payload.get("current").unwrap_or(&Value::Null),
                );
                Ok(res.to_wire())
            }
            "lifecycle.classify_abort_transition" => {
                let transition = parse_mutation(payload.get("transition").unwrap_or(&Value::Null));
                let res = lifecycle::classify_abort_transition(
                    str_arg(payload, "run_id"),
                    payload.get("previous").unwrap_or(&Value::Null),
                    &transition,
                );
                Ok(res.to_wire())
            }
            "lifecycle.delete_precondition" => {
                let res = lifecycle::delete_precondition(
                    str_arg(payload, "run_id"),
                    payload.get("current"),
                );
                Ok(res.map(|m| m.to_wire()).unwrap_or(Value::Null))
            }
            "lifecycle.classify_delete_commit" => {
                let res = lifecycle::classify_delete_commit(
                    str_arg(payload, "run_id"),
                    payload.get("current").unwrap_or(&Value::Null),
                    bool_arg(payload, "deleted", false),
                );
                Ok(res.to_wire())
            }

            // ── adoption ────────────────────────────────────────────
            "adoption.record_projection" => {
                let mut decision = payload.get("decision").cloned().unwrap_or(Value::Null);
                let changed = adoption::record_orchestration_projection(
                    &mut decision,
                    str_arg(payload, "lane"),
                    str_arg(payload, "backend"),
                );
                Ok(json!({"changed": changed, "decision": decision}))
            }
            "adoption.record_execution" => {
                let mut decisions = payload.get("decisions").cloned().unwrap_or(Value::Null);
                let round_index = payload.get("round_index").and_then(Value::as_i64);
                adoption::record_orchestration_execution(
                    &mut decisions,
                    str_arg(payload, "lane"),
                    str_arg(payload, "kind"),
                    str_arg(payload, "backend"),
                    str_arg(payload, "call_id"),
                    payload
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("started"),
                    payload.get("agent_count"),
                    payload.get("child_call_count"),
                    round_index,
                    payload.get("output_position"),
                )
                .map_err(RpcError::value)?;
                Ok(decisions)
            }
            "adoption.reconcile_response" => {
                let mut decisions = payload.get("decisions").cloned().unwrap_or(Value::Null);
                let assistant_msg = payload.get("assistant_message").unwrap_or(&Value::Null);
                let round_index = i64_arg(payload, "round_index", 0);
                adoption::reconcile_response_orchestration(
                    &mut decisions,
                    assistant_msg,
                    round_index,
                )
                .map_err(RpcError::value)?;
                Ok(decisions)
            }
            "adoption.public_decisions" => {
                let task = payload.get("task").unwrap_or(&Value::Null);
                Ok(Value::Array(adoption::public_orchestration_decisions(task)))
            }
            "adoption.validate_decision" => {
                let row = payload.get("row").unwrap_or(&Value::Null);
                adoption::validate_public_orchestration_decision(row)
                    .map(|()| json!(true))
                    .map_err(RpcError::value)
            }
            "adoption.summary" => {
                let records = array_arg(payload, "task_records");
                adoption::orchestration_adoption_summary(&records).map_err(RpcError::value)
            }

            // ── chat_projection ─────────────────────────────────────
            "chat.flow_emits_for_role" => Ok(json!(chat_projection::flow_emits_for_role(str_arg(
                payload, "role"
            )))),
            "chat.project_turn_metadata" => Ok(chat_projection::project_flow_turn_metadata(
                str_arg(payload, "role"),
                str_arg(payload, "emits"),
                str_arg(payload, "projection"),
                str_arg(payload, "vu_msg_id"),
                str_arg(payload, "vu_run_id"),
            )),
            "chat.project_next_phase" => Ok(json!(chat_projection::project_flow_next_phase(
                str_arg(payload, "text"),
                bool_arg(payload, "pending_replan", false),
            ))),
            "chat.project_phase_event" => Ok(chat_projection::project_flow_phase_event(
                payload.get("event").unwrap_or(&Value::Null),
            )),
            "chat.project_goal_budget_checkpoint_phase" => {
                Ok(chat_projection::project_goal_budget_checkpoint_phase(
                    payload.get("event").unwrap_or(&Value::Null),
                ))
            }
            "chat.project_goal_blocked_rejected_phase" => {
                Ok(chat_projection::project_goal_blocked_rejected_phase(
                    payload.get("event").unwrap_or(&Value::Null),
                ))
            }
            "chat.project_tool_rounds" => {
                Ok(Value::Array(chat_projection::project_flow_tool_rounds(
                    payload.get("tool_log").unwrap_or(&Value::Null),
                )))
            }
            "chat.project_modified_files" => {
                Ok(Value::Array(chat_projection::project_flow_modified_files(
                    payload.get("tool_log").unwrap_or(&Value::Null),
                )))
            }
            "chat.extract_user_request" => Ok(json!(chat_projection::extract_user_request(
                payload.get("messages").unwrap_or(&Value::Null)
            ))),
            "chat.extract_system_prompt" => Ok(json!(chat_projection::extract_system_prompt(
                payload.get("messages").unwrap_or(&Value::Null)
            ))),
            "chat.select_entry" => Ok(json!(chat_projection::select_chat_flow_entry(
                payload.get("config").unwrap_or(&Value::Null)
            ))),
            "chat.unavailable_ref" => {
                Ok(json!(chat_projection::unavailable_selected_flow_reference(
                    payload.get("config").unwrap_or(&Value::Null)
                )))
            }

            // ── usage_accounting ────────────────────────────────────
            "usage.project_child_accounting" => {
                let source = payload.get("source").unwrap_or(&Value::Null);
                let inv_id = str_arg(payload, "invocation_id");
                Ok(usage_accounting::project_child_accounting(source, inv_id))
            }
            "usage.summarize_receipts" => {
                let receipts = array_arg(payload, "receipts");
                Ok(usage_accounting::summarize_usage_receipts(&receipts))
            }

            // ── runtime_state ───────────────────────────────────────
            "runtime.classify_tool_usage" => {
                let res = payload.get("result").unwrap_or(&Value::Null);
                Ok(runtime_state::classify_orchestration_tool_usage(res))
            }
            "runtime.normalize_model_route" => {
                let val = payload.get("value").unwrap_or(&Value::Null);
                Ok(runtime_state::normalize_orchestration_model_route(val))
            }
            "runtime.normalize_agent_result" => {
                let val = payload.get("value").unwrap_or(&Value::Null);
                let tname = payload.get("raw_type_name").and_then(Value::as_str);
                Ok(runtime_state::normalize_orchestration_agent_result(
                    val, tname,
                ))
            }
            "runtime.build_transcript_entry" => Ok(runtime_state::build_transcript_entry(
                payload.get("node_id").unwrap_or(&Value::Null),
                payload.get("role").unwrap_or(&Value::Null),
                payload.get("output").unwrap_or(&Value::Null),
                payload.get("status").unwrap_or(&Value::Null),
                payload.get("error").unwrap_or(&Value::Null),
                f64_arg(payload, "elapsed", 0.0),
                payload.get("state_changing").unwrap_or(&json!(0)),
                payload.get("exploratory").unwrap_or(&json!(0)),
            )),
            "runtime.last_verifier_output" => Ok(json!(runtime_state::last_verifier_output(
                &array_arg(payload, "entries"),
                &string_vec_arg(payload, "verifier_roles"),
            ))),
            "runtime.last_verifier_role" => Ok(json!(runtime_state::last_verifier_role(
                &array_arg(payload, "entries"),
                &string_vec_arg(payload, "verifier_roles"),
            ))),
            "runtime.append_role_context" => Ok(json!(runtime_state::append_role_context(
                str_arg(payload, "context"),
                str_arg(payload, "role"),
                str_arg(payload, "output"),
            ))),
            "runtime.subflow_deliverable" => Ok(json!(runtime_state::subflow_deliverable(
                payload.get("result").unwrap_or(&Value::Null),
                &string_vec_arg(payload, "verifier_roles"),
            ))),
            "runtime.aggregate_iteration" => Ok(runtime_state::aggregate_iteration(&array_arg(
                payload,
                "producers",
            ))),
            "runtime.append_deliverables_snapshot" => {
                Ok(json!(runtime_state::append_deliverables_snapshot(
                    str_arg(payload, "context"),
                    payload.get("snapshot").unwrap_or(&Value::Null),
                )))
            }
            "runtime.build_replan_summary" => Ok(json!(runtime_state::build_replan_summary(
                &array_arg(payload, "transcript"),
                &string_vec_arg(payload, "verifier_roles"),
                usize_arg(payload, "limit", runtime_state::REPLAN_SUMMARY_CHARS),
            ))),
            "runtime.compose_shared_context" => Ok(json!(runtime_state::compose_shared_context(
                str_arg(payload, "upstream"),
                str_arg(payload, "prior"),
                str_arg(payload, "feedback"),
                str_arg(payload, "directive"),
                bool_arg(payload, "include_history", true),
                usize_arg(payload, "attempt_chars", runtime_state::CARRY_ATTEMPT_CHARS),
                usize_arg(
                    payload,
                    "feedback_chars",
                    runtime_state::CARRY_FEEDBACK_CHARS
                ),
            ))),
            "runtime.compute_vu_progress_entry" => Ok(runtime_state::compute_vu_progress_entry(
                payload.get("resolved").and_then(Value::as_i64),
                &array_arg(payload, "previous_history"),
                payload.get("producer_snapshot").unwrap_or(&Value::Null),
            )),
            "runtime.classifier_choice" => {
                let verdict = str_arg(payload, "verdict");
                let labels = map_arg(payload, "labels");
                Ok(json!(runtime_state::classifier_choice(verdict, &labels)))
            }
            "runtime.build_replan_payload" => {
                let node = payload.get("planner_node").unwrap_or(&Value::Null);
                let context = str_arg(payload, "context");
                let defect = payload.get("defect").and_then(Value::as_str);
                let progress = str_arg(payload, "progress");
                let replan = i64_arg(payload, "replan", 1);
                let (new_node, new_ctx) =
                    runtime_state::build_replan_payload(node, context, defect, progress, replan);
                Ok(json!({"planner_node": new_node, "context": new_ctx}))
            }

            // ── journal ─────────────────────────────────────────────
            "journal.fingerprint" => {
                let v = payload.get("value").unwrap_or(&Value::Null);
                Ok(json!(journal::fingerprint(v)))
            }
            "journal.format_identity" => Ok(json!(journal::format_identity(
                str_arg(payload, "scope"),
                str_arg(payload, "kind"),
                str_arg(payload, "node_id"),
                i64_arg(payload, "iteration", 0),
                i64_arg(payload, "count", 1),
            ))),
            "journal.validate_invocation_locator" => {
                let ev = payload.get("event").unwrap_or(&Value::Null);
                journal::validate_invocation_locator(ev)
                    .map(|opt| json!(opt))
                    .map_err(RpcError::recovery_refused)
            }
            "journal.validate_prepared_agent_entry" => {
                let key = str_arg(payload, "key");
                let ev = payload.get("event").unwrap_or(&Value::Null);
                journal::validate_prepared_agent_entry(key, ev)
                    .map(|()| json!(true))
                    .map_err(RpcError::recovery_refused)
            }
            "journal.completion_binding" => {
                let ev = payload.get("event").unwrap_or(&Value::Null);
                journal::completion_binding(ev)
                    .map(|opt| opt.unwrap_or(Value::Null))
                    .map_err(RpcError::recovery_refused)
            }
            "journal.split_segments" => {
                let events = array_arg(payload, "events");
                journal::split_journal_segments(&events)
                    .map(|segs| Value::Array(segs.into_iter().map(Value::Array).collect()))
                    .map_err(RpcError::recovery_refused)
            }
            "journal.read_segment" => {
                let events = array_arg(payload, "events");
                let defn = payload.get("definition").unwrap_or(&Value::Null);
                let initial_context = str_arg(payload, "initial_context");
                let prior = payload.get("prior_records").and_then(Value::as_object);
                journal::read_journal_segment(&events, defn, initial_context, prior)
                    .map_err(RpcError::recovery_refused)
            }
            "journal.select_recovery_account_frontier" => {
                let snapshots = array_arg(payload, "snapshots");
                let whole_index = payload
                    .get("whole_index")
                    .and_then(Value::as_u64)
                    .map(|u| u as usize);
                let has_missing = bool_arg(payload, "has_missing", false);
                let bounded = bool_arg(payload, "bounded", false);
                journal::select_recovery_account_frontier(
                    &snapshots,
                    whole_index,
                    has_missing,
                    bounded,
                )
                .map(|opt| json!(opt))
                .map_err(RpcError::recovery_refused)
            }

            // ── batch 6: chat adapter, subflow contract, fanout, endpoint registry ──
            "chat.adapter_on_event" => {
                let state = payload.get("state").unwrap_or(&Value::Null);
                let ev = payload.get("event").unwrap_or(&Value::Null);
                let timestamp = str_arg(payload, "timestamp");
                let new_vu_msg_id = str_arg(payload, "new_vu_msg_id");
                let vu_stripped_out = payload.get("vu_stripped_out").and_then(Value::as_str);
                let completed_ids = string_vec_arg(payload, "completed_ids");
                chat_projection::adapter_on_event(
                    state,
                    ev,
                    timestamp,
                    new_vu_msg_id,
                    vu_stripped_out,
                    &completed_ids,
                )
                .map_err(RpcError::flow_event_delivery)
            }
            "validate.subflow_node_header" => {
                let where_label = str_arg(payload, "where");
                let params = map_arg(payload, "params");
                let depth = usize_arg(payload, "depth", 0);
                let seen_refs: BTreeSet<String> =
                    string_vec_arg(payload, "seen_refs").into_iter().collect();
                let path = str_arg(payload, "path");
                Ok(validation::validate_subflow_node_header(
                    where_label,
                    &params,
                    depth,
                    &seen_refs,
                    path,
                ))
            }
            "validate.merge_nested_verdict" => {
                let verdict = payload.get("verdict").unwrap_or(&Value::Null);
                let message_prefix = str_arg(payload, "message_prefix");
                let path_prefix = str_arg(payload, "path_prefix");
                let fallback_code_prefix = str_arg(payload, "fallback_code_prefix");
                Ok(validation::merge_nested_validation_verdict(
                    verdict,
                    message_prefix,
                    path_prefix,
                    fallback_code_prefix,
                ))
            }
            "graph.validate_fanout_expansion_specs" => {
                let text = str_arg(payload, "text");
                graph::validate_fanout_expansion_specs(text).map_err(RpcError::flow_execution)
            }
            "contracts.http_endpoint_registry" => {
                let replay_query_field = str_arg(payload, "replay_query_field");
                Ok(contracts::http_endpoint_registry(replay_query_field))
            }
            "contracts.browser_endpoint_policy" => Ok(contracts::browser_endpoint_policy()),

            // ── loop_engine ─────────────────────────────────────────
            "loop.constants" => Ok(loop_engine::loop_constants()),
            "loop.bounded_iterations" => {
                let val = payload.get("value").unwrap_or(&Value::Null);
                let default = i64_arg(
                    payload,
                    "default",
                    loop_engine::DEFAULT_EXECUTOR_MAX_ITERATIONS,
                );
                Ok(json!(loop_engine::bounded_executor_iterations(
                    val, default
                )))
            }
            "loop.advance_zero_streak" => Ok(json!(loop_engine::advance_zero_deliverable_streak(
                i64_arg(payload, "current", 0),
                bool_arg(payload, "reported", false),
                i64_arg(payload, "state_changing", 0),
            ))),
            "loop.should_inject_zero" => Ok(json!(loop_engine::should_inject_zero_deliverable(
                i64_arg(payload, "streak", 0),
            ))),
            "loop.validate_budget_policy" => {
                loop_engine::validate_budget_policy(str_arg(payload, "budget_policy"))
                    .map(|()| json!(true))
                    .map_err(RpcError::value)
            }
            "loop.init" => loop_engine::init_loop_state(
                str_arg(payload, "loop_id"),
                payload.get("planner_id").and_then(Value::as_str),
                i64_arg(payload, "max_iterations", 1),
                i64_arg(payload, "configured_cap", 1),
                str_arg(payload, "budget_policy"),
            )
            .map_err(RpcError::value),
            "loop.evaluate_iteration" => {
                let remaining = payload.get("remaining").and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                });
                let cum_resolved = payload.get("cum_resolved").and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                });
                let latest_cum_resolved = payload.get("latest_cum_resolved").and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                });
                loop_engine::evaluate_iteration(
                    payload.get("state").unwrap_or(&Value::Null),
                    str_arg(payload, "verifier_role"),
                    str_arg(payload, "phase"),
                    payload.get("defect").and_then(Value::as_str),
                    remaining,
                    cum_resolved,
                    latest_cum_resolved,
                    i64_arg(payload, "vu_tool_rounds", 0),
                    usize_arg(payload, "justification_chars", 0),
                    bool_arg(payload, "stuck_detected", false),
                    i64_arg(payload, "no_progress_window", 0),
                )
                .map_err(RpcError::value)
            }
            "loop.finalize_exit_reason" => Ok(json!(loop_engine::finalize_exit_reason(
                payload.get("state").unwrap_or(&Value::Null),
            ))),

            // ── engine_runtime ──────────────────────────────────────
            "engine.walk_step" => {
                let nodes = map_arg(payload, "nodes");
                let fwd = map_arg(payload, "fwd");
                engine_runtime::walk_step(
                    &nodes,
                    &fwd,
                    payload.get("node_id").and_then(Value::as_str),
                    payload.get("stop_at").and_then(Value::as_str),
                    usize_arg(payload, "guard", 0),
                    usize_arg(payload, "budget", 0),
                )
                .map_err(RpcError::flow_execution)
            }
            "engine.build_artifact_declaration" => Ok(engine_runtime::build_artifact_declaration(
                payload.get("node").unwrap_or(&Value::Null),
            )),
            "engine.role_step_start" => Ok(engine_runtime::role_step_start(
                payload.get("node").unwrap_or(&Value::Null),
            )),
            "engine.role_step_complete" => Ok(engine_runtime::role_step_complete(
                payload.get("node_id").unwrap_or(&Value::Null),
                str_arg(payload, "role"),
                payload.get("emits").unwrap_or(&Value::Null),
                str_arg(payload, "output"),
                str_arg(payload, "status"),
                str_arg(payload, "error"),
                str_arg(payload, "thinking"),
                str_arg(payload, "resolved_model"),
                payload.get("model_route"),
                &array_arg(payload, "tool_log"),
                payload.get("output_projection"),
                i64_arg(payload, "state_changing", 0),
                i64_arg(payload, "exploratory", 0),
                &string_vec_arg(payload, "names"),
            )),
            "engine.subflow_prepare" => engine_runtime::subflow_prepare(
                payload.get("node").unwrap_or(&Value::Null),
                i64_arg(payload, "depth", 0),
            )
            .map_err(RpcError::flow_execution),
            "engine.subflow_finalize" => Ok(engine_runtime::subflow_finalize(
                payload.get("node_id").unwrap_or(&Value::Null),
                str_arg(payload, "role"),
                payload.get("emits").unwrap_or(&Value::Null),
                str_arg(payload, "context"),
                payload.get("raw_result").unwrap_or(&Value::Null),
                payload.get("raw_type_name").and_then(Value::as_str),
            )),
            "engine.execution_start_plan" => Ok(engine_runtime::execution_start_plan(
                payload.get("definition").unwrap_or(&Value::Null),
                &map_arg(payload, "nodes"),
                str_arg(payload, "start_id"),
                str_arg(payload, "initial_context"),
            )),
            "engine.execution_finish_plan" => Ok(engine_runtime::execution_finish_plan(
                payload.get("terminal").unwrap_or(&Value::Null),
                i64_arg(payload, "agents_run", 0),
                f64_arg(payload, "elapsed", 0.0),
                str_arg(payload, "final_output"),
                payload.get("error").unwrap_or(&Value::Null),
            )),
            "engine.parallel_merge" => Ok(json!(engine_runtime::parallel_merge(
                str_arg(payload, "context"),
                &string_vec_arg(payload, "outputs"),
            ))),
            "engine.parallel_branch_failure" => Ok(engine_runtime::parallel_branch_failure(
                str_arg(payload, "branch_id"),
                str_arg(payload, "error_type"),
                str_arg(payload, "error_msg"),
            )),
            "engine.branch_classifier_spec" => Ok(engine_runtime::branch_classifier_spec(
                str_arg(payload, "branch_id"),
                payload.get("node").unwrap_or(&Value::Null),
                str_arg(payload, "context"),
                &map_arg(payload, "labels"),
            )),
            "engine.fanout_prepare" => Ok(engine_runtime::fanout_prepare(
                payload.get("node").unwrap_or(&Value::Null),
                str_arg(payload, "execution_scope"),
                str_arg(payload, "fallback_suffix"),
            )),
            "engine.fanout_build_nodes" => Ok(engine_runtime::fanout_build_nodes(
                str_arg(payload, "scope"),
                &array_arg(payload, "specs"),
            )),
            "engine.fanout_finalize" => Ok(engine_runtime::fanout_finalize(
                str_arg(payload, "node_id"),
                str_arg(payload, "scope"),
                str_arg(payload, "context"),
                &string_vec_arg(payload, "spec_ids"),
                &map_arg(payload, "outputs"),
            )),
            "engine.human_gate_request_fragment" => {
                Ok(json!(engine_runtime::human_gate_request_fragment(
                    str_arg(payload, "value"),
                    str_arg(payload, "fallback"),
                )))
            }
            "engine.human_gate_request_id" => Ok(json!(engine_runtime::human_gate_request_id(
                str_arg(payload, "scope"),
                str_arg(payload, "node_id"),
                i64_arg(payload, "sequence", 1),
            ))),
            "engine.human_gate_prepare" => Ok(engine_runtime::human_gate_prepare(
                payload.get("node").unwrap_or(&Value::Null),
            )),
            "engine.human_gate_build_request" => Ok(engine_runtime::human_gate_build_request(
                payload.get("node_id").unwrap_or(&Value::Null),
                str_arg(payload, "label"),
                str_arg(payload, "mode"),
                str_arg(payload, "prompt"),
                str_arg(payload, "request_id"),
            )),
            "engine.human_gate_resolve" => Ok(engine_runtime::human_gate_resolve(
                payload.get("node_id").unwrap_or(&Value::Null),
                str_arg(payload, "label"),
                str_arg(payload, "mode"),
                str_arg(payload, "request_id"),
                str_arg(payload, "context"),
                bool_arg(payload, "cancelled", false),
                payload.get("answer").and_then(Value::as_str),
                bool_arg(payload, "approved", false),
            )),

            // ── recovery_runtime ────────────────────────────────────
            "journal.build_begin_events" => Ok(recovery_runtime::build_begin_events(
                payload.get("definition").unwrap_or(&Value::Null),
                str_arg(payload, "initial_context"),
                &map_arg(payload, "records"),
                str_arg(payload, "parent_run_id"),
                bool_arg(payload, "continuation", false),
                payload.get("launch_metadata"),
            )),
            "journal.validate_preparations" => recovery_runtime::validate_preparations(
                payload.get("preparations").unwrap_or(&Value::Null),
            )
            .map(|()| json!(true))
            .map_err(RpcError::recovery_refused),
            "journal.build_admit_event" => recovery_runtime::build_admit_event(
                str_arg(payload, "key"),
                str_arg(payload, "kind"),
                str_arg(payload, "digest"),
                payload.get("invocation_id"),
                payload.get("completion_binding"),
                payload.get("preparation"),
            )
            .map_err(RpcError::recovery_refused),
            "journal.verify_reconciled_record" => recovery_runtime::verify_reconciled_record(
                payload.get("admission").unwrap_or(&Value::Null),
                payload.get("record").unwrap_or(&Value::Null),
            )
            .map(|()| json!(true))
            .map_err(RpcError::recovery_refused),
            "recovery.build_completion_candidate" => recovery_runtime::build_completion_candidate(
                payload.get("event").unwrap_or(&Value::Null),
                payload.get("child_id").unwrap_or(&Value::Null),
                payload.get("user_id").unwrap_or(&Value::Null),
                payload.get("conversation_id").unwrap_or(&Value::Null),
                payload.get("parent_task_id").unwrap_or(&Value::Null),
                payload.get("archive_scope").unwrap_or(&Value::Null),
                payload.get("root_task_id").unwrap_or(&Value::Null),
                str_arg(payload, "nonce"),
                payload.get("preparation"),
            )
            .map_err(RpcError::recovery_refused),
            "recovery.verify_completion_envelope" => recovery_runtime::verify_completion_envelope(
                payload.get("completion").unwrap_or(&Value::Null),
                payload.get("admission").unwrap_or(&Value::Null),
            )
            .map_err(RpcError::recovery_refused),
            "recovery.validate_checkpoint_ack" => recovery_runtime::validate_checkpoint_ack(
                payload.get("ack").unwrap_or(&Value::Null),
                str_arg(payload, "expected_guard"),
                i64_arg(payload, "prev_version", 0),
            )
            .map(|()| json!(true))
            .map_err(RpcError::recovery_refused),
            "recovery.validate_actor_binding" => recovery_runtime::validate_actor_binding(
                payload.get("admission").unwrap_or(&Value::Null),
                i64_arg(payload, "owner", -1),
                payload.get("conversation_id").and_then(Value::as_str),
                payload.get("parent_task_id").and_then(Value::as_str),
                str_arg(payload, "missing_msg"),
                str_arg(payload, "mismatch_msg"),
            )
            .map_err(RpcError::recovery_refused),
            "recovery.validate_actor_frontier_inputs" => {
                let b_arr = array_arg(payload, "bounds");
                let b_refs: Vec<&Value> = b_arr.iter().collect();
                recovery_runtime::validate_actor_frontier_inputs(
                    payload.get("admission").unwrap_or(&Value::Null),
                    i64_arg(payload, "owner", -1),
                    str_arg(payload, "conversation_id"),
                    str_arg(payload, "parent_task_id"),
                    &b_refs,
                )
                .map_err(RpcError::recovery_refused)
            }
            "recovery.validate_actor_frontier_state" => {
                recovery_runtime::validate_actor_frontier_state(
                    payload.get("frontier").unwrap_or(&Value::Null),
                    payload.get("binding").unwrap_or(&Value::Null),
                    i64_arg(payload, "owner", -1),
                    str_arg(payload, "invocation_id"),
                )
                .map(|()| json!(true))
                .map_err(RpcError::recovery_refused)
            }
            "recovery.validate_aggregate_cut" => recovery_runtime::validate_aggregate_cut(
                payload.get("cut").unwrap_or(&Value::Null),
                &array_arg(payload, "admissions"),
                i64_arg(payload, "owner_user_id", -1),
                str_arg(payload, "parent_task_id"),
            )
            .map_err(RpcError::recovery_refused),
            "recovery.verify_actor_account_cut" => recovery_runtime::verify_actor_account_cut(
                payload.get("actor_cut").unwrap_or(&Value::Null),
                payload.get("snapshot_limits").unwrap_or(&Value::Null),
                payload.get("observed_account").unwrap_or(&Value::Null),
            )
            .map(|c| json!(c))
            .map_err(RpcError::recovery_refused),
            "recovery.validate_pending_file_tools" => {
                recovery_runtime::validate_pending_file_tools(
                    payload.get("frontier").unwrap_or(&Value::Null),
                    i64_arg(payload, "charged", 0),
                    payload.get("effect_origin"),
                )
                .map_err(RpcError::recovery_refused)
            }
            "continuation.build_human_request" => Ok(recovery_runtime::build_human_request(
                str_arg(payload, "run_id"),
                str_arg(payload, "key"),
                payload.get("node").unwrap_or(&Value::Null),
                str_arg(payload, "context"),
                str_arg(payload, "digest"),
                f64_arg(payload, "now_ts", 0.0),
            )),
            "continuation.parse_resolve_args" => recovery_runtime::parse_and_validate_resolve_args(
                str_arg(payload, "request_id"),
                payload.get("answer").unwrap_or(&Value::Null),
                str_arg(payload, "mode"),
                usize_arg(payload, "max_len", 0),
            )
            .map_err(RpcError::value),
            "continuation.plan_resolution" => Ok(recovery_runtime::plan_continuation_resolution(
                str_arg(payload, "request_id"),
                payload.get("answer").unwrap_or(&Value::Null),
                str_arg(payload, "mode"),
                str_arg(payload, "run_status"),
                &array_arg(payload, "events"),
                f64_arg(payload, "now_ts", 0.0),
                str_arg(payload, "claim_hex"),
            )),
            "continuation.plan_expire_wait" => Ok(recovery_runtime::plan_expire_wait(
                payload.get("last_event").unwrap_or(&Value::Null),
                f64_arg(payload, "now_ts", 0.0),
            )),
            "continuity.auto_resume_enabled" => Ok(json!(recovery_runtime::auto_resume_enabled(
                str_arg(payload, "raw"),
            ))),
            "continuity.is_retryable_storage_code" => Ok(json!(
                recovery_runtime::is_retryable_storage_code(str_arg(payload, "code"))
            )),
            "continuity.post_resume_event" => {
                Ok(recovery_runtime::build_continuity_post_resume_event(
                    bool_arg(payload, "acknowledged", false),
                    str_arg(payload, "successor"),
                ))
            }
            "continuity.failure_event" => Ok(recovery_runtime::build_continuity_failure_event(
                bool_arg(payload, "retryable", false),
                str_arg(payload, "error"),
            )),
            "recovery.run_id" => Ok(json!(recovery_runtime::recovery_run_id(str_arg(
                payload,
                "source_run_id"
            )))),
            "recovery.is_interrupted_run" => Ok(json!(recovery_runtime::is_interrupted_run(
                payload.get("run").unwrap_or(&Value::Null),
            ))),
            "recovery.scan_page" => recovery_runtime::scan_recovery_page(
                &array_arg(payload, "events"),
                bool_arg(payload, "is_original", false),
                &string_vec_arg(payload, "goal_formats"),
            )
            .map(Value::Array)
            .map_err(RpcError::run_recovery),
            "recovery.scan_claims" => recovery_runtime::scan_claim_events(
                &array_arg(payload, "events"),
                str_arg(payload, "current_successor"),
            )
            .map(|s| json!(s))
            .map_err(RpcError::run_recovery),
            "recovery.validate_boot_retirement" => recovery_runtime::validate_boot_retirement(
                payload.get("result").unwrap_or(&Value::Null),
            )
            .map_err(RpcError::storage_protocol),
            "recovery.match_source_bindings" => recovery_runtime::match_source_bindings(
                &map_arg(payload, "input_hashes"),
                &map_arg(payload, "pending_agents"),
            )
            .map(Value::Array)
            .map_err(RpcError::recovery_refused),
            "recovery.validate_pending_observation" => {
                recovery_runtime::validate_pending_observation(
                    str_arg(payload, "key"),
                    str_arg(payload, "kind"),
                    str_arg(payload, "input_hash"),
                    bool_arg(payload, "iteration_valid", false),
                    bool_arg(payload, "inputs_valid", false),
                    payload.get("expected"),
                    bool_arg(payload, "already_found", false),
                    payload.get("retained_value").unwrap_or(&Value::Null),
                    i64_arg(payload, "remaining_bytes", 0),
                )
                .map(|r| json!(r))
                .map_err(RpcError::recovery_refused)
            }
            "recovery.validate_receipt_account_match" => {
                recovery_runtime::validate_receipt_account_match(
                    payload.get("record").unwrap_or(&Value::Null),
                    payload.get("snapshot").unwrap_or(&Value::Null),
                )
                .map(|()| json!(true))
                .map_err(RpcError::value)
            }

            // ── runner_policy & chat flow helpers ───────────────────
            "runner.validate_config" => runner_policy::validate_runner_config(
                str_arg(payload, "worker_context_policy"),
                str_arg(payload, "model_routing_policy"),
                str_arg(payload, "model"),
            )
            .map(|()| json!(true))
            .map_err(RpcError::value),
            "runner.plan_model_route" => runner_policy::plan_model_route(
                payload.get("node").unwrap_or(&Value::Null),
                str_arg(payload, "selected_model"),
                str_arg(payload, "routing_policy"),
                str_arg(payload, "pinned_provider_id"),
                payload.get("owner_user_id").and_then(Value::as_i64),
                payload.get("tenant_id"),
                payload.get("native_provider_id").and_then(Value::as_str),
                payload.get("native_tenant_id"),
            )
            .map_err(RpcError::value),
            "runner.validate_allowed_tools" => {
                runner_policy::validate_allowed_tools(payload.get("node").unwrap_or(&Value::Null))
                    .map_err(RpcError::value)
            }
            "runner.model_switched_event" => Ok(runner_policy::model_switched_event(
                payload.get("node_id").unwrap_or(&Value::Null),
                str_arg(payload, "role"),
                payload.get("emits").unwrap_or(&Value::Null),
                str_arg(payload, "selected_model"),
                str_arg(payload, "resolved_model"),
                str_arg(payload, "route_role"),
                str_arg(payload, "route_tier"),
                payload.get("model_route").unwrap_or(&Value::Null),
            )),
            "runner.project_child_event" => Ok(Value::Array(runner_policy::project_child_event(
                payload.get("event").unwrap_or(&Value::Null),
                payload.get("node_id").unwrap_or(&Value::Null),
                str_arg(payload, "role"),
                payload.get("emits").unwrap_or(&Value::Null),
                payload.get("model_route").unwrap_or(&Value::Null),
            ))),
            "runner.project_completed_child" => Ok(runner_policy::project_completed_child(
                payload.get("child").unwrap_or(&Value::Null),
                str_arg(payload, "verdict_status"),
            )),
            "chat.launch_task_projection" => Ok(runner_policy::launch_task_projection(
                str_arg(payload, "projection"),
                str_arg(payload, "initial_phase"),
                str_arg(payload, "label"),
            )),
            "chat.launch_executor_policy" => Ok(runner_policy::launch_executor_policy(
                str_arg(payload, "projection"),
                str_arg(payload, "goal_worker_policy"),
            )),
            "chat.final_assistant_text" => Ok(json!(runner_policy::final_assistant_text(
                &array_arg(payload, "messages"),
                str_arg(payload, "fallback_final"),
            ))),
            "chat.last_vu_user_content" => Ok(json!(runner_policy::last_vu_user_content(
                &array_arg(payload, "messages"),
            ))),
            "chat.build_terminal_events" => Ok(runner_policy::build_chat_terminal_events(
                i64_arg(payload, "iterations", 0),
                str_arg(payload, "stop_reason"),
                str_arg(payload, "finish_reason"),
                str_arg(payload, "projection"),
                payload.get("outcome").unwrap_or(&Value::Null),
                payload.get("usage").unwrap_or(&Value::Null),
                payload.get("error"),
                payload.get("model"),
            )),
            "chat.unavailable_failure_spec" => Ok(runner_policy::unavailable_failure_spec(
                payload.get("config").unwrap_or(&Value::Null),
            )),
            "chat.autopilot_closeout_plan" => Ok(runner_policy::autopilot_closeout_plan(
                str_arg(payload, "task_id"),
                str_arg(payload, "task_goal_run_id"),
                str_arg(payload, "run_id_from_result"),
                str_arg(payload, "category"),
                str_arg(payload, "stop_reason"),
                str_arg(payload, "report"),
                str_arg(payload, "full_report"),
            )),
            "chat.sink_flow_iteration_plan" => Ok(runner_policy::sink_flow_iteration_plan(
                payload.get("event").unwrap_or(&Value::Null),
                str_arg(payload, "prev_phase"),
            )),
            "chat.sink_finalize_turn" => Ok(runner_policy::sink_finalize_turn(
                payload.get("event").unwrap_or(&Value::Null),
                str_arg(payload, "cur_content"),
                str_arg(payload, "cur_thinking"),
            )),
            "chat.build_live_turn_message" => Ok(runner_policy::build_live_turn_message(
                payload.get("event").unwrap_or(&Value::Null),
                payload.get("goal_run_id").and_then(Value::as_str),
            )),
            "chat.adapter_init_state" => Ok(runner_policy::adapter_init_state(
                str_arg(payload, "vu_run_id"),
                bool_arg(payload, "vu_flow", false),
                str_arg(payload, "projection"),
            )),

            // ── service_plane ───────────────────────────────────────
            "service.composer_finalize" => Ok(service_plane::composer_finalize(
                payload.get("data").unwrap_or(&Value::Null),
                payload.get("current"),
            )),
            "service.sort_definition_summaries" => Ok(Value::Array(
                service_plane::sort_definition_summaries(&array_arg(payload, "entries")),
            )),
            "service.parse_store_mutation_result" => service_plane::parse_store_mutation_result(
                payload.get("value").unwrap_or(&Value::Null),
            )
            .map_err(RpcError::runtime),
            "service.outcome_details" => Ok(service_plane::outcome_details(
                payload.get("outcome").unwrap_or(&Value::Null),
            )),
            "service.classify_durable_finalization" => {
                Ok(service_plane::classify_durable_finalization(
                    str_arg(payload, "run_id"),
                    bool_arg(payload, "transition_ok", false),
                    str_arg(payload, "transition_reason"),
                    str_arg(payload, "transition_status"),
                ))
            }
            "service.classify_runtime_abort" => Ok(service_plane::classify_runtime_abort(
                str_arg(payload, "task_id"),
                bool_arg(payload, "aborted", false),
                payload.get("task"),
            )),
            "service.plan_abort_continuation" => Ok(service_plane::plan_abort_continuation(
                &array_arg(payload, "events"),
                str_arg(payload, "run_id"),
            )),
            "service.mutation_payload_fields" => Ok(service_plane::mutation_payload_fields_table()),
            "service.normalize_run_replay_cursor" => {
                Ok(json!(service_plane::normalize_run_replay_cursor(
                    payload.get("cursor").unwrap_or(&Value::Null),
                )))
            }
            "service.browser_request_contracts" => Ok(service_plane::browser_request_contracts(
                &map_arg(payload, "endpoints"),
                &map_arg(payload, "response_options"),
                &map_arg(payload, "client_methods"),
                &map_arg(payload, "required_fields"),
                i64_arg(payload, "api_major", 4),
            )),
            "service.event_sink_plan" => Ok(service_plane::event_sink_plan(
                payload.get("event").unwrap_or(&Value::Null),
                bool_arg(payload, "persist_deltas", false),
                bool_arg(payload, "has_durable", false),
            )),
            "service.encode_native_graph_open" => {
                Ok(json!(service_plane::encode_native_graph_open(
                    i64_arg(payload, "owner_user_id", 0),
                    str_arg(payload, "tenant_id"),
                    str_arg(payload, "task_id"),
                    &map_arg(payload, "nodes"),
                    &array_arg(payload, "edges"),
                )))
            }

            other => Err(RpcError::value(format!(
                "unknown tofu-orchestration RPC operation: {other}"
            ))),
        }
    }
}
