//! Pure-Rust orchestrator round leaves:
//! - `_run.py` (`extract_tool_wire_baseline_inputs`)
//! - `_cache_round_accounting.py` (`plan_round_cache_stamps`)
//! - `_startup.py` (`plan_startup_project_roots`, `plan_external_edit_event`)
//! - `_round_request_prep.py` & `_tool_request_metadata.py` (`build_round_request_metadata`)
//! - `_completion_observers.py` (`format_completion_summary`)
//! - `_memory_prefetch.py` (`plan_memory_prefetch`)
//! - `_turn.py` (`plan_single_turn_lifecycle`)
//! - `_context_inject.py` (`plan_context_inject`)
//! - `_llm_round_call.py` (`plan_llm_round_settlement`)
//! - `_tool_call_prelude.py` & `_tool_dispatch_round.py` (`plan_tool_call_prelude`)
//! - `_round_message_hygiene.py`, `_stream_acc_settle.py`, `_stream_decision.py`,
//!   `_turn_prelude.py`, `_abort_before_tools.py`, `_abort_prep.py`, `_round_checkpoint.py`
//!   (`plan_round_hygiene_and_stream`)

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::cache_tracking::round_pipeline::normalize_usage_counts;
use crate::crypto::sha256_hex;
use crate::orchestrator::finalize_plan::provider_tool_name;
use crate::orchestrator::leaves::extract_codex_cache_break;
use crate::rpc::RpcError;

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

fn py_str_nonempty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => "False".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

pub fn dispatch_round_leaves(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "orchestrator.extract_tool_wire_baseline_inputs" => {
            Ok(extract_tool_wire_baseline_inputs(payload))
        }
        "orchestrator.plan_round_cache_stamps" => Ok(plan_round_cache_stamps(payload)),
        "orchestrator.plan_startup_project_roots" => plan_startup_project_roots(payload),
        "orchestrator.plan_external_edit_event" => Ok(plan_external_edit_event(payload)),
        "orchestrator.build_round_request_metadata" => Ok(build_round_request_metadata(payload)),
        "orchestrator.format_completion_summary" => Ok(format_completion_summary(payload)),
        "orchestrator.plan_memory_prefetch" => Ok(plan_memory_prefetch(payload)),
        "orchestrator.plan_single_turn_lifecycle" => Ok(plan_single_turn_lifecycle(payload)),
        "orchestrator.plan_context_inject" => Ok(plan_context_inject(payload)),
        "orchestrator.plan_llm_round_settlement" => Ok(plan_llm_round_settlement(payload)),
        "orchestrator.plan_tool_call_prelude" => Ok(plan_tool_call_prelude(payload)),
        "orchestrator.plan_round_hygiene_and_stream" => Ok(plan_round_hygiene_and_stream(payload)),
        _ => Err(RpcError::unknown_op(op)),
    }
}

// ── 1. _run.py: extract_tool_wire_baseline_inputs ──────────────────────────

pub fn extract_tool_wire_baseline_inputs(payload: &Value) -> Value {
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let transient = payload.get("transient_runtime") == Some(&Value::Bool(true));
    let inline_msgs = is_truthy(payload.get("inline_messages"));
    if round_num < 1 || transient || inline_msgs {
        return json!({ "should_persist": false });
    }
    let owner_user_id = payload
        .get("user_id")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
        .or_else(|| {
            payload
                .get("cfg_user_id")
                .and_then(Value::as_i64)
                .filter(|&v| v > 0)
        })
        .unwrap_or(0);
    let conv_id = payload
        .get("conv_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if owner_user_id < 1 || conv_id.is_empty() {
        return json!({ "should_persist": false });
    }

    let mut wire_names: Vec<String> = Vec::new();
    if let Some(events) = payload.get("events").and_then(Value::as_array) {
        for ev in events.iter().rev() {
            let Some(obj) = ev.as_object() else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) == Some("tool_wire_projection") {
                if let Some(names) = obj
                    .get("toolNames")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
                {
                    wire_names = names
                        .iter()
                        .map(|n| py_str_nonempty(Some(n)).trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    break;
                }
            }
        }
    }
    if wire_names.is_empty() {
        if let Some(prev_names) = payload
            .get("prev_baseline")
            .and_then(Value::as_object)
            .and_then(|p| p.get("wireNames"))
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            wire_names = prev_names
                .iter()
                .map(|n| py_str_nonempty(Some(n)).trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        } else if let Some(schemas) = payload.get("tool_schema").and_then(Value::as_array) {
            for schema in schemas {
                let n = provider_tool_name(schema);
                let trimmed = n.trim();
                if !trimmed.is_empty() {
                    wire_names.push(trimmed.to_string());
                }
            }
        }
    }
    if wire_names.is_empty() {
        return json!({ "should_persist": false });
    }

    let exec_names: Vec<String> = payload
        .get("executable_catalog")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|t| provider_tool_name(t).trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let compaction_boundary = payload
        .get("compaction_boundary")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            payload
                .get("cfg_compaction_boundary")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let disabled_tools = payload
        .get("disabled_tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let plan_mode = payload.get("plan_mode") == Some(&Value::Bool(true));

    json!({
        "should_persist": true,
        "owner_user_id": owner_user_id,
        "conversation_id": conv_id,
        "compaction_boundary": compaction_boundary,
        "wire_names": wire_names,
        "executable_names": exec_names,
        "disabled_tools": disabled_tools,
        "plan_mode": plan_mode,
    })
}

// ── 2. _cache_round_accounting.py: plan_round_cache_stamps ─────────────────

pub fn plan_round_cache_stamps(payload: &Value) -> Value {
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let usage = payload.get("usage").filter(|v| is_truthy(Some(*v)));
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let rn1 = round_num + 1;

    if conv_id.is_empty() || usage.is_none() {
        return json!({ "action": "skip" });
    }
    let is_responses = payload
        .get("is_responses_usage")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let completed_state = payload
        .get("completed_stream_state")
        .and_then(Value::as_str)
        .unwrap_or("provider_finished");
    let stream_state = usage
        .and_then(Value::as_object)
        .and_then(|u| u.get("_stream_state"))
        .and_then(Value::as_str)
        .unwrap_or(completed_state);

    let last_api_round_num = payload.get("last_api_round_num").and_then(Value::as_i64);
    let round_matches = last_api_round_num == Some(rn1);

    let last_prompt_admission = payload
        .get("last_prompt_admission")
        .and_then(Value::as_object);
    let admission_matches = last_prompt_admission
        .and_then(|a| a.get("round"))
        .and_then(Value::as_i64)
        == Some(rn1);
    let sent_schema_tokens = payload
        .get("sent_tool_schema_local_tokens")
        .and_then(Value::as_i64);
    let last_snapshot_round = payload.get("last_snapshot_round").and_then(Value::as_i64);
    let update_snapshot =
        admission_matches && sent_schema_tokens.is_some() && last_snapshot_round == Some(rn1);

    if is_responses && stream_state != completed_state {
        return json!({
            "action": "bind_admission_only",
            "round_matches": round_matches,
            "admission_matches": admission_matches,
            "sent_schema_tokens": sent_schema_tokens,
            "update_snapshot": update_snapshot,
        });
    }

    let durable = !is_truthy(payload.get("transient_runtime"))
        && !is_truthy(payload.get("inline_messages"))
        && !payload
            .get("is_child")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let api_rounds_len = payload
        .get("api_rounds_len")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let needs_prev_turn_read = api_rounds_len < 2;

    let tool_call_names: Vec<String> = payload
        .get("assistant_tool_calls")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .map(|tc| {
                    tc.get("function")
                        .and_then(Value::as_object)
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("?")
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default();

    let codex_break = usage
        .and_then(Value::as_object)
        .and_then(|u| u.get("_codex_cache"))
        .filter(|v| v.is_object())
        .map(|cc| extract_codex_cache_break(&json!({ "codex_cache": cc })))
        .unwrap_or(Value::Null);

    json!({
        "action": "full",
        "durable": durable,
        "needs_prev_turn_read": needs_prev_turn_read,
        "round_matches": round_matches,
        "admission_matches": admission_matches,
        "sent_schema_tokens": sent_schema_tokens,
        "update_snapshot": update_snapshot,
        "tool_call_names": tool_call_names,
        "codex_cache_break": codex_break,
    })
}

// ── 3. _startup.py: plan_startup_project_roots & plan_external_edit_event ──

pub fn plan_startup_project_roots(payload: &Value) -> Result<Value, RpcError> {
    if let Some(stage) = payload.get("phase_stage").and_then(Value::as_str) {
        let (detail, detail_key) = match stage {
            "config" => (
                "Resolving model and workspace settings…",
                "stream.phase.startupConfig",
            ),
            "tools" => (
                "Preparing tools and workspace…",
                "stream.phase.startupTools",
            ),
            "context" => (
                "Loading project context and relevant memory…",
                "stream.phase.startupContext",
            ),
            other => return Err(RpcError::key(other)),
        };
        return Ok(json!({
            "detail": detail,
            "detailKey": detail_key,
        }));
    }

    let project_enabled = payload
        .get("project_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let project_path = payload
        .get("project_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !project_enabled || project_path.is_empty() {
        return Ok(json!({ "enabled": false }));
    }

    let all_paths: Vec<String> = payload
        .get("project_paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let extra_paths: Vec<String> = if all_paths.len() > 1 {
        all_paths[1..]
            .iter()
            .filter(|p| !p.is_empty() && p.as_str() != project_path)
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let readonly_paths: Vec<String> = payload
        .get("readonly_paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let info_log = format!(
        "[Task:{task_id}] project_path={project_path} extra_roots={} readonly={}",
        extra_paths.len(),
        readonly_paths.len(),
    );

    Ok(json!({
        "enabled": true,
        "extra_paths": extra_paths,
        "readonly_paths": readonly_paths,
        "info_log": info_log,
        "announce_presence": !conv_id.is_empty(),
        "presence_kwargs": {
            "run_id": payload.get("autopilot_run_id").and_then(Value::as_str).unwrap_or(""),
            "title": payload.get("conv_title").and_then(Value::as_str).unwrap_or(""),
            "objective": payload.get("autopilot_objective").and_then(Value::as_str).unwrap_or(""),
            "phase": "working",
        },
    }))
}

pub fn plan_external_edit_event(payload: &Value) -> Value {
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("post");
    let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("?");
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    let is_terminal = aborted || matches!(status, "done" | "error" | "aborted" | "interrupted");
    let has_modified = payload
        .get("has_modified_files")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if stage == "pre" {
        if is_terminal {
            return json!({
                "proceed": false,
                "logs": [{
                    "level": "debug",
                    "message": format!("[Task:{tid}] skipping external-edit probe — task is cancelled or terminal"),
                }],
            });
        }
        if has_modified {
            return json!({
                "proceed": false,
                "logs": [{
                    "level": "debug",
                    "message": format!("[Task:{tid}] skipping external-edit probe — round already mutated files"),
                }],
            });
        }
        return json!({ "proceed": true, "logs": [] });
    }

    // stage == "post"
    let mut logs: Vec<Value> = Vec::new();
    if is_terminal {
        logs.push(json!({
            "level": "debug",
            "message": format!("[Task:{tid}] external-edit probe completed after task cancel/settlement — suppressing stale event"),
        }));
        return json!({ "emit": false, "logs": logs });
    }
    let empty_ext = Map::new();
    let ext = payload
        .get("ext")
        .and_then(Value::as_object)
        .unwrap_or(&empty_ext);
    if let Some(siblings) = ext
        .get("siblingFiles")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        logs.push(json!({
            "level": "info",
            "message": format!(
                "[Task:{tid}] external-edit probe attributed {} drifted file(s) to concurrent Tofu task(s) — suppressed IDE toast",
                siblings.len()
            ),
        }));
    }
    if has_modified {
        logs.push(json!({
            "level": "debug",
            "message": format!("[Task:{tid}] external-edit probe completed after round started mutating files — not emitting SSE event (attribution ambiguous)"),
        }));
        return json!({ "emit": false, "logs": logs });
    }
    if is_truthy(ext.get("committed")) {
        let files = ext
            .get("files")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let snap = ext.get("snapshotId").cloned().unwrap_or(Value::Null);
        let snap8: String = snap.as_str().unwrap_or("").chars().take(8).collect();
        logs.push(json!({
            "level": "info",
            "message": format!(
                "[Task:{tid}] captured {} external edit(s) snap={snap8}",
                files.len()
            ),
        }));
        return json!({
            "emit": true,
            "event_fields": {
                "files": files,
                "sha": snap,
            },
            "logs": logs,
        });
    }
    json!({ "emit": false, "logs": logs })
}

// ── 4. _round_request_prep.py & _tool_request_metadata.py ──────────────────

pub fn build_round_request_metadata(payload: &Value) -> Value {
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let turn_id = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
    let attempt_id = payload
        .get("attempt_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let user_id_val = payload.get("user_id").cloned().unwrap_or(json!(0));
    let archive_user_id = if is_truthy(Some(&user_id_val)) {
        user_id_val.clone()
    } else {
        json!(0)
    };

    let raw_archive_context = json!({
        "userId": archive_user_id,
        "conversationId": conv_id,
        "turnId": turn_id,
        "attemptId": attempt_id,
        "taskId": task_id,
        "roundNum": round_num + 1,
        "model": model,
    });

    let principal = if is_truthy(payload.get("user_id")) {
        py_str_nonempty(payload.get("user_id"))
    } else if is_truthy(payload.get("cfg_user")) {
        py_str_nonempty(payload.get("cfg_user"))
    } else {
        String::new()
    };
    let safety_identifier = if !principal.is_empty() {
        let digest = sha256_hex(format!("tofu-safety:{principal}").as_bytes());
        Value::String(format!("tofu_{}", &digest[..32]))
    } else {
        Value::Null
    };

    // Validated admitted_input_tokens (positive non-bool int)
    let admitted_input_tokens = match payload.get("admitted_input_tokens") {
        Some(Value::Number(n)) => n
            .as_i64()
            .filter(|&v| v > 0)
            .map(|v| json!(v))
            .unwrap_or(Value::Null),
        _ => Value::Null,
    };

    let mut body_updates = Map::new();
    if !admitted_input_tokens.is_null() {
        body_updates.insert(
            "_admitted_input_tokens".into(),
            admitted_input_tokens.clone(),
        );
    }
    body_updates.insert("_task_id".into(), Value::String(task_id.to_string()));
    body_updates.insert("_conv_id".into(), Value::String(conv_id.to_string()));
    if let Some(td) = payload.get("thinking_depth") {
        body_updates.insert("_thinking_depth".into(), td.clone());
    }
    body_updates.insert("_raw_archive_context".into(), raw_archive_context.clone());
    if !safety_identifier.is_null() {
        body_updates.insert("_safety_identifier".into(), safety_identifier.clone());
    }

    // Optional tool_request_metadata latch evaluation when experiment_flags is supplied
    let mut orchestration_plan = Value::Null;
    if let Some(flags) = payload.get("experiment_flags").and_then(Value::as_object) {
        let coordinator = payload
            .get("coordinator")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let delegate = payload
            .get("delegate")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_child = payload
            .get("is_child")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_conv_tool_policy = payload
            .get("has_invocation_conv_tool_policy")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let empty_m = Map::new();
        let cache_f = flags
            .get("cache")
            .and_then(Value::as_object)
            .unwrap_or(&empty_m);
        let tools_f = flags
            .get("tools")
            .and_then(Value::as_object)
            .unwrap_or(&empty_m);
        let resp_f = flags
            .get("responses")
            .and_then(Value::as_object)
            .unwrap_or(&empty_m);
        let orch_f = flags
            .get("orchestration")
            .and_then(Value::as_object)
            .unwrap_or(&empty_m);

        let mut flag_body = Map::new();
        flag_body.insert(
            "_gpt56_breakpoint_mode".into(),
            cache_f
                .get("gpt56BreakpointMode")
                .cloned()
                .unwrap_or(Value::Null),
        );
        flag_body.insert(
            "_tool_search_mode".into(),
            tools_f.get("toolSearch").cloned().unwrap_or(Value::Null),
        );
        flag_body.insert(
            "_tool_schema_budget_tokens".into(),
            json!(tools_f
                .get("schemaBudgetTokens")
                .and_then(Value::as_i64)
                .unwrap_or(0)),
        );
        flag_body.insert(
            "_responses_transport".into(),
            resp_f.get("transport").cloned().unwrap_or(Value::Null),
        );
        flag_body.insert(
            "_reasoning_mode".into(),
            resp_f.get("reasoningMode").cloned().unwrap_or(Value::Null),
        );
        flag_body.insert(
            "_text_verbosity".into(),
            resp_f.get("verbosity").cloned().unwrap_or(Value::Null),
        );
        flag_body.insert(
            "_image_detail".into(),
            resp_f.get("imageDetail").cloned().unwrap_or(Value::Null),
        );

        let multi_agent = if is_child && !has_conv_tool_policy {
            "disabled".to_string()
        } else {
            orch_f
                .get("multiAgent")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let requested_programmatic = if coordinator || delegate {
            "off".to_string()
        } else {
            tools_f
                .get("programmaticCalling")
                .and_then(Value::as_str)
                .unwrap_or("off")
                .to_string()
        };
        let requested_multi_agent = if coordinator {
            "disabled".to_string()
        } else {
            multi_agent
        };
        let latched = payload
            .get("latched_optimization")
            .and_then(Value::as_object);
        let reuse_latch = latched.is_some_and(|l| {
            !coordinator
                && l.get("programmaticRequestedMode").and_then(Value::as_str)
                    == Some(requested_programmatic.as_str())
                && (!delegate
                    || l.get("multiAgent").and_then(Value::as_str)
                        == Some(requested_multi_agent.as_str()))
        });
        orchestration_plan = json!({
            "flag_body_updates": Value::Object(flag_body),
            "requested_programmatic": requested_programmatic,
            "requested_programmatic_exposure": tools_f.get("programmaticExposure").cloned().unwrap_or(Value::Null),
            "requested_multi_agent": requested_multi_agent,
            "policy_version": orch_f.get("policy").cloned().unwrap_or(Value::Null),
            "reuse_latch": reuse_latch,
        });
    }

    json!({
        "raw_archive_context": raw_archive_context,
        "safety_identifier": safety_identifier,
        "admitted_input_tokens": admitted_input_tokens,
        "body_updates": Value::Object(body_updates),
        "orchestration_plan": orchestration_plan,
    })
}

// ── 5. _completion_observers.py: format_completion_summary ─────────────────

pub fn format_completion_summary(payload: &Value) -> Value {
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let conv_id = payload
        .get("conv_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("-");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let finish_reason = payload
        .get("finish_reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("-");
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Metric outcome classification
    let metric_error = payload.get("error").filter(|v| is_truthy(Some(*v)));
    let metric_code = metric_error
        .and_then(Value::as_object)
        .and_then(|e| e.get("code"))
        .map(|v| py_str_nonempty(Some(v)))
        .unwrap_or_default();
    let metric_outcome = if metric_code.contains("budget") {
        "budget"
    } else if aborted || finish_reason == "aborted" {
        "aborted"
    } else if metric_error.is_some() {
        "error"
    } else {
        "success"
    };

    // Usage normalization (matches lib/cost.py normalize_usage)
    let usage = payload.get("usage").filter(|v| v.is_object());
    let (_, cr, cw) = normalize_usage_counts(usage);

    // API rounds & cache miss rounds
    let rounds = payload
        .get("api_rounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let miss_rounds: Vec<String> = rounds
        .iter()
        .filter_map(Value::as_object)
        .filter(|r| is_truthy(r.get("cacheBreak")))
        .map(|r| match r.get("round") {
            None | Some(Value::Null) => "None".into(),
            Some(Value::String(s)) => format!("'{s}'"),
            Some(other) => other.to_string(),
        })
        .collect();

    let cost_cny = payload
        .get("cost")
        .and_then(Value::as_object)
        .and_then(|c| c.get("costCny"))
        .and_then(Value::as_f64);
    let cost_usd = payload
        .get("cost")
        .and_then(Value::as_object)
        .and_then(|c| c.get("costUsd"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let cost_str = match cost_cny {
        Some(c) => format!("\u{00a5}{c:.3}"),
        None => "?".to_string(),
    };
    let miss_suffix = if miss_rounds.is_empty() {
        String::new()
    } else {
        format!(" \u{26a0} CACHE_MISS rounds=[{}]", miss_rounds.join(", "))
    };
    let summary_log = format!(
        "[Task:{task_id}] ■ DONE conv={conv_id} model={model} rounds={} finish={finish_reason} cache_write={cw} cache_read={cr} cost={cost_str} elapsed={elapsed:.1}s{miss_suffix}",
        rounds.len()
    );

    json!({
        "metric_outcome": metric_outcome,
        "cost_usd": cost_usd,
        "cache_write": cw,
        "cache_read": cr,
        "rounds_count": rounds.len(),
        "summary_log": summary_log,
    })
}

// ── 6. _memory_prefetch.py: plan_memory_prefetch ───────────────────────────

pub fn plan_memory_prefetch(payload: &Value) -> Value {
    let project_enabled = payload
        .get("project_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let project_path = payload
        .get("project_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let canonical_project_path = payload
        .get("canonical_project_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let paths: Vec<String> = payload
        .get("canonical_project_paths")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .or_else(|| payload.get("project_paths").and_then(Value::as_array))
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let primary: Option<String> = if project_enabled {
        canonical_project_path.or(project_path).map(str::to_string)
    } else {
        None
    };
    let extras: Vec<String> = match primary.as_deref() {
        Some(p) => paths.into_iter().filter(|x| x != p).collect(),
        None => Vec::new(),
    };

    if payload.get("roots_only") == Some(&Value::Bool(true)) {
        return json!({
            "primary": primary,
            "extras": extras,
        });
    }

    let third_party = payload
        .get("third_party")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let preferences_enabled = payload
        .get("preferences_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let memory_enabled = payload
        .get("memory_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_real_tools = payload
        .get("has_real_tools")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let injected_tool_calls = payload
        .get("injected_tool_calls")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let turn_selection_retained = payload
        .get("turn_selection_retained")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let profile_consolidate_eligible = !third_party && preferences_enabled;

    if third_party || !(memory_enabled && has_real_tools && injected_tool_calls == 0) {
        let reason = if third_party || !memory_enabled {
            "memory_disabled"
        } else {
            "gate_disabled"
        };
        return json!({
            "profile_consolidate_eligible": profile_consolidate_eligible,
            "action": "skip",
            "memory_prefetch": { "phase": "skipped", "reason": reason },
            "primary": primary,
            "extras": extras,
            "held_tool_names": null,
        });
    }
    if turn_selection_retained {
        return json!({
            "profile_consolidate_eligible": profile_consolidate_eligible,
            "action": "skip",
            "memory_prefetch": { "phase": "skipped", "reason": "turn_selection_retained" },
            "primary": primary,
            "extras": extras,
            "held_tool_names": null,
        });
    }

    let mut held: HashSet<String> = HashSet::new();
    for key in ["tool_list", "executable_catalog"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            for tool in arr {
                if let Some(name) = tool
                    .as_object()
                    .and_then(|t| t.get("function"))
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                {
                    held.insert(name.to_string());
                }
            }
        }
    }
    let held_val = if held.is_empty() {
        Value::Null
    } else {
        let mut sorted: Vec<String> = held.into_iter().collect();
        sorted.sort();
        json!(sorted)
    };

    json!({
        "profile_consolidate_eligible": profile_consolidate_eligible,
        "action": "run",
        "memory_prefetch": null,
        "primary": primary,
        "extras": extras,
        "held_tool_names": held_val,
    })
}

// ── 7. _turn.py: plan_single_turn_lifecycle ────────────────────────────────

pub fn plan_single_turn_lifecycle(payload: &Value) -> Value {
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("reset");
    if stage == "reset" {
        return json!({
            "reset_fields": {
                "usage": {},
                "status": "running",
                "error": null,
                "finishReason": null,
                "toolRounds": [],
                "programRuns": [],
                "_execute_gateway_receipts": {},
            },
            "pop_keys": ["_programResultRefs"],
        });
    }

    let mut res = Map::new();
    res.insert(
        "content".into(),
        payload
            .get("content")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    res.insert(
        "thinking".into(),
        payload
            .get("thinking")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    res.insert(
        "usage".into(),
        payload
            .get("usage")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new())),
    );
    res.insert(
        "finishReason".into(),
        payload.get("finish_reason").cloned().unwrap_or(Value::Null),
    );
    res.insert(
        "error".into(),
        payload.get("error").cloned().unwrap_or(Value::Null),
    );
    if let Some(ss) = payload.get("stream_state").filter(|v| is_truthy(Some(*v))) {
        res.insert("streamState".into(), ss.clone());
    }
    if let Some(fm) = payload
        .get("fallback_model")
        .filter(|v| is_truthy(Some(*v)))
    {
        res.insert("fallbackModel".into(), fm.clone());
        res.insert(
            "fallbackFrom".into(),
            payload
                .get("fallback_from")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        if let Some(fr) = payload
            .get("fallback_reason")
            .filter(|v| is_truthy(Some(*v)))
        {
            res.insert("fallbackReason".into(), fr.clone());
        }
        if let Some(fk) = payload.get("fallback_kind").filter(|v| is_truthy(Some(*v))) {
            res.insert("fallbackKind".into(), fk.clone());
        }
    }
    Value::Object(res)
}

// ── 8. _context_inject.py: plan_context_inject ─────────────────────────────

pub fn plan_context_inject(payload: &Value) -> Value {
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("pre");
    if stage == "pre" {
        let mut names: HashSet<String> = HashSet::new();
        if let Some(tools) = payload.get("tool_list").and_then(Value::as_array) {
            for t in tools {
                if let Some(n) = t
                    .as_object()
                    .and_then(|o| o.get("function"))
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                {
                    names.insert(n.to_string());
                }
            }
        }
        let mut sorted: Vec<String> = names.into_iter().collect();
        sorted.sort();
        let project_enabled = payload
            .get("project_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let project_path = payload
            .get("project_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let project_remote = is_truthy(payload.get("project_remote"));
        let owns_root = project_enabled && !project_path.is_empty() && !project_remote;
        return json!({
            "context_tool_names": sorted,
            "project_guidance_owns_root": owns_root,
        });
    }

    // stage == "post"
    let timings = payload
        .get("provider_timings")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut slowest_provider: Value = Value::Null;
    let mut slowest_ms: Value = Value::Null;
    let mut best_ms: f64 = -1.0;
    for row in timings {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let dur = obj.get("durationMs").and_then(Value::as_f64).unwrap_or(0.0);
        if dur > best_ms || best_ms < 0.0 {
            best_ms = dur;
            slowest_provider = obj.get("provider").cloned().unwrap_or(Value::Null);
            slowest_ms = obj.get("durationMs").cloned().unwrap_or(Value::Null);
        }
    }

    let prefs_event = payload
        .get("applied_preferences")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
        .map(|p| {
            json!({
                "chars": p.get("chars").cloned().unwrap_or(json!(0)),
                "items": p.get("items").cloned().unwrap_or_else(|| Value::Array(Vec::new())),
            })
        })
        .unwrap_or(Value::Null);

    let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("?");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let prep_elapsed = payload
        .get("prep_elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let timing_log = format!(
        "[Timing:{tid}] prep={prep_elapsed:.3}s (run_task→context-ready, model={model}) — about to build first LLM request"
    );

    json!({
        "has_slowest": best_ms >= 0.0,
        "slowest_provider": slowest_provider,
        "slowest_provider_ms": slowest_ms,
        "preferences_event": prefs_event,
        "timing_log": timing_log,
    })
}

// ── 9. _llm_round_call.py: plan_llm_round_settlement ───────────────────────

pub fn plan_llm_round_settlement(payload: &Value) -> Value {
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("normal");
    if stage == "exception" {
        let is_admission_refused = payload
            .get("is_admission_refused")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_admission_refused {
            return json!({ "action": "reraise" });
        }
        let is_aborted_or_cancelled = payload
            .get("is_aborted_or_cancelled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !is_aborted_or_cancelled {
            return json!({ "action": "reraise" });
        }
        if let Some(reason) = payload
            .get("execution_limit_reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return json!({
                "action": "break_budget",
                "last_finish_reason": "error",
                "exit_reason": reason,
            });
        }
        let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("?");
        let round_num = payload
            .get("round_num")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        return json!({
            "action": "break_user_abort",
            "last_finish_reason": "aborted",
            "exit_reason": "user_abort",
            "info_log": format!("[{tid}] ✋ User abort caught at round {round_num}"),
        });
    }

    let has_raw_stream_result = payload
        .get("has_raw_stream_result")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_verified_complete = payload
        .get("is_verified_complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let loop_action = payload
        .get("loop_action")
        .and_then(Value::as_str)
        .unwrap_or("proceed");
    let provider_consumed = has_raw_stream_result && is_verified_complete && loop_action != "break";

    json!({
        "provider_consumed": provider_consumed,
        "return_action": if loop_action == "break" { "break" } else { "proceed" },
    })
}

// ── 10. _tool_call_prelude.py & _tool_dispatch_round.py ────────────────────

pub fn plan_tool_call_prelude(payload: &Value) -> Value {
    let is_child = payload
        .get("is_child")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let has_responses_items = is_truthy(payload.get("has_responses_items"));
    let has_anthropic_blocks = is_truthy(payload.get("has_anthropic_blocks"));
    let has_exec_catalog_list = payload
        .get("has_executable_catalog_list")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    json!({
        "include_responses_items": has_responses_items,
        "include_anthropic_blocks": has_anthropic_blocks,
        "submit_incremental_translate": !is_child,
        "thinking_segment_id": format!("thinking:llm-{round_num}"),
        "use_executable_catalog": has_exec_catalog_list,
    })
}

// ── 11. Mid-sized round leaves unified planner ─────────────────────────────

pub fn plan_round_hygiene_and_stream(payload: &Value) -> Value {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "hygiene" => {
            let round_num = payload
                .get("round_num")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let first_dispatch_round = payload
                .get("first_dispatch_round")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            json!({
                "pop_keys": ["_nativeCompactionMode", "_nativeCompactionPrimary"],
                "run_attachments": round_num > first_dispatch_round,
            })
        }
        "stream_acc_settle" => {
            let is_psr = payload
                .get("is_provider_stream_result")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let verified = payload
                .get("is_verified_complete")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let unverified = is_psr && !verified;
            let has_announced = payload
                .get("has_announced")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let submitted_count = payload
                .get("submitted_count")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            json!({
                "unverified": unverified,
                "readback_round_num": has_announced,
                "inject_cache": !unverified && submitted_count > 0,
                "reconcile_post_stream": !unverified,
            })
        }
        "stream_decision" => {
            let action = payload
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("proceed");
            let is_psr = payload
                .get("is_provider_stream_result")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let provider_content = payload.get("provider_content");
            let stream_msg_content = payload.get("stream_message_content");
            let rebind_stream_result =
                action == "break" && is_psr && stream_msg_content != provider_content;
            let mapped = match action {
                "break" => "break",
                "continue" => "continue",
                "program_continue" => "program_continue",
                _ => "proceed",
            };
            json!({
                "return_action": mapped,
                "rebind_stream_result": rebind_stream_result,
                "set_exit_reason": mapped == "break",
            })
        }
        "turn_prelude" => {
            let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let has_user_id = is_truthy(payload.get("user_id"));
            let transient = is_truthy(payload.get("transient_runtime"));
            let storage_free = is_truthy(payload.get("invocation_storage_free"));
            let recover_bg = !conv_id.is_empty() && has_user_id && !transient && !storage_free;
            let profile_name = payload
                .get("profile_name")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let receipts = payload
                .get("pending_receipts")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_object)
                        .map(|r| {
                            let val = r.get("value").cloned().unwrap_or(Value::Null);
                            let extra: Map<String, Value> = r
                                .iter()
                                .filter(|(k, _)| k.as_str() != "value")
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect();
                            json!({ "value": val, "extra": Value::Object(extra) })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            json!({
                "recover_background_receipts": recover_bg,
                "enqueue_specs": receipts,
                "apply_profile": profile_name != "default",
            })
        }
        "abort_before_tools" => {
            let aborted = payload
                .get("aborted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !aborted {
                return json!({ "aborted": false });
            }
            let round_num = payload
                .get("round_num")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("?");
            let last_has_tool_calls = payload
                .get("last_message_has_tool_calls")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let last_content = payload
                .get("last_message_content")
                .filter(|v| is_truthy(Some(*v)));
            let reappend_msg = if last_has_tool_calls {
                last_content.map(|c| json!({ "role": "assistant", "content": c }))
            } else {
                None
            };
            let mut logs: Vec<Value> = Vec::new();
            if last_has_tool_calls {
                logs.push(json!({
                    "level": "info",
                    "message": format!("[{tid}] Removed trailing tool_calls message (abort) — prevents orphaned tool_use in stored history"),
                }));
                if reappend_msg.is_some() {
                    logs.push(json!({
                        "level": "debug",
                        "message": format!("[{tid}] Re-added assistant content without tool_calls"),
                    }));
                }
            }
            logs.push(json!({
                "level": "info",
                "message": format!("[{tid}] Task aborted before tool execution at round {round_num} — skipping all tools"),
            }));
            json!({
                "aborted": true,
                "abort_phase": format!("before_tool_exec_round_{round_num}"),
                "exit_reason": format!("aborted_before_tools_round_{round_num}"),
                "pop_trailing_message": last_has_tool_calls,
                "reappend_message": reappend_msg,
                "round_end_event": { "roundNum": round_num, "reason": "aborted" },
                "logs": logs,
            })
        }
        "abort_prep" => {
            let aborted = payload
                .get("aborted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !aborted {
                return json!({ "aborted": false });
            }
            let stage = payload.get("stage").and_then(Value::as_str).unwrap_or("");
            let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("?");
            let abort_ts = payload
                .get("abort_timestamp")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let content_len = payload
                .get("content_len")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let delay = if abort_ts != 0.0 {
                format!("{:.1}s ago", now - abort_ts)
            } else {
                "unknown".to_string()
            };
            json!({
                "aborted": true,
                "abort_phase": format!("prep_{stage}"),
                "exit_reason": format!("aborted_during_prep_{stage}"),
                "info_log": format!(
                    "[{tid}] Task aborted during PREP stage={stage} — skipping the round loop (abort signal arrived {delay}, content so far: {content_len}chars)"
                ),
            })
        }
        "settle_finished_tool_rounds" => {
            let terminal_statuses: HashSet<&str> = payload
                .get("terminal_statuses")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut indices: Vec<usize> = Vec::new();
            for (idx, row) in rows.iter().enumerate() {
                let Some(obj) = row.as_object() else {
                    continue;
                };
                if obj.get("is_plain_dict") != Some(&Value::Bool(true)) {
                    continue;
                }
                let st = obj.get("status").and_then(Value::as_str).unwrap_or("");
                let tn = obj.get("toolName").and_then(Value::as_str).unwrap_or("");
                let has_bg = is_truthy(obj.get("has_background_command_id"));
                let is_live = is_truthy(obj.get("is_live_row"));
                if terminal_statuses.contains(st) && tn != "spawn_agents" && !has_bg && !is_live {
                    indices.push(idx);
                }
            }
            json!({ "settle_indices": indices })
        }
        _ => json!({}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_baseline_inputs_prefers_projection_event_and_skips_transient() {
        let skipped = extract_tool_wire_baseline_inputs(&json!({
            "round_num": 0,
            "user_id": 1,
            "conv_id": "c1"
        }));
        assert_eq!(skipped["should_persist"], false);

        let ok = extract_tool_wire_baseline_inputs(&json!({
            "round_num": 2,
            "user_id": 7,
            "conv_id": "conv-9",
            "events": [
                { "type": "tool_wire_projection", "toolNames": ["read_files", "write_file"] }
            ],
            "executable_catalog": [{ "function": { "name": "read_files" } }],
            "disabled_tools": ["run_command"],
            "plan_mode": true
        }));
        assert_eq!(ok["should_persist"], true);
        assert_eq!(ok["wire_names"], json!(["read_files", "write_file"]));
        assert_eq!(ok["plan_mode"], true);
    }

    #[test]
    fn round_request_metadata_hashes_safety_identifier_deterministically() {
        let out = build_round_request_metadata(&json!({
            "task_id": "t1",
            "conv_id": "c1",
            "turn_id": "turn1",
            "attempt_id": "att1",
            "round_num": 1,
            "model": "gpt-5",
            "user_id": 42,
            "admitted_input_tokens": 1234,
        }));
        let expected = format!("tofu_{}", &sha256_hex(b"tofu-safety:42")[..32]);
        assert_eq!(out["safety_identifier"], expected);
        assert_eq!(out["raw_archive_context"]["roundNum"], 2);
        assert_eq!(out["admitted_input_tokens"], 1234);
    }

    #[test]
    fn completion_summary_formats_cny_and_cache_miss_rounds() {
        let out = format_completion_summary(&json!({
            "task_id": "task-123",
            "conv_id": "conv-1",
            "model": "claude-sonnet",
            "finish_reason": "stop",
            "elapsed": 3.45,
            "usage": { "cache_creation_input_tokens": 500, "cache_read_input_tokens": 1200 },
            "cost": { "costCny": 0.1234, "costUsd": 0.017 },
            "api_rounds": [
                { "round": 1 },
                { "round": 2, "cacheBreak": { "tools": "changed" } }
            ]
        }));
        assert_eq!(out["metric_outcome"], "success");
        assert_eq!(out["cache_write"], 500);
        assert_eq!(out["cache_read"], 1200);
        let msg = out["summary_log"].as_str().unwrap();
        assert!(msg.contains("cost=¥0.123"));
        assert!(msg.contains("elapsed=3.5s"));
        assert!(msg.contains("⚠ CACHE_MISS rounds=[2]"));
    }

    #[test]
    fn memory_prefetch_gates_third_party_and_retained_turn_selection() {
        let tp = plan_memory_prefetch(&json!({
            "third_party": true,
            "preferences_enabled": true,
            "memory_enabled": true,
            "has_real_tools": true,
            "injected_tool_calls": 0
        }));
        assert_eq!(tp["profile_consolidate_eligible"], false);
        assert_eq!(tp["action"], "skip");
        assert_eq!(tp["memory_prefetch"]["reason"], "memory_disabled");

        let run = plan_memory_prefetch(&json!({
            "third_party": false,
            "preferences_enabled": true,
            "memory_enabled": true,
            "has_real_tools": true,
            "injected_tool_calls": 0,
            "project_enabled": true,
            "project_path": "/repo",
            "project_paths": ["/repo", "/extra"],
            "tool_list": [{ "function": { "name": "read_files" } }]
        }));
        assert_eq!(run["action"], "run");
        assert_eq!(run["primary"], "/repo");
        assert_eq!(run["extras"], json!(["/extra"]));
        assert_eq!(run["held_tool_names"], json!(["read_files"]));
    }

    #[test]
    fn abort_before_tools_preserves_prose_and_pops_orphan_tool_calls() {
        let out = plan_round_hygiene_and_stream(&json!({
            "kind": "abort_before_tools",
            "aborted": true,
            "round_num": 2,
            "tid": "abc",
            "last_message_has_tool_calls": true,
            "last_message_content": "Partial reply"
        }));
        assert_eq!(out["abort_phase"], "before_tool_exec_round_2");
        assert_eq!(out["pop_trailing_message"], true);
        assert_eq!(
            out["reappend_message"],
            json!({ "role": "assistant", "content": "Partial reply" })
        );
    }
}
