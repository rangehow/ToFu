//! Pure FlowExecutor-event projections for the chat-flow wire
//! (`chat_flow_projection.py`), chat launch message extractors (`chat_launch.py`),
//! and chat flow entry selection (`chat_flow_selection.py`, `chat_failure.py`).

use serde_json::{json, Map, Value};

use crate::specs::is_verifier_role;

fn str_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub fn flow_emits_for_role(role: &str) -> &'static str {
    if is_verifier_role(role) {
        "user"
    } else {
        "assistant"
    }
}

pub fn project_flow_turn_metadata(
    role: &str,
    emits: &str,
    projection: &str,
    vu_msg_id: &str,
    vu_run_id: &str,
) -> Value {
    let mut meta = Map::new();
    meta.insert("flowProjection".into(), json!(projection));
    meta.insert("turnRole".into(), json!(role));
    meta.insert(
        "emits".into(),
        json!(if emits.is_empty() {
            flow_emits_for_role(role)
        } else {
            emits
        }),
    );
    if role == "virtual_user" {
        meta.insert("vuMsgId".into(), json!(vu_msg_id));
        if !vu_run_id.is_empty() {
            meta.insert("autopilotRunId".into(), json!(vu_run_id));
        }
    }
    Value::Object(meta)
}

pub fn project_flow_next_phase(text: &str, pending_replan: bool) -> &'static str {
    if pending_replan {
        return "planner";
    }
    let lowered = text.to_lowercase();
    if lowered.contains("[vu: task_done]") {
        return "stop";
    }
    if lowered.contains("[verdict: stop]") || lowered.contains("verdict: stop") {
        return "stop";
    }
    if lowered.contains("continue_planner") {
        return "planner";
    }
    "worker"
}

pub fn project_flow_phase_event(event: &Value) -> Value {
    let empty = Map::new();
    let obj = event.as_object().unwrap_or(&empty);
    let phase = obj
        .get("phase")
        .filter(|v| is_truthy(Some(*v)))
        .cloned()
        .unwrap_or_else(|| json!("working"));
    let detail = obj
        .get("detail")
        .filter(|v| is_truthy(Some(*v)))
        .cloned()
        .unwrap_or_else(|| json!(""));
    let mut projected = Map::new();
    projected.insert("type".into(), json!("phase"));
    projected.insert("phase".into(), phase);
    projected.insert("detail".into(), detail);
    if let Some(v) = obj.get("attempt").filter(|v| is_truthy(Some(*v))) {
        projected.insert("attempt".into(), v.clone());
    }
    if let Some(v) = obj.get("status_code").filter(|v| is_truthy(Some(*v))) {
        projected.insert("statusCode".into(), v.clone());
    }
    if let Some(v) = obj.get("detailKey").filter(|v| is_truthy(Some(*v))) {
        projected.insert("detailKey".into(), v.clone());
    }
    if let Some(v) = obj.get("detailArgs").filter(|v| is_truthy(Some(*v))) {
        projected.insert("detailArgs".into(), v.clone());
    }
    if let Some(v) = obj.get("model").filter(|v| is_truthy(Some(*v))) {
        projected.insert("model".into(), v.clone());
    }
    if let Some(mr) = obj.get("modelRoute").filter(|v| v.is_object()) {
        projected.insert("modelRoute".into(), mr.clone());
    }
    Value::Object(projected)
}

fn int_or_zero(v: Option<&Value>) -> i64 {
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

pub fn project_goal_budget_checkpoint_phase(event: &Value) -> Value {
    let empty = Map::new();
    let obj = event.as_object().unwrap_or(&empty);
    let action = str_or_empty(obj.get("action"));
    let (detail_key, detail) = if action == "extend" {
        (
            "stream.phase.goalBudgetExtended",
            "Goal mode: the budget window closed and was extended — the \
work is still advancing (checkpoint {checkpoint}, budget now \
{newMax} iterations).",
        )
    } else {
        (
            "stream.phase.goalStalledBreaker",
            "Goal mode: a full budget window passed with zero durable \
state changes and zero verified progress — stopping as \
stalled (evidence, not budget).",
        )
    };
    let phase = obj
        .get("phase")
        .filter(|v| is_truthy(Some(*v)))
        .cloned()
        .unwrap_or_else(|| json!("working"));
    json!({
        "type": "phase",
        "phase": phase,
        "detail": detail,
        "detailKey": detail_key,
        "detailArgs": {
            "checkpoint": int_or_zero(obj.get("checkpoint")),
            "newMax": int_or_zero(obj.get("new_max")),
        },
    })
}

pub fn project_goal_blocked_rejected_phase(event: &Value) -> Value {
    let empty = Map::new();
    let obj = event.as_object().unwrap_or(&empty);
    let reason = str_or_empty(obj.get("reason"));
    json!({
        "type": "phase",
        "phase": "working",
        "detail": format!(
            "Goal mode: the verifier declared the run blocked, but the \
    claim did not pass the {reason} gate — work continues."
        ),
        "detailKey": "stream.phase.goalBlockedRejected",
        "detailArgs": {"reason": reason},
    })
}

fn positive_timestamp_ms(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if v.is_boolean() {
        return None;
    }
    let f = v.as_f64()?;
    if f > 0.0 && f.is_finite() {
        Some((f * 1000.0).trunc() as i64)
    } else {
        None
    }
}

pub fn project_flow_tool_rounds(tool_log: &Value) -> Vec<Value> {
    let Some(rows) = tool_log.as_array() else {
        return Vec::new();
    };
    let mut rounds: Vec<Value> = Vec::new();
    for row in rows {
        let Some(row_obj) = row.as_object() else {
            continue;
        };
        let tool = str_or_empty(row_obj.get("tool"));
        if tool.is_empty() {
            continue;
        }

        if let Some(canonical) = row_obj
            .get("canonical_round")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
        {
            let mut entry = canonical.clone();
            if let Some(iref) = row_obj.get("inspectorRef").filter(|v| v.is_object()) {
                entry.insert("inspectorRef".into(), iref.clone());
            }
            entry.insert("toolName".into(), json!(tool));
            let call_id = {
                let a = str_or_empty(row_obj.get("tool_call_id"));
                if !a.is_empty() {
                    a
                } else {
                    let b = str_or_empty(entry.get("toolCallId"));
                    if !b.is_empty() {
                        b
                    } else {
                        format!("flow-tool-{}", rounds.len() + 1)
                    }
                }
            };
            entry.insert("toolCallId".into(), json!(call_id));

            let agent_id = {
                let a = str_or_empty(row_obj.get("agentId"));
                if !a.is_empty() {
                    a
                } else {
                    str_or_empty(entry.get("agentId"))
                }
            };
            if !agent_id.is_empty() {
                entry.insert("agentId".into(), json!(agent_id));
            } else {
                entry.shift_remove("agentId");
            }

            if !entry.contains_key("roundNum") {
                let rn = row_obj
                    .get("round")
                    .filter(|v| is_truthy(Some(*v)))
                    .cloned()
                    .unwrap_or_else(|| json!((rounds.len() + 1) as i64));
                entry.insert("roundNum".into(), rn);
            }
            if !entry.contains_key("llmRound") {
                entry.insert(
                    "llmRound".into(),
                    row_obj.get("round").cloned().unwrap_or(Value::Null),
                );
            }
            if !entry.contains_key("query") {
                let brief = str_or_empty(row_obj.get("args_brief"));
                entry.insert(
                    "query".into(),
                    json!(if brief.is_empty() {
                        tool.clone()
                    } else {
                        brief
                    }),
                );
            }
            let persisted_status = str_or_empty(row_obj.get("status"));
            if !persisted_status.is_empty() {
                let mapped = if persisted_status == "failed" || persisted_status == "error" {
                    "error".to_string()
                } else if persisted_status == "done" {
                    "done".to_string()
                } else {
                    persisted_status
                };
                entry.insert("status".into(), json!(mapped));
            } else if !entry.contains_key("status") {
                entry.insert("status".into(), json!("done"));
            }
            if entry.get("toolArgs").is_none_or(Value::is_null) {
                if let Some(ta) = row_obj.get("tool_args").filter(|v| v.is_object()) {
                    entry.insert("toolArgs".into(), ta.clone());
                }
            }
            if !is_truthy(entry.get("toolContent")) {
                let err_s = str_or_empty(row_obj.get("error"));
                let tc = if !err_s.is_empty() {
                    err_s
                } else {
                    str_or_empty(row_obj.get("preview"))
                };
                entry.insert("toolContent".into(), json!(tc));
            }
            if entry.get("tEnd").is_none_or(Value::is_null) {
                if let Some(ms) = positive_timestamp_ms(row_obj.get("timestamp")) {
                    entry.insert("tEnd".into(), json!(ms));
                }
            }
            rounds.push(Value::Object(entry));
            continue;
        }

        let rn = (rounds.len() + 1) as i64;
        let persisted_call_id = str_or_empty(row_obj.get("tool_call_id"));
        let agent_round = row_obj.get("round").and_then(Value::as_i64);
        let display_round = match agent_round {
            Some(r) if r > 0 => r,
            _ => rn,
        };
        let brief = str_or_empty(row_obj.get("args_brief"));
        let mut entry = Map::new();
        entry.insert("roundNum".into(), json!(display_round));
        entry.insert(
            "toolCallId".into(),
            json!(if !persisted_call_id.is_empty() {
                persisted_call_id
            } else {
                format!("flow-tool-{rn}")
            }),
        );
        entry.insert("toolName".into(), json!(tool));
        entry.insert(
            "query".into(),
            json!(if !brief.is_empty() {
                brief
            } else {
                tool.clone()
            }),
        );
        if let Some(iref) = row_obj.get("inspectorRef").filter(|v| v.is_object()) {
            entry.insert("inspectorRef".into(), iref.clone());
        }
        if let Some(r) = agent_round.filter(|&r| r > 0) {
            entry.insert("llmRound".into(), json!(r));
        }
        let agent_id = str_or_empty(row_obj.get("agentId"));
        if !agent_id.is_empty() {
            entry.insert("agentId".into(), json!(agent_id));
        }
        if let Some(ms) = positive_timestamp_ms(row_obj.get("timestamp")) {
            entry.insert("tStart".into(), json!(ms));
        }
        let error = str_or_empty(row_obj.get("error"));
        let preview = str_or_empty(row_obj.get("preview"));
        let persisted_status = str_or_empty(row_obj.get("status"));
        let finished = matches!(persisted_status.as_str(), "done" | "failed" | "error")
            || row_obj.contains_key("preview_full_chars")
            || row_obj.contains_key("error_full_chars");

        if !error.is_empty() {
            entry.insert("status".into(), json!("error"));
            entry.insert("toolContent".into(), json!(error));
        } else if !finished {
            entry.insert("status".into(), json!("aborted"));
        } else {
            entry.insert("status".into(), json!("done"));
            let fetched_chars: i64 = row_obj
                .get("preview_full_chars")
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_f64)
                .filter(|&f| f > 0.0 && f.is_finite())
                .map(|f| f.trunc() as i64)
                .unwrap_or_else(|| preview.chars().count() as i64);
            if !preview.is_empty() {
                let snippet: String = preview
                    .chars()
                    .take(120)
                    .collect::<String>()
                    .replace('\n', " ");
                entry.insert("toolContent".into(), json!(preview));
                entry.insert(
                    "results".into(),
                    json!([{
                        "toolName": tool,
                        "title": tool,
                        "snippet": snippet,
                        "source": "Flow",
                        "fetched": true,
                        "fetchedChars": fetched_chars,
                    }]),
                );
            } else if fetched_chars != 0 {
                entry.insert(
                    "results".into(),
                    json!([{
                        "toolName": tool,
                        "title": tool,
                        "snippet": "",
                        "source": "Flow",
                        "fetched": false,
                        "fetchedChars": fetched_chars,
                    }]),
                );
            } else {
                entry.insert("results".into(), json!([]));
            }
        }

        if let Some(structured) = row_obj
            .get("result_meta")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
        {
            let needs_default = entry
                .get("results")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty);
            if needs_default {
                entry.insert(
                    "results".into(),
                    json!([{
                        "toolName": tool,
                        "title": tool,
                        "snippet": "",
                        "source": "Flow",
                        "fetched": false,
                        "fetchedChars": 0,
                    }]),
                );
            }
            if let Some(first_meta) = entry
                .get_mut("results")
                .and_then(Value::as_array_mut)
                .and_then(|arr| arr.first_mut())
                .and_then(Value::as_object_mut)
            {
                for (k, v) in structured {
                    first_meta.insert(k.clone(), v.clone());
                }
            }
        }

        rounds.push(Value::Object(entry));
    }
    rounds
}

pub fn project_flow_modified_files(tool_log: &Value) -> Vec<Value> {
    let Some(rows) = tool_log.as_array() else {
        return Vec::new();
    };
    // Preserve first-appearance order while letting last write per path win.
    let mut order: Vec<String> = Vec::new();
    let mut by_path: Map<String, Value> = Map::new();
    for row in rows {
        let Some(row_obj) = row.as_object() else {
            continue;
        };
        let path = str_or_empty(row_obj.get("edited_path")).trim().to_string();
        if path.is_empty() {
            continue;
        }
        let action = {
            let a = str_or_empty(row_obj.get("edited_action"));
            if a.is_empty() {
                "edited".to_string()
            } else {
                a
            }
        };
        if !by_path.contains_key(&path) {
            order.push(path.clone());
        }
        by_path.insert(path.clone(), json!({"action": action, "path": path}));
    }
    order
        .into_iter()
        .filter_map(|p| by_path.shift_remove(&p))
        .collect()
}

// ── Chat launch message extractors & entry selection ────────────────────

pub fn extract_user_request(messages: &Value) -> String {
    let Some(arr) = messages.as_array() else {
        return String::new();
    };
    for msg in arr.iter().rev() {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        match obj.get("content") {
            Some(Value::String(s)) => return s.clone(),
            Some(Value::Array(blocks)) => {
                let parts: Vec<&str> = blocks
                    .iter()
                    .filter_map(Value::as_object)
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                    .collect();
                return parts.join("\n");
            }
            _ => {}
        }
    }
    String::new()
}

pub fn extract_system_prompt(messages: &Value) -> String {
    let Some(arr) = messages.as_array() else {
        return String::new();
    };
    let mut blocks: Vec<String> = Vec::new();
    for msg in arr {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("system") {
            continue;
        }
        match obj.get("content") {
            Some(Value::String(s)) if !s.trim().is_empty() => {
                blocks.push(s.clone());
            }
            Some(Value::Array(parts)) => {
                let joined = parts
                    .iter()
                    .filter_map(Value::as_object)
                    .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                    .map(|p| p.get("text").and_then(Value::as_str).unwrap_or(""))
                    .collect::<Vec<_>>()
                    .join("\n");
                let trimmed = joined.trim();
                if !trimmed.is_empty() {
                    blocks.push(trimmed.to_string());
                }
            }
            _ => {}
        }
    }
    blocks.join("\n\n")
}

pub fn select_chat_flow_entry(config: &Value) -> &'static str {
    let Some(obj) = config.as_object() else {
        return "";
    };
    if is_truthy(obj.get("flowDefinition"))
        || is_truthy(obj.get("flowBuiltin"))
        || is_truthy(obj.get("flowId"))
    {
        return "selected";
    }
    if is_truthy(obj.get("autopilot")) {
        return "autopilot";
    }
    ""
}

pub fn unavailable_selected_flow_reference(config: &Value) -> String {
    let Some(obj) = config.as_object() else {
        return "inline".to_string();
    };
    if is_truthy(obj.get("flowId")) {
        return format!("stored:{}", str_or_empty(obj.get("flowId")));
    }
    if is_truthy(obj.get("flowBuiltin")) {
        return format!("builtin:{}", str_or_empty(obj.get("flowBuiltin")));
    }
    "inline".to_string()
}

// ── Stateful FlowEventAdapter translator (chat_flow_adapter.py) ─────────

fn is_planner_role(role: &str) -> bool {
    role == "planner"
}

fn completion_route_fields(event: &Map<String, Value>) -> Map<String, Value> {
    let route = crate::runtime_state::normalize_orchestration_model_route(
        event.get("modelRoute").unwrap_or(&Value::Null),
    );
    let resolved = route
        .get("resolved_model")
        .and_then(Value::as_str)
        .unwrap_or("");
    if resolved.is_empty() {
        return Map::new();
    }
    let mut out = Map::new();
    out.insert("model".into(), json!(resolved));
    out.insert(
        "orchestration".into(),
        json!({
            "modelRoute": {
                "selectedModel": route.get("selected_model").and_then(Value::as_str).unwrap_or(""),
                "resolvedModel": resolved,
                "role": route.get("role").and_then(Value::as_str).unwrap_or(""),
                "tier": route.get("tier").and_then(Value::as_str).unwrap_or(""),
                "kind": route.get("kind").and_then(Value::as_str).unwrap_or("selected"),
            }
        }),
    );
    out
}

fn merge_map(dst: &mut Map<String, Value>, src: &Map<String, Value>) {
    for (k, v) in src {
        dst.insert(k.clone(), v.clone());
    }
}

#[allow(clippy::too_many_arguments)]
fn mark_user_side(
    msg: &mut Map<String, Value>,
    role: &str,
    next_phase: &str,
    synthetic: bool,
    vu_flow: bool,
    vu_msg_id: &str,
    new_vu_msg_id: &str,
    vu_run_id: &str,
    iteration: i64,
) {
    let is_vu = role == "virtual_user" || (synthetic && vu_flow);
    if is_vu {
        msg.insert("_isVirtualUser".into(), json!(true));
        msg.insert("_initiator".into(), json!("autopilot"));
        let mid = if !vu_msg_id.is_empty() {
            vu_msg_id
        } else {
            new_vu_msg_id
        };
        msg.insert("_msgId".into(), json!(mid));
        if !vu_run_id.is_empty() {
            msg.insert("_autopilotRunId".into(), json!(vu_run_id));
        }
    } else {
        msg.insert("_isFlowReview".into(), json!(true));
        msg.insert("_flowIteration".into(), json!(iteration));
        msg.insert("_flowApproved".into(), json!(next_phase == "stop"));
        msg.insert("_flowNextPhase".into(), json!(next_phase));
    }
}

fn stamp_goal_run_id(msg: &mut Map<String, Value>, projection: &str, vu_run_id: &str) {
    if projection == "autopilot" && !vu_run_id.is_empty() {
        let mut orch = msg
            .get("orchestration")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        orch.insert("goalRunId".into(), json!(vu_run_id));
        msg.insert("orchestration".into(), Value::Object(orch));
    }
}

pub fn adapter_on_event(
    state_val: &Value,
    event_val: &Value,
    timestamp: &str,
    new_vu_msg_id: &str,
    vu_stripped_out: Option<&str>,
    completed_ids: &[String],
) -> Result<Value, String> {
    let mut state = state_val.as_object().cloned().unwrap_or_default();
    let empty_ev = Map::new();
    let ev = event_val.as_object().unwrap_or(&empty_ev);

    let vu_run_id = str_or_empty(state.get("vu_run_id"));
    let vu_flow = state
        .get("vu_flow")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let projection = {
        let p = str_or_empty(state.get("projection"));
        if matches!(p.as_str(), "critic" | "autopilot" | "flow") {
            p
        } else {
            "flow".to_string()
        }
    };
    let mut vu_msg_id = str_or_empty(state.get("vu_msg_id"));
    let mut iteration = state.get("iteration").and_then(Value::as_i64).unwrap_or(0);
    let mut planner_iteration = state
        .get("planner_iteration")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut next_phase_state = {
        let np = str_or_empty(state.get("next_phase"));
        if np.is_empty() {
            "worker".to_string()
        } else {
            np
        }
    };
    let mut pending_replan = state
        .get("pending_replan")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut cur_role = str_or_empty(state.get("cur_role"));
    let mut terminal_fingerprints = state
        .get("terminal_fingerprints")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut actions: Vec<Value> = Vec::new();
    let mut accounting_to_record: Value = Value::Null;

    let etype = ev.get("type").and_then(Value::as_str).unwrap_or("");
    match etype {
        "replan" => {
            pending_replan = true;
        }
        "step_start" => {
            let role = str_or_empty(ev.get("role"));
            let emits = {
                let raw = str_or_empty(ev.get("emits"));
                if raw.is_empty() {
                    flow_emits_for_role(&role).to_string()
                } else {
                    raw
                }
            };
            cur_role = role.clone();
            if role == "virtual_user" {
                vu_msg_id = new_vu_msg_id.to_string();
            }
            let turn_meta =
                project_flow_turn_metadata(&role, &emits, &projection, &vu_msg_id, &vu_run_id);
            let mut stream_ev = Map::new();
            stream_ev.insert("type".into(), json!("flow_iteration"));
            if is_planner_role(&role) {
                stream_ev.insert("iteration".into(), json!(0));
                stream_ev.insert("phase".into(), json!("planning"));
            } else if emits == "user" {
                stream_ev.insert("iteration".into(), json!(iteration));
                stream_ev.insert("phase".into(), json!("reviewing"));
            } else {
                iteration += 1;
                stream_ev.insert("iteration".into(), json!(iteration));
                stream_ev.insert("phase".into(), json!("working"));
            }
            if let Some(tm) = turn_meta.as_object() {
                merge_map(&mut stream_ev, tm);
            }
            actions.push(json!({"kind": "stream", "event": Value::Object(stream_ev)}));
        }
        "step_delta" => {
            let chunk = str_or_empty(ev.get("chunk"));
            if !chunk.is_empty() {
                let role = {
                    let r = str_or_empty(ev.get("role"));
                    if r.is_empty() {
                        cur_role.clone()
                    } else {
                        r
                    }
                };
                let emits = str_or_empty(ev.get("emits"));
                let turn_meta =
                    project_flow_turn_metadata(&role, &emits, &projection, &vu_msg_id, &vu_run_id);
                let mut stream_ev = Map::new();
                stream_ev.insert("type".into(), json!("delta"));
                if ev.get("kind").and_then(Value::as_str) == Some("thinking") {
                    stream_ev.insert("thinking".into(), json!(chunk));
                } else {
                    stream_ev.insert("content".into(), json!(chunk));
                }
                if let Some(tm) = turn_meta.as_object() {
                    merge_map(&mut stream_ev, tm);
                }
                actions.push(json!({"kind": "stream", "event": Value::Object(stream_ev)}));
            }
        }
        "step_event" => {
            if let Some(inner) = ev.get("event").and_then(Value::as_object) {
                let role = {
                    let r = str_or_empty(ev.get("role"));
                    if r.is_empty() {
                        cur_role.clone()
                    } else {
                        r
                    }
                };
                let emits = str_or_empty(ev.get("emits"));
                let turn_meta =
                    project_flow_turn_metadata(&role, &emits, &projection, &vu_msg_id, &vu_run_id);
                let mut stream_ev = inner.clone();
                if let Some(tm) = turn_meta.as_object() {
                    merge_map(&mut stream_ev, tm);
                }
                actions.push(json!({"kind": "stream", "event": Value::Object(stream_ev)}));
            }
        }
        "step_tool_event" => {
            if let Some(inner) = ev.get("event").and_then(Value::as_object) {
                let role = {
                    let r = str_or_empty(ev.get("role"));
                    if r.is_empty() {
                        cur_role.clone()
                    } else {
                        r
                    }
                };
                let emits = {
                    let raw = str_or_empty(ev.get("emits"));
                    if raw.is_empty() {
                        flow_emits_for_role(&role).to_string()
                    } else {
                        raw
                    }
                };
                let turn_meta =
                    project_flow_turn_metadata(&role, &emits, &projection, &vu_msg_id, &vu_run_id);
                let mut stream_ev = inner.clone();
                if let Some(tm) = turn_meta.as_object() {
                    merge_map(&mut stream_ev, tm);
                }
                actions.push(json!({"kind": "stream", "event": Value::Object(stream_ev)}));
            }
        }
        "step_phase" => {
            let role = str_or_empty(ev.get("role"));
            let emits = {
                let raw = str_or_empty(ev.get("emits"));
                if raw.is_empty() {
                    flow_emits_for_role(&role).to_string()
                } else {
                    raw
                }
            };
            if emits != "user" || projection == "autopilot" {
                actions.push(json!({
                    "kind": "stream",
                    "event": project_flow_phase_event(event_val),
                }));
            }
        }
        "step_complete" => {
            let role = str_or_empty(ev.get("role"));
            let canonical_opt = ev.get("outputProjection").and_then(Value::as_object);
            let accounting = match canonical_opt {
                Some(_) => crate::usage_accounting::project_child_accounting(
                    ev.get("outputProjection").unwrap_or(&Value::Null),
                    "",
                ),
                None => json!({}),
            };
            let identity = accounting
                .get("usageAccounting")
                .and_then(|u| u.get("invocationId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);

            if let Some(ref id) = identity {
                let mut merged_proj = canonical_opt.cloned().unwrap_or_default();
                if let Some(acc_map) = accounting.as_object() {
                    merge_map(&mut merged_proj, acc_map);
                }
                let fp_val = json!({
                    "projection": Value::Object(merged_proj),
                    "role": role,
                    "emits": ev.get("emits").cloned().unwrap_or(Value::Null),
                    "status": ev.get("status").cloned().unwrap_or(Value::Null),
                    "error": ev.get("error").cloned().unwrap_or(Value::Null),
                });
                let fp = crate::journal::fingerprint(&fp_val);
                if completed_ids.iter().any(|existing| existing == id) {
                    if terminal_fingerprints.get(id).and_then(Value::as_str) != Some(fp.as_str()) {
                        return Err("Conflicting Flow child accounting/output replay".to_string());
                    }
                    actions.push(json!({"kind": "replay_emit", "identity": id}));
                    state.insert(
                        "terminal_fingerprints".into(),
                        Value::Object(terminal_fingerprints),
                    );
                    return Ok(json!({
                        "state": Value::Object(state),
                        "actions": actions,
                        "accounting": Value::Null,
                    }));
                }
                accounting_to_record = accounting.clone();
                terminal_fingerprints.insert(id.clone(), json!(fp));
            }

            let mut out = if let Some(can) = canonical_opt {
                str_or_empty(can.get("content"))
            } else if let Some(ov) = ev.get("output").filter(|v| !v.is_null()) {
                str_or_empty(Some(ov))
            } else {
                str_or_empty(ev.get("preview"))
            };
            let thinking = if let Some(can) = canonical_opt {
                str_or_empty(can.get("thinking"))
            } else {
                str_or_empty(ev.get("thinking"))
            };
            let emits = {
                let raw = str_or_empty(ev.get("emits"));
                if raw.is_empty() {
                    flow_emits_for_role(&role).to_string()
                } else {
                    raw
                }
            };
            cur_role.clear();
            let route_fields = completion_route_fields(ev);

            let mut round_fields = Map::new();
            let mut file_fields = Map::new();
            if canonical_opt.is_none() {
                let tool_log = ev.get("tool_log").unwrap_or(&Value::Null);
                let tool_rounds = project_flow_tool_rounds(tool_log);
                if !tool_rounds.is_empty() {
                    round_fields.insert("toolRounds".into(), Value::Array(tool_rounds));
                }
                let modified_files = project_flow_modified_files(tool_log);
                if !modified_files.is_empty() {
                    let count = modified_files.len();
                    file_fields.insert("modifiedFileList".into(), Value::Array(modified_files));
                    file_fields.insert("modifiedFiles".into(), json!(count));
                }
            }

            let mut error_fields = Map::new();
            if is_truthy(ev.get("error")) {
                if let Some(err) = ev.get("error") {
                    error_fields.insert("error".into(), err.clone());
                }
            }
            let ev_status = ev.get("status").and_then(Value::as_str).unwrap_or("");
            if !ev_status.is_empty() {
                let mapped = match ev_status {
                    "completed" => "stop",
                    "cancelled" | "aborted" => "aborted",
                    "failed" => "error",
                    "stalled" => "incomplete",
                    _ => "error",
                };
                error_fields.insert("finishReason".into(), json!(mapped));
            }

            if let Some(can) = canonical_opt {
                for key in [
                    "segments",
                    "toolRounds",
                    "streamState",
                    "finishReason",
                    "modifiedFiles",
                    "modifiedFileList",
                ] {
                    if let Some(val) = can.get(key) {
                        round_fields.insert(key.into(), val.clone());
                    }
                }
                if let Some(acc_map) = accounting.as_object() {
                    merge_map(&mut round_fields, acc_map);
                }
                file_fields.clear();
                if let Some(fr) = can.get("finishReason") {
                    if !matches!(ev_status, "cancelled" | "aborted" | "failed" | "stalled") {
                        error_fields.insert("finishReason".into(), fr.clone());
                    }
                }
                if is_truthy(can.get("error")) {
                    if let Some(err) = can.get("error") {
                        error_fields.insert("error".into(), err.clone());
                    }
                }
            }

            if is_planner_role(&role) {
                planner_iteration += 1;
                let mut msg = Map::new();
                msg.insert("role".into(), json!("assistant"));
                msg.insert("content".into(), json!(out));
                msg.insert("thinking".into(), json!(thinking));
                msg.insert("timestamp".into(), json!(timestamp));
                msg.insert("_isFlowPlanner".into(), json!(true));
                msg.insert("_flowPlannerIteration".into(), json!(planner_iteration));
                merge_map(&mut msg, &route_fields);
                merge_map(&mut msg, &round_fields);
                merge_map(&mut msg, &file_fields);
                merge_map(&mut msg, &error_fields);
                stamp_goal_run_id(&mut msg, &projection, &vu_run_id);
                actions.push(json!({"kind": "push", "message": Value::Object(msg)}));
                pending_replan = false;
                actions.push(json!({
                    "kind": "stream",
                    "event": {
                        "type": "flow_planner_done",
                        "content": out,
                        "thinking": thinking,
                    }
                }));
            } else if emits == "user" {
                let next_phase = project_flow_next_phase(&out, pending_replan).to_string();
                next_phase_state = next_phase.clone();
                if role == "virtual_user" {
                    if let Some(stripped) = vu_stripped_out {
                        out = stripped.to_string();
                    }
                }
                let mut msg = Map::new();
                msg.insert("role".into(), json!("user"));
                msg.insert("content".into(), json!(out));
                msg.insert("thinking".into(), json!(thinking));
                msg.insert("timestamp".into(), json!(timestamp));
                merge_map(&mut msg, &route_fields);
                merge_map(&mut msg, &round_fields);
                merge_map(&mut msg, &file_fields);
                merge_map(&mut msg, &error_fields);
                msg.insert("_flowLivePhase".into(), json!(true));
                mark_user_side(
                    &mut msg,
                    &role,
                    &next_phase,
                    false,
                    vu_flow,
                    &vu_msg_id,
                    new_vu_msg_id,
                    &vu_run_id,
                    iteration,
                );
                stamp_goal_run_id(&mut msg, &projection, &vu_run_id);
                actions.push(json!({"kind": "push", "message": Value::Object(msg)}));

                let turn_meta =
                    project_flow_turn_metadata(&role, &emits, &projection, &vu_msg_id, &vu_run_id);
                let mut stream_ev = Map::new();
                stream_ev.insert("type".into(), json!("flow_critic_msg"));
                stream_ev.insert("iteration".into(), json!(iteration));
                stream_ev.insert("content".into(), json!(out));
                stream_ev.insert("thinking".into(), json!(thinking));
                stream_ev.insert("next_phase".into(), json!(next_phase));
                if let Some(tm) = turn_meta.as_object() {
                    merge_map(&mut stream_ev, tm);
                }
                actions.push(json!({"kind": "stream", "event": Value::Object(stream_ev)}));
                if role == "virtual_user" {
                    vu_msg_id.clear();
                }
            } else {
                let mut msg = Map::new();
                msg.insert("role".into(), json!("assistant"));
                msg.insert("content".into(), json!(out));
                msg.insert("thinking".into(), json!(thinking));
                msg.insert("timestamp".into(), json!(timestamp));
                msg.insert("_flowIteration".into(), json!(iteration));
                msg.insert(
                    "_flowStateChangingCount".into(),
                    ev.get("state_changing")
                        .cloned()
                        .unwrap_or_else(|| json!(0)),
                );
                merge_map(&mut msg, &route_fields);
                merge_map(&mut msg, &round_fields);
                merge_map(&mut msg, &file_fields);
                merge_map(&mut msg, &error_fields);
                stamp_goal_run_id(&mut msg, &projection, &vu_run_id);
                actions.push(json!({"kind": "push", "message": Value::Object(msg)}));
            }
        }
        "zero_deliverable_guard" => {
            if projection != "autopilot" {
                let content = "⚠️ Convergence hint: recent worker turns produced no durable deliverable. Move forward if the evidence is sufficient; otherwise name and investigate the specific remaining question. Read-only exploration is still valid.";
                actions.push(json!({
                    "kind": "stream",
                    "event": {
                        "type": "flow_iteration",
                        "iteration": iteration,
                        "phase": "reviewing",
                    }
                }));
                let mut guard_msg = Map::new();
                guard_msg.insert("role".into(), json!("user"));
                guard_msg.insert("content".into(), json!(content));
                guard_msg.insert("timestamp".into(), json!(timestamp));
                guard_msg.insert("_isSyntheticCritic".into(), json!(true));
                mark_user_side(
                    &mut guard_msg,
                    "",
                    "worker",
                    true,
                    vu_flow,
                    &vu_msg_id,
                    new_vu_msg_id,
                    &vu_run_id,
                    iteration,
                );
                stamp_goal_run_id(&mut guard_msg, &projection, &vu_run_id);
                actions.push(json!({"kind": "push", "message": Value::Object(guard_msg)}));
                actions.push(json!({
                    "kind": "stream",
                    "event": {
                        "type": "flow_critic_msg",
                        "iteration": iteration,
                        "content": content,
                        "next_phase": "worker",
                        "synthetic": true,
                    }
                }));
            }
        }
        "goal_budget_checkpoint" => {
            actions.push(json!({
                "kind": "stream",
                "event": project_goal_budget_checkpoint_phase(event_val),
            }));
        }
        "goal_blocked_rejected" => {
            actions.push(json!({
                "kind": "stream",
                "event": project_goal_blocked_rejected_phase(event_val),
            }));
        }
        _ => {}
    }

    state.insert("vu_run_id".into(), json!(vu_run_id));
    state.insert("vu_flow".into(), json!(vu_flow));
    state.insert("projection".into(), json!(projection));
    state.insert("vu_msg_id".into(), json!(vu_msg_id));
    state.insert("iteration".into(), json!(iteration));
    state.insert("planner_iteration".into(), json!(planner_iteration));
    state.insert("next_phase".into(), json!(next_phase_state));
    state.insert("pending_replan".into(), json!(pending_replan));
    state.insert("cur_role".into(), json!(cur_role));
    state.insert(
        "terminal_fingerprints".into(),
        Value::Object(terminal_fingerprints),
    );

    Ok(json!({
        "state": Value::Object(state),
        "actions": actions,
        "accounting": accounting_to_record,
    }))
}
