//! Wave 4 pure-Rust domain ops — Cluster 2 (`stream_handler/` & `llm_fallback/`):
//! `stream_handler/_analyse.py`, `_terminal_recovery.py`, `_transport_recovery.py`,
//! `_router_silence.py`, `api.py`, `_decision.py`,
//! `llm_fallback/_errors.py`, `_recovery.py`, `_call.py`, `_configured.py`, `_pool.py`.

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::llm_fallback;
use crate::pipeline_ops;
use crate::stream_handler;
use crate::wave3_ops;

fn s(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(st)) => st.clone(),
        Some(Value::Null) | None => String::new(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(other) => other.to_string(),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n
            .as_i64()
            .map_or_else(|| n.as_f64().is_some_and(|f| f != 0.0), |i| i != 0),
        Some(Value::String(st)) => !st.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn as_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::String(st)) => st.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn as_f64(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::String(st)) => st.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn py_repr_str(text: &str) -> String {
    let has_single = text.contains('\'');
    let has_double = text.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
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

// ── 1. stream_handler/_analyse.py ───────────────────────────────────────────

pub fn plan_program_continuation(payload: &Value) -> Value {
    let allowed = truthy(payload.get("allowed"));
    let round_num = as_i64(payload.get("round_num")).unwrap_or(0);
    let assistant_msg = payload.get("assistant_msg").unwrap_or(&Value::Null);

    if allowed {
        let mut replay = Map::new();
        replay.insert("role".to_string(), Value::String("assistant".to_string()));
        replay.insert(
            "content".to_string(),
            Value::String(s(assistant_msg.get("content"))),
        );
        for field in [
            "reasoning_content",
            "_responses_items",
            "_anthropic_content_blocks",
        ] {
            if let Some(val) = assistant_msg.get(field).filter(|v| truthy(Some(v))) {
                replay.insert(field.to_string(), val.clone());
            }
        }
        return json!({
            "action": "program_continue",
            "replay_message": Value::Object(replay),
            "result_updates": {"action": "program_continue"},
        });
    }

    json!({
        "action": "break",
        "replay_message": Value::Null,
        "result_updates": {
            "action": "break",
            "last_finish_reason": "abnormal_stop",
            "loop_exit_reason": format!("program_continuation_exhausted_round_{round_num}"),
        },
    })
}

pub fn plan_prose_continuation(payload: &Value) -> Value {
    let kind = s(payload.get("kind"));
    let round_num = as_i64(payload.get("round_num")).unwrap_or(0);
    let count = as_i64(payload.get("count")).unwrap_or(0);

    match kind.as_str() {
        "commentary" => {
            let limit = as_i64(payload.get("limit")).unwrap_or(2);
            if count >= limit {
                return json!({
                    "action": "break",
                    "result_updates": {
                        "action": "break",
                        "last_finish_reason": "abnormal_stop",
                        "loop_exit_reason": format!("commentary_continuation_exhausted_round_{round_num}"),
                    },
                });
            }
            let next_count = count + 1;
            let injection_text =
                pipeline_ops::build_continuation_prompt("intermediate_response", "");
            json!({
                "action": "continue",
                "next_count": next_count,
                "count_field": "_commentary_continuation_count",
                "reset_task_text": true,
                "injection_kind": "intermediate_response",
                "injection_reason": "intermediate_response",
                "injection_text": injection_text,
                "phase_kwargs": {
                    "attempt": next_count,
                    "max": limit,
                    "detail": format!("Model returned only a progress note — continuing ({next_count}/{limit})…"),
                    "detailKey": "stream.phase.commentaryContinuationNudge",
                    "detailArgs": {"attempt": next_count, "max": limit},
                },
                "result_updates": {"action": "continue"},
            })
        }
        "output_contract" => {
            let error_text = s(payload.get("error_text"));
            let next_count = count + 1;
            let injection_text =
                pipeline_ops::build_continuation_prompt("output_contract", &error_text);
            json!({
                "action": "continue",
                "next_count": next_count,
                "count_field": "_output_contract_retry_count",
                "reset_task_text": true,
                "injection_kind": "output_contract",
                "injection_reason": "output_contract",
                "injection_text": injection_text,
                "phase_kwargs": Value::Null,
                "result_updates": {"action": "continue"},
            })
        }
        "intent_stall" => {
            let next_count = count + 1;
            json!({
                "action": "continue",
                "next_count": next_count,
                "count_field": "_intent_stall_nudge_count",
                "reset_task_text": false,
                "injection_kind": "intent_stall",
                "injection_reason": "intent_stall",
                "phase_kwargs": {
                    "attempt": next_count,
                    "max": 1,
                    "detail": "↻ Previous tool call did not run — nudging the model to continue…",
                    "detailKey": "stream.phase.intentStallNudge",
                },
                "result_updates": {"action": "continue"},
            })
        }
        _ => json!({"action": "none"}),
    }
}

pub fn plan_direct_stream_exit(payload: &Value) -> Value {
    let kind = s(payload.get("kind"));
    let round_num = as_i64(payload.get("round_num")).unwrap_or(0);
    let mut base = payload
        .get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    match kind.as_str() {
        "finish_error" => {
            base.insert("action".to_string(), Value::String("break".to_string()));
            base.insert(
                "loop_exit_reason".to_string(),
                Value::String(format!("finish_reason_error_round_{round_num}")),
            );
        }
        "aborted_post_stream" => {
            base.insert("action".to_string(), Value::String("break".to_string()));
            base.insert(
                "abort_detected_phase".to_string(),
                Value::String(format!("post_stream_round_{round_num}")),
            );
            base.insert(
                "loop_exit_reason".to_string(),
                Value::String(format!("aborted_post_stream_round_{round_num}")),
            );
        }
        "deliberate_silence" => {
            base.insert("action".to_string(), Value::String("break".to_string()));
            base.insert(
                "loop_exit_reason".to_string(),
                Value::String(format!("deliberate_silence_round_{round_num}")),
            );
        }
        _ => {
            // "no_tool_calls"
            base.insert("action".to_string(), Value::String("break".to_string()));
            base.insert(
                "loop_exit_reason".to_string(),
                Value::String(format!("no_tool_calls_round_{round_num}")),
            );
        }
    }
    Value::Object(base)
}

// ── 2. stream_handler/_terminal_recovery.py ─────────────────────────────────

const ABNORMAL_TERMINAL_RECOVERY_MAX: i64 = 2;

const TOOL_PROTOCOL_RECOVERY_NOTICE: &str = concat!(
    "[SYSTEM: TOOL PROTOCOL RECOVERY]\n",
    "Your last response contained an unexecuted tool-call packet. ",
    "No operation from that text was executed. Continue from the ",
    "preserved tool results and reissue the intended next operation ",
    "using the provided native tool schema, not XML tags. Do not ",
    "repeat operations that already have execution receipts.",
);

const TERMINAL_RESPONSE_RECOVERY_NOTICE: &str = concat!(
    "[SYSTEM: TERMINAL RESPONSE RECOVERY]\n",
    "Your last response ended without usable assistant text ",
    "or a tool call. Continue the current authorized task from ",
    "the preserved tool results. If more work is needed, use ",
    "the native tool schema. Otherwise provide a final answer, ",
    "or state the specific blocker or required user input. ",
    "Do not repeat operations with execution receipts.",
);

const REFUSED_SILENCE_RECOVERY_NOTICE: &str = concat!(
    "[SYSTEM: TERMINAL RESPONSE RECOVERY]\n",
    "Your last response was the [SILENT] declaration, and it was refused: ",
    "this Turn may not end silently. Only a Global Router reply to a nonhuman ",
    "notice, with no owner message steered into its Turn, may end with [SILENT]. ",
    "Write a brief reply now, or continue with the native tool schema if more ",
    "work is needed. Do not answer [SILENT] again, and do not repeat operations ",
    "with execution receipts.",
);

const OUTPUT_LIMIT_RECOVERY_NOTICE: &str = concat!(
    "[SYSTEM: OUTPUT LIMIT RECOVERY]\n",
    "Your last response reached the output-token limit. Its generated ",
    "analysis and text are preserved above; no tool call from it ran. ",
    "Resume directly from that work instead of restarting or repeating it. ",
    "Provide the requested deliverable, preserving the original task ",
    "requirements and required output format; if more work is needed and ",
    "a native tool is available, issue one complete call with its schema. ",
    "Do not replace requested code or structured output with a short status ",
    "note, and do not repeat operations that already have receipts.",
);

const OUTPUT_LIMIT_EXHAUSTED_MESSAGE: &str = concat!(
    "Model repeatedly reached the output-token limit without ",
    "a usable answer or a complete tool call.",
);

const OUTPUT_LIMIT_EXHAUSTED_HINT: &str = concat!(
    "• 这不是网络中断：模型把整轮输出预算都用在思考上，没有产出答复或工具调用。\n",
    "• 直接 Retry 很可能重复同样结果。请降低或关闭思考（thinking）、换一个模型，",
    "或把任务拆小后再试。\n",
    "• This is not a network cut: the model spent the whole output budget on ",
    "reasoning and produced no answer or tool call.\n",
    "• A plain Retry will likely repeat it. Lower or disable thinking, switch ",
    "models, or split the task, then retry.",
);

pub fn plan_output_limit_recovery(payload: &Value) -> Value {
    let assistant_msg = payload.get("assistant_msg").unwrap_or(&Value::Null);
    let round_num = as_i64(payload.get("round_num")).unwrap_or(0);
    let model = s(payload.get("model"));
    let attempts = as_i64(payload.get("attempts")).unwrap_or(0);
    let trace_id = truncate_chars(
        &s(payload.get("usage").and_then(|u| u.get("trace_id"))),
        160,
    );
    let mut decision = payload
        .get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    if attempts >= ABNORMAL_TERMINAL_RECOVERY_MAX {
        if !s(assistant_msg.get("content")).trim().is_empty() {
            decision.insert("action".to_string(), Value::String("break".to_string()));
            decision.insert(
                "last_finish_reason".to_string(),
                Value::String("length".to_string()),
            );
            decision.insert(
                "loop_exit_reason".to_string(),
                Value::String(format!("output_limit_round_{round_num}")),
            );
            return json!({
                "action": "break_preserve_content",
                "decision": Value::Object(decision),
                "envelope": Value::Null,
            });
        }
        decision.insert("action".to_string(), Value::String("break".to_string()));
        decision.insert(
            "last_finish_reason".to_string(),
            Value::String("abnormal_stop".to_string()),
        );
        decision.insert(
            "loop_exit_reason".to_string(),
            Value::String(format!("output_limit_exhausted_round_{round_num}")),
        );
        return json!({
            "action": "break_exhausted",
            "decision": Value::Object(decision),
            "envelope": {
                "kind": "abnormal_stop",
                "message": OUTPUT_LIMIT_EXHAUSTED_MESSAGE,
                "detail": "The cut response and completed tool results were preserved. The existing two-attempt terminal recovery budget is exhausted.",
                "hint": OUTPUT_LIMIT_EXHAUSTED_HINT,
                "model": model,
                "context": format!("round-{round_num}"),
                "source": "llm-stream",
                "raw": format!("bucket=output_limit attempts={attempts}/{ABNORMAL_TERMINAL_RECOVERY_MAX} trace_id={trace_id}"),
            },
        });
    }

    let next_attempts = attempts + 1;
    let cont = stream_handler::build_output_limit_continuation(
        assistant_msg,
        OUTPUT_LIMIT_RECOVERY_NOTICE,
    );
    decision.insert("action".to_string(), Value::String("continue".to_string()));
    json!({
        "action": "continue",
        "next_attempts": next_attempts,
        "cut": cont.get("cut").cloned().unwrap_or(Value::Null),
        "injection_text": cont.get("text").cloned().unwrap_or(Value::Null),
        "phase_kwargs": {
            "attempt": next_attempts,
            "max": ABNORMAL_TERMINAL_RECOVERY_MAX,
            "bucket": "output_limit",
            "detail": format!("Output limit reached; resuming from the preserved response ({next_attempts}/{ABNORMAL_TERMINAL_RECOVERY_MAX})."),
        },
        "decision": Value::Object(decision),
    })
}

pub fn plan_abnormal_terminal_recovery(payload: &Value) -> Value {
    let assistant_msg = payload.get("assistant_msg").unwrap_or(&Value::Null);
    let finish_reason = s(payload.get("finish_reason"));
    let task = payload.get("task").unwrap_or(&Value::Null);
    let usage = payload.get("usage");
    let kind = match payload.get("kind").and_then(Value::as_str) {
        Some(k) if !k.is_empty() => k.to_string(),
        _ => {
            match stream_handler::abnormal_terminal_kind(assistant_msg, &finish_reason, task, usage)
            {
                Some(k) => k.to_string(),
                None => return json!({"matched": false}),
            }
        }
    };

    if kind == "output_limit" {
        let mut out_payload = payload.as_object().cloned().unwrap_or_default();
        if !out_payload.contains_key("attempts") {
            out_payload.insert(
                "attempts".to_string(),
                json!(as_i64(task.get("_output_limit_recovery_count")).unwrap_or(0)),
            );
        }
        let mut plan = plan_output_limit_recovery(&Value::Object(out_payload));
        if let Some(obj) = plan.as_object_mut() {
            obj.insert("matched".to_string(), Value::Bool(true));
            obj.insert(
                "kind".to_string(),
                Value::String("output_limit".to_string()),
            );
        }
        return plan;
    }

    let round_num = as_i64(payload.get("round_num")).unwrap_or(0);
    let model = s(payload.get("model"));
    let silence_refused = truthy(payload.get("silence_refused"));
    let result = payload.get("result").unwrap_or(&Value::Null);
    let task_attempts = as_i64(task.get("_abnormal_terminal_recovery_count")).unwrap_or(0);
    let res_attempts = as_i64(result.get("premature_retry_count")).unwrap_or(0);
    let attempts = task_attempts.max(res_attempts);
    let trace_id = truncate_chars(&s(usage.and_then(|u| u.get("trace_id"))), 160);
    let mut decision = result.as_object().cloned().unwrap_or_default();

    if attempts < ABNORMAL_TERMINAL_RECOVERY_MAX {
        let next_attempts = attempts + 1;
        decision.insert("premature_retry_count".to_string(), json!(next_attempts));
        decision.insert("action".to_string(), Value::String("continue".to_string()));
        let notice = if kind == "empty_stop" && silence_refused {
            REFUSED_SILENCE_RECOVERY_NOTICE
        } else if kind == "unresolved_tool_marker" {
            TOOL_PROTOCOL_RECOVERY_NOTICE
        } else {
            TERMINAL_RESPONSE_RECOVERY_NOTICE
        };
        return json!({
            "matched": true,
            "kind": kind,
            "action": "continue",
            "next_attempts": next_attempts,
            "injection_text": notice,
            "phase_kwargs": {
                "attempt": next_attempts,
                "max": ABNORMAL_TERMINAL_RECOVERY_MAX,
                "bucket": kind,
                "detail": format!("Model ended without a usable terminal response; continuing from preserved tool results ({next_attempts}/{ABNORMAL_TERMINAL_RECOVERY_MAX})."),
            },
            "decision": Value::Object(decision),
        });
    }

    decision.insert("action".to_string(), Value::String("break".to_string()));
    decision.insert(
        "last_finish_reason".to_string(),
        Value::String("abnormal_stop".to_string()),
    );
    decision.insert(
        "loop_exit_reason".to_string(),
        Value::String(format!(
            "abnormal_terminal_retries_exhausted_round_{round_num}"
        )),
    );
    json!({
        "matched": true,
        "kind": kind,
        "action": "break_exhausted",
        "decision": Value::Object(decision),
        "envelope": {
            "kind": "abnormal_stop",
            "message": format!("Model repeatedly returned no usable terminal response ({kind}); bounded recovery exhausted."),
            "detail": "Model repeatedly ended without a usable terminal response; the two per-task recovery attempts are exhausted. Completed tool operations and their results were preserved.",
            "model": model,
            "context": format!("round-{round_num}"),
            "source": "llm-stream",
            "raw": format!("bucket={kind} attempts={attempts}/{ABNORMAL_TERMINAL_RECOVERY_MAX} trace_id={trace_id}"),
        },
    })
}

// ── 3. stream_handler/_transport_recovery.py ────────────────────────────────

pub fn plan_empty_abnormal_recovery(payload: &Value) -> Value {
    let usage = payload.get("usage");
    let round_thinking_len = as_i64(payload.get("round_thinking_len"))
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(0);
    let round_content = s(payload.get("round_content"));
    let stream_elapsed_ms = as_f64(payload.get("stream_elapsed_ms")).unwrap_or(0.0);
    let stream_anomaly = truthy(payload.get("stream_anomaly"));
    let semantic_progress_timeout = truthy(payload.get("semantic_progress_timeout"));
    let is_zero_byte = truthy(payload.get("is_zero_byte"));
    let phase_retry_count = as_i64(payload.get("phase_retry_count")).unwrap_or(0);
    let no_actionable_streak = as_i64(payload.get("no_actionable_streak")).unwrap_or(0);
    let model = s(payload.get("model"));
    let round_num = as_i64(payload.get("round_num")).unwrap_or(0);
    let trace_id = s(payload.get("trace_id"));
    let route_id = s(payload.get("route_id"));
    let route_mode = s(payload.get("route_mode"));
    let failure_stage = s(payload.get("failure_stage"));

    let mut plan = stream_handler::classify_empty_abnormal_stream(
        usage,
        round_thinking_len,
        &round_content,
        stream_elapsed_ms,
        stream_anomaly,
        semantic_progress_timeout,
        is_zero_byte,
        phase_retry_count,
        no_actionable_streak,
        &model,
        round_num,
        &trace_id,
        &route_id,
        &route_mode,
        &failure_stage,
    );

    if !truthy(plan.get("matched")) {
        return plan;
    }

    if plan.get("action").and_then(Value::as_str) == Some("continue") {
        let next_retry = as_i64(plan.get("next_retry_count")).unwrap_or(1);
        let retry_cap = as_i64(plan.get("retry_cap")).unwrap_or(1);
        let retry_bucket = s(plan.get("retry_bucket"));
        let backoff_s = as_f64(payload.get("backoff_s"))
            .unwrap_or_else(|| stream_handler::zero_byte_backoff_base(next_retry));
        let semantic_stall_s = as_f64(plan.get("semantic_stall_s")).unwrap_or(0.0);
        let request_elapsed_s = as_f64(plan.get("request_elapsed_s")).unwrap_or(0.0);

        let phase_fields = stream_handler::build_abnormal_retry_phase_fields(
            &model,
            stream_elapsed_ms,
            &route_id,
            &route_mode,
            &failure_stage,
            semantic_progress_timeout,
            semantic_stall_s,
            request_elapsed_s,
            is_zero_byte,
            next_retry,
            retry_cap,
            &retry_bucket,
            backoff_s,
        );

        let dispatch = usage.and_then(|u| u.get("_dispatch"));
        let dispatch_key = s(dispatch.and_then(|d| d.get("key")));
        let dispatch_model = {
            let dm = s(dispatch.and_then(|d| d.get("model")));
            if dm.is_empty() {
                model.clone()
            } else {
                dm
            }
        };
        let force_rotate_pair = if !dispatch_key.is_empty() {
            json!([dispatch_key, dispatch_model])
        } else {
            Value::Null
        };

        if let Some(obj) = plan.as_object_mut() {
            obj.insert("backoff_s".to_string(), json!(backoff_s));
            obj.insert("phase_fields".to_string(), phase_fields);
            obj.insert("force_rotate_pair".to_string(), force_rotate_pair);
        }
    }

    plan
}

// ── 4. stream_handler/_router_silence.py + api.py + _decision.py ────────────

pub fn extract_steer_authors_to_verify(payload: &Value) -> Value {
    let pending = payload
        .get("pending")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let task_steers = payload
        .get("task_steers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let proj_steers = payload
        .get("projection_steers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut records: Vec<Value> =
        Vec::with_capacity(pending.len() + task_steers.len() + proj_steers.len());
    for item in pending {
        if let Some(obj) = item.as_object() {
            records.push(json!({
                "commandId": obj.get("injectionId").cloned().unwrap_or(Value::Null),
                "author": obj.get("steerAuthor").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    records.extend(task_steers.iter().cloned());
    records.extend(proj_steers.iter().cloned());

    let mut authors_to_verify: Vec<Value> = Vec::new();
    for record in &records {
        let Some(robj) = record.as_object() else {
            continue;
        };
        match robj.get("author") {
            None | Some(Value::Null) => {
                if robj
                    .get("commandId")
                    .and_then(Value::as_str)
                    .is_some_and(|cid| cid.starts_with("channel-owner-"))
                {
                    return json!({"definitely_human": true, "authors": []});
                }
            }
            Some(Value::Object(_)) => {
                authors_to_verify.push(robj.get("author").cloned().unwrap());
            }
            Some(_) => {
                return json!({"definitely_human": true, "authors": []});
            }
        }
    }

    json!({
        "definitely_human": false,
        "authors": authors_to_verify,
    })
}

pub fn evaluate_silence_turn_eligibility(payload: &Value) -> Value {
    let conversation_id = payload
        .get("conversation_id")
        .cloned()
        .unwrap_or(Value::Null);
    let turn_id = payload.get("turn_id").cloned().unwrap_or(Value::Null);
    let attempt_id = payload.get("attempt_id").cloned().unwrap_or(Value::Null);
    let cached = payload.get("cached").and_then(Value::as_object);

    let same_turn = cached.is_some_and(|c| {
        c.get("conversationId") == Some(&conversation_id)
            && c.get("turnId") == Some(&turn_id)
            && c.get("attemptId") == Some(&attempt_id)
    });

    if same_turn && cached.and_then(|c| c.get("eligible")) == Some(&Value::Bool(false)) {
        return json!({
            "decision": "deny_cached",
            "same_turn": true,
        });
    }

    let make_cache = |eligible: bool| {
        json!({
            "conversationId": conversation_id,
            "turnId": turn_id,
            "attemptId": attempt_id,
            "eligible": eligible,
        })
    };

    if let Some(pending_items) = payload.get("pending_inbox").and_then(Value::as_array) {
        if pending_items.iter().any(|it| truthy(it.get("steerAuthor"))) {
            return json!({
                "decision": "deny",
                "reason": "owner steer pending in inbox",
                "cache_update": make_cache(false),
                "same_turn": same_turn,
            });
        }
    }

    let output = payload.get("output_turn").and_then(Value::as_object);
    if payload.get("output_turn").is_none() {
        return json!({
            "decision": "need_turn",
            "same_turn": same_turn,
        });
    }

    let parent_id = output
        .and_then(|o| o.get("parentTurnId"))
        .filter(|v| truthy(Some(v)))
        .cloned();
    let valid_reply_turn = output.is_some_and(|o| {
        o.get("actor").and_then(Value::as_str) == Some("assistant")
            && o.get("conversationId") == Some(&conversation_id)
            && o.get("turnId") == Some(&turn_id)
            && parent_id.is_some()
    });
    if !valid_reply_turn {
        return json!({
            "decision": "deny",
            "reason": "reply Turn is not a parented assistant Turn",
            "cache_update": Value::Null,
            "same_turn": same_turn,
        });
    }

    if !same_turn {
        match payload.get("parent_is_nonhuman_notice") {
            None | Some(Value::Null) => {
                return json!({
                    "decision": "need_parent_check",
                    "parent_turn_id": parent_id.unwrap_or(Value::Null),
                    "same_turn": false,
                });
            }
            Some(Value::Bool(false)) => {
                return json!({
                    "decision": "deny",
                    "reason": "parent Turn is not a nonhuman notice",
                    "cache_update": make_cache(false),
                    "same_turn": false,
                });
            }
            Some(_) => {}
        }
    }

    if truthy(payload.get("has_human_steer")) {
        return json!({
            "decision": "deny",
            "reason": "owner steer in this Turn",
            "cache_update": make_cache(false),
            "same_turn": same_turn,
        });
    }

    json!({
        "decision": "allow",
        "reason": "",
        "cache_update": make_cache(true),
        "same_turn": same_turn,
    })
}

pub fn plan_terminal_silence_control(payload: &Value) -> Value {
    let already_declared = truthy(payload.get("already_declared"));
    if already_declared {
        return json!({
            "silent": true,
            "rejected": false,
            "action": "already_silent",
        });
    }
    let content = s(payload.get("content"));
    let has_tool_calls = truthy(payload.get("has_tool_calls"));
    let is_router = truthy(payload.get("is_router"));
    let is_silent = stream_handler::is_silent_turn(&content);

    if !is_silent || has_tool_calls {
        return json!({
            "silent": false,
            "rejected": false,
            "action": "none",
        });
    }
    if !is_router {
        return json!({
            "silent": false,
            "rejected": false,
            "action": "none",
        });
    }

    let allowed = payload.get("allowed").and_then(Value::as_bool);
    match allowed {
        None => json!({
            "action": "check_eligibility",
            "has_silent_marker": content.contains("[SILENT]"),
        }),
        Some(true) => json!({
            "silent": true,
            "rejected": false,
            "action": "declare",
            "reset_control_text": true,
            "assistant_content": "[SILENT]",
            "note_kind": "deliberate-silence",
            "note_text": "已审阅，无需回复 / Reviewed; no reply required.",
        }),
        Some(false) => {
            let has_marker = content.contains("[SILENT]");
            json!({
                "silent": false,
                "rejected": has_marker,
                "action": "deny",
                "reset_control_text": true,
                "assistant_content": "",
            })
        }
    }
}

pub fn evaluate_closed_stream_state(payload: &Value) -> Value {
    let state = s(payload.get("state"));
    let round_num = as_i64(payload.get("round_num")).unwrap_or(0);
    let retry_count = as_i64(payload.get("retry_count")).unwrap_or(0).max(0);
    let model = s(payload.get("model"));
    let has_error = truthy(payload.get("has_error"));

    if state == "client_aborted" {
        return json!({
            "terminal": true,
            "decision": {
                "action": "break",
                "loop_exit_reason": format!("client_aborted_stream_round_{round_num}"),
                "abort_detected_phase": format!("post_stream_round_{round_num}"),
                "premature_retry_count": retry_count,
                "last_finish_reason": "aborted",
                "stream_state": "client_aborted",
            },
            "envelope": Value::Null,
        });
    }
    if state == "unknown" {
        let envelope = if has_error {
            Value::Null
        } else {
            json!({
                "kind": "internal",
                "detail": "Provider stream ended without a recognized semantic state; tool execution and successful settlement were suppressed.",
                "model": model,
                "context": format!("round-{round_num}"),
                "source": "llm-stream",
                "raw": "provider_stream_state=unknown",
            })
        };
        return json!({
            "terminal": true,
            "decision": {
                "action": "break",
                "loop_exit_reason": format!("unknown_stream_state_round_{round_num}"),
                "abort_detected_phase": Value::Null,
                "premature_retry_count": retry_count,
                "last_finish_reason": "error",
                "stream_state": "unknown",
            },
            "envelope": envelope,
        });
    }
    json!({"terminal": false})
}

pub fn validate_recovery_decision(payload: &Value) -> RpcResult<Value> {
    let action_val = payload.get("action");
    let action_raw = match action_val {
        Some(Value::String(st)) => st.as_str(),
        _ => "",
    };
    if !matches!(
        action_raw,
        "break" | "continue" | "program_continue" | "proceed"
    ) {
        let repr = match action_val {
            None | Some(Value::Null) => "None".to_string(),
            Some(Value::String(st)) => py_repr_str(st),
            Some(other) => other.to_string(),
        };
        return Err(RpcError::value_error(format!(
            "unknown stream recovery action: {repr}"
        )));
    }

    let retry_count = as_i64(payload.get("premature_retry_count")).unwrap_or(0);
    if retry_count < 0 {
        return Err(RpcError::value_error(
            "premature_retry_count must be non-negative",
        ));
    }

    let loop_exit_reason = payload
        .get("loop_exit_reason")
        .filter(|v| !v.is_null())
        .map(|v| s(Some(v)));
    let abort_detected_phase = payload
        .get("abort_detected_phase")
        .filter(|v| !v.is_null())
        .map(|v| s(Some(v)));
    let last_finish_reason = payload
        .get("last_finish_reason")
        .filter(|v| !v.is_null())
        .map(|v| s(Some(v)));

    if action_raw == "break" && loop_exit_reason.as_deref().unwrap_or("").is_empty() {
        return Err(RpcError::value_error(
            "break recovery decisions require loop_exit_reason",
        ));
    }
    if action_raw != "break" && loop_exit_reason.is_some() {
        return Err(RpcError::value_error(
            "only break recovery decisions may carry loop_exit_reason",
        ));
    }
    if abort_detected_phase.is_some() && action_raw != "break" {
        return Err(RpcError::value_error(
            "abort_detected_phase requires a break decision",
        ));
    }

    Ok(json!({
        "action": action_raw,
        "loop_exit_reason": loop_exit_reason,
        "abort_detected_phase": abort_detected_phase,
        "premature_retry_count": retry_count,
        "last_finish_reason": last_finish_reason,
    }))
}

// ── 5. llm_fallback/_errors.py ──────────────────────────────────────────────

pub fn plan_primary_error_settlement(payload: &Value) -> Value {
    let kind = s(payload.get("kind"));
    let model = s(payload.get("model"));
    let round_num = as_i64(payload.get("round_num")).unwrap_or(0);
    let tool_call_happened = truthy(payload.get("tool_call_happened"));
    let preset = payload.get("preset").cloned().unwrap_or(Value::Null);
    let thinking_enabled = payload
        .get("thinking_enabled")
        .cloned()
        .unwrap_or(Value::Null);

    match kind.as_str() {
        "gateway_outage" => {
            let status = as_i64(payload.get("status_code")).unwrap_or(0);
            json!({
                "action": if tool_call_happened { "break" } else { "reraise" },
                "context": "gateway-outage",
                "source": "llm-stream",
                "phase_kwargs": {
                    "detail": format!(
                        "⛔ 后端网关故障持续未恢复——模型保持 {model}，未自动切换。可稍后重试，或中断后手动切换模型。"
                    ),
                    "detailKey": "stream.phase.gatewayOutageFinal",
                    "detailArgs": {"model": model, "status": status},
                },
                "round_result": if tool_call_happened {
                    json!({
                        "assistant_msg": {"role": "assistant", "content": ""},
                        "finish_reason": "error",
                        "usage": Value::Null,
                        "model": model,
                        "preset": preset,
                        "thinking_enabled": thinking_enabled,
                        "_loop_action": "break",
                        "_loop_exit_reason": format!("gateway_outage_round_{round_num}"),
                    })
                } else {
                    Value::Null
                },
            })
        }
        "local_prepare" => {
            let is_subscription_cred = truthy(payload.get("is_subscription_cred"));
            if is_subscription_cred {
                json!({"action": "rotate"})
            } else {
                json!({
                    "action": "reraise",
                    "context": "request-prepare",
                    "source": "llm-stream",
                })
            }
        }
        "request_payload" => json!({
            "action": if tool_call_happened { "break" } else { "reraise" },
            "context": "request-rejected",
            "source": "llm-stream",
            "round_result": if tool_call_happened {
                json!({
                    "assistant_msg": {"role": "assistant", "content": ""},
                    "finish_reason": "error",
                    "usage": Value::Null,
                    "model": model,
                    "preset": preset,
                    "thinking_enabled": thinking_enabled,
                    "_loop_action": "break",
                    "_loop_exit_reason": format!("request_rejected_round_{round_num}"),
                })
            } else {
                Value::Null
            },
        }),
        "content_filter_provider" => json!({
            "action": "break",
            "round_result": {
                "assistant_msg": {"role": "assistant", "content": ""},
                "finish_reason": "content_filter",
                "usage": Value::Null,
                "model": model,
                "preset": preset,
                "thinking_enabled": thinking_enabled,
                "_loop_action": "break",
                "_loop_exit_reason": format!("content_filter_provider_round_{round_num}"),
            },
        }),
        "invalid_image" => {
            let spec = llm_fallback::build_invalid_image_envelope_spec(
                &s(payload.get("error_str")),
                &model,
                round_num,
            );
            json!({
                "action": "break",
                "envelope_spec": spec,
                "round_result": {
                    "assistant_msg": {"role": "assistant", "content": ""},
                    "finish_reason": "error",
                    "usage": Value::Null,
                    "model": model,
                    "preset": preset,
                    "thinking_enabled": thinking_enabled,
                    "_loop_action": "break",
                    "_loop_exit_reason": format!("invalid_image_round_{round_num}"),
                },
            })
        }
        _ => json!({"action": "none"}),
    }
}

pub fn finalize_failed_fallback_envelope(payload: &Value) -> Value {
    let mut envelope = payload
        .get("envelope")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let ctx = llm_fallback::build_failed_fallback_context(
        &s(payload.get("original_model")),
        &s(payload.get("fallback_model")),
        as_i64(payload.get("round_num")).unwrap_or(0),
        truthy(payload.get("has_blocked_error")),
        payload.get("blocked_error_str").and_then(Value::as_str),
        payload.get("blocked_error_stage").and_then(Value::as_str),
        truthy(payload.get("primary_permission_refused")),
    );

    if truthy(payload.get("primary_permission_refused")) {
        let fb_env = payload.get("fallback_envelope").unwrap_or(&Value::Null);
        let err_str = s(payload.get("error_str"));
        let fb_detail = {
            let d = s(fb_env.get("detail"));
            if d.is_empty() {
                err_str
            } else {
                d
            }
        };
        let fb_kind = {
            let k = s(fb_env.get("kind"));
            if k.is_empty() {
                "generic".to_string()
            } else {
                k
            }
        };
        envelope.insert(
            "fallbackDetail".to_string(),
            Value::String(truncate_chars(&fb_detail, 300)),
        );
        envelope.insert("fallbackFailureKind".to_string(), Value::String(fb_kind));
    }

    if let Some(updates) = ctx.get("envelopeUpdates").and_then(Value::as_object) {
        for (k, v) in updates {
            envelope.insert(k.clone(), v.clone());
        }
    }

    if let Some(extra_attrs) = payload.get("error_attrs").and_then(Value::as_object) {
        for field in [
            "attempts",
            "limit",
            "credential_delivery_anomaly_attempts",
            "credential_delivery_anomaly_limit",
        ] {
            if let Some(val) = extra_attrs.get(field).filter(|v| !v.is_null()) {
                envelope.insert(field.to_string(), val.clone());
            }
        }
    }

    let preset = payload.get("preset").cloned().unwrap_or(Value::Null);
    let thinking_enabled = payload
        .get("thinking_enabled")
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "context": ctx.get("context").cloned().unwrap_or(Value::Null),
        "envelope_model": ctx.get("envelopeModel").cloned().unwrap_or(Value::Null),
        "envelope": Value::Object(envelope),
        "round_result": {
            "assistant_msg": {"role": "assistant", "content": ""},
            "finish_reason": "error",
            "usage": Value::Null,
            "model": ctx.get("resultModel").cloned().unwrap_or(Value::Null),
            "preset": preset,
            "thinking_enabled": thinking_enabled,
            "_loop_action": "break",
            "_loop_exit_reason": ctx.get("loopExitReason").cloned().unwrap_or(Value::Null),
        },
    })
}

// ── 6. llm_fallback/_recovery.py + _call.py + _configured.py + _pool.py ─────

pub fn plan_same_request_rebuild_args(payload: &Value) -> Value {
    let body = payload.get("body").unwrap_or(&Value::Null);
    let model = s(payload.get("model"));
    let task_config = payload.get("task_config").unwrap_or(&Value::Null);

    let same_model = body.get("model").and_then(Value::as_str) == Some(model.as_str());
    let inference_profile = if same_model {
        body.get("_route_inference_profile")
            .or_else(|| body.get("_inference_profile"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let max_tokens = task_config
        .get("maxTokens")
        .cloned()
        .unwrap_or_else(|| json!(128000));
    let defer_reasoning = truthy(body.get("_reasoning_pending")) || !same_model;
    let temperature = body
        .get("temperature")
        .cloned()
        .unwrap_or_else(|| json!(1.0));
    let thinking_depth = body
        .get("effort")
        .filter(|v| truthy(Some(v)))
        .or_else(|| task_config.get("thinkingDepth"))
        .cloned()
        .unwrap_or(Value::Null);

    json!({
        "same_model": same_model,
        "reasoning_intent": body.get("_reasoning_intent").cloned().unwrap_or(Value::Null),
        "max_tokens": max_tokens,
        "inference_profile": inference_profile,
        "defer_reasoning": defer_reasoning,
        "temperature": temperature,
        "thinking_depth": thinking_depth,
        "response_format": body.get("response_format").cloned().unwrap_or(Value::Null),
    })
}

pub fn plan_reactive_compact_step(payload: &Value) -> Value {
    let attempts = as_i64(payload.get("attempts")).unwrap_or(0);
    let max_retries = as_i64(payload.get("max_retries")).unwrap_or(2);
    let round_num = as_i64(payload.get("round_num")).unwrap_or(0);

    if attempts >= max_retries {
        return json!({
            "allowed": false,
            "attempts": attempts,
            "max_retries": max_retries,
        });
    }
    let next_attempt = attempts + 1;
    json!({
        "allowed": true,
        "next_attempt": next_attempt,
        "tag": format!("R{}-REACTIVE", round_num + 1),
        "refused_tag": format!("R{}-REACTIVE-REFUSED", round_num + 1),
        "phase_kwargs": {
            "detail": format!(
                "⚡ 上下文超长，已自动压缩 (reactive compact {next_attempt}/{max_retries})…"
            ),
            "detailKey": "stream.phase.reactiveCompact",
            "detailArgs": {"attempt": next_attempt, "max": max_retries},
        },
    })
}

pub fn build_round_result(payload: &Value) -> Value {
    json!({
        "assistant_msg": payload.get("assistant_msg").cloned().unwrap_or_else(|| json!({"role": "assistant", "content": ""})),
        "finish_reason": payload.get("finish_reason").cloned().unwrap_or(Value::Null),
        "usage": payload.get("usage").cloned().unwrap_or(Value::Null),
        "model": payload.get("model").cloned().unwrap_or(Value::Null),
        "preset": payload.get("preset").cloned().unwrap_or(Value::Null),
        "thinking_enabled": payload.get("thinking_enabled").cloned().unwrap_or(Value::Null),
        "_loop_action": payload.get("_loop_action").cloned().unwrap_or(Value::Null),
        "_loop_exit_reason": payload.get("_loop_exit_reason").cloned().unwrap_or(Value::Null),
    })
}

pub fn plan_primary_failure_route(payload: &Value) -> Value {
    let model = s(payload.get("model"));
    let fallback_model = s(payload.get("fallback_model"));
    let fallback_disabled = truthy(payload.get("fallback_disabled"));
    let is_model_refusal = truthy(payload.get("is_model_refusal"));
    let tool_call_happened = truthy(payload.get("tool_call_happened"));
    let round_num = as_i64(payload.get("round_num")).unwrap_or(0);

    let no_fallback_context = if fallback_disabled {
        "fallback-disabled"
    } else {
        "no-fallback"
    };
    let no_configured_fallback = fallback_model.is_empty() || model == fallback_model;

    if is_model_refusal && no_configured_fallback {
        let note =
            pipeline_ops::build_refusal_fallback_note(fallback_disabled, &fallback_model, &model);
        return json!({
            "route": "settle_refusal",
            "refusal_note": note,
        });
    }

    if no_configured_fallback {
        let error_context = if fallback_model.is_empty() {
            no_fallback_context
        } else {
            "on-fallback-model"
        };
        return json!({
            "route": "no_configured_fallback",
            "try_pool_rescue": !fallback_disabled,
            "error_context": error_context,
            "break_if_tool_calls": tool_call_happened,
            "loop_exit_reason": format!("opus_error_with_tool_calls_round_{round_num}"),
        });
    }

    json!({
        "route": "configured_fallback",
        "fallback_model": fallback_model,
    })
}

pub fn plan_configured_fallback_transition(payload: &Value) -> Value {
    let original_model = s(payload.get("original_model"));
    let fallback_model = s(payload.get("fallback_model"));
    let is_route_missing = truthy(payload.get("is_route_missing"));
    let is_model_refusal = truthy(payload.get("is_model_refusal"));
    let fb_envelope = payload.get("fb_envelope").unwrap_or(&Value::Null);
    let err_str = s(payload.get("err_str"));
    let round_num = as_i64(payload.get("round_num")).unwrap_or(0);

    let fb_kind = if is_route_missing {
        "upstream_error".to_string()
    } else {
        let k = s(fb_envelope.get("kind"));
        if k.is_empty() {
            "generic".to_string()
        } else {
            k
        }
    };
    let detail = {
        let d = s(fb_envelope.get("detail"));
        if d.is_empty() {
            err_str
        } else {
            d
        }
    };
    let fb_reason = wave3_ops::build_fallback_reason(&fb_kind, &detail);
    let detail_key = if is_model_refusal {
        Some("stream.phase.refusalFallback")
    } else {
        None
    };
    let detail_args = if is_model_refusal {
        Some(json!({"model": original_model, "fallback": fallback_model}))
    } else {
        None
    };
    let switch_plan = llm_fallback::build_model_switch_plan(
        &original_model,
        &fallback_model,
        &fb_kind,
        &fb_reason,
        detail_key,
        detail_args.as_ref(),
        "fallback",
    );
    let primary_refusal_note = if is_model_refusal {
        format!("{original_model} declined first.")
    } else {
        format!("It was the fallback after {original_model} failed ({fb_kind}).")
    };

    json!({
        "fb_kind": fb_kind,
        "fb_reason": fb_reason,
        "reason_short": truncate_chars(&fb_reason, 200),
        "record_refused_history": fb_kind == "content_filter",
        "tag": format!("R{}-FALLBACK", round_num + 1),
        "refused_tag": format!("R{}-FALLBACK-REFUSED", round_num + 1),
        "primary_refusal_note": primary_refusal_note,
        "switch_plan": switch_plan,
    })
}

pub fn plan_configured_fallback_error(payload: &Value) -> Value {
    let original_model = s(payload.get("original_model"));
    let is_protocol_unrepresentable = truthy(payload.get("is_protocol_unrepresentable"));
    let is_model_refusal = truthy(payload.get("is_model_refusal"));
    let fallback_disabled = truthy(payload.get("fallback_disabled"));
    let is_gateway_error = truthy(payload.get("is_gateway_error"));
    let is_local_prepare_non_cred = truthy(payload.get("is_local_prepare_non_cred"));
    let is_request_payload_error = truthy(payload.get("is_request_payload_error"));

    if is_protocol_unrepresentable {
        return json!({"action": "settle_protocol_unrepresentable"});
    }
    if is_model_refusal {
        return json!({
            "action": "settle_refusal",
            "fallback_note": format!("The fallback after {original_model} failed also declined."),
        });
    }
    let allow_pool_rescue = !fallback_disabled
        && !is_gateway_error
        && !is_local_prepare_non_cred
        && !is_request_payload_error;
    json!({
        "action": if allow_pool_rescue { "try_pool_rescue" } else { "settle_both_failed" },
        "allow_pool_rescue": allow_pool_rescue,
    })
}

pub fn plan_pool_rescue_launch(payload: &Value) -> Value {
    let original_model = s(payload.get("original_model"));
    let is_route_missing = truthy(payload.get("is_route_missing"));
    let rk_env = payload.get("rk_envelope");
    let cause_str = s(payload.get("cause_str"));
    let round_num = as_i64(payload.get("round_num")).unwrap_or(0);

    let (rk_kind, rk_detail) = if let Some(env) = rk_env.filter(|v| v.is_object()) {
        let kind = if is_route_missing {
            "upstream_error".to_string()
        } else {
            let k = s(env.get("kind"));
            if k.is_empty() {
                "generic".to_string()
            } else {
                k
            }
        };
        let detail = {
            let d = s(env.get("detail"));
            if d.is_empty() {
                cause_str.trim().to_string()
            } else {
                d.trim().to_string()
            }
        };
        (kind, detail)
    } else {
        ("generic".to_string(), truncate_chars(&cause_str, 200))
    };

    json!({
        "rk_kind": rk_kind,
        "rk_detail": rk_detail,
        "tag": format!("R{}-RESCUE", round_num + 1),
        "refused_tag": format!("R{}-RESCUE-REFUSED", round_num + 1),
        "phase_detail": format!(
            "⚠️ {original_model} 及其回退模型均不可用（{rk_kind}）— 正在尝试池中其它可用模型…"
        ),
        "exception_refusal_note": format!("The rescue after {original_model} failed also declined."),
        "stream_refusal_note": format!(
            "The rescue model after {original_model} failed ({rk_kind}) also declined."
        ),
    })
}

pub fn settle_pool_rescue_result(payload: &Value) -> Value {
    let usage = payload.get("usage").unwrap_or(&Value::Null);
    let dispatch = usage.get("_dispatch").unwrap_or(&Value::Null);
    let body_model = s(payload.get("body_model"));
    let original_model = s(payload.get("original_model"));

    let rescue_model = [
        s(dispatch.get("logical_model")),
        s(dispatch.get("model")),
        body_model.clone(),
        original_model.clone(),
    ]
    .into_iter()
    .find(|m| !m.is_empty())
    .unwrap_or_default();

    let rescue_from_model = if !body_model.is_empty() {
        body_model
    } else {
        original_model.clone()
    };

    let stamps_plan = wave3_ops::build_pool_rescue_stamps(
        &s(payload.get("existing_from")),
        &original_model,
        &rescue_model,
        &rescue_from_model,
        &s(payload.get("rk_kind")),
        &s(payload.get("rk_detail")),
    );

    json!({
        "rescue_model": rescue_model,
        "rescue_from_model": rescue_from_model,
        "stamps_plan": stamps_plan,
    })
}

// ── RPC entry points ────────────────────────────────────────────────────────

pub fn rpc_plan_program_continuation(payload: &Value) -> RpcResult<Value> {
    Ok(plan_program_continuation(payload))
}
pub fn rpc_plan_prose_continuation(payload: &Value) -> RpcResult<Value> {
    Ok(plan_prose_continuation(payload))
}
pub fn rpc_plan_direct_stream_exit(payload: &Value) -> RpcResult<Value> {
    Ok(plan_direct_stream_exit(payload))
}
pub fn rpc_plan_abnormal_terminal_recovery(payload: &Value) -> RpcResult<Value> {
    Ok(plan_abnormal_terminal_recovery(payload))
}
pub fn rpc_plan_output_limit_recovery(payload: &Value) -> RpcResult<Value> {
    Ok(plan_output_limit_recovery(payload))
}
pub fn rpc_plan_empty_abnormal_recovery(payload: &Value) -> RpcResult<Value> {
    Ok(plan_empty_abnormal_recovery(payload))
}
pub fn rpc_extract_steer_authors_to_verify(payload: &Value) -> RpcResult<Value> {
    Ok(extract_steer_authors_to_verify(payload))
}
pub fn rpc_evaluate_silence_turn_eligibility(payload: &Value) -> RpcResult<Value> {
    Ok(evaluate_silence_turn_eligibility(payload))
}
pub fn rpc_plan_terminal_silence_control(payload: &Value) -> RpcResult<Value> {
    Ok(plan_terminal_silence_control(payload))
}
pub fn rpc_evaluate_closed_stream_state(payload: &Value) -> RpcResult<Value> {
    Ok(evaluate_closed_stream_state(payload))
}
pub fn rpc_validate_recovery_decision(payload: &Value) -> RpcResult<Value> {
    validate_recovery_decision(payload)
}
pub fn rpc_plan_primary_error_settlement(payload: &Value) -> RpcResult<Value> {
    Ok(plan_primary_error_settlement(payload))
}
pub fn rpc_finalize_failed_fallback_envelope(payload: &Value) -> RpcResult<Value> {
    Ok(finalize_failed_fallback_envelope(payload))
}
pub fn rpc_plan_same_request_rebuild_args(payload: &Value) -> RpcResult<Value> {
    Ok(plan_same_request_rebuild_args(payload))
}
pub fn rpc_plan_reactive_compact_step(payload: &Value) -> RpcResult<Value> {
    Ok(plan_reactive_compact_step(payload))
}
pub fn rpc_build_round_result(payload: &Value) -> RpcResult<Value> {
    Ok(build_round_result(payload))
}
pub fn rpc_plan_primary_failure_route(payload: &Value) -> RpcResult<Value> {
    Ok(plan_primary_failure_route(payload))
}
pub fn rpc_plan_configured_fallback_transition(payload: &Value) -> RpcResult<Value> {
    Ok(plan_configured_fallback_transition(payload))
}
pub fn rpc_plan_configured_fallback_error(payload: &Value) -> RpcResult<Value> {
    Ok(plan_configured_fallback_error(payload))
}
pub fn rpc_plan_pool_rescue_launch(payload: &Value) -> RpcResult<Value> {
    Ok(plan_pool_rescue_launch(payload))
}
pub fn rpc_settle_pool_rescue_result(payload: &Value) -> RpcResult<Value> {
    Ok(settle_pool_rescue_result(payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_analyse_and_terminal_recovery_ops() {
        let prog = plan_program_continuation(&json!({
            "allowed": true,
            "round_num": 2,
            "assistant_msg": {"content": "working", "reasoning_content": "think"},
        }));
        assert_eq!(prog["action"], "program_continue");
        assert_eq!(prog["replay_message"]["reasoning_content"], "think");

        let prose = plan_prose_continuation(&json!({
            "kind": "commentary",
            "count": 2,
            "limit": 2,
            "round_num": 4,
        }));
        assert_eq!(prose["action"], "break");
        assert_eq!(
            prose["result_updates"]["loop_exit_reason"],
            "commentary_continuation_exhausted_round_4"
        );

        let term = plan_abnormal_terminal_recovery(&json!({
            "kind": "empty_stop",
            "silence_refused": true,
            "task": {"_abnormal_terminal_recovery_count": 0},
            "result": {"premature_retry_count": 0},
            "round_num": 1,
            "model": "m1",
        }));
        assert_eq!(term["action"], "continue");
        assert!(term["injection_text"]
            .as_str()
            .unwrap()
            .contains("[SILENT]"));

        let out_lim = plan_output_limit_recovery(&json!({
            "assistant_msg": {"content": ""},
            "attempts": 2,
            "round_num": 3,
            "model": "m1",
            "result": {},
        }));
        assert_eq!(out_lim["action"], "break_exhausted");
        assert_eq!(out_lim["envelope"]["kind"], "abnormal_stop");
    }

    #[test]
    fn transport_silence_and_decision_validation_ops() {
        let empty = plan_empty_abnormal_recovery(&json!({
            "usage": {"_dispatch": {"key": "k1", "model": "m1"}},
            "round_thinking_len": 2000,
            "round_content": "",
            "stream_elapsed_ms": 1500.0,
            "stream_anomaly": false,
            "semantic_progress_timeout": false,
            "is_zero_byte": false,
            "phase_retry_count": 0,
            "no_actionable_streak": 0,
            "model": "m1",
            "round_num": 1,
            "trace_id": "t1",
            "route_id": "r1",
            "route_mode": "direct",
            "failure_stage": "stream",
        }));
        assert_eq!(empty["matched"], true);
        assert_eq!(empty["action"], "continue");
        assert_eq!(empty["force_rotate_pair"], json!(["k1", "m1"]));
        assert!(empty["phase_fields"].is_object());

        let authors = extract_steer_authors_to_verify(&json!({
            "pending": [{"injectionId": "channel-owner-1", "steerAuthor": null}],
        }));
        assert_eq!(authors["definitely_human"], true);

        let closed = evaluate_closed_stream_state(&json!({
            "state": "unknown",
            "round_num": 2,
            "retry_count": 1,
            "model": "m1",
            "has_error": false,
        }));
        assert_eq!(closed["terminal"], true);
        assert_eq!(closed["decision"]["last_finish_reason"], "error");
        assert_eq!(closed["envelope"]["kind"], "internal");

        let err = validate_recovery_decision(&json!({
            "action": "break",
            "loop_exit_reason": null,
            "premature_retry_count": 0,
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert!(err.message.contains("require loop_exit_reason"));
    }

    #[test]
    fn llm_fallback_ops() {
        let settle = plan_primary_error_settlement(&json!({
            "kind": "gateway_outage",
            "model": "claude",
            "status_code": 503,
            "tool_call_happened": true,
            "round_num": 2,
        }));
        assert_eq!(settle["action"], "break");
        assert_eq!(
            settle["round_result"]["_loop_exit_reason"],
            "gateway_outage_round_2"
        );

        let route = plan_primary_failure_route(&json!({
            "model": "m1",
            "fallback_model": "",
            "fallback_disabled": false,
            "is_model_refusal": false,
            "tool_call_happened": true,
            "round_num": 1,
        }));
        assert_eq!(route["route"], "no_configured_fallback");
        assert_eq!(route["try_pool_rescue"], true);
        assert_eq!(route["error_context"], "no-fallback");

        let trans = plan_configured_fallback_transition(&json!({
            "original_model": "m1",
            "fallback_model": "m2",
            "is_model_refusal": true,
            "fb_envelope": {"kind": "content_filter", "detail": "refused"},
            "round_num": 0,
        }));
        assert_eq!(trans["record_refused_history"], true);
        assert_eq!(trans["switch_plan"]["eventKwargs"]["fallbackModel"], "m2");

        let rescue = settle_pool_rescue_result(&json!({
            "usage": {"_dispatch": {"logical_model": "m3"}},
            "body_model": "m1",
            "original_model": "m1",
            "rk_kind": "rate_limit",
            "rk_detail": "429",
        }));
        assert_eq!(rescue["rescue_model"], "m3");
        assert_eq!(rescue["stamps_plan"]["stamps"]["_fallback_model"], "m3");
    }
}
