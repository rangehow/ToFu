#![forbid(unsafe_code)]
//! JSON-RPC surface for the static DAG pump, topology tracker, write-lease
//! arbitration and topology-board projection (`pd_dag_*`).
//!
//! Responsibility: marshal the pure state machines in
//! [`crate::dag_pump`] and [`crate::topology_tracker`] to and from JSON so the
//! resident execution host can drive them through one deterministic,
//! clock-injected interface. The functions themselves never read the clock and
//! never touch storage: the caller supplies `now_ms`, persists the returned
//! node map and applies the returned effects only after its CAS commit wins.
//!
//! Invariants: node maps round-trip as deterministically ordered JSON objects;
//! no `HashMap` participates in state or serialization.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::dag_pump::{
    apply_redline_resolution_to_dag, cancel_directive_subtree, compile_dag_plan,
    compute_project_context_sha256, evaluate_coordinator_wake_if_settled, on_worker_code_complete,
    on_worker_verification_failed, on_worker_verified_success, park_node_for_redline,
    pump_ready_frontier, reconcile_dag_revision, refresh_dependency_blockers, AbortWorkerCommand,
    NodeInputSpec, RedlineNodeResolution, TransitionEffects,
};
use crate::error::{ProjectError, ProjectResult};
use crate::topology_tracker::{
    build_topology_board_snapshot, mark_worker_running, record_worker_step_heartbeat,
    sweep_stalled_workers, DagTaskNode, TaskNodeState,
};

fn required<'a>(payload: &'a Value, key: &str) -> ProjectResult<&'a Value> {
    payload
        .get(key)
        .ok_or_else(|| ProjectError::value(format!("missing field {key}")))
}

fn required_str<'a>(payload: &'a Value, key: &str) -> ProjectResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ProjectError::value(format!("missing string field {key}")))
}

fn required_i64(payload: &Value, key: &str) -> ProjectResult<i64> {
    payload
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| ProjectError::value(format!("missing integer field {key}")))
}

fn required_u64(payload: &Value, key: &str) -> ProjectResult<u64> {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| ProjectError::value(format!("missing unsigned field {key}")))
}

fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn required_usize(payload: &Value, key: &str) -> ProjectResult<usize> {
    let raw = payload
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| ProjectError::value(format!("missing slot field {key}")))?;
    usize::try_from(raw).map_err(|_| {
        ProjectError::value(format!(
            "slot field {key} is out of range for this host: {raw}"
        ))
    })
}

fn parse_nodes(payload: &Value, key: &str) -> ProjectResult<BTreeMap<String, DagTaskNode>> {
    let raw = required(payload, key)?;
    let mut nodes = BTreeMap::new();
    let decode = |value: &Value| -> ProjectResult<DagTaskNode> {
        serde_json::from_value(value.clone())
            .map_err(|error| ProjectError::value(format!("invalid DAG node: {error}")))
    };
    let insert = |nodes: &mut BTreeMap<String, DagTaskNode>, node: DagTaskNode| {
        let node_id = node.node_id.clone();
        if nodes.insert(node_id.clone(), node).is_some() {
            return Err(ProjectError::value(format!(
                "duplicate DAG node id '{node_id}' in {key}"
            )));
        }
        Ok(())
    };
    match raw {
        Value::Array(items) => {
            for item in items {
                let node = decode(item)?;
                insert(&mut nodes, node)?;
            }
        }
        Value::Object(map) => {
            for (map_key, value) in map {
                let node = decode(value)?;
                if map_key != &node.node_id {
                    return Err(ProjectError::value(format!(
                        "DAG node in {key} is keyed '{map_key}' but declares node id '{}'",
                        node.node_id
                    )));
                }
                insert(&mut nodes, node)?;
            }
        }
        _ => return Err(ProjectError::value("nodes must be an object or array")),
    }
    Ok(nodes)
}

fn nodes_json(nodes: &BTreeMap<String, DagTaskNode>) -> ProjectResult<Value> {
    let mut out = Map::new();
    for (id, node) in nodes {
        let serialized = serde_json::to_value(node).map_err(|error| {
            ProjectError::runtime(format!("DAG node '{id}' serialize: {error}"))
        })?;
        out.insert(id.clone(), serialized);
    }
    Ok(Value::Object(out))
}

fn effects_json(effects: &TransitionEffects) -> ProjectResult<Value> {
    serde_json::to_value(effects)
        .map_err(|error| ProjectError::runtime(format!("transition effects serialize: {error}")))
}

fn parse_specs(payload: &Value) -> ProjectResult<Vec<NodeInputSpec>> {
    serde_json::from_value(required(payload, "specs")?.clone())
        .map_err(|error| ProjectError::value(format!("invalid node specs: {error}")))
}

fn source_directive(payload: &Value) -> Option<String> {
    opt_str(payload, "source_directive_id").map(str::to_owned)
}

fn parse_resolution(raw: &Value) -> ProjectResult<RedlineNodeResolution> {
    serde_json::from_value(raw.clone())
        .map_err(|error| ProjectError::value(format!("invalid redline resolution: {error}")))
}

/// `pd_dag_compile_and_pump`: compile a fresh DAG, or reconcile it against the
/// caller's previous revision when `previous_nodes` is supplied.
pub fn compile_and_pump(payload: &Value) -> ProjectResult<Value> {
    let project_path = required_str(payload, "project_path")?;
    let dag_revision = required_u64(payload, "dag_revision")?;
    let max_parallel_slots = required_usize(payload, "max_parallel_slots")?;
    let now_ms = required_i64(payload, "now_ms")?;
    let specs = parse_specs(payload)?;

    if payload.get("previous_nodes").is_some() {
        let prev = parse_nodes(payload, "previous_nodes")?;
        let (nodes, effects) = reconcile_dag_revision(
            project_path,
            &prev,
            dag_revision,
            source_directive(payload),
            specs,
            max_parallel_slots,
            now_ms,
        )
        .map_err(ProjectError::value)?;
        return Ok(json!({
            "nodes": nodes_json(&nodes)?,
            "effects": effects_json(&effects)?,
        }));
    }

    let mut nodes = compile_dag_plan(dag_revision, source_directive(payload), specs)
        .map_err(ProjectError::value)?;
    let spawn_commands = pump_ready_frontier(project_path, &mut nodes, max_parallel_slots, now_ms);
    let coordinator_wake = evaluate_coordinator_wake_if_settled(dag_revision, &nodes);
    Ok(json!({
        "nodes": nodes_json(&nodes)?,
        "effects": effects_json(&TransitionEffects {
            spawn_commands,
            abort_commands: Vec::new(),
            coordinator_wake,
        })?,
    }))
}

pub fn mark_running(payload: &Value) -> ProjectResult<Value> {
    let mut nodes = parse_nodes(payload, "nodes")?;
    mark_worker_running(
        &mut nodes,
        required_str(payload, "node_id")?,
        required_str(payload, "worker_conv_id")?.to_owned(),
        required_str(payload, "attempt_id")?.to_owned(),
        required_i64(payload, "now_ms")?,
    )
    .map_err(ProjectError::value)?;
    Ok(json!({ "nodes": nodes_json(&nodes)? }))
}

/// Decode the optional `touched_files_delta` step counter.
///
/// The pump keeps a saturating `u32` counter, so an out-of-range or non-integer
/// delta is a governed rejection here instead of a silent wrap at the RPC
/// boundary. An absent (or null) field means "no new files touched".
fn touched_files_delta(payload: &Value) -> ProjectResult<u32> {
    match payload.get("touched_files_delta") {
        None | Some(Value::Null) => Ok(0),
        Some(value) => {
            let raw = value.as_u64().ok_or_else(|| {
                ProjectError::value("touched_files_delta must be a non-negative integer")
            })?;
            u32::try_from(raw).map_err(|_| {
                ProjectError::value(format!(
                    "touched_files_delta {raw} exceeds the u32 step counter range"
                ))
            })
        }
    }
}

pub fn step_heartbeat(payload: &Value) -> ProjectResult<Value> {
    let mut nodes = parse_nodes(payload, "nodes")?;
    let touched = touched_files_delta(payload)?;
    record_worker_step_heartbeat(
        &mut nodes,
        required_str(payload, "node_id")?,
        opt_str(payload, "tool_name").map(str::to_owned),
        touched,
        required_i64(payload, "now_ms")?,
    )
    .map_err(ProjectError::value)?;
    Ok(json!({ "nodes": nodes_json(&nodes)? }))
}

pub fn on_code_complete(payload: &Value) -> ProjectResult<Value> {
    let mut nodes = parse_nodes(payload, "nodes")?;
    on_worker_code_complete(
        &mut nodes,
        required_str(payload, "node_id")?,
        opt_str(payload, "checkpoint_sha").map(str::to_owned),
        required_i64(payload, "now_ms")?,
    )
    .map_err(ProjectError::value)?;
    Ok(json!({ "nodes": nodes_json(&nodes)? }))
}

/// `pd_dag_on_verified`: the verifier's verdict. `ok=true` needs the worker
/// conversation id; `ok=false` needs the failure code and summary.
pub fn on_verified(payload: &Value) -> ProjectResult<Value> {
    let project_path = required_str(payload, "project_path")?;
    let dag_revision = required_u64(payload, "dag_revision")?;
    let max_parallel_slots = required_usize(payload, "max_parallel_slots")?;
    let now_ms = required_i64(payload, "now_ms")?;
    let node_id = required_str(payload, "node_id")?.to_owned();
    let ok = payload
        .get("ok")
        .and_then(Value::as_bool)
        .ok_or_else(|| ProjectError::value("missing boolean field ok"))?;
    let mut nodes = parse_nodes(payload, "nodes")?;

    let effects = if ok {
        on_worker_verified_success(
            project_path,
            dag_revision,
            &mut nodes,
            &node_id,
            required_str(payload, "worker_conv_id")?.to_owned(),
            opt_str(payload, "landed_sha").map(str::to_owned),
            max_parallel_slots,
            now_ms,
        )
    } else {
        on_worker_verification_failed(
            project_path,
            dag_revision,
            &mut nodes,
            &node_id,
            opt_str(payload, "error_code")
                .unwrap_or("VERIFICATION_FAILED")
                .to_owned(),
            required_str(payload, "error_summary")?.to_owned(),
            max_parallel_slots,
            now_ms,
        )
    }
    .map_err(ProjectError::value)?;

    Ok(json!({
        "nodes": nodes_json(&nodes)?,
        "effects": effects_json(&effects)?,
    }))
}

pub fn park_redline(payload: &Value) -> ProjectResult<Value> {
    let mut nodes = parse_nodes(payload, "nodes")?;
    let effects = park_node_for_redline(
        required_str(payload, "project_path")?,
        &mut nodes,
        required_str(payload, "node_id")?,
        required_str(payload, "decision_id")?.to_owned(),
        required_i64(payload, "expires_at_ms")?,
        required_usize(payload, "max_parallel_slots")?,
        required_i64(payload, "now_ms")?,
    )
    .map_err(ProjectError::value)?;
    Ok(json!({
        "nodes": nodes_json(&nodes)?,
        "effects": effects_json(&effects)?,
    }))
}

pub fn resolve_redline(payload: &Value) -> ProjectResult<Value> {
    let mut nodes = parse_nodes(payload, "nodes")?;
    let resolution = parse_resolution(required(payload, "resolution")?)?;
    let effects = apply_redline_resolution_to_dag(
        required_str(payload, "project_path")?,
        required_u64(payload, "dag_revision")?,
        &mut nodes,
        required_str(payload, "node_id")?,
        resolution,
        required_usize(payload, "max_parallel_slots")?,
        required_i64(payload, "now_ms")?,
    )
    .map_err(ProjectError::value)?;
    Ok(json!({
        "nodes": nodes_json(&nodes)?,
        "effects": effects_json(&effects)?,
    }))
}

pub fn cancel_directive(payload: &Value) -> ProjectResult<Value> {
    let mut nodes = parse_nodes(payload, "nodes")?;
    let effects = cancel_directive_subtree(
        required_str(payload, "project_path")?,
        required_u64(payload, "dag_revision")?,
        &mut nodes,
        required_str(payload, "directive_id")?,
        required_str(payload, "reason")?,
        required_usize(payload, "max_parallel_slots")?,
        required_i64(payload, "now_ms")?,
    );
    Ok(json!({
        "nodes": nodes_json(&nodes)?,
        "effects": effects_json(&effects)?,
    }))
}

pub fn watchdog_sweep(payload: &Value) -> ProjectResult<Value> {
    let mut nodes = parse_nodes(payload, "nodes")?;
    let now_ms = required_i64(payload, "now_ms")?;
    let project_path = required_str(payload, "project_path")?;
    let max_parallel_slots = required_usize(payload, "max_parallel_slots")?;
    let dag_revision = payload
        .get("dag_revision")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| nodes.values().map(|n| n.dag_revision).max().unwrap_or(1));

    let active_convs: BTreeMap<String, String> = nodes
        .iter()
        .filter_map(|(id, node)| match &node.state {
            TaskNodeState::Running { worker_conv_id, .. }
            | TaskNodeState::Verifying { worker_conv_id, .. } => {
                Some((id.clone(), worker_conv_id.clone()))
            }
            _ => None,
        })
        .collect();

    let report = sweep_stalled_workers(&mut nodes, now_ms);
    let mut abort_commands = Vec::new();
    for node_id in report
        .requeued_node_ids
        .iter()
        .chain(report.permanently_failed_node_ids.iter())
    {
        if let Some(worker_conv_id) = active_convs.get(node_id) {
            if report.abort_conv_ids.contains(worker_conv_id) {
                let reason = if report.no_progress_node_ids.contains(node_id) {
                    "Watchdog recovered stalled worker (no forward progress)".to_owned()
                } else {
                    "Watchdog recovered stalled worker".to_owned()
                };
                abort_commands.push(AbortWorkerCommand {
                    node_id: node_id.clone(),
                    worker_conv_id: worker_conv_id.clone(),
                    reason,
                });
            }
        }
    }

    refresh_dependency_blockers(&mut nodes);
    let spawn_commands = pump_ready_frontier(project_path, &mut nodes, max_parallel_slots, now_ms);
    let coordinator_wake = evaluate_coordinator_wake_if_settled(dag_revision, &nodes);
    let effects = TransitionEffects {
        spawn_commands: spawn_commands.clone(),
        abort_commands,
        coordinator_wake,
    };

    let report_val = serde_json::to_value(&report)
        .map_err(|error| ProjectError::runtime(format!("watchdog report serialize: {error}")))?;
    let spawn_val = serde_json::to_value(&spawn_commands)
        .map_err(|error| ProjectError::runtime(format!("spawn commands serialize: {error}")))?;

    Ok(json!({
        "nodes": nodes_json(&nodes)?,
        "report": report_val,
        "effects": effects_json(&effects)?,
        "spawn_commands": spawn_val,
    }))
}

pub fn board_snapshot(payload: &Value) -> ProjectResult<Value> {
    let nodes = parse_nodes(payload, "nodes")?;
    let max_parallel_slots = payload
        .get("max_parallel_slots")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(0);
    let dag_revision = required_u64(payload, "dag_revision")?;
    let snapshot = build_topology_board_snapshot(dag_revision, &nodes, max_parallel_slots);
    let mut value = serde_json::to_value(&snapshot)
        .map_err(|error| ProjectError::value(format!("invalid board snapshot: {error}")))?;
    // The redline proposal binds this exact fingerprint; a coordinator reads it
    // from the board instead of inventing its own context hash.
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "contextSha256".to_owned(),
            Value::String(compute_project_context_sha256(dag_revision, &nodes)),
        );
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(id: &str, deps: Vec<&str>, reads: Vec<&str>, writes: Vec<&str>) -> Value {
        json!({
            "nodeId": id,
            "title": id,
            "promptSpec": format!("Implement {id}"),
            "dependsOn": deps,
            "readScopes": reads,
            "writeScopes": writes,
            "acceptanceChecks": ["cargo test"],
        })
    }

    #[test]
    fn compile_pump_and_board_round_trip_through_json() {
        let compiled = compile_and_pump(&json!({
            "project_path": "/repo",
            "dag_revision": 1,
            "max_parallel_slots": 2,
            "now_ms": 1_000,
            "specs": [
                spec("a", vec![], vec![], vec!["src/a"]),
                spec("b", vec![], vec![], vec!["src/b"]),
            ],
        }))
        .expect("compile and pump");
        assert_eq!(
            compiled["effects"]["spawnCommands"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(compiled["nodes"]["a"]["state"]["status"] == json!("admitting"));

        let board = board_snapshot(&json!({
            "dag_revision": 1,
            "nodes": compiled["nodes"],
            "max_parallel_slots": 2,
        }))
        .expect("board");
        assert_eq!(board["saturation"]["saturationPct"], json!(100));
        assert_eq!(board["waves"].as_array().unwrap().len(), 1);
        assert_eq!(
            board["contextSha256"].as_str().map(str::len),
            Some(64),
            "the board publishes the redline context fingerprint"
        );
    }

    #[test]
    fn mark_running_heartbeat_and_finish_round_trip() {
        let compiled = compile_and_pump(&json!({
            "project_path": "/repo",
            "dag_revision": 1,
            "max_parallel_slots": 1,
            "now_ms": 1_000,
            "specs": [spec("a", vec![], vec![], vec!["src/a"])],
        }))
        .unwrap();
        let running = mark_running(&json!({
            "nodes": compiled["nodes"],
            "node_id": "a",
            "worker_conv_id": "conv-a",
            "attempt_id": "attempt-a",
            "now_ms": 1_100,
        }))
        .unwrap();
        assert_eq!(running["nodes"]["a"]["state"]["status"], json!("running"));

        let heartbeat = step_heartbeat(&json!({
            "nodes": running["nodes"],
            "node_id": "a",
            "tool_name": "run_command",
            "touched_files_delta": 3,
            "now_ms": 2_000,
        }))
        .unwrap();
        assert_eq!(heartbeat["nodes"]["a"]["state"]["step_count"], json!(1));
        assert_eq!(
            heartbeat["nodes"]["a"]["state"]["last_tool_name"],
            json!("run_command")
        );

        let verifying = on_code_complete(&json!({
            "nodes": heartbeat["nodes"],
            "node_id": "a",
            "checkpoint_sha": "sha-a",
            "now_ms": 3_000,
        }))
        .unwrap();
        let verified = on_verified(&json!({
            "project_path": "/repo",
            "dag_revision": 1,
            "nodes": verifying["nodes"],
            "node_id": "a",
            "worker_conv_id": "conv-a",
            "landed_sha": "sha-a",
            "ok": true,
            "max_parallel_slots": 1,
            "now_ms": 4_000,
        }))
        .unwrap();
        assert_eq!(
            verified["nodes"]["a"]["state"]["status"],
            json!("succeeded")
        );
        assert_eq!(
            verified["effects"]["coordinatorWake"]["wake_reason"],
            json!("dag_all_terminal")
        );
    }
}
