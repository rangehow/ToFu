//! Wave 2 pure-Rust domain operations across `commit_round`, `stream_handler`,
//! `conv_message_builder`, `tool_display`, `llm_fallback`, `executor`, and `segments`.

use serde_json::{json, Map, Value};
use std::collections::HashSet;

use crate::error::RpcError;
use crate::stream_handler::zero_byte_backoff_base;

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
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(st)) => !st.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn is_strict_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

// ── commit_round/_commit.py ─────────────────────────────────────────────────

pub fn task_round_has_opaque_writer(tool_rounds: &[Value]) -> bool {
    const KNOWN_NON_OPAQUE: &[&str] = &[
        "list_dir",
        "read_files",
        "search_files",
        "grep_search",
        "find_files",
        "web_search",
        "fetch_url",
        "inspect_image",
        "inspect_video",
        "write_file",
        "edit_file",
        "apply_diff",
        "apply_diffs",
        "insert_content",
        "insert_contents",
        "run_command",
    ];
    for rec in tool_rounds {
        let Some(obj) = rec.as_object() else {
            continue;
        };
        let tool_name = {
            let a = s(obj.get("toolName"));
            if a.is_empty() {
                s(obj.get("tool_name"))
            } else {
                a
            }
        };
        if tool_name.is_empty() || KNOWN_NON_OPAQUE.contains(&tool_name.as_str()) {
            continue;
        }
        return true;
    }
    false
}

pub fn extract_turn_mod_summary(mods: &[Value], task_id: &str) -> Value {
    let mut tool_names = Vec::new();
    let mut rel_paths = Vec::new();
    for m in mods {
        if m.get("taskId").and_then(Value::as_str) != Some(task_id) {
            continue;
        }
        let t = s(m.get("type"));
        if !t.is_empty() {
            tool_names.push(Value::String(t));
        }
        let p = s(m.get("path"));
        if !p.is_empty() {
            rel_paths.push(Value::String(p));
        }
    }
    json!({"tool_names": tool_names, "rel_paths": rel_paths})
}

pub fn filter_fh_changes(
    fh_changes: &[Value],
    tracked_index: &Map<String, Value>,
    own_task_id: &str,
    round_has_opaque_writer: bool,
) -> Value {
    let mut filtered = Vec::new();
    let mut dropped = 0usize;
    let mut dropped_drift = 0usize;
    for entry in fh_changes {
        let path = s(entry.get("path"));
        let writer = tracked_index
            .get(&path)
            .and_then(|v| v.get("last_writer_task_id"))
            .map(|v| s(Some(v)))
            .unwrap_or_default();
        if !writer.is_empty() && writer != own_task_id {
            dropped += 1;
        } else if writer.is_empty() && !round_has_opaque_writer {
            dropped_drift += 1;
        } else {
            filtered.push(entry.clone());
        }
    }
    json!({
        "filtered": filtered,
        "dropped": dropped,
        "dropped_drift": dropped_drift,
    })
}

pub fn merge_fh_additions(existing: &[Value], fh_changes: &[Value], fh_root: &str) -> Value {
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut merged = existing.to_vec();
    for f in existing {
        let src_ok = match f.get("source") {
            None | Some(Value::Null) => true,
            Some(Value::String(st)) => st == "local",
            _ => false,
        };
        let root_path = s(f.get("rootPath"));
        let is_host = src_ok && !root_path.starts_with("remote:");
        if !is_host {
            continue;
        }
        let p = s(f.get("path"));
        let r = s(f.get("root"));
        seen.insert((r, p.clone()));
        seen.insert((String::new(), p));
    }
    let mut added = Vec::new();
    for entry in fh_changes {
        let p = s(entry.get("path"));
        if seen.contains(&(fh_root.to_string(), p.clone()))
            || seen.contains(&(String::new(), p.clone()))
        {
            continue;
        }
        let mut item = Map::new();
        item.insert("path".to_string(), Value::String(p.clone()));
        item.insert(
            "action".to_string(),
            entry.get("action").cloned().unwrap_or(Value::Null),
        );
        if !fh_root.is_empty() {
            item.insert("root".to_string(), Value::String(fh_root.to_string()));
        }
        let val = Value::Object(item);
        merged.push(val.clone());
        added.push(val);
        seen.insert((fh_root.to_string(), p.clone()));
        seen.insert((String::new(), p));
    }
    json!({"merged": merged, "added": added})
}

pub fn build_lane_sync_advisories(saved: &[Value]) -> Value {
    let mut out = Vec::new();
    for entry in saved {
        let sync = entry.get("sync").unwrap_or(&Value::Null);
        if sync.get("status").and_then(Value::as_str) != Some("conflict") {
            continue;
        }
        let paths_vec: Vec<String> = sync
            .get("paths")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
            .unwrap_or_default();
        let joined = paths_vec.join(", ");
        let paths = if joined.is_empty() {
            "the lane checkout"
        } else {
            joined.as_str()
        };
        let key = format!(
            "lane-sync:{}:{}",
            s(entry.get("checkout")),
            s(sync.get("tip"))
        );
        let msg = format!(
            "[Trunk sync] The shared checkout moved and conflicts with your lane at: {paths}.\n\
             Merge the shared checkout's branch into your lane, resolve, and commit before \
             continuing. The merge queue verifies the final result."
        );
        out.push(json!({"key": key, "message": msg}));
    }
    Value::Array(out)
}

// ── stream_handler/{_analyse,_response_recovery,_tool_recovery,_transport_recovery}.py

pub fn is_zero_byte_stream(
    round_content: &str,
    round_thinking: &str,
    stream_anomaly: bool,
    empty_stop: bool,
    chunks_received: Option<i64>,
    stream_elapsed_ms: f64,
) -> bool {
    if !round_content.trim().is_empty() || !stream_anomaly {
        return false;
    }
    match chunks_received {
        Some(chunks) => {
            round_thinking.trim().is_empty()
                && (chunks == 0 || (empty_stop && chunks <= 5 && stream_elapsed_ms < 60_000.0))
        }
        None => round_thinking.chars().count() < 100 && stream_elapsed_ms < 60_000.0,
    }
}

pub fn build_continuation_prompt(kind: &str, error_text: &str) -> String {
    match kind {
        "intermediate_response" => "[SYSTEM: INTERMEDIATE RESPONSE]\n\
             Your response was marked commentary, an intermediate progress update. \
             Continue the current authorized task using the preserved context. \
             When finished, provide the final answer. If essential user input or \
             authorization is required, state the specific blocker in the final \
             answer or use the available human-input tool. Do not repeat this update."
            .to_string(),
        "output_contract" => format!(
            "[SYSTEM: RESULT CONTRACT]\n\
             Your final answer does not satisfy the delegated result contract: {error_text}\n\
             Reply with ONLY the corrected JSON object that validates against the JSON \
             Schema in your Result contract section: no prose, no code fence."
        ),
        _ => String::new(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn plan_response_artifact_recovery(
    empty_stop: bool,
    is_zero_byte: bool,
    is_canned_greeting: bool,
    is_gateway_limit: bool,
    round_content: &str,
    round_thinking_len: usize,
    phase_retry_count: i64,
    empty_stop_max: i64,
    canned_greeting_max: i64,
    gateway_limit_max: i64,
    round_num: i64,
    model: &str,
    trace_id: &str,
    rand_unit: f64,
) -> Value {
    let round2 = |x: f64| (x * 100.0).round() / 100.0;
    let is_empty_stop = empty_stop && round_content.trim().is_empty() && !is_zero_byte;
    if is_empty_stop && phase_retry_count < empty_stop_max {
        let next = phase_retry_count + 1;
        let backoff = 0.5 + rand_unit * 0.5;
        return json!({
            "decision": "retry_empty_stop",
            "next_retry_count": next,
            "backoff_s": backoff,
            "phase_fields": {
                "attempt": next,
                "max": empty_stop_max,
                "bucket": "empty_stop",
                "backoff_s": round2(backoff),
                "detail": format!(
                    "⚠️ 模型空回复（{round_thinking_len}字符思考但无正文），重试中 ({next}/{empty_stop_max})…"
                ),
            },
        });
    }
    let clear_streak = !round_content.trim().is_empty() && !is_canned_greeting;
    if is_canned_greeting && phase_retry_count < canned_greeting_max {
        let next = phase_retry_count + 1;
        let backoff = 1.0 + rand_unit;
        let clen = round_content.chars().count();
        return json!({
            "decision": "retry_canned_greeting",
            "clear_streak": clear_streak,
            "next_retry_count": next,
            "backoff_s": backoff,
            "phase_fields": {
                "attempt": next,
                "max": canned_greeting_max,
                "bucket": "canned_greeting",
                "backoff_s": round2(backoff),
                "detail": format!(
                    "⚠️ 上游返回了与任务无关的模板问候（{clen}字符），重试中 ({next}/{canned_greeting_max})…"
                ),
            },
        });
    }
    if is_canned_greeting {
        return json!({
            "decision": "accept_canned_greeting",
            "clear_streak": clear_streak,
        });
    }
    if is_gateway_limit && phase_retry_count < gateway_limit_max {
        let next = phase_retry_count + 1;
        let backoff = 1.0 + rand_unit;
        return json!({
            "decision": "retry_gateway_limit",
            "clear_streak": clear_streak,
            "next_retry_count": next,
            "backoff_s": backoff,
            "phase_fields": {
                "attempt": next,
                "max": gateway_limit_max,
                "bucket": "gateway_limit",
                "backoff_s": round2(backoff),
                "detail": format!(
                    "⚠️ 网关返回了限流提示而非模型回复，正在切换密钥重试 ({next}/{gateway_limit_max})…"
                ),
            },
        });
    }
    if is_gateway_limit {
        let preview = truncate_chars(round_content, 80);
        return json!({
            "decision": "fail_gateway_limit",
            "clear_streak": clear_streak,
            "loop_exit_reason": format!("gateway_limit_retries_exhausted_round_{round_num}"),
            "envelope": {
                "kind": "premature_close",
                "detail": format!(
                    "Gateway returned a rate-limit notice as a normal stop completion and the \
                     retry budget was exhausted ({phase_retry_count}/{gateway_limit_max}). \
                     content='{preview}' M-TraceId={trace_id}"
                ),
                "model": model,
                "context": format!("round-{round_num}"),
                "source": "llm-stream",
                "raw": format!(
                    "bucket=gateway_limit attempts={phase_retry_count}/{gateway_limit_max} M-TraceId={trace_id}"
                ),
            },
        });
    }
    json!({"decision": "none", "clear_streak": clear_streak})
}

#[allow(clippy::too_many_arguments)]
pub fn plan_missing_tool_payload_recovery(
    last_finish_reason: &str,
    void_cause: &str,
    phase_retry_count: i64,
    max_retries: i64,
    round_num: i64,
    model: &str,
    trace_id: &str,
    backoff_override: Option<f64>,
) -> Value {
    if last_finish_reason != "tool_calls" && last_finish_reason != "tool_use" {
        return json!({"decision": "none"});
    }
    let cause = if void_cause.is_empty() {
        "unknown"
    } else {
        void_cause
    };
    if phase_retry_count < max_retries {
        let next = phase_retry_count + 1;
        let backoff = backoff_override.unwrap_or_else(|| zero_byte_backoff_base(next));
        let round2 = (backoff * 100.0).round() / 100.0;
        return json!({
            "decision": "retry",
            "next_retry_count": next,
            "backoff_s": backoff,
            "void_cause": cause,
            "phase_fields": {
                "attempt": next,
                "max": max_retries,
                "bucket": "tool_calls_no_payload",
                "backoff_s": round2,
                "detail": format!(
                    "⚠️ 网关声明了工具调用但载荷未送达，退避 {backoff:.1}s 后重试 ({next}/{max_retries})…"
                ),
            },
        });
    }
    json!({
        "decision": "exhausted",
        "void_cause": cause,
        "loop_exit_reason": format!("tool_calls_no_payload_retries_exhausted_round_{round_num}"),
        "envelope": {
            "kind": "premature_close",
            "detail": format!(
                "Gateway repeatedly reported finish_reason={last_finish_reason} without delivering \
                 any tool_call payload (cause={cause}); retries exhausted ({phase_retry_count}/{max_retries}). \
                 M-TraceId={trace_id}"
            ),
            "model": model,
            "context": format!("round-{round_num}"),
            "source": "llm-stream",
            "raw": format!(
                "bucket=tool_calls_no_payload cause={cause} attempts={phase_retry_count}/{max_retries} M-TraceId={trace_id}"
            ),
        },
    })
}

#[allow(clippy::too_many_arguments)]
pub fn plan_incomplete_tool_stream_recovery(
    malformed: bool,
    has_bad_tcs: bool,
    bad_names: &[String],
    phase_retry_count: i64,
    max_retries: i64,
    round_num: i64,
    model: &str,
    trace_id: &str,
    backoff_override: Option<f64>,
) -> Value {
    let issue = if malformed {
        "malformed provider frame"
    } else if has_bad_tcs {
        "truncated tool arguments"
    } else {
        "missing provider completion"
    };
    let bucket = if malformed {
        "malformed_tool_stream"
    } else if has_bad_tcs {
        "truncated_tool_args"
    } else {
        "incomplete_tool_stream"
    };
    let names_repr = format!(
        "[{}]",
        bad_names
            .iter()
            .map(|n| format!("'{n}'"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    if phase_retry_count < max_retries {
        let next = phase_retry_count + 1;
        let backoff = backoff_override.unwrap_or_else(|| zero_byte_backoff_base(next));
        let round2 = (backoff * 100.0).round() / 100.0;
        return json!({
            "decision": "retry",
            "issue": issue,
            "bucket": bucket,
            "next_retry_count": next,
            "backoff_s": backoff,
            "phase_fields": {
                "attempt": next,
                "max": max_retries,
                "bucket": bucket,
                "backoff_s": round2,
                "detail": format!(
                    "⚠️ 上游工具数据流不完整（{} 个调用），退避 {backoff:.1}s 后重试 ({next}/{max_retries})…",
                    bad_names.len()
                ),
            },
        });
    }
    json!({
        "decision": "exhausted",
        "issue": issue,
        "bucket": bucket,
        "loop_exit_reason": format!("truncated_tool_args_retries_exhausted_round_{round_num}"),
        "envelope": {
            "kind": "premature_close",
            "detail": format!(
                "Provider tool stream repeatedly arrived incomplete ({issue}; calls={names_repr}); \
                 retries exhausted ({phase_retry_count}/{max_retries}). M-TraceId={trace_id}"
            ),
            "model": model,
            "context": format!("round-{round_num}"),
            "source": "llm-stream",
            "raw": format!(
                "bucket=untrustworthy_tool_stream issue={issue} bad_calls={names_repr} \
                 attempts={phase_retry_count}/{max_retries} M-TraceId={trace_id}"
            ),
        },
    })
}

#[allow(clippy::too_many_arguments)]
pub fn plan_stream_anomaly_recovery(
    round_content: &str,
    phase_retry_count: i64,
    max_retries: i64,
    round_num: i64,
    model: &str,
    trace_id: &str,
    empty_stop: bool,
    backoff_override: Option<f64>,
) -> Value {
    let clen = round_content.chars().count();
    if !round_content.trim().is_empty() {
        if phase_retry_count < max_retries {
            let next = phase_retry_count + 1;
            let backoff = backoff_override.unwrap_or_else(|| zero_byte_backoff_base(next));
            let round2 = (backoff * 100.0).round() / 100.0;
            return json!({
                "decision": "retry_partial",
                "next_retry_count": next,
                "backoff_s": backoff,
                "phase_fields": {
                    "attempt": next,
                    "max": max_retries,
                    "bucket": "partial_stream",
                    "backoff_s": round2,
                    "errorKind": "premature_close",
                    "detail": format!(
                        "⚠️ Upstream stream broke after {clen} characters; discarding the partial \
                         reply and resending the same request ({next}/{max_retries})…"
                    ),
                    "detailKey": "stream.phase.partialStreamRetry",
                    "detailArgs": {"chars": clen, "attempt": next, "max": max_retries},
                },
            });
        }
        return json!({
            "decision": "exhausted_partial",
            "last_finish_reason": "premature_close",
            "loop_exit_reason": format!("partial_stream_retries_exhausted_round_{round_num}"),
            "envelope": {
                "kind": "premature_close",
                "detail": format!(
                    "Upstream stream ended without finish markers after {clen} content characters; \
                     bounded rewind-and-resend retries were exhausted ({phase_retry_count}/{max_retries}). \
                     M-TraceId={trace_id}"
                ),
                "model": model,
                "context": format!("round-{round_num}"),
                "source": "llm-stream",
                "raw": format!(
                    "bucket=partial_stream attempts={phase_retry_count}/{max_retries} \
                     content={clen}chars M-TraceId={trace_id}"
                ),
            },
        });
    }
    let py_bool = if empty_stop { "True" } else { "False" };
    json!({
        "decision": "empty_anomaly",
        "last_finish_reason": "abnormal_stop",
        "loop_exit_reason": format!("stream_anomaly_empty_round_{round_num}"),
        "envelope": {
            "kind": "abnormal_stop",
            "detail": format!("Stream ended without finish marker (M-TraceId: {trace_id})"),
            "model": model,
            "context": format!("round-{round_num}"),
            "source": "llm-stream",
            "raw": format!("has_content=False stream_anomaly=True empty_stop={py_bool} M-TraceId={trace_id}"),
        },
    })
}

// ── conv_message_builder/_transform.py ──────────────────────────────────────

pub fn assemble_assistant_messages(payload: &Value) -> Value {
    let has_rounds = truthy(payload.get("has_rounds"));
    let final_content = s(payload.get("final_content"));
    let final_thinking = s(payload.get("final_thinking"));
    let replay_reasoning = truthy(payload.get("replay_reasoning"));
    let responses_items = payload
        .get("responses_items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let anthropic_blocks = payload
        .get("anthropic_blocks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tool_summary = s(payload.get("tool_summary"));

    let attach_extras = |m: &mut Map<String, Value>, include_reasoning: bool| {
        if include_reasoning && replay_reasoning && !final_thinking.is_empty() {
            m.insert(
                "reasoning_content".to_string(),
                Value::String(final_thinking.clone()),
            );
        }
        if !responses_items.is_empty() {
            m.insert(
                "_responses_items".to_string(),
                Value::Array(responses_items.clone()),
            );
        }
        if !anthropic_blocks.is_empty() {
            m.insert(
                "_anthropic_content_blocks".to_string(),
                Value::Array(anthropic_blocks.clone()),
            );
        }
    };

    if !has_rounds {
        if !final_content.is_empty() || !responses_items.is_empty() || !anthropic_blocks.is_empty()
        {
            let mut m = Map::new();
            m.insert("role".to_string(), Value::String("assistant".to_string()));
            m.insert("content".to_string(), Value::String(final_content));
            attach_extras(&mut m, true);
            return json!({"messages": [Value::Object(m)], "dropped_empty": false});
        }
        if !tool_summary.is_empty() {
            return json!({"messages": [{"role": "assistant", "content": tool_summary}], "dropped_empty": false});
        }
        return json!({"messages": [], "dropped_empty": true});
    }

    if let Some(mut structured) = payload.get("structured").and_then(Value::as_array).cloned() {
        if !final_content.is_empty() {
            let mut m = Map::new();
            m.insert("role".to_string(), Value::String("assistant".to_string()));
            m.insert("content".to_string(), Value::String(final_content));
            attach_extras(&mut m, true);
            structured.push(Value::Object(m));
        } else if !responses_items.is_empty() || !anthropic_blocks.is_empty() {
            let mut m = Map::new();
            m.insert("role".to_string(), Value::String("assistant".to_string()));
            m.insert("content".to_string(), Value::String(String::new()));
            attach_extras(&mut m, false);
            structured.push(Value::Object(m));
        }
        return json!({"messages": structured, "dropped_empty": false});
    }

    let legacy_summary = s(payload.get("legacy_summary"));
    let content = if !final_content.is_empty() {
        final_content.clone()
    } else if !tool_summary.is_empty() {
        tool_summary
    } else {
        legacy_summary
    };
    let mut m = Map::new();
    m.insert("role".to_string(), Value::String("assistant".to_string()));
    m.insert("content".to_string(), Value::String(content));
    if !final_content.is_empty() && replay_reasoning && !final_thinking.is_empty() {
        m.insert(
            "reasoning_content".to_string(),
            Value::String(final_thinking),
        );
    }
    json!({"messages": [Value::Object(m)], "dropped_empty": false})
}

// ── tool_display/_dispatch.py & _renderers.py ───────────────────────────────

pub fn build_round_and_event_fields(payload: &Value) -> Value {
    let rn = payload.get("rn").and_then(Value::as_i64).unwrap_or(1);
    let display_query = s(payload.get("display_query"));
    let tc_id = s(payload.get("tc_id"));
    let tc_args_str = s(payload.get("tc_args_str"));
    let t_start = payload.get("t_start").cloned().unwrap_or(Value::Null);
    let attention_kind = s(payload.get("attention_kind"));
    let mut extra = payload
        .get("extra")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let task_id = s(payload.get("task_id"));
    let attempt_id = s(payload.get("attempt_id"));
    let root_name = s(payload.get("root_name"));
    if !task_id.is_empty() {
        extra.insert("taskId".to_string(), Value::String(task_id));
    }
    if !attempt_id.is_empty() {
        extra.insert("attemptId".to_string(), Value::String(attempt_id));
    }
    if let Some(insp) = payload.get("inspector_ref").and_then(Value::as_object) {
        extra.insert("inspectorRef".to_string(), Value::Object(insp.clone()));
    }
    let mut round_entry = Map::new();
    round_entry.insert("roundNum".to_string(), json!(rn));
    round_entry.insert("query".to_string(), Value::String(display_query.clone()));
    round_entry.insert("results".to_string(), Value::Null);
    round_entry.insert("status".to_string(), Value::String("searching".to_string()));
    round_entry.insert("toolCallId".to_string(), Value::String(tc_id.clone()));
    round_entry.insert("toolArgs".to_string(), Value::String(tc_args_str.clone()));
    round_entry.insert("tStart".to_string(), t_start.clone());
    round_entry.insert(
        "attentionKind".to_string(),
        Value::String(attention_kind.clone()),
    );
    for (k, v) in &extra {
        round_entry.insert(k.clone(), v.clone());
    }
    let event_query = extra
        .get("_display_query")
        .cloned()
        .unwrap_or(Value::String(display_query));
    let mut event_fields = Map::new();
    event_fields.insert("roundNum".to_string(), json!(rn));
    event_fields.insert("query".to_string(), event_query);
    event_fields.insert("toolCallId".to_string(), Value::String(tc_id));
    event_fields.insert("toolArgs".to_string(), Value::String(tc_args_str));
    event_fields.insert("tStart".to_string(), t_start);
    event_fields.insert("attentionKind".to_string(), Value::String(attention_kind));
    for (k, v) in &extra {
        if !k.starts_with("_display_") {
            event_fields.insert(k.clone(), v.clone());
        }
    }
    if !root_name.is_empty() {
        round_entry.insert("_toolRoot".to_string(), Value::String(root_name.clone()));
        event_fields.insert("_toolRoot".to_string(), Value::String(root_name));
    }
    json!({
        "round_entry": Value::Object(round_entry),
        "event_fields": Value::Object(event_fields),
    })
}

pub fn workflow_tool_labels() -> Value {
    const LABELS: &[(&str, &str)] = &[
        (
            "get_conversation_status",
            "Read conversation execution status",
        ),
        (
            "control_conversation",
            "Continue, retry or stop a conversation",
        ),
        ("create_conversation", "Create a project conversation"),
        (
            "dispatch_project_assignment",
            "Dispatch a project assignment",
        ),
        ("get_project_assignment", "Read a project assignment"),
        ("report_to_user", "Send a Coordinator update"),
        ("update_task_progress", "Update the task board"),
        ("get_project_workers", "Read project Workers"),
        ("cancel_project_work", "Cancel project work"),
        ("finish_project_request", "Finish project request"),
        ("request_user_decision", "Request a project decision"),
        ("delegate_project_work", "Delegate project work"),
        ("await_project_workers", "Wait for Worker results"),
        ("review_project_work", "Review Worker evidence"),
        ("route_to_project", "Forward a request to a Project Router"),
        ("get_router_projects", "Read Project Routers"),
        (
            "list_project_leads",
            "List project leads and owner resources",
        ),
        ("router_portfolio", "Read the project portfolio"),
        ("router_project", "Manage a project and its Project Router"),
        (
            "owner_settings",
            "Read or change a reversible owner setting",
        ),
        ("router_instruction_create", "Record a standing instruction"),
        ("router_instruction_list", "List standing instructions"),
        ("router_instruction_cancel", "Cancel a standing instruction"),
        ("restart_server", "Restart Tofu for the owner"),
        (
            "repair_project",
            "Recover a Project Router or replace the current lead binding",
        ),
        (
            "broadcast_project_message",
            "Broadcast a message to every lead and running Worker",
        ),
        ("watchdog_snapshot", "Read router health"),
        ("watchdog_resolve_signals", "Close fault signals"),
        ("watchdog_schedule_recheck", "Schedule a Watchdog re-check"),
        ("watchdog_message", "Send a Watchdog message"),
        ("watchdog_notify_router", "Notify the Global Router"),
        ("watchdog_configure_review", "Configure the Watchdog review"),
        ("resume_stalled_continuation", "Resume a stalled lead"),
        ("send_project_message", "Send a project message"),
        ("get_project_messages", "Read project messages"),
        ("consider_project_message", "Consider a project message"),
        ("list_agents", "List retained agents"),
        ("manage_agents", "Manage retained agents"),
        ("publish_response_asset", "Publish a response asset"),
        ("publish_response_file", "Publish a response file"),
        ("publish_rich_response", "Publish a rich response"),
        ("inspect_tool_effect", "Inspect a tool effect"),
        ("channel_threads", "List channel threads"),
        ("channel_read", "Read channel events"),
        ("channel_send", "Send a channel message"),
        ("channel_configure_thread", "Configure a channel thread"),
        ("channel_subscribe", "Subscribe a conversation to a thread"),
        (
            "channel_unsubscribe",
            "Unsubscribe a conversation from a thread",
        ),
        ("channel_outbox", "Read the channel outbox"),
        ("channel_outbox_approve", "Decide a channel draft"),
    ];
    let mut map = Map::with_capacity(LABELS.len());
    for &(k, v) in LABELS {
        map.insert(k.to_string(), Value::String(v.to_string()));
    }
    Value::Object(map)
}

// ── llm_fallback helpers ────────────────────────────────────────────────────

pub fn build_refusal_fallback_note(
    fallback_disabled: bool,
    fallback_model: &str,
    model: &str,
) -> String {
    if fallback_disabled {
        "Model fallback is disabled for this request.".to_string()
    } else if fallback_model.is_empty() {
        "No fallback model is configured.".to_string()
    } else {
        format!("{model} is already the configured fallback model.")
    }
}

// ── executor/_execute.py helpers ────────────────────────────────────────────

pub fn resolve_tool_error_message(
    fn_name: &str,
    exc_type: &str,
    error_detail: &str,
    arg_preview: &str,
    terminal_status: &str,
    stopped_by: &str,
) -> String {
    if terminal_status == "aborted" {
        if !stopped_by.is_empty() {
            format!("Tool \"{fn_name}\" was interrupted by {stopped_by}.")
        } else {
            format!("Tool \"{fn_name}\" was cancelled by its owner.")
        }
    } else {
        format!(
            "Error: tool \"{fn_name}\" execution failed with {exc_type}: {error_detail}. \
             Arguments received: {arg_preview}"
        )
    }
}

pub fn resolve_tool_terminal_state(
    cancellation_requested: bool,
    verdict: &str,
    closed_status: &str,
) -> &'static str {
    const FAILED: &[&str] = &["error", "rejected", "aborted", "unanswerable"];
    if cancellation_requested || verdict == "aborted" || closed_status == "aborted" {
        "cancelled"
    } else if !verdict.is_empty() || FAILED.contains(&closed_status) {
        "error"
    } else {
        "done"
    }
}

// ── segments/_assemble.py helpers ───────────────────────────────────────────

pub fn build_continuation_prose_entry(payload: &Value) -> Value {
    let text = payload.get("content").and_then(Value::as_str).unwrap_or("");
    let think = payload
        .get("thinking")
        .and_then(Value::as_str)
        .unwrap_or("");
    if text.trim().is_empty() && think.trim().is_empty() {
        return Value::Null;
    }
    let mut entry = Map::new();
    entry.insert(
        "llmRound".to_string(),
        is_strict_int(payload.get("llm_round"))
            .map(|n| json!(n))
            .unwrap_or(Value::Null),
    );
    entry.insert("content".to_string(), Value::String(text.to_string()));
    entry.insert("thinking".to_string(), Value::String(think.to_string()));
    let attempt_id = s(payload.get("attempt_id"));
    let task_id = s(payload.get("task_id"));
    if !attempt_id.is_empty() {
        entry.insert("attemptId".to_string(), Value::String(attempt_id));
        if !task_id.is_empty() {
            entry.insert("taskId".to_string(), Value::String(task_id));
        }
    }
    let mut hold = Map::new();
    for (channel, value, live_key) in [
        ("content", text, "live_content"),
        ("thinking", think, "live_thinking"),
    ] {
        if let Some(live) = payload.get(live_key).and_then(Value::as_str) {
            if !value.trim().is_empty() && live.trim_end().ends_with(value.trim()) {
                hold.insert(channel.to_string(), json!(live.chars().count()));
            }
        }
    }
    if !hold.is_empty() {
        entry.insert("liveTextHold".to_string(), Value::Object(hold));
    }
    Value::Object(entry)
}

pub fn prepare_injected_note_entry(payload: &Value) -> Value {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let note_kinds: HashSet<String> = payload
        .get("note_kinds")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();
    let note_actions: HashSet<String> = payload
        .get("note_actions")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();
    let text_limit = payload
        .get("text_limit")
        .and_then(Value::as_u64)
        .unwrap_or(4000) as usize;
    let reason_limit = payload
        .get("reason_limit")
        .and_then(Value::as_u64)
        .unwrap_or(200) as usize;
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("prompt");
    let raw_text = match payload.get("text").and_then(Value::as_str) {
        Some(t) => truncate_chars(t, text_limit),
        None => String::new(),
    };
    if !note_kinds.contains(kind) || raw_text.trim().is_empty() || !note_actions.contains(action) {
        return json!({"kind": "invalid"});
    }
    let mut entry = Map::new();
    entry.insert(
        "llmRound".to_string(),
        is_strict_int(payload.get("llm_round"))
            .map(|n| json!(n))
            .unwrap_or(Value::Null),
    );
    entry.insert("kind".to_string(), Value::String(kind.to_string()));
    entry.insert("text".to_string(), Value::String(raw_text));
    entry.insert("action".to_string(), Value::String(action.to_string()));
    if let Some(reason) = payload.get("reason").and_then(Value::as_str) {
        if !reason.is_empty() {
            entry.insert(
                "reason".to_string(),
                Value::String(truncate_chars(reason, reason_limit)),
            );
        }
    }
    let attempt_id = s(payload.get("attempt_id"));
    let task_id = s(payload.get("task_id"));
    if !attempt_id.is_empty() {
        entry.insert("attemptId".to_string(), Value::String(attempt_id.clone()));
        if !task_id.is_empty() {
            entry.insert("taskId".to_string(), Value::String(task_id.clone()));
        }
    }
    let existing = payload
        .get("existing")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for (idx, prev) in existing.iter().enumerate() {
        let Some(pobj) = prev.as_object() else {
            continue;
        };
        let all_match = entry.iter().all(|(k, v)| {
            let pv = pobj.get(k).cloned().unwrap_or_else(|| {
                if k == "action" {
                    Value::String("prompt".to_string())
                } else {
                    Value::Null
                }
            });
            &pv == v
        });
        if all_match && pobj.get("reason") == entry.get("reason") {
            return json!({"kind": "duplicate", "index": idx});
        }
    }
    let scope = if !attempt_id.is_empty() {
        attempt_id
    } else {
        task_id
    };
    let scope_prefix = if scope.is_empty() {
        String::new()
    } else {
        format!("{scope}:")
    };
    entry.insert(
        "blockId".to_string(),
        Value::String(format!(
            "system-note:{scope_prefix}{kind}-{}",
            existing.len()
        )),
    );
    json!({"kind": "new", "entry": Value::Object(entry)})
}

// ── RPC entry points ────────────────────────────────────────────────────────

pub fn rpc_task_round_has_opaque_writer(payload: &Value) -> Result<Value, RpcError> {
    let rounds = payload
        .get("tool_rounds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(Value::Bool(task_round_has_opaque_writer(&rounds)))
}

pub fn rpc_extract_turn_mod_summary(payload: &Value) -> Result<Value, RpcError> {
    let mods = payload
        .get("mods")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(extract_turn_mod_summary(&mods, &s(payload.get("task_id"))))
}

pub fn rpc_filter_fh_changes(payload: &Value) -> Result<Value, RpcError> {
    let changes = payload
        .get("fh_changes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tracked = payload
        .get("tracked_index")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Ok(filter_fh_changes(
        &changes,
        &tracked,
        &s(payload.get("own_task_id")),
        truthy(payload.get("round_has_opaque_writer")),
    ))
}

pub fn rpc_merge_fh_additions(payload: &Value) -> Result<Value, RpcError> {
    let existing = payload
        .get("existing")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let changes = payload
        .get("fh_changes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(merge_fh_additions(
        &existing,
        &changes,
        &s(payload.get("fh_root")),
    ))
}

pub fn rpc_build_lane_sync_advisories(payload: &Value) -> Result<Value, RpcError> {
    let saved = payload
        .get("saved")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(build_lane_sync_advisories(&saved))
}

pub fn rpc_is_zero_byte_stream(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::Bool(is_zero_byte_stream(
        &s(payload.get("round_content")),
        &s(payload.get("round_thinking")),
        truthy(payload.get("stream_anomaly")),
        truthy(payload.get("empty_stop")),
        is_strict_int(payload.get("chunks_received")),
        payload
            .get("stream_elapsed_ms")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
    )))
}

pub fn rpc_build_continuation_prompt(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::String(build_continuation_prompt(
        &s(payload.get("kind")),
        &s(payload.get("error_text")),
    )))
}

pub fn rpc_plan_response_artifact_recovery(payload: &Value) -> Result<Value, RpcError> {
    Ok(plan_response_artifact_recovery(
        truthy(payload.get("empty_stop")),
        truthy(payload.get("is_zero_byte")),
        truthy(payload.get("is_canned_greeting")),
        truthy(payload.get("is_gateway_limit")),
        &s(payload.get("round_content")),
        payload
            .get("round_thinking_len")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        payload
            .get("phase_retry_count")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload
            .get("empty_stop_max")
            .and_then(Value::as_i64)
            .unwrap_or(2),
        payload
            .get("canned_greeting_max")
            .and_then(Value::as_i64)
            .unwrap_or(2),
        payload
            .get("gateway_limit_max")
            .and_then(Value::as_i64)
            .unwrap_or(2),
        payload
            .get("round_num")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        &s(payload.get("model")),
        &s(payload.get("trace_id")),
        payload
            .get("rand_unit")
            .and_then(Value::as_f64)
            .unwrap_or(0.5),
    ))
}

pub fn rpc_plan_missing_tool_payload_recovery(payload: &Value) -> Result<Value, RpcError> {
    Ok(plan_missing_tool_payload_recovery(
        &s(payload.get("last_finish_reason")),
        &s(payload.get("void_cause")),
        payload
            .get("phase_retry_count")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload
            .get("max_retries")
            .and_then(Value::as_i64)
            .unwrap_or(2),
        payload
            .get("round_num")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        &s(payload.get("model")),
        &s(payload.get("trace_id")),
        payload.get("backoff_s").and_then(Value::as_f64),
    ))
}

pub fn rpc_plan_incomplete_tool_stream_recovery(payload: &Value) -> Result<Value, RpcError> {
    let bad_names: Vec<String> = payload
        .get("bad_names")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();
    Ok(plan_incomplete_tool_stream_recovery(
        truthy(payload.get("malformed")),
        truthy(payload.get("has_bad_tcs")),
        &bad_names,
        payload
            .get("phase_retry_count")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload
            .get("max_retries")
            .and_then(Value::as_i64)
            .unwrap_or(2),
        payload
            .get("round_num")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        &s(payload.get("model")),
        &s(payload.get("trace_id")),
        payload.get("backoff_s").and_then(Value::as_f64),
    ))
}

pub fn rpc_plan_stream_anomaly_recovery(payload: &Value) -> Result<Value, RpcError> {
    Ok(plan_stream_anomaly_recovery(
        &s(payload.get("round_content")),
        payload
            .get("phase_retry_count")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload
            .get("max_retries")
            .and_then(Value::as_i64)
            .unwrap_or(2),
        payload
            .get("round_num")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        &s(payload.get("model")),
        &s(payload.get("trace_id")),
        truthy(payload.get("empty_stop")),
        payload.get("backoff_s").and_then(Value::as_f64),
    ))
}

pub fn rpc_assemble_assistant_messages(payload: &Value) -> Result<Value, RpcError> {
    Ok(assemble_assistant_messages(payload))
}

pub fn rpc_build_round_and_event_fields(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_round_and_event_fields(payload))
}

pub fn rpc_workflow_tool_labels(_payload: &Value) -> Result<Value, RpcError> {
    Ok(workflow_tool_labels())
}

pub fn rpc_build_refusal_fallback_note(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::String(build_refusal_fallback_note(
        truthy(payload.get("fallback_disabled")),
        &s(payload.get("fallback_model")),
        &s(payload.get("model")),
    )))
}

pub fn rpc_resolve_tool_error_message(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::String(resolve_tool_error_message(
        &s(payload.get("fn_name")),
        &s(payload.get("exc_type")),
        &s(payload.get("error_detail")),
        &s(payload.get("arg_preview")),
        &s(payload.get("terminal_status")),
        &s(payload.get("stopped_by")),
    )))
}

pub fn rpc_resolve_tool_terminal_state(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::String(
        resolve_tool_terminal_state(
            truthy(payload.get("cancellation_requested")),
            &s(payload.get("verdict")),
            &s(payload.get("closed_status")),
        )
        .to_string(),
    ))
}

pub fn rpc_build_continuation_prose_entry(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_continuation_prose_entry(payload))
}

pub fn rpc_prepare_injected_note_entry(payload: &Value) -> Result<Value, RpcError> {
    Ok(prepare_injected_note_entry(payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_round_opaque_and_fh_filter() {
        assert!(!task_round_has_opaque_writer(&[
            json!({"toolName": "read_files"})
        ]));
        assert!(task_round_has_opaque_writer(&[
            json!({"toolName": "mcp__custom"})
        ]));
        let tracked: Map<String, Value> =
            serde_json::from_value(json!({"a.py": {"last_writer_task_id": "t2"}})).unwrap();
        let res = filter_fh_changes(
            &[
                json!({"path": "a.py", "action": "modified"}),
                json!({"path": "b.py", "action": "created"}),
            ],
            &tracked,
            "t1",
            false,
        );
        assert_eq!(res["dropped"], 1);
        assert_eq!(res["dropped_drift"], 1);
    }

    #[test]
    fn stream_anomaly_and_assistant_assembly() {
        assert!(is_zero_byte_stream("", "", true, false, Some(0), 120.0));
        let built = assemble_assistant_messages(&json!({
            "has_rounds": false,
            "final_content": "hello",
            "final_thinking": "thought",
            "replay_reasoning": true,
        }));
        assert_eq!(built["messages"][0]["reasoning_content"], "thought");
    }
}
