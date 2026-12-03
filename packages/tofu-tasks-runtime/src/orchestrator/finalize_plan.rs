//! Pure-Rust finalization, tool-assembly prep, and post-loop fatal classification
//! (`_finalize.py`, `_tool_assembly_prep.py`, `_post_loop.py`).

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::crypto::py_round_f64;
use crate::rpc::RpcError;
use crate::tool_dispatch::flags_labels_repair::tool_label;

const MODEL_ADMISSION_TITLE: &str = "⚠️ 模型请求在发送前被授权检查拒绝，任务未完成\nModel request was refused by an authority check before it was sent";
const MODEL_ADMISSION_HINT: &str = "解决办法 / How to fix:\n\
• 这不是 Key / 配额 / 模型问题：请求没有发往任何服务商，因此不会换 Key 或回退到其他模型。展开下方详情可查看拒绝原因。\n\
• 该请求所依赖的授权已变化（例如授权它的消息被编辑、请求被停止或项目绑定变更）；重新发送或重新生成即可在当前授权下开始新请求。\n\n\
• This is NOT a key / quota / model problem: no provider was contacted, so no other key or model was tried. Expand the detail for the reason.\n\
• An authority this request depends on changed (for example the message that authorized it was edited, the request was stopped, or the project binding changed); send or regenerate to start a new request under the current authority.";

const PROTECTED_GATEWAY_TOOLS: &[&str] = &["search_tools", "execute_tools", "execute_program"];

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

fn py_repr_str(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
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
                out.push(quote);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn py_repr_val(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => "False".into(),
        Some(Value::String(s)) => py_repr_str(s),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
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

pub fn provider_tool_name(tool: &Value) -> String {
    let Some(obj) = tool.as_object() else {
        return String::new();
    };
    if let Some(fn_obj) = obj.get("function").and_then(Value::as_object) {
        if let Some(name) = fn_obj.get("name").and_then(Value::as_str) {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    obj.get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub fn parse_namespaced_name(namespaced: &str) -> Option<(&str, &str)> {
    let rest = namespaced.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

pub fn is_tool_disabled(name: &str, namespace: &str, disabled: &[String]) -> bool {
    let clean_name = name.trim();
    if clean_name.is_empty() || PROTECTED_GATEWAY_TOOLS.contains(&clean_name) || disabled.is_empty()
    {
        return false;
    }
    let clean_ns = namespace.trim();
    let derived_mcp_server = parse_namespaced_name(clean_name)
        .map(|(s, _)| s)
        .unwrap_or("");
    for rule in disabled {
        if rule == clean_name {
            return true;
        }
    }
    for rule in disabled {
        if let Some(prefix) = rule.strip_suffix('*') {
            if prefix.starts_with("mcp__")
                && prefix.ends_with("__")
                && clean_name.starts_with(prefix)
            {
                return true;
            }
        }
    }
    for rule in disabled {
        if let Some(ns) = rule.strip_prefix("namespace:") {
            if (!clean_ns.is_empty() && clean_ns.eq_ignore_ascii_case(ns))
                || (!derived_mcp_server.is_empty() && derived_mcp_server.eq_ignore_ascii_case(ns))
                || (ns == "mcp" && clean_name.starts_with("mcp__"))
            {
                return true;
            }
        }
    }
    false
}

pub fn dispatch_finalize_plan(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "orchestrator.plan_auto_retry_turn" => Ok(plan_auto_retry_turn(payload)),
        "orchestrator.plan_terminal_tool_rejection" => Ok(plan_terminal_tool_rejection(payload)),
        "orchestrator.format_terminal_runtime_stats" => Ok(format_terminal_runtime_stats(payload)),
        "orchestrator.plan_tool_round_phase" => Ok(plan_tool_round_phase(payload)),
        "orchestrator.plan_steer_salvage" => Ok(plan_steer_salvage(payload)),
        "orchestrator.plan_finalize_predicates" => Ok(plan_finalize_predicates(payload)),
        "orchestrator.disabled_tools_task_patch" => Ok(disabled_tools_task_patch()),
        "orchestrator.apply_assembled_tool_policy_plan" => {
            Ok(apply_assembled_tool_policy_plan(payload))
        }
        "orchestrator.prepare_initial_tool_surface_plan" => {
            Ok(prepare_initial_tool_surface_plan(payload))
        }
        "orchestrator.plan_root_mcp_refresh" => Ok(plan_root_mcp_refresh(payload)),
        "orchestrator.collect_root_mcp_tool_names" => Ok(collect_root_mcp_tool_names(payload)),
        "orchestrator.classify_task_fatal" => Ok(classify_task_fatal(payload)),
        "orchestrator.plan_base_exception_envelope" => Ok(plan_base_exception_envelope(payload)),
        _ => Err(RpcError::unknown_op(op)),
    }
}

// ── 1. _finalize.py: plan_auto_retry_turn ──────────────────────────────────

pub fn plan_auto_retry_turn(payload: &Value) -> Value {
    let suppress_partial = payload
        .get("suppress_partial")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_error = payload
        .get("has_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("?");
    if suppress_partial && has_error {
        return json!({
            "proceed": false,
            "suppressed": true,
            "warning_log": format!(
                "[{tid}] whole-turn auto-retry suppressed: a partial stream reply is being preserved across a later terminal error"
            ),
        });
    }

    let tool_call_count = payload
        .get("tool_call_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let has_admitted_tool_round = payload
        .get("tool_rounds")
        .and_then(Value::as_array)
        .is_some_and(|rows| {
            rows.iter().filter_map(Value::as_object).any(|r| {
                let st = r.get("status").and_then(Value::as_str).unwrap_or("");
                !matches!(st, "pending" | "queued" | "searching")
            })
        });
    if tool_call_count != 0 || has_admitted_tool_round {
        return json!({ "proceed": false, "suppressed": false });
    }

    let retry_allowed = payload
        .get("retry_allowed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !retry_allowed {
        return json!({ "proceed": false, "suppressed": false });
    }

    let err_obj = payload.get("error").and_then(Value::as_object);
    let kind = err_obj
        .and_then(|e| e.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    let attempt = payload.get("attempt").and_then(Value::as_i64).unwrap_or(0);
    let next = attempt + 1;
    let cap = payload.get("cap").and_then(Value::as_i64).unwrap_or(0);
    let backoff_s = payload
        .get("backoff_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let task_model = payload
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let cfg_model = payload
        .get("cfg_model")
        .and_then(Value::as_str)
        .unwrap_or("");
    let audit_model = task_model.unwrap_or(cfg_model);

    let detail = format!(
        "⚠️ 请求失败（{kind}），正在自动重试整轮 ({next}/{cap}）… / Transient error — auto-retrying the turn"
    );
    let warning_log = format!(
        "[{tid}] ⟳ TURN AUTO-RETRY ({next}/{cap}): transient error kind={kind} — re-running the whole turn after {backoff_s:.1}s backoff (transparent, no user action). conv={conv_id}"
    );

    let mut numeric_spent = Map::new();
    if let Some(spent) = payload.get("spent_usage").and_then(Value::as_object) {
        for (k, v) in spent {
            if v.is_number() {
                numeric_spent.insert(k.clone(), v.clone());
            }
        }
    }

    json!({
        "proceed": true,
        "suppressed": false,
        "kind": kind,
        "next_attempt": next,
        "cap": cap,
        "backoff_s": backoff_s,
        "audit_kwargs": {
            "tid": tid,
            "conv": conv_id,
            "kind": kind,
            "attempt": next,
            "max": cap,
            "backoff_s": py_round_f64(backoff_s, 2),
            "model": audit_model,
        },
        "warning_log": warning_log,
        "detail": detail,
        "retry_reset_fields": {
            "attempt": next,
            "max": cap,
            "kind": kind,
        },
        "retrying_phase_fields": {
            "detail": detail,
            "attempt": next,
            "max": cap,
            "bucket": "turn",
        },
        "numeric_spent": Value::Object(numeric_spent),
        "reset_task_fields": {
            "usage": {},
            "apiRounds": [],
            "status": "running",
            "error": null,
            "finishReason": null,
            "toolRounds": [],
            "programRuns": [],
        },
        "pop_task_keys": ["_premature_retry_count_phase", "_force_rotate_pair"],
    })
}

// ── 2. _finalize.py: plan_terminal_tool_rejection ──────────────────────────

pub fn plan_terminal_tool_rejection(payload: &Value) -> Value {
    let has_error = payload
        .get("has_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let finish_reason = payload
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();

    let task_was_aborted = aborted
        || matches!(status.as_str(), "aborted" | "interrupted")
        || matches!(
            finish_reason.as_str(),
            "aborted" | "interrupted" | "user_abort"
        );
    if has_error || task_was_aborted {
        return json!({ "surface": false, "task_was_aborted": task_was_aborted });
    }
    let has_tail = payload.get("has_rejection_tail").and_then(Value::as_bool);
    let rj_opt = payload.get("rejection").and_then(Value::as_object);
    if has_tail == Some(false) || rj_opt.is_none() {
        return json!({ "surface": false, "task_was_aborted": false });
    }
    let rj = rj_opt.unwrap();
    let bad = payload
        .get("bad_tool_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("(unnamed tool)");
    let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
    let unavailable = payload
        .get("unavailable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let error_kind = if unavailable {
        "tool_not_available"
    } else {
        "tool_call_rejected"
    };
    let rj_kind_str = rj
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unspecified_rejection");
    let detail = if unavailable {
        format!(
            "The model tried to call `{bad}`, which is not in this turn's toolset, and the turn ended without any tool running afterwards."
        )
    } else if !reason.is_empty() {
        reason.to_string()
    } else {
        format!("`{bad}` was blocked before execution ({rj_kind_str}).")
    };

    let mut extensions = Map::new();
    extensions.insert("rejection".into(), Value::Object(rj.clone()));
    if let Some(blocker) = payload.get("blocker").and_then(Value::as_object) {
        if let Some(rp) = blocker.get("retryPolicy") {
            extensions.insert("retryPolicy".into(), rp.clone());
        }
        extensions.insert(
            "condition".into(),
            blocker.get("condition").cloned().unwrap_or(Value::Null),
        );
        extensions.insert("autoRetryExhausted".into(), Value::Bool(true));
    }

    let raw = format!(
        "kind={}, tool={}",
        py_repr_val(rj.get("kind")),
        py_repr_str(bad)
    );
    let retryable = is_truthy(rj.get("retryable"));
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("?");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let warning_log = format!(
        "[{tid}] conv={conv_id} Task ended on tool rejection kind={} tool={} — surfacing {error_kind} instead of a silent success",
        py_str_opt(rj.get("kind")),
        py_repr_str(bad)
    );

    json!({
        "surface": true,
        "task_was_aborted": false,
        "envelope_args": {
            "kind": error_kind,
            "detail": detail,
            "model": model,
            "context": "tool-dispatch",
            "source": "orchestrator._finalize",
            "raw": raw,
            "retryable": retryable,
            "extensions": Value::Object(extensions),
        },
        "warning_log": warning_log,
    })
}

// ── 3. _finalize.py: format_terminal_runtime_stats ─────────────────────────

pub fn format_terminal_runtime_stats(payload: &Value) -> Value {
    let tid = payload.get("tid").and_then(Value::as_str).unwrap_or("?");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let content_len = payload
        .get("content_len")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let thinking_len = payload
        .get("thinking_len")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let elapsed = payload
        .get("elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let has_error = payload
        .get("has_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let error_display = payload
        .get("error_display")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("none");
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let last_finish_reason = py_str_opt(payload.get("last_finish_reason"));
    let tool_call_happened = payload
        .get("tool_call_happened")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let loop_exit_reason = py_str_opt(payload.get("loop_exit_reason"));
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let api_rounds_count = payload
        .get("api_rounds_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let abort_detected_phase = payload
        .get("abort_detected_phase")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("n/a");

    let mut logs: Vec<Value> = Vec::new();

    if !conv_id.is_empty() {
        if let Some(st) = payload.get("session_stats").and_then(Value::as_object) {
            let calls = st.get("calls").and_then(Value::as_i64).unwrap_or(0);
            if calls > 1 {
                let tr = st
                    .get("total_cache_read")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tw = st
                    .get("total_cache_write")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let hit = st
                    .get("overall_hit_pct")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let br = st.get("total_breaks").and_then(Value::as_i64).unwrap_or(0);
                let dur = st
                    .get("session_duration_s")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let smodel = st.get("model").and_then(Value::as_str).unwrap_or("");
                logs.push(json!({
                    "level": "info",
                    "message": format!(
                        "[CacheSession] {tid} conv={conv_id} END — {calls} calls, total_read={tr} total_write={tw} overall_hit={hit}% breaks={br} duration={dur:.1}s model={smodel}"
                    ),
                }));
            }
        }
    }

    let conv_or_qqq = if conv_id.is_empty() { "???" } else { conv_id };
    for (label, entries_k, evict_k) in [
        ("DedupCache", "dedup_entries", "dedup_evictions"),
        (
            "UnchangedResult",
            "unchanged_entries",
            "unchanged_evictions",
        ),
    ] {
        if let Some(entries) = payload.get(entries_k).and_then(Value::as_i64) {
            let evictions = payload
                .get(evict_k)
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0);
            if entries > 0 || evictions > 0 {
                logs.push(json!({
                    "level": "info",
                    "message": format!(
                        "[{label}] {tid} conv={conv_or_qqq} task END — {entries} entries, {evictions} evicted"
                    ),
                }));
            }
        }
    }

    let tc_yes_no = if tool_call_happened { "yes" } else { "no" };
    logs.push(json!({
        "level": "debug",
        "message": format!(
            "[Orchestrator] Task {tid} conv={conv_id} COMPLETED — content={content_len}chars thinking={thinking_len}chars error={error_display} elapsed={elapsed:.1}s finishReason={last_finish_reason} toolCalls={tc_yes_no}"
        ),
    }));

    let empty_content_warning = content_len == 0 && thinking_len == 0 && !has_error && !aborted;
    if empty_content_warning {
        logs.push(json!({
            "level": "warning",
            "message": format!(
                "[Orchestrator] Task {tid} conv={conv_id} ⚠️ COMPLETED WITH EMPTY CONTENT and no error! This will appear as a blank message to the user."
            ),
        }));
    }

    let tc_py = if tool_call_happened { "True" } else { "False" };
    let ab_py = if aborted { "True" } else { "False" };
    logs.push(json!({
        "level": "debug",
        "message": format!(
            "[Orchestrator] Task {tid} LIFECYCLE SUMMARY:\n  loop_exit_reason   = {loop_exit_reason}\n  last_finish_reason = {last_finish_reason}\n  rounds_completed   = {}\n  tool_call_happened = {tc_py}\n  content_length     = {content_len}\n  thinking_length    = {thinking_len}\n  error              = {error_display}\n  model              = {model}\n  elapsed            = {elapsed:.1}s\n  api_rounds         = {api_rounds_count}\n  aborted            = {ab_py}\n  abort_phase        = {abort_detected_phase}",
            round_num + 1
        ),
    }));

    json!({
        "logs": logs,
        "empty_content_warning": empty_content_warning,
    })
}

// ── 4. _finalize.py: plan_tool_round_phase ─────────────────────────────────

pub fn plan_tool_round_phase(payload: &Value) -> Value {
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if round_num == 0 {
        let vu_subtask = payload
            .get("vu_subtask")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (detail, detail_key) = if vu_subtask {
            ("Autopilot is composing your reply…", "autopilot.composing")
        } else {
            ("Generating response…", "stream.phase.generatingResponse")
        };
        return json!({
            "detail": detail,
            "detailKey": detail_key,
            "roundNum": 1,
        });
    }

    let mut unique_names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(names) = payload.get("tool_names").and_then(Value::as_array) {
        for v in names {
            if let Some(s) = v.as_str() {
                if seen.insert(s.to_string()) {
                    unique_names.push(s.to_string());
                }
            }
        }
    } else if let Some(tcs) = payload.get("tool_calls").and_then(Value::as_array) {
        for tc in tcs {
            if let Some(name) = tc
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
            {
                if seen.insert(name.to_string()) {
                    unique_names.push(name.to_string());
                }
            }
        }
    }
    let labeled: Vec<String> = unique_names.iter().map(|n| tool_label(n)).collect();
    let summary = labeled.join(", ");
    let rn1 = round_num + 1;
    json!({
        "detail": format!("Analyzing results and planning next step… (round {rn1})"),
        "detailKey": "stream.phase.analyzingRound",
        "detailArgs": { "round": rn1 },
        "toolContext": summary,
        "toolContextTools": unique_names,
        "roundNum": rn1,
    })
}

// ── 5. _finalize.py: plan_steer_salvage ────────────────────────────────────

pub fn plan_steer_salvage(payload: &Value) -> Value {
    let undelivered = payload
        .get("undelivered")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let committed_key = payload
        .get("committed_steer_key")
        .and_then(Value::as_str)
        .unwrap_or("_committedSteer");

    let taken_block_ids: Vec<Value> = undelivered
        .iter()
        .map(|sit| sit.get("blockId").cloned().unwrap_or(Value::Null))
        .collect();

    if undelivered.is_empty() || conv_id.is_empty() {
        return json!({
            "taken_block_ids": taken_block_ids,
            "actions": [],
        });
    }

    let mut actions: Vec<Value> = Vec::new();
    for (idx, sit) in undelivered.iter().enumerate() {
        let Some(obj) = sit.as_object() else {
            continue;
        };
        let block_id = obj
            .get("blockId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let injection_id = obj
            .get("injectionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if is_truthy(obj.get(committed_key)) {
            actions.push(json!({
                "kind": "requeue_committed",
                "index": idx,
                "block_id": block_id,
                "injection_id": injection_id,
            }));
            continue;
        }
        let umsg = obj.get("_user_msg").filter(|v| is_truthy(Some(*v)));
        let enqueue_payload = if let Some(u) = umsg {
            let text = u
                .as_object()
                .and_then(|m| m.get("content"))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            json!({
                "text": text,
                "_user_msg": u,
            })
        } else {
            json!({
                "text": obj.get("value").cloned().unwrap_or_else(|| Value::String(String::new())),
            })
        };
        let scfg = obj
            .get("config")
            .filter(|v| is_truthy(Some(*v)))
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        actions.push(json!({
            "kind": "enqueue_ordinary",
            "index": idx,
            "payload": enqueue_payload,
            "config": scfg,
            "block_id": block_id,
            "injection_id": injection_id,
        }));
    }

    json!({
        "taken_block_ids": taken_block_ids,
        "actions": actions,
    })
}

// ── 6. _finalize.py: plan_finalize_predicates ──────────────────────────────

pub fn plan_finalize_predicates(payload: &Value) -> Value {
    let terminal_error = payload.get("terminal_error").and_then(Value::as_object);
    let has_error = terminal_error.is_some();
    let last_finish_reason = payload.get("last_finish_reason").and_then(Value::as_str);
    let stream_state = payload.get("stream_state").and_then(Value::as_str);
    let provider_finish_reason = payload
        .get("provider_finish_reason")
        .and_then(Value::as_str);
    let stream_content = payload
        .get("stream_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let stream_has_tool_calls = payload
        .get("stream_has_tool_calls")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_provider_stream_result = payload
        .get("is_provider_stream_result")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let recoverable_empty_stop = terminal_error
        .and_then(|e| e.get("kind"))
        .and_then(Value::as_str)
        == Some("abnormal_stop")
        && last_finish_reason == Some("abnormal_stop")
        && is_provider_stream_result
        && matches!(stream_state, Some("empty_response" | "provider_finished"))
        && provider_finish_reason == Some("stop")
        && stream_content.trim().is_empty()
        && !stream_has_tool_calls;

    let deliberate_silence = payload
        .get("deliberate_silence")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let task_content = payload
        .get("task_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_call_happened = payload
        .get("tool_call_happened")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_search_results = payload
        .get("has_search_results")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let should_run_fallback = !deliberate_silence
        && task_content.trim().is_empty()
        && tool_call_happened
        && has_search_results
        && !aborted
        && (recoverable_empty_stop
            || (!has_error && matches!(last_finish_reason, Some("stop" | "end_turn"))));

    let has_cf_settlement = payload
        .get("has_cf_settlement")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let loop_exit_reason = payload
        .get("loop_exit_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let should_settle_content_filter = !aborted
        && !has_cf_settlement
        && (last_finish_reason == Some("content_filter")
            || loop_exit_reason.to_lowercase().contains("content_filter"));

    let fallback_clears_prior_error = payload
        .get("has_prior_error")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && payload
            .get("same_prior_error")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        && payload
            .get("is_verified_complete")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        && matches!(last_finish_reason, Some("stop" | "end_turn"))
        && !stream_content.trim().is_empty();

    let cfg = payload.get("cfg").and_then(Value::as_object);
    let preset = cfg
        .and_then(|c| c.get("preset"))
        .filter(|v| is_truthy(Some(*v)))
        .cloned()
        .or_else(|| {
            cfg.and_then(|c| c.get("effort"))
                .filter(|v| !v.is_null())
                .cloned()
        })
        .unwrap_or_else(|| Value::String("medium".into()));

    let diagnostics = payload
        .get("suspicion_reasons")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .map(|reasons| {
            json!({
                "loop_exit_reason": payload.get("loop_exit_reason").cloned().unwrap_or(Value::Null),
                "rounds_completed": payload.get("round_num").and_then(Value::as_i64).unwrap_or(0) + 1,
                "finish_reason": payload.get("last_finish_reason").cloned().unwrap_or(Value::Null),
                "content_len": payload.get("content_len").and_then(Value::as_u64).unwrap_or(0),
                "thinking_len": payload.get("thinking_len").and_then(Value::as_u64).unwrap_or(0),
                "suspicions": reasons,
            })
        })
        .unwrap_or(Value::Null);

    json!({
        "recoverable_empty_stop": recoverable_empty_stop,
        "should_run_fallback": should_run_fallback,
        "should_settle_content_filter": should_settle_content_filter,
        "fallback_clears_prior_error": fallback_clears_prior_error,
        "preset": preset,
        "diagnostics": diagnostics,
    })
}

// ── 7. _tool_assembly_prep.py: disabled_tools_task_patch ───────────────────

pub fn disabled_tools_task_patch() -> Value {
    json!({
        "pop_keys": [
            "_rootToolAssemblyConfig",
            "_rootMcpToolNames",
            "_rootMcpPendingServers",
            "_toolLifecycleBaseline",
            "_toolExposureTelemetry",
        ],
        "set_fields": {
            "_tool_gateway_names": [],
            "_tool_schema": [],
            "_toolInitialVisibleNames": [],
            "_executable_tool_catalog": [],
            "_requiredDirectToolNames": [],
            "_toolExecutionScope": "available",
            "_toolDiscoveryPolicyByName": {},
            "_toolSearchCatalogSize": 0,
            "_toolSearchableCount": 0,
            "_toolSearchMode": "off",
            "_toolScriptSafeByName": {},
            "_executableToolNamespaceByName": {},
            "_executableToolSearchTextByName": {},
            "_toolContractDocumentsByName": {},
            "_frontendSelectedToolNames": [],
            "_toolNamespaceByName": {},
            "_disabledTools": [],
            "_disabledCatalogToolNames": [],
            "_disabledToolRuleByName": {},
            "_planBlockedToolNames": [],
            "_softRevokedWireToolNames": [],
            "_deferredAddedToolNames": [],
            "_keepGatewayOnWire": false,
            "_toolPrefixPreserved": false,
        }
    })
}

// ── 8. _tool_assembly_prep.py: apply_assembled_tool_policy_plan ────────────

pub fn apply_assembled_tool_policy_plan(payload: &Value) -> Value {
    let empty = Map::new();
    let cfg = payload
        .get("cfg")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let tool_list = payload
        .get("tool_list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let default_search_mode = payload
        .get("default_search_mode")
        .and_then(Value::as_str)
        .unwrap_or("local");

    let exec_catalog = match cfg.get("_executableToolCatalog").and_then(Value::as_array) {
        Some(arr) => arr.clone(),
        None => tool_list,
    };
    let exec_len = exec_catalog.len() as i64;
    let catalog_size = cfg
        .get("_toolSearchCatalogSize")
        .and_then(Value::as_i64)
        .unwrap_or(exec_len);
    let searchable_count = cfg
        .get("_toolSearchableCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let raw_search_mode = cfg
        .get("_toolSearchMode")
        .and_then(Value::as_str)
        .unwrap_or("");
    let effective_mode = if raw_search_mode.is_empty() {
        default_search_mode
    } else {
        raw_search_mode
    };
    let search_mode = if effective_mode != "off" {
        "local"
    } else {
        "off"
    };

    let exec_ns = cfg
        .get("_executableToolNamespaceByName")
        .filter(|v| is_truthy(Some(*v)))
        .and_then(Value::as_object)
        .or_else(|| {
            cfg.get("_toolNamespaceByName")
                .filter(|v| is_truthy(Some(*v)))
                .and_then(Value::as_object)
        })
        .cloned()
        .unwrap_or_default();

    let mut pre = Map::new();
    pre.insert(
        "_executable_tool_catalog".into(),
        Value::Array(exec_catalog),
    );
    pre.insert(
        "_toolExecutionScope".into(),
        Value::String(
            cfg.get("_toolExecutionScope")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("available")
                .to_string(),
        ),
    );
    pre.insert(
        "_toolDiscoveryPolicyByName".into(),
        Value::Object(
            cfg.get("_toolDiscoveryPolicyByName")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    pre.insert(
        "_requiredDirectToolNames".into(),
        Value::Array(
            cfg.get("_requiredDirectToolNames")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    pre.insert("_toolSearchCatalogSize".into(), json!(catalog_size));
    pre.insert("_toolSearchableCount".into(), json!(searchable_count));
    pre.insert(
        "_toolSearchMode".into(),
        Value::String(raw_search_mode.into()),
    );
    pre.insert(
        "_toolScriptSafeByName".into(),
        Value::Object(
            cfg.get("_toolScriptSafeByName")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    pre.insert(
        "_executableToolNamespaceByName".into(),
        Value::Object(exec_ns),
    );
    pre.insert(
        "_executableToolSearchTextByName".into(),
        Value::Object(
            cfg.get("_executableToolSearchTextByName")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    pre.insert(
        "_toolContractDocumentsByName".into(),
        Value::Object(
            cfg.get("_toolContractDocumentsByName")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        ),
    );

    let mut post = Map::new();
    if let Some(telem) = cfg.get("_toolExposureTelemetry").and_then(Value::as_object) {
        post.insert(
            "_toolExposureTelemetry".into(),
            Value::Object(telem.clone()),
        );
    }
    post.insert(
        "_frontendSelectedToolNames".into(),
        Value::Array(
            cfg.get("_frontendSelectedToolNames")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    post.insert(
        "_toolNamespaceByName".into(),
        Value::Object(
            cfg.get("_toolNamespaceByName")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    for (k, is_map) in [
        ("_disabledTools", false),
        ("_disabledCatalogToolNames", false),
        ("_disabledToolRuleByName", true),
        ("_planBlockedToolNames", false),
        ("_softRevokedWireToolNames", false),
        ("_deferredAddedToolNames", false),
    ] {
        if is_map {
            post.insert(
                k.into(),
                Value::Object(
                    cfg.get(k)
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default(),
                ),
            );
        } else {
            post.insert(
                k.into(),
                Value::Array(
                    cfg.get(k)
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                ),
            );
        }
    }
    post.insert(
        "_keepGatewayOnWire".into(),
        Value::Bool(is_truthy(cfg.get("_keepGatewayOnWire"))),
    );
    post.insert(
        "_toolPrefixPreserved".into(),
        Value::Bool(is_truthy(cfg.get("_toolPrefixPreserved"))),
    );
    post.insert(
        "_toolLifecycleBaseline".into(),
        cfg.get("_toolLifecycleBaseline")
            .and_then(Value::as_object)
            .map(|m| Value::Object(m.clone()))
            .unwrap_or(Value::Null),
    );

    json!({
        "pre_gateway_updates": Value::Object(pre),
        "search_mode": search_mode,
        "post_gateway_updates": Value::Object(post),
    })
}

// ── 9. _tool_assembly_prep.py: prepare_initial_tool_surface_plan ───────────

pub fn prepare_initial_tool_surface_plan(payload: &Value) -> Value {
    let authority = payload
        .get("authority")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let raw_tool_list = payload
        .get("tool_list")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let search_mode = payload
        .get("search_mode")
        .and_then(Value::as_str)
        .unwrap_or("local");
    let keep_gateway = payload
        .get("keep_gateway_on_wire")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let is_mcp = |name: &str| name.starts_with("mcp__");

    // Strip MCP tools from candidate wire list
    let mut tool_list: Vec<Value> = raw_tool_list
        .iter()
        .filter(|t| !is_mcp(&provider_tool_name(t)))
        .cloned()
        .collect();

    let req_clean: Vec<String> = payload
        .get("required_direct")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|n| !is_mcp(n))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let sel_clean: Vec<String> = payload
        .get("frontend_selected")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|n| !is_mcp(n))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let authority_names: HashSet<String> = authority
        .iter()
        .map(provider_tool_name)
        .filter(|n| !is_mcp(n))
        .collect();
    let required: HashSet<String> = req_clean
        .iter()
        .filter(|n| authority_names.contains(*n))
        .cloned()
        .collect();
    let pins: HashSet<String> = sel_clean
        .iter()
        .filter(|n| authority_names.contains(*n))
        .cloned()
        .collect();

    if let Some(initial_arr) = payload.get("initial_visible").and_then(Value::as_array) {
        let mut allowed: HashSet<String> = initial_arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        allowed.extend(required.iter().cloned());
        allowed.extend(pins.iter().cloned());
        tool_list.retain(|t| allowed.contains(&provider_tool_name(t)));
    }

    let mut visible_names: HashSet<String> = tool_list.iter().map(provider_tool_name).collect();
    let mut missing: HashSet<String> = HashSet::new();
    for n in required.iter().chain(pins.iter()) {
        if !visible_names.contains(n) {
            missing.insert(n.clone());
        }
    }
    if !missing.is_empty() {
        for t in authority {
            let n = provider_tool_name(t);
            if missing.contains(&n) {
                tool_list.push(t.clone());
            }
        }
        visible_names.extend(missing);
    }

    let mut initial_visible_sorted: Vec<String> = visible_names.iter().cloned().collect();
    initial_visible_sorted.sort();

    let mut policies = payload
        .get("discovery_policy")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for n in required.iter().chain(pins.iter()) {
        policies.insert(n.clone(), Value::String("eager".into()));
    }

    let computed_searchable = authority
        .iter()
        .filter(|t| {
            let n = provider_tool_name(t);
            policies.get(&n).and_then(Value::as_str) == Some("searchable")
                || !visible_names.contains(&n)
        })
        .count() as i64;
    let prev_searchable = payload
        .get("searchable_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let searchable_count = prev_searchable.max(computed_searchable);

    let withholds_mcp = authority.iter().any(|t| {
        let n = provider_tool_name(t);
        is_mcp(&n) && !visible_names.contains(&n)
    });
    let needs_local_wire = (!authority.is_empty() || keep_gateway) && search_mode == "local";

    let mut required_sorted: Vec<String> = required.into_iter().collect();
    required_sorted.sort();
    let mut pins_sorted: Vec<String> = pins.into_iter().collect();
    pins_sorted.sort();

    json!({
        "tool_list": tool_list,
        "required_direct_names": req_clean,
        "frontend_selected_names": sel_clean,
        "initial_visible_names": initial_visible_sorted,
        "policies": Value::Object(policies),
        "searchable_count": searchable_count,
        "search_mode": search_mode,
        "required": required_sorted,
        "pins": pins_sorted,
        "withholds_mcp": withholds_mcp,
        "needs_local_wire": needs_local_wire,
        "keep_discovery": withholds_mcp || keep_gateway,
    })
}

// ── 10. _tool_assembly_prep.py: plan_root_mcp_refresh & collect_root_mcp ───

pub fn collect_root_mcp_tool_names(payload: &Value) -> Value {
    let mut mcp_names: HashSet<String> = HashSet::new();
    for key in ["tool_list", "executable_catalog", "delegation_catalog"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            for t in arr {
                let n = provider_tool_name(t);
                if n.starts_with("mcp__") {
                    mcp_names.insert(n);
                }
            }
        }
    }
    let mut sorted_names: Vec<String> = mcp_names.iter().cloned().collect();
    sorted_names.sort();

    let assembled_servers: HashSet<&str> = sorted_names
        .iter()
        .map(|n| parse_namespaced_name(n).map(|(s, _)| s).unwrap_or(""))
        .collect();
    let pending_servers: Vec<String> = payload
        .get("owner_enabled_servers")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|s| !assembled_servers.contains(*s))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    json!({
        "root_mcp_tool_names": sorted_names,
        "pending_servers": pending_servers,
    })
}

pub fn plan_root_mcp_refresh(payload: &Value) -> Value {
    let names: HashSet<&str> = payload
        .get("root_mcp_tool_names")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let pending: HashSet<&str> = payload
        .get("root_mcp_pending_servers")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if names.is_empty() && pending.is_empty() {
        return json!({ "updates": null });
    }
    let disabled_rules: Vec<String> = payload
        .get("disabled_rules")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let empty_map = Map::new();
    let source_ns = payload
        .get("source_ns")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let target_catalog = payload
        .get("target_catalog")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let source_catalog = payload
        .get("source_catalog")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let eligible = |tool_name: &str| -> bool {
        if names.contains(tool_name) {
            return true;
        }
        let srv = parse_namespaced_name(tool_name)
            .map(|(s, _)| s)
            .unwrap_or("");
        pending.contains(srv)
    };

    let mut refreshed: Vec<Value> = Vec::new();
    let mut live_names: HashSet<String> = HashSet::new();
    for tool in source_catalog {
        let tn = provider_tool_name(tool);
        if !eligible(&tn) {
            continue;
        }
        let ns = source_ns.get(&tn).and_then(Value::as_str).unwrap_or("");
        if !disabled_rules.is_empty() && is_tool_disabled(&tn, ns, &disabled_rules) {
            continue;
        }
        live_names.insert(tn);
        refreshed.push(tool.clone());
    }

    let mut merged_catalog: Vec<Value> = target_catalog
        .iter()
        .filter(|t| !provider_tool_name(t).starts_with("mcp__"))
        .cloned()
        .collect();
    merged_catalog.extend(refreshed);

    let mut updates = Map::new();
    updates.insert(
        "_executable_tool_catalog".into(),
        Value::Array(merged_catalog),
    );

    let target_maps = payload
        .get("target_maps")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let source_maps = payload
        .get("source_maps")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    for key in [
        "_toolContractDocumentsByName",
        "_executableToolNamespaceByName",
        "_executableToolSearchTextByName",
        "_toolScriptSafeByName",
    ] {
        let mut out_map = Map::new();
        if let Some(tm) = target_maps.get(key).and_then(Value::as_object) {
            for (k, v) in tm {
                if !k.starts_with("mcp__") {
                    out_map.insert(k.clone(), v.clone());
                }
            }
        }
        if let Some(sm) = source_maps.get(key).and_then(Value::as_object) {
            for (k, v) in sm {
                if live_names.contains(k) {
                    out_map.insert(k.clone(), v.clone());
                }
            }
        }
        updates.insert(key.into(), Value::Object(out_map));
    }

    json!({ "updates": Value::Object(updates) })
}

// ── 11. _post_loop.py: classify_task_fatal & plan_base_exception_envelope ──

pub fn classify_task_fatal(payload: &Value) -> Value {
    let is_admission_refused = payload
        .get("is_admission_refused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let admission_tool_name = payload
        .get("admission_tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_model_admission_refused = payload
        .get("is_model_admission_refused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_aborted_error = payload
        .get("is_aborted_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_event_delivery_cancelled = payload
        .get("is_event_delivery_cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_event_delivery_revoked = payload
        .get("is_event_delivery_revoked")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_event_delivery_error = payload
        .get("is_event_delivery_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_import_error = payload
        .get("is_import_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let exc_str = payload.get("exc_str").and_then(Value::as_str).unwrap_or("");
    let task_aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let chat_terminal_stamped = payload
        .get("chat_terminal_stamped")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let verdict_is_interrupted = payload
        .get("verdict_is_interrupted")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let cancelled_delivery =
        (is_aborted_error || is_event_delivery_cancelled) && !is_admission_refused;
    let stamped_revocation = is_event_delivery_revoked && task_aborted;

    if cancelled_delivery && chat_terminal_stamped {
        return json!({ "early_return_true": true });
    }

    let interrupted = (cancelled_delivery || stamped_revocation) && verdict_is_interrupted;
    let terminal_status = if interrupted { "aborted" } else { "error" };
    let terminal_finish = if interrupted { "aborted" } else { "error" };

    let delivery_failure = is_event_delivery_error || is_event_delivery_revoked;
    let invocation_stop_reason = payload
        .get("invocation_stop_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_task_error = payload
        .get("has_task_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_exc_user_message = payload
        .get("has_exc_user_message")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let has_initial_user_err = if delivery_failure {
        false
    } else if matches!(invocation_stop_reason, "stalled" | "deadline") {
        has_task_error
    } else {
        has_exc_user_message
    };
    let initial_user_err_source = if delivery_failure {
        "none"
    } else if matches!(invocation_stop_reason, "stalled" | "deadline") {
        if has_task_error {
            "task_error"
        } else {
            "none"
        }
    } else if has_exc_user_message {
        "exc_user_message"
    } else {
        "none"
    };

    let abort_reason = payload
        .get("abort_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let dispatch_reasons: HashSet<&str> = payload
        .get("dispatch_authority_reasons")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_else(|| ["dispatch_grant_revoked", "dispatch_authority_lost"].into());
    let authority_stop = if dispatch_reasons.contains(abort_reason) {
        abort_reason
    } else {
        ""
    };

    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let system_abort_label = payload
        .get("system_abort_label")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut envelope_plan: Value = Value::Null;
    let mut use_from_exception = false;
    let mut use_format_llm_error = false;
    let mut has_user_err = has_initial_user_err;

    if delivery_failure && authority_stop.is_empty() {
        if !system_abort_label.is_empty() || is_event_delivery_revoked {
            let who = if system_abort_label.is_empty() {
                "server"
            } else {
                system_abort_label
            };
            envelope_plan = json!({
                "kind": "storage_fence",
                "detail": format!("The {who} stopped this attempt's event publication; this was not a user Stop. {exc_str}"),
                "model": model,
                "context": "task-fatal",
                "source": "task-event-delivery",
                "raw": format!("abort_reason={abort_reason} {exc_str}"),
            });
            has_user_err = true;
        } else {
            use_from_exception = true;
            has_user_err = true;
        }
    }

    if !has_user_err && authority_stop.is_empty() && is_model_admission_refused {
        envelope_plan = json!({
            "kind": "permission",
            "message": MODEL_ADMISSION_TITLE,
            "hint": MODEL_ADMISSION_HINT,
            "detail": format!("Refused before any provider was contacted: {exc_str}"),
            "model": model,
            "context": "model-admission",
            "source": "orchestrator",
            "raw": exc_str,
            "retryable": false,
        });
        has_user_err = true;
    }

    if !has_user_err && (is_admission_refused || !authority_stop.is_empty()) {
        let detail = if is_admission_refused {
            let refused_tool = if !admission_tool_name.is_empty() {
                format!("`{admission_tool_name}`")
            } else {
                "A tool call".to_string()
            };
            format!("{refused_tool} was refused before execution: {exc_str}")
        } else {
            let provenance = payload
                .get("abort_reason_detail")
                .and_then(Value::as_str)
                .unwrap_or("");
            let base = payload
                .get("dispatch_authority_detail")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !provenance.contains(exc_str) {
                format!("{base} Refusal: {exc_str}")
            } else {
                base.to_string()
            }
        };
        envelope_plan = json!({
            "kind": if authority_stop.is_empty() { "tool_call_rejected" } else { authority_stop },
            "detail": detail,
            "model": model,
            "context": if is_admission_refused { "tool-admission" } else { "dispatch-authority" },
            "source": "orchestrator",
            "raw": exc_str,
            "retryable": false,
        });
        has_user_err = true;
    }

    if !has_user_err && is_import_error {
        envelope_plan = json!({
            "kind": "internal",
            "detail": format!("Task dependency failed: {exc_str}"),
            "model": model,
            "context": "task-fatal",
            "source": "orchestrator",
            "raw": exc_str,
        });
        has_user_err = true;
    }

    if !has_user_err {
        use_format_llm_error = true;
    }

    let prefer_existing_task_error = !interrupted && cancelled_delivery && has_task_error;
    let allow_retry = payload
        .get("allow_retry")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let final_aborted = task_aborted || interrupted;
    let should_try_auto_retry = allow_retry && !final_aborted && !delivery_failure;
    let flow_managed = payload
        .get("flow_managed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_sink = payload
        .get("has_invocation_event_sink")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_delivery_error = payload
        .get("has_invocation_delivery_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    json!({
        "early_return_true": false,
        "cancelled_delivery": cancelled_delivery,
        "stamped_revocation": stamped_revocation,
        "interrupted": interrupted,
        "terminal_status": terminal_status,
        "terminal_finish": terminal_finish,
        "delivery_failure": delivery_failure,
        "authority_stop": authority_stop,
        "initial_user_err_source": initial_user_err_source,
        "envelope_plan": envelope_plan,
        "use_from_exception": use_from_exception,
        "use_format_llm_error": use_format_llm_error,
        "prefer_existing_task_error": prefer_existing_task_error,
        "should_try_auto_retry": should_try_auto_retry,
        "flow_managed_return": flow_managed && !has_sink,
        "delivery_error_port_failure": has_delivery_error,
    })
}

pub fn plan_base_exception_envelope(payload: &Value) -> Value {
    let exc_type_name = payload
        .get("exc_type_name")
        .and_then(Value::as_str)
        .unwrap_or("BaseException");
    let exc_str = payload.get("exc_str").and_then(Value::as_str).unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let flow_managed = payload
        .get("flow_managed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_child = payload
        .get("is_child")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    json!({
        "envelope_args": {
            "kind": "internal",
            "detail": format!("Task terminated: {exc_type_name}"),
            "model": model,
            "context": "task-fatal-base",
            "source": "orchestrator",
            "raw": exc_str,
        },
        "task_updates": {
            "status": "error",
            "finishReason": "error",
        },
        "emit_done": !flow_managed,
        "persist": !flow_managed && !is_child,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_retry_plan_blocks_admitted_tools_and_formats_bilingual_detail() {
        let blocked = plan_auto_retry_turn(&json!({
            "tool_call_count": 0,
            "tool_rounds": [{ "status": "done" }],
            "retry_allowed": true,
        }));
        assert_eq!(blocked["proceed"], false);

        let ok = plan_auto_retry_turn(&json!({
            "tid": "abc12345",
            "conv_id": "conv-1",
            "tool_call_count": 0,
            "tool_rounds": [{ "status": "searching" }],
            "retry_allowed": true,
            "error": { "kind": "ratelimit" },
            "attempt": 0,
            "cap": 2,
            "backoff_s": 1.256,
            "model": "claude-sonnet",
            "spent_usage": { "input_tokens": 100, "extra": "skip" },
        }));
        assert_eq!(ok["proceed"], true);
        assert_eq!(ok["next_attempt"], 1);
        assert_eq!(ok["audit_kwargs"]["backoff_s"], 1.26);
        assert!(ok["detail"].as_str().unwrap().contains("（ratelimit）"));
        assert!(ok["detail"].as_str().unwrap().contains("(1/2）…"));
        assert_eq!(ok["numeric_spent"], json!({"input_tokens": 100}));
    }

    #[test]
    fn terminal_tool_rejection_formats_unavailable_vs_blocked_and_respects_abort() {
        let aborted = plan_terminal_tool_rejection(&json!({
            "has_error": false,
            "aborted": false,
            "status": "aborted",
            "rejection": { "kind": "hallucinated" }
        }));
        assert_eq!(aborted["surface"], false);

        let unavail = plan_terminal_tool_rejection(&json!({
            "has_error": false,
            "aborted": false,
            "has_rejection_tail": true,
            "rejection": { "kind": "hallucinated", "retryable": false },
            "bad_tool_name": "magic_tool",
            "unavailable": true,
            "model": "gpt-5",
            "tid": "t1",
            "conv_id": "c1",
            "blocker": { "retryPolicy": "never", "condition": "missing_tool" }
        }));
        assert_eq!(unavail["surface"], true);
        assert_eq!(unavail["envelope_args"]["kind"], "tool_not_available");
        assert_eq!(
            unavail["envelope_args"]["raw"],
            "kind='hallucinated', tool='magic_tool'"
        );
        assert_eq!(
            unavail["envelope_args"]["extensions"]["autoRetryExhausted"],
            true
        );
    }

    #[test]
    fn root_mcp_refresh_filters_pending_servers_and_disabled_rules() {
        let out = plan_root_mcp_refresh(&json!({
            "root_mcp_tool_names": ["mcp__srv1__read"],
            "root_mcp_pending_servers": ["srv2"],
            "disabled_rules": ["mcp__srv2__danger"],
            "source_ns": { "mcp__srv1__read": "srv1", "mcp__srv2__ok": "srv2", "mcp__srv2__danger": "srv2" },
            "target_catalog": [
                { "function": { "name": "read_files" } },
                { "function": { "name": "mcp__old__gone" } }
            ],
            "source_catalog": [
                { "function": { "name": "mcp__srv1__read" } },
                { "function": { "name": "mcp__srv2__ok" } },
                { "function": { "name": "mcp__srv2__danger" } },
                { "function": { "name": "mcp__unlisted__x" } }
            ],
            "target_maps": {
                "_toolContractDocumentsByName": { "read_files": { "a": 1 }, "mcp__old__gone": { "b": 2 } }
            },
            "source_maps": {
                "_toolContractDocumentsByName": { "mcp__srv1__read": { "c": 3 }, "mcp__srv2__ok": { "d": 4 } }
            }
        }));
        let cat = out["updates"]["_executable_tool_catalog"]
            .as_array()
            .unwrap();
        let names: Vec<&str> = cat
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec!["read_files", "mcp__srv1__read", "mcp__srv2__ok"]
        );
        let docs = out["updates"]["_toolContractDocumentsByName"]
            .as_object()
            .unwrap();
        assert!(docs.contains_key("read_files"));
        assert!(docs.contains_key("mcp__srv1__read"));
        assert!(docs.contains_key("mcp__srv2__ok"));
        assert!(!docs.contains_key("mcp__old__gone"));
    }

    #[test]
    fn classify_task_fatal_handles_model_admission_and_interrupted() {
        let ma = classify_task_fatal(&json!({
            "is_model_admission_refused": true,
            "exc_str": "binding changed",
            "model": "gpt-5",
            "allow_retry": true
        }));
        assert_eq!(ma["envelope_plan"]["kind"], "permission");
        assert!(ma["envelope_plan"]["message"]
            .as_str()
            .unwrap()
            .contains("模型请求在发送前被授权检查拒绝"));
        assert!(ma["envelope_plan"]["hint"]
            .as_str()
            .unwrap()
            .contains("This is NOT a key / quota / model problem"));

        let intr = classify_task_fatal(&json!({
            "is_aborted_error": true,
            "verdict_is_interrupted": true,
            "allow_retry": true
        }));
        assert_eq!(intr["interrupted"], true);
        assert_eq!(intr["terminal_status"], "aborted");
        assert_eq!(intr["should_try_auto_retry"], false);
    }
}
