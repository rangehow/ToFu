//! Pure-Rust agent runner policy & chat flow projection helpers
//! (`agent_runner`, `chat_launch`, `chat_completion`, `chat_failure`,
//! `chat_autopilot`, `chat_event_sink`, `chat_live_turn`,
//! `chat_flow_adapter`, `chat_flow_runtime`).

use serde_json::{json, Map, Value};

use crate::chat_projection::unavailable_selected_flow_reference;
use crate::loop_engine::{BUDGET_POLICY_BOUNDED, BUDGET_POLICY_CHECKPOINT_EXTEND};
use crate::runtime_state::classify_orchestration_tool_usage as classify_tool_usage;
use crate::specs::resolve_node_runtime_param;
use crate::usage_accounting::project_child_accounting;

const TURN_META_KEYS: &[&str] = &[
    "flowProjection",
    "turnRole",
    "emits",
    "vuMsgId",
    "autopilotRunId",
];

const CHILD_PROJECTION_KEYS: &[&str] = &[
    "content",
    "thinking",
    "segments",
    "toolRounds",
    "finishReason",
    "streamState",
    "error",
    "model",
    "modifiedFiles",
    "modifiedFileList",
];

// ── Agent Runner policy (agent_runner) ───────────────────────────────

pub fn validate_runner_config(
    worker_context_policy: &str,
    model_routing_policy: &str,
    model: &str,
) -> Result<(), String> {
    if !matches!(worker_context_policy, "handoff" | "conversation") {
        return Err(format!(
            "unsupported worker context policy: '{worker_context_policy}'"
        ));
    }
    if !matches!(model_routing_policy, "selected" | "role_tier") {
        return Err(format!(
            "unsupported orchestration model routing policy: '{model_routing_policy}'"
        ));
    }
    if model_routing_policy == "selected" && model.is_empty() {
        return Err("selected-model orchestration requires a model".to_string());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn plan_model_route(
    node: &Value,
    selected_model: &str,
    routing_policy: &str,
    pinned_provider_id: &str,
    owner_user_id: Option<i64>,
    tenant_id: Option<&Value>,
    native_provider_id: Option<&str>,
    native_tenant_id: Option<&Value>,
) -> Result<Value, String> {
    let role = node
        .get("role")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("general");
    let tier = resolve_node_runtime_param(node, "tier")
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("standard")
        .to_string();
    let raw_override = resolve_node_runtime_param(node, "model_override");
    let override_str = match &raw_override {
        Value::Null => String::new(),
        Value::String(s) if s.chars().count() <= 256 => s.trim().to_string(),
        _ => return Err("node model_override must be a bounded model id".to_string()),
    };

    if routing_policy == "selected" {
        if !override_str.is_empty() && override_str != selected_model {
            return Err("node model override conflicts with selected-model authority".to_string());
        }
        return Ok(json!({
            "resolved": true,
            "route": {
                "selected_model": selected_model,
                "resolved_model": selected_model,
                "role": role,
                "tier": tier,
                "kind": "selected",
            },
        }));
    }
    if !override_str.is_empty() {
        return Ok(json!({
            "resolved": true,
            "route": {
                "selected_model": selected_model,
                "resolved_model": override_str,
                "role": role,
                "tier": tier,
                "kind": "selected",
            },
        }));
    }

    let mut resolver_kwargs = Map::new();
    resolver_kwargs.insert("role".into(), json!(role));
    let mut provider_id = pinned_provider_id.to_string();
    if let Some(uid) = owner_user_id {
        resolver_kwargs.insert("owner_user_id".into(), json!(uid));
        resolver_kwargs.insert(
            "tenant_id".into(),
            tenant_id.cloned().unwrap_or(Value::Null),
        );
        if let Some(np) = native_provider_id {
            provider_id = np.to_string();
        }
        if let Some(nt) = native_tenant_id {
            resolver_kwargs.insert("tenant_id".into(), nt.clone());
        }
    }
    resolver_kwargs.insert("provider_id".into(), json!(provider_id));

    Ok(json!({
        "resolved": false,
        "role": role,
        "tier": tier,
        "selected_model": selected_model,
        "resolver_kwargs": Value::Object(resolver_kwargs),
    }))
}

pub fn validate_allowed_tools(node: &Value) -> Result<Value, String> {
    let allowed = resolve_node_runtime_param(node, "tools");
    if allowed.is_null() {
        return Ok(Value::Null);
    }
    let Some(arr) = allowed.as_array() else {
        return Err("node tools must be a bounded list of tool names".to_string());
    };
    if arr.len() > 128 {
        return Err("node tools must be a bounded list of tool names".to_string());
    }
    let mut names = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err("node tools must be a bounded list of tool names".to_string());
        };
        if s.trim().is_empty() || s.chars().count() > 256 {
            return Err("node tools must be a bounded list of tool names".to_string());
        }
        names.push(Value::String(s.to_string()));
    }
    Ok(Value::Array(names))
}

#[allow(clippy::too_many_arguments)]
pub fn model_switched_event(
    node_id: &Value,
    role: &str,
    emits: &Value,
    selected_model: &str,
    resolved_model: &str,
    route_role: &str,
    route_tier: &str,
    model_route_proj: &Value,
) -> Value {
    json!({
        "type": "step_phase",
        "node_id": node_id,
        "role": role,
        "emits": emits,
        "phase": "working",
        "detail": format!(
            "Model routing: {selected_model} \u{2192} {resolved_model} ({route_role}, {route_tier})"
        ),
        "detailKey": "stream.phase.modelRouted",
        "detailArgs": {
            "from": selected_model,
            "to": resolved_model,
            "role": route_role,
            "tier": route_tier,
        },
        "model": resolved_model,
        "modelRoute": model_route_proj,
    })
}

pub fn project_child_event(
    event: &Value,
    node_id: &Value,
    role: &str,
    emits: &Value,
    model_route_proj: &Value,
) -> Vec<Value> {
    let Some(ev) = event.as_object() else {
        return Vec::new();
    };
    let kind = ev.get("type").and_then(Value::as_str).unwrap_or("");
    if matches!(
        kind,
        "round_start" | "round_end" | "delta_reset" | "retry_reset"
    ) {
        return vec![json!({
            "type": "step_event",
            "node_id": node_id,
            "role": role,
            "emits": emits,
            "event": Value::Object(ev.clone()),
        })];
    }
    if kind == "delta" {
        let mut out = Vec::new();
        for field in ["thinking", "content"] {
            if let Some(chunk) = ev.get(field).filter(|v| match v {
                Value::String(s) => !s.is_empty(),
                Value::Null | Value::Bool(false) => false,
                _ => true,
            }) {
                out.push(json!({
                    "type": "step_delta",
                    "node_id": node_id,
                    "role": role,
                    "emits": emits,
                    "kind": field,
                    "chunk": chunk,
                }));
            }
        }
        return out;
    }
    if kind == "phase" {
        let mut out = Map::new();
        out.insert("type".into(), json!("step_phase"));
        out.insert("node_id".into(), node_id.clone());
        out.insert("role".into(), json!(role));
        out.insert("emits".into(), emits.clone());
        let phase = ev
            .get("phase")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("working");
        out.insert("phase".into(), json!(phase));
        let detail = ev.get("detail").and_then(Value::as_str).unwrap_or("");
        out.insert("detail".into(), json!(detail));
        out.insert("modelRoute".into(), model_route_proj.clone());
        for key in ["detailKey", "detailArgs", "attempt"] {
            if let Some(v) = ev.get(key) {
                out.insert(key.into(), v.clone());
            }
        }
        return vec![Value::Object(out)];
    }
    if matches!(
        kind,
        "tool_start" | "tool_progress" | "tool_result" | "tool_complete" | "tool_compacted"
    ) {
        return vec![json!({
            "type": "step_tool_event",
            "node_id": node_id,
            "role": role,
            "emits": emits,
            "event": Value::Object(ev.clone()),
        })];
    }
    Vec::new()
}

pub fn project_completed_child(child: &Value, verdict_status: &str) -> Value {
    let empty = Map::new();
    let obj = child.as_object().unwrap_or(&empty);
    let mut projection = Map::new();
    for &key in CHILD_PROJECTION_KEYS {
        if let Some(v) = obj.get(key).filter(|v| !v.is_null()) {
            projection.insert(key.into(), v.clone());
        }
    }
    let inv_id = obj.get("id").and_then(Value::as_str).unwrap_or("");
    let accounting = project_child_accounting(child, inv_id);
    if let Some(acc_obj) = accounting.as_object() {
        for (k, v) in acc_obj {
            projection.insert(k.clone(), v.clone());
        }
    }
    let status = match verdict_status {
        "completed" => "completed",
        "interrupted" => "cancelled",
        "truncated" => "stalled",
        _ => "failed",
    };
    let tool_rounds = obj
        .get("toolRounds")
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let tool_usage = classify_tool_usage(&json!({"tool_log": tool_rounds}));
    let output = obj.get("content").and_then(Value::as_str).unwrap_or("");
    let thinking = obj.get("thinking").and_then(Value::as_str).unwrap_or("");
    let error = match obj.get("error") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    json!({
        "output": output,
        "status": status,
        "error": error,
        "thinking": thinking,
        "tool_usage": tool_usage,
        "output_projection": Value::Object(projection),
    })
}

// ── Chat Flow Launch / Completion / Failure / Autopilot / Sink / Live ──

pub fn launch_task_projection(projection: &str, initial_phase: &str, label: &str) -> Value {
    json!({
        "flow_mode": true,
        "_flow_projection": projection,
        "_flow_phase": initial_phase,
        "_flow_iteration": 0,
        "_flow_label": label,
    })
}

pub fn launch_executor_policy(projection: &str, goal_worker_policy: &str) -> Value {
    let is_autopilot = projection == "autopilot";
    json!({
        "worker_context_policy": if is_autopilot { goal_worker_policy } else { "handoff" },
        "model_routing_policy": if is_autopilot { "selected" } else { "role_tier" },
        "loop_budget_policy": if is_autopilot {
            BUDGET_POLICY_CHECKPOINT_EXTEND
        } else {
            BUDGET_POLICY_BOUNDED
        },
    })
}

pub fn final_assistant_text(messages: &[Value], fallback_final: &str) -> String {
    for msg in messages.iter().rev() {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if let Some(content) = obj.get("content").and_then(Value::as_str) {
            if !content.is_empty() {
                return content.to_string();
            }
        }
    }
    fallback_final.to_string()
}

pub fn last_vu_user_content(messages: &[Value]) -> String {
    for msg in messages.iter().rev() {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if let Some(content) = obj.get("content").and_then(Value::as_str) {
            if !content.trim().is_empty() {
                return content.to_string();
            }
        }
    }
    String::new()
}

#[allow(clippy::too_many_arguments)]
pub fn build_chat_terminal_events(
    iterations: i64,
    stop_reason: &str,
    finish_reason: &str,
    projection: &str,
    outcome: &Value,
    usage: &Value,
    error: Option<&Value>,
    model: Option<&Value>,
) -> Value {
    let flow_complete = json!({
        "totalIterations": iterations,
        "reason": stop_reason,
        "replanCount": 0,
        "flowProjection": projection,
        "orchestrationOutcome": outcome,
    });
    let mut done = Map::new();
    done.insert(
        "usage".into(),
        if usage.is_object() {
            usage.clone()
        } else {
            json!({})
        },
    );
    done.insert("finishReason".into(), json!(finish_reason));
    done.insert("flowReason".into(), json!(stop_reason));
    done.insert("flowMode".into(), json!(true));
    done.insert("flowProjection".into(), json!(projection));
    done.insert("orchestrationOutcome".into(), outcome.clone());
    if finish_reason == "incomplete" {
        done.insert("incomplete".into(), json!(true));
    }
    if let Some(err) = error.filter(|v| match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::Array(a) => !a.is_empty(),
        _ => true,
    }) {
        done.insert("error".into(), err.clone());
    }
    if let Some(m) = model.filter(|v| v.as_str().is_some_and(|s| !s.is_empty())) {
        done.insert("model".into(), m.clone());
    }
    json!({
        "flow_complete": flow_complete,
        "done": Value::Object(done),
    })
}

pub fn unavailable_failure_spec(config: &Value) -> Value {
    let selected = unavailable_selected_flow_reference(config);
    let model = config.get("model").and_then(Value::as_str).unwrap_or("");
    json!({
        "selected": selected,
        "flow_label": format!("flow({selected})"),
        "envelope_args": {
            "kind": "bad_request",
            "message": "所选编排流程不可用\nSelected orchestration flow is unavailable",
            "detail": format!("Could not resolve selected flow {selected}."),
            "model": model,
            "context": "orchestration-flow-selection",
            "source": "lib.orchestration.chat_flow_runner",
            "retryable": false,
            "hint": "请重新打开“编排流程”选择器并选择一个仍然存在的流程。\nReopen the orchestration picker and select an available flow.",
        },
    })
}

#[allow(clippy::too_many_arguments)]
pub fn autopilot_closeout_plan(
    task_id: &str,
    task_goal_run_id: &str,
    run_id_from_result: &str,
    category: &str,
    stop_reason: &str,
    report: &str,
    full_report: &str,
) -> Value {
    let reason = if category == "success" {
        "task_done"
    } else {
        stop_reason
    };
    let goal_run_id = if !task_goal_run_id.is_empty() {
        task_goal_run_id
    } else if !run_id_from_result.is_empty() {
        run_id_from_result
    } else {
        task_id
    };
    let has_full_report =
        !full_report.is_empty() && full_report.chars().count() > report.chars().count();
    json!({
        "reason": reason,
        "goal_run_id": goal_run_id,
        "has_full_report": has_full_report,
    })
}

pub fn sink_flow_iteration_plan(event: &Value, prev_phase: &str) -> Value {
    let empty = Map::new();
    let ev = event.as_object().unwrap_or(&empty);
    let phase = ev
        .get("phase")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(if prev_phase.is_empty() {
            "working"
        } else {
            prev_phase
        });
    let iteration = ev.get("iteration").cloned().unwrap_or_else(|| json!(0));
    let mut turn_meta = Map::new();
    for &key in TURN_META_KEYS {
        if let Some(v) = ev.get(key).filter(|v| !v.is_null()) {
            turn_meta.insert(key.into(), v.clone());
        }
    }
    json!({
        "phase": phase,
        "iteration": iteration,
        "current_turn": Value::Object(turn_meta),
    })
}

pub fn sink_finalize_turn(event: &Value, cur_content: &str, cur_thinking: &str) -> Value {
    let empty = Map::new();
    let ev = event.as_object().unwrap_or(&empty);
    if ev.get("discard").is_some_and(|v| {
        matches!(v, Value::Bool(true)) || v.as_str().is_some_and(|s| !s.is_empty())
    }) {
        return json!({"content": "", "thinking": ""});
    }
    let content = ev
        .get("content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(cur_content);
    let thinking = ev
        .get("thinking")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(cur_thinking);
    json!({"content": content, "thinking": thinking})
}

pub fn build_live_turn_message(event: &Value, goal_run_id: Option<&str>) -> Value {
    let empty = Map::new();
    let ev = event.as_object().unwrap_or(&empty);
    let role = ev
        .get("turnRole")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("worker");
    let emits = ev
        .get("emits")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("assistant");
    let mut msg = Map::new();
    msg.insert("role".into(), json!(emits));
    msg.insert("content".into(), json!(""));
    msg.insert("thinking".into(), json!(""));
    msg.insert("_flowLivePhase".into(), json!(true));
    msg.insert(
        "_flowIteration".into(),
        ev.get("iteration").cloned().unwrap_or(Value::Null),
    );
    if let Some(gid) = goal_run_id.filter(|s| !s.is_empty()) {
        msg.insert("orchestration".into(), json!({"goalRunId": gid}));
    }
    if role == "virtual_user" {
        msg.insert("_isVirtualUser".into(), json!(true));
        msg.insert(
            "_autopilotRunId".into(),
            ev.get("autopilotRunId").cloned().unwrap_or(Value::Null),
        );
    } else if emits == "user" {
        msg.insert("_isFlowReview".into(), json!(true));
    } else if ev.get("phase").and_then(Value::as_str) == Some("planning") {
        msg.insert("_isFlowPlanner".into(), json!(true));
    }
    Value::Object(msg)
}

pub fn adapter_init_state(vu_run_id: &str, vu_flow: bool, projection: &str) -> Value {
    let norm_proj = match projection {
        "critic" | "autopilot" | "flow" => projection,
        _ => "flow",
    };
    json!({
        "vu_run_id": vu_run_id,
        "vu_flow": vu_flow,
        "projection": norm_proj,
        "vu_msg_id": "",
        "iteration": 0,
        "planner_iteration": 0,
        "next_phase": "worker",
        "pending_replan": false,
        "cur_role": "",
        "terminal_fingerprints": {},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_config_and_route_planning() {
        assert_eq!(validate_runner_config("handoff", "role_tier", ""), Ok(()));
        assert_eq!(
            validate_runner_config("bad", "role_tier", ""),
            Err("unsupported worker context policy: 'bad'".to_string())
        );
        assert_eq!(
            validate_runner_config("handoff", "unknown_routing", ""),
            Err("unsupported orchestration model routing policy: 'unknown_routing'".to_string())
        );
        assert_eq!(
            validate_runner_config("handoff", "selected", ""),
            Err("selected-model orchestration requires a model".to_string())
        );
        let r = plan_model_route(
            &json!({"id": "w", "role": "worker", "params": {"tier": "heavy"}}),
            "gpt-5",
            "selected",
            "",
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(r["resolved"], true);
        assert_eq!(r["route"]["resolved_model"], "gpt-5");
    }

    #[test]
    fn child_event_projection_maps_deltas_phases_and_tools() {
        let proj = json!({"selectedModel": "m1", "resolvedModel": "m2"});
        let deltas = project_child_event(
            &json!({"type": "delta", "thinking": "t", "content": "c"}),
            &json!("n1"),
            "worker",
            &json!("assistant"),
            &proj,
        );
        assert_eq!(deltas.len(), 2);
        assert_eq!(deltas[0]["kind"], "thinking");
        assert_eq!(deltas[1]["kind"], "content");
    }

    #[test]
    fn chat_helpers_build_live_message_and_terminal_events() {
        let msg = build_live_turn_message(
            &json!({"turnRole": "virtual_user", "emits": "user", "iteration": 2, "autopilotRunId": "g1"}),
            Some("g1"),
        );
        assert_eq!(msg["_isVirtualUser"], true);
        assert_eq!(msg["orchestration"]["goalRunId"], "g1");

        let term = build_chat_terminal_events(
            3,
            "completed",
            "incomplete",
            "autopilot",
            &json!({"ok": false}),
            &json!({}),
            Some(&json!({"msg": "e"})),
            Some(&json!("m1")),
        );
        assert_eq!(term["done"]["incomplete"], true);
        assert_eq!(term["done"]["model"], "m1");
    }
}
