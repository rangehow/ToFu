use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use crate::execution_identity::public_execution_fields;

use super::*;

pub fn without_client_plan_authority(
    projection: &Map<String, Value>,
    reserved_keys: &BTreeSet<String>,
    allow_proposed_plan: bool,
) -> Map<String, Value> {
    let mut result = public_execution_fields(projection, reserved_keys);
    result.remove("planExecution");
    if !allow_proposed_plan {
        result.remove("proposedPlan");
    }
    result
}

/// Validate `execute_plan` request inputs and source turn eligibility.
pub fn validate_execute_plan_request(data: &Map<String, Value>) -> Result<Value, (String, String)> {
    let command_id = data.get("commandId").and_then(Value::as_str).unwrap_or("");
    if command_id.is_empty() {
        return Err(("commandId".to_owned(), "commandId required".to_owned()));
    }
    let Some(expected) = data
        .get("expectedProjectionRevision")
        .filter(|v| !v.is_null())
    else {
        return Err((
            "expectedProjectionRevision".to_owned(),
            "expectedProjectionRevision required".to_owned(),
        ));
    };
    let plan_id = data.get("planId").and_then(Value::as_str).unwrap_or("");
    if plan_id.is_empty() {
        return Err(("planId".to_owned(), "planId required".to_owned()));
    }
    let context_mode = data
        .get("contextMode")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(context_mode, "current" | "fresh") {
        return Err((
            "contextMode".to_owned(),
            "contextMode must be current or fresh".to_owned(),
        ));
    }
    let raw_config = match data.get("config") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        _ => return Err(("config".to_owned(), "config object required".to_owned())),
    };
    Ok(json!({
        "commandId": command_id,
        "expectedProjectionRevision": expected,
        "planId": plan_id,
        "contextMode": context_mode,
        "config": Value::Object(raw_config),
    }))
}

pub fn validate_execute_plan_source(
    source: &Map<String, Value>,
    expected_revision: i64,
    expected_plan_id: &str,
) -> Result<Value, (String, String)> {
    let source_revision = source
        .get("projectionRevision")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if source_revision != expected_revision {
        return Err((
            "conflict:stale_projection".to_owned(),
            "The proposed plan changed before execution was accepted.".to_owned(),
        ));
    }
    let actor = source.get("actor").and_then(Value::as_str).unwrap_or("");
    if !matches!(actor, "assistant" | "planner") {
        return Err((
            "bad_request".to_owned(),
            "plan source must be an assistant or planner turn".to_owned(),
        ));
    }
    if source.get("status").and_then(Value::as_str) != Some("completed") {
        return Err((
            "bad_request".to_owned(),
            "plan source must be completed".to_owned(),
        ));
    }
    let Some(proposed_plan) = source
        .get("projection")
        .and_then(Value::as_object)
        .and_then(|p| p.get("proposedPlan"))
        .and_then(Value::as_object)
    else {
        return Err((
            "bad_request".to_owned(),
            "turn has no authoritative proposed plan".to_owned(),
        ));
    };
    let plan_id = proposed_plan
        .get("planId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if plan_id != expected_plan_id {
        return Err((
            "conflict:stale_projection".to_owned(),
            "The selected plan no longer matches the source turn.".to_owned(),
        ));
    }
    Ok(json!({
        "sourceRevision": source_revision,
        "planId": plan_id,
        "planText": proposed_plan.get("text").cloned().unwrap_or(Value::Null),
    }))
}

pub fn prepare_execute_plan_config(config: &Map<String, Value>) -> Map<String, Value> {
    let mut out = config.clone();
    out.remove("_goalRecoverySourceRunId");
    out.remove("_goalRecoveryAbortAfterTs");
    out.remove(ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY);
    out.insert("planMode".to_owned(), Value::Bool(false));
    out.insert("humanGuidanceEnabled".to_owned(), Value::Bool(true));
    out.insert("autopilot".to_owned(), Value::Bool(false));
    out.insert("autopilotEnabled".to_owned(), Value::Bool(false));
    out.insert("imageGenMode".to_owned(), Value::Bool(false));
    out.insert("activeFlow".to_owned(), Value::String(String::new()));
    for key in ["flowDefinition", "flowBuiltin", "flowId"] {
        out.remove(key);
    }
    out
}

/// Extract authoritative plan fields (`proposedPlan`, `planExecution`) from a projection.
pub fn extract_preserved_plan_fields(current_projection: Option<&Value>) -> Map<String, Value> {
    let mut preserved = Map::new();
    if let Some(cp) = current_projection.and_then(Value::as_object) {
        for field in ["proposedPlan", "planExecution"] {
            if let Some(v) = cp.get(field).filter(|v| v.is_object()) {
                preserved.insert(field.to_owned(), v.clone());
            }
        }
    }
    preserved
}

/// Validate `update_turn` request parameters and collect authoritative plan fields to preserve.
pub fn validate_update_turn_request(
    body: &Map<String, Value>,
    current_projection: Option<&Value>,
) -> Result<Value, (String, String)> {
    let expected = body.get("expectedProjectionRevision");
    if expected.is_none() || expected.is_some_and(Value::is_null) {
        return Err((
            "expectedProjectionRevision".to_owned(),
            "expectedProjectionRevision required".to_owned(),
        ));
    }
    if !body.get("projection").is_some_and(Value::is_object) {
        return Err((
            "projection".to_owned(),
            "projection object required".to_owned(),
        ));
    }
    Ok(
        json!({"preservedPlanFields": Value::Object(extract_preserved_plan_fields(current_projection))}),
    )
}

/// Assemble `execute_plan` `create_turn_pair` kwargs and dispatch config.
pub fn plan_execute_plan_turn_args(
    source: &Map<String, Value>,
    command_id: &str,
    turn_id: &str,
    handoff: &Value,
    request_started_at: f64,
) -> Value {
    let lane_id = source
        .get("laneId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    let dispatch_patch = durable_dispatch_config(&Map::new(), request_started_at);
    json!({
        "dispatchPatch": Value::Object(dispatch_patch),
        "kwargs": {
            "command_id": command_id,
            "input_projection": {"content": "", "planExecution": handoff},
            "lane_id": lane_id,
            "parent_turn_id": turn_id,
            "kind": "plan_execution_result",
            "output_actor": "assistant",
            "input_actor": "human",
            "input_kind": "plan_execution",
            "require_parent_is_lane_tail": true,
            "conversation_defaults": {
                "settings": {
                    "planMode": false,
                    "autopilotEnabled": false,
                    "activeFlow": "",
                    "imageGenMode": false,
                }
            },
            "dispatch_mode": crate::dispatch_contract::CONVERSATION_EXECUTOR_DISPATCH_MODE,
        }
    })
}
