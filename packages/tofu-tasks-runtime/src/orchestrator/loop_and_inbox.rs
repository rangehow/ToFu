//! Pure-Rust root-agent-loop directives, clean-finish breaker guards,
//! swarm/peer/steer inbox planning, and deferred inbox flush projections
//! (`_root_agent_loop.py`, `_tool_loop_breaker.py`, `_swarm_inbox.py`, `_deferred_inbox_flush.py`).

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::rpc::RpcError;

pub const IDLE_COORDINATOR_WAIT_TEXT: &str =
    "Waiting for my Workers: their next settlement or delivery change, or a message to me, resumes me.";
pub const IDLE_SWARM_WAIT_TEXT: &str =
    "Waiting for the required agents to finish. I\u{2019}ll continue automatically when their batch settles with a result.";
const COORDINATOR_WAIT_TOOLS: &[&str] = &["poll", "await_project_workers"];
const NONRETRYABLE_RECOVERY_PROMPT: &str =
    "The same tool operation has been rejected repeatedly. retryable=false applies \
to repeating that unchanged call; it does not stop your whole task. Read the \
tool error and correct the arguments, choose another authorized approach, or \
continue independent work. An optional progress message is not a prerequisite \
for your assigned work. Do not invent identities, broaden permissions or repeat \
uncertain side effects. Another identical non-retryable failure without progress \
will stop this loop; if the task is truly blocked, report the blocker and findings.";
const AUDIT_MAX: usize = 64;

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn py_str_opt(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => "False".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

pub fn dispatch_loop_and_inbox(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "orchestrator.plan_round_directive" => Ok(plan_round_directive(payload)),
        "orchestrator.extract_tool_round_results_and_attribution" => {
            Ok(extract_tool_round_results_and_attribution(payload))
        }
        "orchestrator.plan_open_round_predicates" => Ok(plan_open_round_predicates(payload)),
        "orchestrator.loop_plan_clean_finish" => Ok(loop_plan_clean_finish(payload)),
        "orchestrator.plan_inbox_injection" => Ok(plan_inbox_injection(payload)),
        "orchestrator.plan_deferred_inbox_flush" => Ok(plan_deferred_inbox_flush(payload)),
        _ => Err(RpcError::unknown_op(op)),
    }
}

// ── 1. _root_agent_loop.py: plan_round_directive ───────────────────────────

pub fn plan_round_directive(payload: &Value) -> Value {
    let llm_action = payload
        .get("llm_action")
        .and_then(Value::as_str)
        .unwrap_or("proceed");
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let exit_reason = payload
        .get("exit_reason")
        .and_then(Value::as_str)
        .unwrap_or("");

    if llm_action == "break" {
        let dir_kind = if aborted || exit_reason == "user_abort" {
            "abort"
        } else {
            "stop"
        };
        return json!({
            "short_circuit": true,
            "emit_round_end": false,
            "round_end_reason": null,
            "directive": { "kind": dir_kind, "reason": exit_reason },
            "info_log": null,
        });
    }

    let stream_action = payload
        .get("stream_action")
        .and_then(Value::as_str)
        .unwrap_or("proceed");
    let has_tool_calls = payload
        .get("has_tool_calls")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let last_finish_reason = payload.get("last_finish_reason");
    let last_finish_str = last_finish_reason
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let emit_round_end = matches!(stream_action, "continue" | "program_continue")
        || (stream_action == "break" && has_tool_calls);
    let round_end_reason: Option<String> = if emit_round_end {
        Some(match stream_action {
            "continue" => "retry".into(),
            "program_continue" => "program_continue".into(),
            _ => last_finish_str.unwrap_or("error").to_string(),
        })
    } else {
        None
    };

    if stream_action == "break" {
        let has_abort_phase = is_truthy(payload.get("abort_phase"));
        let dir_kind = if has_abort_phase { "abort" } else { "stop" };
        return json!({
            "short_circuit": false,
            "emit_round_end": emit_round_end,
            "round_end_reason": round_end_reason,
            "directive": { "kind": dir_kind, "reason": exit_reason },
            "info_log": null,
        });
    }
    if stream_action == "continue" {
        return json!({
            "short_circuit": false,
            "emit_round_end": emit_round_end,
            "round_end_reason": round_end_reason,
            "directive": { "kind": "continue_round", "reason": null },
            "info_log": null,
        });
    }

    let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("?");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let content_chars = payload
        .get("content_chars")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let tool_calls_count = payload
        .get("tool_calls_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let info_log = format!(
        "[{tid}] conv={conv_id} Round {} result: finish_reason={} model={model} content={content_chars}chars tool_calls={tool_calls_count} → proceeding to tool execution",
        round_num + 1,
        py_str_opt(last_finish_reason),
    );
    let dir_kind = if stream_action == "program_continue" {
        "continue_round"
    } else {
        "proceed"
    };
    json!({
        "short_circuit": false,
        "emit_round_end": emit_round_end,
        "round_end_reason": round_end_reason,
        "directive": { "kind": dir_kind, "reason": null },
        "info_log": info_log,
    })
}

// ── 2. _root_agent_loop.py: extract_tool_round_results_and_attribution ─────

pub fn extract_tool_round_results_and_attribution(payload: &Value) -> Value {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("results");

    if mode == "terminal_error" {
        let execution_limit_reason = payload
            .get("execution_limit_reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let outcome_exit_reason = payload
            .get("outcome_exit_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        let state_exit_reason = payload
            .get("state_exit_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        let model = payload.get("model").and_then(Value::as_str).unwrap_or("");

        let next_exit_reason = if state_exit_reason == "running" {
            outcome_exit_reason
        } else {
            state_exit_reason
        };

        let mut envelopes: Vec<Value> = Vec::new();
        let mut set_finish_error = false;

        if let Some(reason) = execution_limit_reason {
            let kind = if reason == "execution_token_usage_unknown" {
                reason
            } else {
                "budget_exceeded"
            };
            envelopes.push(json!({
                "kind": kind,
                "source": "execution-budget",
                "detail": reason,
                "retryable": false,
                "attach_attribution": false,
            }));
            set_finish_error = true;
        }
        if outcome_exit_reason == "nonretryable_tool_failure" {
            let failing = payload
                .get("last_nonretryable_tool_call")
                .and_then(Value::as_object);
            let tn = failing
                .and_then(|f| f.get("toolName"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let cid = failing
                .and_then(|f| f.get("toolCallId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            envelopes.push(json!({
                "kind": "tool_loop",
                "source": "tool-execution",
                "model": model,
                "detail": "The same operation failed without a retry path in three consecutive rounds. Execution stopped; inspect the tool evidence for the missing capability.",
                "attach_attribution": true,
                "attribution_phase": "nonretryable_tool_failure",
                "attribution_tool_name": tn,
                "attribution_tool_call_id": cid,
            }));
            set_finish_error = true;
        }

        return json!({
            "next_exit_reason": next_exit_reason,
            "envelopes": envelopes,
            "set_finish_error": set_finish_error,
        });
    }

    if mode == "aggregate_signatures" {
        let calls = payload
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let sigs_by_idx = payload
            .get("signatures")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let round_num = payload
            .get("round_num")
            .and_then(Value::as_i64)
            .unwrap_or(0);

        let mut collected: Vec<String> = Vec::new();
        let mut last_failing: Option<&Map<String, Value>> = None;
        for (idx, call) in calls.iter().enumerate() {
            let sig = sigs_by_idx.get(idx).and_then(Value::as_str);
            let Some(s) = sig else {
                collected.clear();
                last_failing = None;
                break;
            };
            last_failing = call.as_object();
            collected.push(s.to_string());
        }

        let last_nonretryable = if !collected.is_empty() {
            last_failing.map(|lf| {
                let tn = lf
                    .get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let cid = lf.get("id").and_then(Value::as_str).unwrap_or("");
                json!({
                    "toolName": tn,
                    "toolCallId": cid,
                    "roundNum": round_num,
                })
            })
        } else {
            None
        };

        let mut uniq: Vec<String> = collected
            .into_iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        uniq.sort();

        return json!({
            "nonretryable_failure_signatures": uniq,
            "last_nonretryable_tool_call": last_nonretryable,
        });
    }

    // Default mode == "results": reverse scan messages[result_start..] for tool results
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let result_start = payload
        .get("result_start")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let mut pending: HashSet<String> = payload
        .get("call_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let mut results = Map::new();
    let mut result_indices = Map::new();
    let start = result_start.min(messages.len());
    for idx in (start..messages.len()).rev() {
        if pending.is_empty() {
            break;
        }
        let Some(msg) = messages[idx].as_object() else {
            continue;
        };
        if msg.get("role").and_then(Value::as_str) != Some("tool") {
            continue;
        }
        let Some(cid) = msg.get("tool_call_id").and_then(Value::as_str) else {
            continue;
        };
        if pending.remove(cid) {
            results.insert(
                cid.to_string(),
                msg.get("content").cloned().unwrap_or(Value::Null),
            );
            result_indices.insert(cid.to_string(), json!(idx));
        }
    }

    json!({
        "results": Value::Object(results),
        "result_indices": Value::Object(result_indices),
    })
}

// ── 3. _root_agent_loop.py: plan_open_round_predicates ─────────────────────

pub fn plan_open_round_predicates(payload: &Value) -> Value {
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("finally");

    match stage {
        "admission_tools" => {
            let has_initial_list = payload
                .get("has_initial_tools_list")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let tool_search_mode = payload
                .get("tool_search_mode")
                .and_then(Value::as_str)
                .unwrap_or("");
            let use_initial = has_initial_list && tool_search_mode == "local";
            let same_source = payload
                .get("same_schema_source")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let state_model = payload
                .get("state_model")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cached_model = payload
                .get("cached_model")
                .and_then(Value::as_str)
                .unwrap_or("");
            let reusable = same_source && state_model == cached_model;
            json!({
                "use_initial_tools": use_initial,
                "reusable_schema_evidence": reusable,
            })
        }
        "close_round" => {
            let raw_phase = payload
                .get("checkpoint_phase")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("ready");
            let round_num = payload
                .get("round_num")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let checkpoint_round = if raw_phase == "tools_in_flight" {
                round_num
            } else {
                round_num + 1
            };
            json!({
                "phase": raw_phase,
                "checkpoint_round": checkpoint_round,
                "defer_events": raw_phase == "ready",
                "prefetch_reads": raw_phase == "ready",
            })
        }
        _ => {
            // stage == "finally"
            let has_budget = payload
                .get("has_execution_budget")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_limits = payload
                .get("has_execution_limits")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_sink = payload
                .get("has_checkpoint_sink")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_cp_usage = payload
                .get("has_checkpoint_usage")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_cp_rounds = payload
                .get("has_checkpoint_api_rounds")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let should_settle =
                has_budget || has_limits || has_sink || has_cp_usage || has_cp_rounds;
            let request_attempted = payload
                .get("request_attempted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let known_unsent = payload
                .get("known_unsent")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let dispatch_returned = payload
                .get("dispatch_returned")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let usage_observed = payload
                .get("usage_observed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mark_incomplete = should_settle
                && request_attempted
                && !known_unsent
                && (!dispatch_returned || !usage_observed);
            json!({
                "should_settle_checkpoint": should_settle,
                "mark_actuals_incomplete": mark_incomplete,
                "mark_checkpoint_usage_merged": should_settle && has_cp_usage,
            })
        }
    }
}

// ── 4. _tool_loop_breaker.py: loop_plan_clean_finish ───────────────────────

pub fn loop_plan_clean_finish(payload: &Value) -> Value {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let task_content = payload
        .get("task_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("?");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");

    let build_finish = |reason: &str,
                        detail: String,
                        signature: String,
                        detector: &str,
                        event_reason: &str,
                        set_content: Option<String>| {
        let rn1 = round_num + 1;
        json!({
            "trigger": true,
            "set_content": set_content,
            "reason": reason,
            "detail": detail,
            "signature": signature,
            "detector": detector,
            "event_reason": event_reason,
            "clean_finish_record": {
                "reason": reason,
                "detail": detail,
                "round": rn1,
            },
            "audit_entry": {
                "round": rn1,
                "detector": detector,
                "action": "finish",
                "signature": signature,
            },
            "round_end_event": {
                "roundNum": round_num,
                "reason": event_reason,
            },
            "warning_log": format!(
                "[{tid}] conv={conv_id} CLEAN FINISH: {reason} round={rn1} model={model} signature={signature}"
            ),
        })
    };

    match kind {
        "background_task" => {
            let Some(accepted) = payload.get("accepted").and_then(Value::as_object) else {
                return json!({ "trigger": false });
            };
            let task_id_val = accepted.get("taskId");
            if !is_truthy(task_id_val) {
                return json!({ "trigger": false });
            }
            if accepted.get("continueConversation") == Some(&Value::Bool(true)) {
                return json!({ "trigger": false });
            }
            if payload
                .get("already_consumed")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return json!({ "trigger": false });
            }
            let message = accepted
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let set_content = if !message.is_empty() && task_content.trim().is_empty() {
                Some(message)
            } else {
                None
            };
            let tool_raw = accepted
                .get("tool")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("background_task");
            let tool = truncate_chars(tool_raw, 80);
            let task_id_raw = task_id_val.and_then(Value::as_str).unwrap_or("");
            let task_id = truncate_chars(task_id_raw, 80);
            let detail = format!(
                "{tool} accepted task {task_id}; progress and terminal quality are owned by the background task runtime."
            );
            let sig = format!("tool={tool} task={task_id}");
            build_finish(
                "background_task_accepted",
                detail,
                sig,
                "background_task",
                "background_task_accepted",
                set_content,
            )
        }
        "coordinator_wait" => {
            let waits = payload
                .get("waits")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let calls = payload
                .get("calls")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if waits.is_empty() || waits.len() != calls.len() {
                return json!({ "trigger": false });
            }
            let all_wait_tools = calls.iter().all(|c| {
                let name = c
                    .get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                COORDINATOR_WAIT_TOOLS.contains(&name)
            });
            if !all_wait_tools {
                return json!({ "trigger": false });
            }
            let set_content = if task_content.trim().is_empty() {
                Some(IDLE_COORDINATOR_WAIT_TEXT.to_string())
            } else {
                None
            };
            build_finish(
                "coordinator_idle_wait",
                "Every Worker wait of this round timed out with nothing new; the Workers' settlement resumes the Coordinator through its continuation.".into(),
                format!("polls={}", calls.len()),
                "coordinator_wait",
                "coordinator_idle_wait",
                set_content,
            )
        }
        "swarm_wait" => {
            let dispatch_timed_out = payload
                .get("dispatch_timed_out")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let aborted = payload
                .get("aborted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_error = payload
                .get("has_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let waits = payload
                .get("waits")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let calls = payload
                .get("calls")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if dispatch_timed_out || aborted || has_error || waits.len() != 1 || calls.len() != 1 {
                return json!({ "trigger": false });
            }
            let Some(w0) = waits[0].as_array().filter(|a| a.len() >= 4) else {
                return json!({ "trigger": false });
            };
            let rn = w0[0].as_i64();
            let call_id = w0[1].as_str();
            let ids_len = w0[3].as_array().map(Vec::len).unwrap_or(0);
            let c0 = &calls[0];
            let c0_id = c0.get("id").and_then(Value::as_str);
            let c0_fn = c0
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str);
            if rn != Some(round_num) || c0_id != call_id || c0_fn != Some("poll") {
                return json!({ "trigger": false });
            }
            let can_handoff = payload
                .get("can_handoff")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if !can_handoff {
                return json!({ "trigger": false, "handoff_candidate": { "source_id": w0[2], "ids": w0[3] } });
            }
            let set_content = if task_content.trim().is_empty() {
                Some(IDLE_SWARM_WAIT_TEXT.to_string())
            } else {
                None
            };
            build_finish(
                "swarm_idle_wait",
                "The required swarm batch is still working; its settlement owns the next wake."
                    .into(),
                format!("agents={ids_len}"),
                "swarm_wait",
                "swarm_idle_wait",
                set_content,
            )
        }
        "nonretryable_recovery" => {
            let limit = payload.get("limit").and_then(Value::as_i64).unwrap_or(0);
            let consecutive = payload
                .get("consecutive")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let aborted = payload
                .get("aborted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let abort_event_set = payload
                .get("abort_event_set")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if limit <= 1 || consecutive != limit - 1 || aborted || abort_event_set {
                return json!({ "inject": false });
            }
            json!({
                "inject": true,
                "injection_kind": "tool_progress",
                "reason": "nonretryable_tool_recovery",
                "text": NONRETRYABLE_RECOVERY_PROMPT,
            })
        }
        "audit_append" => {
            let mut rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            rows.push(json!({
                "round": round_num + 1,
                "detector": payload.get("detector").and_then(Value::as_str).unwrap_or(""),
                "action": payload.get("action").and_then(Value::as_str).unwrap_or(""),
                "signature": payload.get("signature").and_then(Value::as_str).unwrap_or(""),
            }));
            if rows.len() > AUDIT_MAX {
                let drop = rows.len() - AUDIT_MAX;
                rows.drain(0..drop);
            }
            json!({ "rows": rows })
        }
        _ => json!({ "trigger": false }),
    }
}

// ── 5. _swarm_inbox.py: plan_inbox_injection ───────────────────────────────

pub fn plan_inbox_injection(payload: &Value) -> Value {
    let swarm_raw = payload
        .get("swarm_items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let peer_raw = payload
        .get("peer_items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let steer_raw = payload
        .get("steer_items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let bgcmd_raw = payload
        .get("bgcmd_items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let project_raw = payload
        .get("project_items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let empty_map = Map::new();
    let steer_carriers = payload
        .get("steer_carriers")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("?");

    let has_value = |it: &&Value| is_truthy(it.as_object().and_then(|o| o.get("value")));

    let mut payloads: Vec<String> = Vec::new();
    for it in swarm_raw
        .iter()
        .chain(peer_raw.iter())
        .chain(steer_raw.iter())
        .chain(bgcmd_raw.iter())
    {
        let Some(obj) = it.as_object() else {
            continue;
        };
        if !is_truthy(obj.get("value")) {
            continue;
        }
        let carrier = if obj.get("mode").and_then(Value::as_str) == Some("user-steer") {
            obj.get("injectionId")
                .and_then(Value::as_str)
                .and_then(|id| steer_carriers.get(id))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let val = carrier.unwrap_or_else(|| obj.get("value").and_then(Value::as_str).unwrap_or(""));
        payloads.push(val.to_string());
    }

    let project_payloads: Vec<String> = project_raw
        .iter()
        .filter_map(Value::as_object)
        .filter(|o| is_truthy(o.get("value")))
        .filter_map(|o| o.get("value").and_then(Value::as_str).map(str::to_string))
        .collect();

    let swarm_items: Vec<Value> = swarm_raw.iter().filter(has_value).cloned().collect();
    let peer_items: Vec<Value> = peer_raw.iter().filter(has_value).cloned().collect();
    let steer_items: Vec<Value> = steer_raw.iter().filter(has_value).cloned().collect();
    let bgcmd_items: Vec<Value> = bgcmd_raw.iter().filter(has_value).cloned().collect();

    let swarm_previews: Vec<Value> = swarm_items
        .iter()
        .map(|it| {
            let obj = it.as_object();
            json!({
                "agentId": obj.and_then(|o| o.get("agent_id")).cloned().unwrap_or_else(|| Value::String(String::new())),
                "text": obj.and_then(|o| o.get("value")).filter(|v| is_truthy(Some(*v))).cloned().unwrap_or_else(|| Value::String(String::new())),
            })
        })
        .collect();
    let swarm_agent_ids: Vec<Value> = swarm_items
        .iter()
        .map(|it| {
            it.as_object()
                .and_then(|o| o.get("agent_id"))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()))
        })
        .collect();

    let rn1 = round_num + 1;
    let inbox_inject_record = if !swarm_items.is_empty() {
        json!({
            "round": rn1,
            "count": swarm_items.len(),
            "agentIds": swarm_agent_ids,
            "previews": swarm_previews,
        })
    } else {
        Value::Null
    };
    let swarm_event_fields = if !swarm_items.is_empty() {
        json!({
            "roundNum": rn1,
            "count": swarm_items.len(),
            "agentIds": swarm_agent_ids,
            "previews": swarm_previews,
        })
    } else {
        Value::Null
    };

    let inbox_text = if payloads.is_empty() {
        Value::Null
    } else {
        Value::String(payloads.join("\n\n"))
    };
    let project_text = if project_payloads.is_empty() {
        Value::Null
    } else {
        Value::String(project_payloads.join("\n\n"))
    };

    let info_log_with_project = format!(
        "[Task {tid}] injected {} inbox/advice item(s) ({} swarm, {} peer, {} steer, {} bgcmd, {} advice) at round {rn1}",
        payloads.len() + project_payloads.len(),
        swarm_items.len(),
        peer_items.len(),
        steer_items.len(),
        bgcmd_items.len(),
        project_payloads.len(),
    );
    let info_log_without_project = format!(
        "[Task {tid}] injected {} inbox/advice item(s) ({} swarm, {} peer, {} steer, {} bgcmd, 0 advice) at round {rn1}",
        payloads.len(),
        swarm_items.len(),
        peer_items.len(),
        steer_items.len(),
        bgcmd_items.len(),
    );

    json!({
        "has_work": !payloads.is_empty() || !project_payloads.is_empty(),
        "inbox_text": inbox_text,
        "project_text": project_text,
        "contains_human_steer": !steer_raw.is_empty(),
        "swarm_items": swarm_items,
        "peer_items": peer_items,
        "steer_items": steer_items,
        "bgcmd_items": bgcmd_items,
        "inbox_inject_record": inbox_inject_record,
        "swarm_event_fields": swarm_event_fields,
        "info_log_with_project": info_log_with_project,
        "info_log_without_project": info_log_without_project,
    })
}

// ── 6. _deferred_inbox_flush.py: plan_deferred_inbox_flush ─────────────────

pub fn plan_deferred_inbox_flush(payload: &Value) -> Value {
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let rn1 = round_num + 1;
    let peer_drain_key = payload
        .get("peer_drain_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let bound = payload
        .get("bound")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // 1. Peer lane
    let peer_plan = match payload
        .get("peer_items")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        None => Value::Null,
        Some(items) => {
            let previews: Vec<Value> = items
                .iter()
                .map(|pit| {
                    let obj = pit.as_object();
                    let from_conv = obj
                        .and_then(|o| o.get("fromConv"))
                        .cloned()
                        .unwrap_or_else(|| Value::String(String::new()));
                    let text_src = obj
                        .and_then(|o| o.get("peerText"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| obj.and_then(|o| o.get("value")).and_then(Value::as_str))
                        .unwrap_or("");
                    json!({
                        "fromConv": from_conv,
                        "text": truncate_chars(text_src, 1200),
                    })
                })
                .collect();
            let dedup_conv = if !peer_drain_key.is_empty() {
                peer_drain_key
            } else {
                conv_id
            };
            let dedup_ids: Vec<Value> = items
                .iter()
                .filter_map(|pit| {
                    pit.as_object()
                        .and_then(|o| o.get("queueId"))
                        .filter(|v| is_truthy(Some(*v)))
                        .cloned()
                })
                .collect();
            json!({
                "event_fields": {
                    "roundNum": rn1,
                    "count": items.len(),
                    "previews": previews,
                },
                "sidecar_record": {
                    "round": rn1,
                    "count": items.len(),
                    "previews": previews,
                },
                "dedup_conv": dedup_conv,
                "dedup_ids": dedup_ids,
            })
        }
    };

    // 2. Steer lane
    let steer_images_list = payload
        .get("steer_preview_images")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let steer_plan = match payload
        .get("steer_items")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        None => Value::Null,
        Some(items) => {
            let mut previews: Vec<Value> = Vec::with_capacity(items.len());
            let mut lane_records: Vec<Value> = Vec::new();
            let mut legacy_previews: Vec<Value> = Vec::new();

            for (idx, sit) in items.iter().enumerate() {
                let obj = sit.as_object();
                let raw_text = obj
                    .and_then(|o| o.get("value"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut preview = Map::new();
                preview.insert("text".into(), Value::String(truncate_chars(raw_text, 1200)));
                if let Some(imgs) = steer_images_list.get(idx).filter(|v| is_truthy(Some(*v))) {
                    preview.insert("images".into(), imgs.clone());
                }
                if let Some(tf) = obj
                    .and_then(|o| o.get("_translateFailed"))
                    .filter(|v| is_truthy(Some(*v)))
                {
                    let reason = truncate_chars(&py_str_opt(Some(tf)), 120);
                    preview.insert("sendFailure".into(), json!({ "reason": reason }));
                }
                let prev_val = Value::Object(preview);
                previews.push(prev_val.clone());

                let block_id = obj
                    .and_then(|o| o.get("blockId"))
                    .filter(|v| is_truthy(Some(*v)))
                    .map(|v| py_str_opt(Some(v)))
                    .unwrap_or_default();
                if block_id.is_empty() {
                    legacy_previews.push(prev_val);
                } else {
                    let cmd_id = obj
                        .and_then(|o| o.get("injectionId"))
                        .filter(|v| is_truthy(Some(*v)))
                        .map(|v| py_str_opt(Some(v)))
                        .unwrap_or_default();
                    let mut rec = Map::new();
                    rec.insert("blockId".into(), Value::String(block_id));
                    rec.insert("commandId".into(), Value::String(cmd_id));
                    rec.insert("round".into(), json!(rn1));
                    rec.insert("count".into(), json!(1));
                    rec.insert("previews".into(), Value::Array(vec![prev_val]));
                    rec.insert("deliveryState".into(), Value::String("delivered".into()));
                    if let Some(author) = obj
                        .and_then(|o| o.get("steerAuthor"))
                        .and_then(Value::as_object)
                    {
                        rec.insert("author".into(), Value::Object(author.clone()));
                    }
                    lane_records.push(Value::Object(rec));
                }
            }
            if !legacy_previews.is_empty() {
                lane_records.push(json!({
                    "round": rn1,
                    "count": legacy_previews.len(),
                    "previews": legacy_previews,
                }));
            }
            json!({
                "previews": previews,
                "lane_records": lane_records,
                "event_fields": {
                    "roundNum": rn1,
                    "count": items.len(),
                    "previews": previews,
                },
            })
        }
    };

    // 3. Background-command lane
    let bgcmd_plan = match payload
        .get("bgcmd_items")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        None => Value::Null,
        Some(items) => {
            let previews: Vec<Value> = items
                .iter()
                .map(|bit| {
                    let obj = bit.as_object();
                    let mut row = Map::new();
                    if let Some(qid) = obj
                        .and_then(|o| o.get("queueId"))
                        .filter(|v| is_truthy(Some(*v)))
                    {
                        row.insert("queueId".into(), qid.clone());
                    }
                    let cmd_id = obj
                        .and_then(|o| o.get("commandId"))
                        .filter(|v| is_truthy(Some(*v)))
                        .map(|v| py_str_opt(Some(v)))
                        .unwrap_or_default();
                    let val = obj
                        .and_then(|o| o.get("value"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    row.insert("commandId".into(), Value::String(cmd_id));
                    row.insert("text".into(), Value::String(truncate_chars(val, 1200)));
                    row.insert(
                        "textTruncated".into(),
                        Value::Bool(val.chars().count() > 1200),
                    );
                    if let Some(bg) = obj
                        .and_then(|o| o.get("backgroundCommand"))
                        .and_then(Value::as_object)
                    {
                        row.insert("backgroundCommand".into(), Value::Object(bg.clone()));
                    }
                    Value::Object(row)
                })
                .collect();
            json!({
                "event_fields": {
                    "roundNum": rn1,
                    "count": items.len(),
                    "previews": previews,
                },
                "retry_attempts": if bound { 2 } else { 1 },
            })
        }
    };

    json!({
        "peer": peer_plan,
        "steer": steer_plan,
        "bgcmd": bgcmd_plan,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_finish_guards_match_python_messages_and_gates() {
        let bg = loop_plan_clean_finish(&json!({
            "kind": "background_task",
            "accepted": { "taskId": "bg-42", "tool": "spawn_worker", "message": "Started." },
            "task_content": "",
            "round_num": 1,
            "tid": "t1",
            "conv_id": "c1",
            "model": "gpt-5"
        }));
        assert_eq!(bg["trigger"], true);
        assert_eq!(bg["set_content"], "Started.");
        assert_eq!(bg["signature"], "tool=spawn_worker task=bg-42");

        let sw = loop_plan_clean_finish(&json!({
            "kind": "swarm_wait",
            "round_num": 2,
            "waits": [[2, "c1", "src", ["a1", "a2"]]],
            "calls": [{ "id": "c1", "function": { "name": "poll" } }],
            "can_handoff": true,
            "task_content": ""
        }));
        assert_eq!(sw["trigger"], true);
        assert_eq!(sw["set_content"], IDLE_SWARM_WAIT_TEXT);
        assert_eq!(sw["signature"], "agents=2");

        let rec = loop_plan_clean_finish(&json!({
            "kind": "nonretryable_recovery",
            "limit": 3,
            "consecutive": 2,
            "aborted": false,
            "abort_event_set": false
        }));
        assert_eq!(rec["inject"], true);
        assert_eq!(rec["reason"], "nonretryable_tool_recovery");
    }

    #[test]
    fn deferred_inbox_flush_slices_chars_and_splits_block_vs_legacy_steers() {
        let long_text = "中".repeat(1205);
        let out = plan_deferred_inbox_flush(&json!({
            "round_num": 0,
            "peer_drain_key": "parent-conv",
            "conv_id": "",
            "bound": true,
            "peer_items": [{ "fromConv": "peer-1", "value": long_text, "queueId": "q1" }],
            "steer_items": [
                { "blockId": "blk-1", "injectionId": "inj-1", "value": "steer1", "_translateFailed": "timeout", "steerAuthor": { "name": "alice" } },
                { "value": "legacy steer" }
            ],
            "steer_preview_images": [[{ "url": "x" }], []],
            "bgcmd_items": [{ "commandId": "cmd-1", "value": long_text, "queueId": "bq1" }]
        }));
        assert_eq!(out["peer"]["dedup_conv"], "parent-conv");
        assert_eq!(out["peer"]["dedup_ids"], json!(["q1"]));
        assert_eq!(
            out["peer"]["event_fields"]["previews"][0]["text"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            1200
        );
        assert_eq!(out["steer"]["lane_records"].as_array().unwrap().len(), 2);
        assert_eq!(out["steer"]["lane_records"][0]["blockId"], "blk-1");
        assert_eq!(
            out["steer"]["lane_records"][0]["deliveryState"],
            "delivered"
        );
        assert_eq!(
            out["bgcmd"]["event_fields"]["previews"][0]["textTruncated"],
            true
        );
        assert_eq!(out["bgcmd"]["retry_attempts"], 2);
    }

    #[test]
    fn extract_tool_round_results_scans_newest_in_reverse_and_builds_attribution() {
        let res = extract_tool_round_results_and_attribution(&json!({
            "mode": "results",
            "result_start": 1,
            "call_ids": ["c1", "c2"],
            "messages": [
                { "role": "tool", "tool_call_id": "c1", "content": "old" },
                { "role": "tool", "tool_call_id": "c1", "content": "first" },
                { "role": "tool", "tool_call_id": "c2", "content": "second" },
                { "role": "tool", "tool_call_id": "c1", "content": "newest" }
            ]
        }));
        assert_eq!(res["results"]["c1"], "newest");
        assert_eq!(res["results"]["c2"], "second");

        let attr = extract_tool_round_results_and_attribution(&json!({
            "mode": "aggregate_signatures",
            "round_num": 3,
            "tool_calls": [
                { "id": "c1", "function": { "name": "read_files" } },
                { "id": "c2", "function": { "name": "write_file" } }
            ],
            "signatures": ["sig_b", "sig_a"]
        }));
        assert_eq!(
            attr["nonretryable_failure_signatures"],
            json!(["sig_a", "sig_b"])
        );
        assert_eq!(
            attr["last_nonretryable_tool_call"]["toolName"],
            "write_file"
        );
        assert_eq!(attr["last_nonretryable_tool_call"]["roundNum"], 3);
    }
}
