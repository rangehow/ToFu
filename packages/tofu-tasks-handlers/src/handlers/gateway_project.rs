//! Pure-Rust domain helpers for `tool_gateway.py`, `project.py`, `code_exec.py`,
//! `poll.py`, `_background_command.py`, `misc/_human.py`, and `misc/_agents.py`.

use serde_json::{json, Map, Value};
use std::collections::HashSet;

use crate::error::RpcError;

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

fn as_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::String(st)) => st.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

// ── tool_gateway.py helpers ─────────────────────────────────────────────────

pub fn build_gateway_receipt_from_round(
    call: &Value,
    row: &Value,
    delivered_output: &Value,
    duration_ms: i64,
    approval: &Value,
    internal_delivery: &Value,
) -> Value {
    let name = call
        .get("function")
        .and_then(|f| f.get("name"))
        .map(|v| s(Some(v)))
        .unwrap_or_default();
    let raw_status = row.get("status").map(|v| s(Some(v))).unwrap_or_default();
    let status = match raw_status.as_str() {
        "" | "searching" | "executing" | "pending_approval" => "done".to_string(),
        other => other.to_string(),
    };
    let source = {
        let src = s(call.get("source"));
        if src.is_empty() {
            "execute_calls".to_string()
        } else {
            src
        }
    };
    let mut receipt = Map::new();
    receipt.insert("call_id".to_string(), Value::String(s(call.get("id"))));
    receipt.insert("name".to_string(), Value::String(name));
    receipt.insert("status".to_string(), Value::String(status.clone()));
    receipt.insert("approval".to_string(), approval.clone());
    receipt.insert("duration".to_string(), json!(duration_ms.max(0)));
    receipt.insert("source".to_string(), Value::String(source));

    let payload_key = if matches!(status.as_str(), "error" | "rejected" | "aborted") {
        "error"
    } else {
        "output"
    };
    receipt.insert(payload_key.to_string(), delivered_output.clone());

    if let Some(idel) = internal_delivery.as_object() {
        for key in ["canonicalRef", "resultId", "retentionError"] {
            if let Some(v) = idel.get(key) {
                receipt.insert(key.to_string(), v.clone());
            }
        }
        let truncated = if idel.contains_key("content") {
            truthy(idel.get("truncated"))
        } else {
            truthy(
                row.get("toolResultEvidence")
                    .and_then(|e| e.get("truncated")),
            )
        };
        receipt.insert("output_truncated".to_string(), Value::Bool(truncated));
        receipt.insert(
            "raw_output_bytes".to_string(),
            json!(as_i64(idel.get("rawBytes")).unwrap_or(0).max(0)),
        );
        receipt.insert(
            "output_bytes".to_string(),
            json!(as_i64(idel.get("outputBytes")).unwrap_or(0).max(0)),
        );
    }
    if let Some(repairs) = call.get("_normalization_repairs").and_then(Value::as_array) {
        if !repairs.is_empty() {
            receipt.insert("normalization".to_string(), json!({"repairs": repairs}));
        }
    }
    Value::Object(receipt)
}

pub fn build_batch_rejected_receipts(prepared: &[Value], first_error: &Value) -> Value {
    let mut receipts = Vec::with_capacity(prepared.len());
    for entry in prepared {
        let raw = entry.get("raw").unwrap_or(&Value::Null);
        let call_row = entry.get("call_row").unwrap_or(&Value::Null);
        let err = entry.get("error").unwrap_or(&Value::Null);
        let identity = if truthy(Some(call_row)) {
            call_row
        } else if raw.is_object() {
            raw
        } else {
            &Value::Null
        };
        let name = if let Some(func) = identity.get("function").and_then(Value::as_object) {
            s(func.get("name"))
        } else {
            s(identity.get("name"))
        };
        let call_id = {
            let id = s(identity.get("id"));
            if !id.is_empty() {
                id
            } else {
                s(identity.get("call_id"))
            }
        };
        let err_val = if truthy(Some(err)) {
            err.clone()
        } else {
            json!({
                "code": "batch_rejected",
                "message": "Batch rejected before execution because a sibling call is invalid",
                "cause": first_error,
            })
        };
        receipts.push(json!({
            "call_id": call_id,
            "name": name,
            "status": "error",
            "error": err_val,
            "approval": {"required": false, "status": "not_required"},
            "duration": 0,
            "source": "execute_program",
        }));
    }
    Value::Array(receipts)
}

pub fn mint_program_run_record(
    provider_call_id: &str,
    source: &str,
    used_ids: &[String],
    t_start: &Value,
    max_source_bytes: i64,
    max_calls: i64,
    max_output_bytes: i64,
) -> Value {
    let used: HashSet<&str> = used_ids.iter().map(String::as_str).collect();
    let call_id = if used.contains(provider_call_id) {
        let mut ordinal = used.len() + 1;
        let base = if provider_call_id.is_empty() {
            "program".to_string()
        } else {
            truncate_chars(provider_call_id, 80)
        };
        loop {
            let cand = format!("{base}__tofu_local_{ordinal}");
            if !used.contains(cand.as_str()) {
                break cand;
            }
            ordinal += 1;
        }
    } else {
        provider_call_id.to_string()
    };
    json!({
        "callId": call_id,
        "gatewayCallId": provider_call_id,
        "source": source,
        "code": "",
        "status": "running",
        "result": Value::Null,
        "childCalls": [],
        "tStart": t_start,
        "limits": {
            "maxSourceBytes": max_source_bytes,
            "maxCalls": max_calls,
            "maxOutputBytes": max_output_bytes,
        },
    })
}

pub fn merge_capability_availability(
    result: &Value,
    evidence: &[Value],
    is_browser: bool,
) -> Value {
    let mut obj = result.as_object().cloned().unwrap_or_default();
    if obj.get("status").and_then(Value::as_str) != Some("ok") || evidence.is_empty() {
        return Value::Object(obj);
    }
    if is_browser {
        let avail = &evidence[0];
        obj.insert(
            "capability_availability".to_string(),
            Value::Array(vec![avail.clone()]),
        );
        if truthy(avail.get("tool_name")) {
            obj.remove("missing_name");
        }
        let prefix = if truthy(obj.get("missing_name")) {
            format!("{} ", s(obj.get("notice")))
        } else {
            String::new()
        };
        obj.insert(
            "notice".to_string(),
            Value::String(format!(
                "{prefix}{} {}",
                s(avail.get("message")),
                s(avail.get("recovery_hint"))
            )),
        );
        return Value::Object(obj);
    }
    let mut combined = obj
        .get("capability_availability")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    combined.extend(evidence.iter().cloned());
    obj.insert(
        "capability_availability".to_string(),
        Value::Array(combined),
    );
    let dormant: HashSet<String> = evidence
        .iter()
        .filter(|row| {
            matches!(
                row.get("reason_code").and_then(Value::as_str),
                Some(
                    "bundled_plugin_not_enabled"
                        | "environment_capability_missing"
                        | "tool_disabled_by_user"
                )
            )
        })
        .filter_map(|row| row.get("tool_name").and_then(Value::as_str))
        .map(ToString::to_string)
        .collect();
    if let Some(missing) = obj.get("missing_name").and_then(Value::as_str) {
        if dormant.contains(missing) {
            obj.remove("missing_name");
        }
    }
    let mut parts = Vec::new();
    let existing_notice = s(obj.get("notice"));
    if !existing_notice.is_empty() {
        parts.push(existing_notice);
    }
    for row in evidence {
        parts.push(format!(
            "{} {}",
            s(row.get("message")),
            s(row.get("recovery_hint"))
        ));
    }
    obj.insert("notice".to_string(), Value::String(parts.join(" ")));
    Value::Object(obj)
}

pub fn evaluate_repeated_search_notice(result: &Value, repeat: i64) -> Value {
    if repeat < 2 {
        return json!({"apply": false});
    }
    let exact_recovery = truthy(result.get("already_disclosed"))
        || truthy(result.get("already_visible"))
        || truthy(result.get("resolved_name"));
    if exact_recovery {
        return json!({"apply": true, "exact_recovery": true, "notice": Value::Null});
    }
    if truthy(result.get("capability_availability")) {
        return json!({"apply": true, "exact_recovery": false, "notice": Value::Null});
    }
    json!({
        "apply": true,
        "exact_recovery": false,
        "notice": format!(
            "This exact search has already run {repeat} times in this task against an unchanged \
             catalog — the outcome cannot change. Break the loop: act on the results above, or \
             treat the capability as unavailable this turn and proceed without re-searching."
        ),
    })
}

pub fn build_program_error_envelope_spec(error: &Value, input_shapes: &Value) -> Value {
    const RETRYABLE_CODES: &[&str] = &[
        "syntax_error",
        "javascript_error",
        "unawaited_tools",
        "unresolved_promise",
        "type_error",
        "invalid_call",
        "missing_program_result",
        "unhandled_promise_rejection",
        "output_limit",
        "memory_limit",
        "execution_limit",
    ];
    let raw_code = s(error.get("code"));
    let code = if raw_code.is_empty() {
        "program_error".to_string()
    } else {
        raw_code.clone()
    };
    let retryable = RETRYABLE_CODES.contains(&raw_code.as_str());
    let hint = s(error.get("retry_hint"));
    let next_action = if hint.is_empty() {
        "Completed child calls remain settled. Use tools.inputs to reuse retained data; \
         process or page large results and return the needed findings. Do not repeat completed tool effects."
            .to_string()
    } else {
        hint
    };
    let mut detail = Map::new();
    if let Some(obj) = error.as_object() {
        for (k, v) in obj {
            if !matches!(k.as_str(), "code" | "message" | "retry_hint") {
                detail.insert(k.clone(), v.clone());
            }
        }
    }
    let mut diagnostics = Map::new();
    diagnostics.insert("detail".to_string(), Value::Object(detail));
    if truthy(Some(input_shapes)) {
        diagnostics.insert("inputs".to_string(), input_shapes.clone());
    }
    json!({
        "code": code,
        "retryable": retryable,
        "message": s(error.get("message")),
        "next_action": next_action,
        "diagnostics": Value::Object(diagnostics),
    })
}

// ── project.py helpers ──────────────────────────────────────────────────────

pub fn remote_cmd_for_tool(fn_name: &str) -> Option<&'static str> {
    match fn_name {
        "list_dir" => Some("project_list_dir"),
        "read_files" => Some("project_read_files"),
        "write_file" => Some("project_write_file"),
        "apply_diff" => Some("project_apply_diff"),
        "edit_file" => Some("project_edit_file"),
        "search_files" | "grep_search" => Some("project_grep_search"),
        "find_files" => Some("project_find_files"),
        "run_command" => Some("project_run_command"),
        _ => None,
    }
}

pub fn build_remote_run_command_meta(result: &Value) -> Value {
    let mut output = s(result.get("stdout"));
    let stderr = s(result.get("stderr"));
    if !stderr.is_empty() {
        if !output.is_empty() {
            output.push_str("\n[stderr]\n");
        } else {
            output.push_str("[stderr]\n");
        }
        output.push_str(&stderr);
    }
    let timed_out = truthy(result.get("timed_out"));
    let exit_code = if timed_out {
        Value::String("timeout".to_string())
    } else if let Some(ec) = result.get("exit_code").filter(|v| !v.is_null()) {
        ec.clone()
    } else {
        Value::String("?".to_string())
    };
    json!({
        "output": output.trim(),
        "exitCode": exit_code,
        "timedOut": timed_out,
    })
}

pub fn build_fabric_tool_args(
    access_kind: &str,
    fn_name: &str,
    fn_args: &Value,
    rel_inside: &str,
) -> Value {
    let mut args = fn_args.as_object().cloned().unwrap_or_default();
    let target = if rel_inside.is_empty() {
        "."
    } else {
        rel_inside
    };
    if access_kind == "local" {
        if fn_name == "read_files" {
            if let Some(reads) = fn_args.get("reads").and_then(Value::as_array) {
                let mapped: Vec<Value> = reads
                    .iter()
                    .map(|item| {
                        let mut m = item.as_object().cloned().unwrap_or_default();
                        m.insert("path".to_string(), Value::String(target.to_string()));
                        Value::Object(m)
                    })
                    .collect();
                args.insert("reads".to_string(), Value::Array(mapped));
            } else if fn_args.get("paths").and_then(Value::as_array).is_some() {
                args.insert("reads".to_string(), json!([{"path": target}]));
                args.remove("paths");
            }
        } else if fn_name == "run_command" {
            if !rel_inside.is_empty() {
                args.insert("cwd".to_string(), Value::String(rel_inside.to_string()));
            }
        } else if args.contains_key("path") {
            args.insert("path".to_string(), Value::String(target.to_string()));
        }
    } else if access_kind == "native" {
        if fn_name == "read_files" {
            if let Some(reads) = fn_args.get("reads").and_then(Value::as_array) {
                let mapped: Vec<Value> = reads
                    .iter()
                    .map(|item| {
                        let mut m = item.as_object().cloned().unwrap_or_default();
                        m.insert("path".to_string(), Value::String(target.to_string()));
                        Value::Object(m)
                    })
                    .collect();
                args.insert("reads".to_string(), Value::Array(mapped));
            } else if fn_args.get("paths").and_then(Value::as_array).is_some() {
                args.insert("paths".to_string(), json!([target]));
            }
        } else if fn_name == "edit_file" {
            if let Some(edits) = fn_args.get("edits").and_then(Value::as_array) {
                let mapped: Vec<Value> = edits
                    .iter()
                    .map(|e| {
                        if let Some(mut m) = e.as_object().cloned() {
                            m.insert("path".to_string(), Value::String(rel_inside.to_string()));
                            Value::Object(m)
                        } else {
                            e.clone()
                        }
                    })
                    .collect();
                args.insert("edits".to_string(), Value::Array(mapped));
            }
        } else if args.contains_key("path") {
            args.insert("path".to_string(), Value::String(target.to_string()));
        }
    }
    Value::Object(args)
}

pub fn build_batch_gate_skip_note(kind: &str, skipped: usize, paths: &[String]) -> String {
    let joined = paths.join(", ");
    if kind == "stale" {
        format!(
            "Write-freshness guard: skipped {skipped} edit(s) targeting file(s) changed on disk \
             since this conversation last read/wrote them: {joined}. See indexed execution results \
             below. read_files the skipped path(s), reconcile against the current content, then \
             re-issue the skipped edit(s)."
        )
    } else {
        format!(
            "Read-before-edit gate: skipped {skipped} edit(s) targeting unread file(s): {joined}. \
             See indexed execution results below. read_files those path(s) this turn, then \
             re-issue the skipped edit(s) NEXT turn (a sibling read_files in the same parallel \
             batch does not count)."
        )
    }
}

// ── code_exec.py / poll.py / _background_command.py helpers ─────────────────

pub fn format_check_background_result(
    command_id: &str,
    info: &Value,
    live_commands: &[Value],
    wait_s: f64,
    wait_cap_s: f64,
    cap_advice: &str,
) -> Value {
    if info.is_null() {
        let tool_content = if !live_commands.is_empty() {
            let ids: Vec<String> = live_commands
                .iter()
                .take(8)
                .map(|c| format!("{} ({})", s(c.get("command_id")), s(c.get("status"))))
                .collect();
            format!(
                "Unknown background command: {command_id}. This session's background commands: {}",
                ids.join(", ")
            )
        } else {
            format!(
                "Unknown background command: {command_id}. No background commands exist for this session."
            )
        };
        return json!({
            "found": false,
            "tool_content": tool_content,
            "title": command_id,
            "snippet": "Not found or expired",
            "badge": "error",
        });
    }
    let status = s(info.get("status"));
    let elapsed_s = info.get("elapsed_s").cloned().unwrap_or(json!(0));
    let elapsed_str = match &elapsed_s {
        Value::String(st) => st.clone(),
        other => other.to_string(),
    };
    let cmd = s(info.get("command"));
    let result_raw = s(info.get("result"));
    let mut tool_content = if status == "completed" {
        let result_text = if result_raw.is_empty() {
            "(no output)"
        } else {
            result_raw.as_str()
        };
        let elapsed = if elapsed_s.is_null() {
            String::new()
        } else {
            format!(" (elapsed {elapsed_str}s)")
        };
        format!("Background command {command_id} completed{elapsed}:\n\n{result_text}")
    } else {
        format!(
            "Background command {command_id} is still running (elapsed {elapsed_str}s). Command: {}",
            truncate_chars(&cmd, 200)
        )
    };
    if status != "completed" && wait_s != 0.0 {
        let waited = wait_s.min(wait_cap_s);
        let fmt_g = |x: f64| {
            if (x - x.trunc()).abs() < 1e-9 {
                format!("{}", x as i64)
            } else {
                format!("{x}")
            }
        };
        let clamp = if wait_s > wait_cap_s {
            format!(" (wait_s clamped to {}s)", fmt_g(wait_cap_s))
        } else {
            String::new()
        };
        tool_content.push_str(&format!(
            "\n\nWaited {}s{clamp}. {cap_advice}",
            fmt_g(waited)
        ));
    }
    json!({
        "found": true,
        "completed": status == "completed",
        "tool_content": tool_content,
        "title": format!("{command_id}: {status}"),
        "snippet": if elapsed_s.is_null() { status.clone() } else { format!("elapsed {elapsed_str}s") },
        "badge": if status == "completed" { "done" } else { "running" },
        "extra": {
            "commandId": command_id,
            "command": cmd,
            "status": status,
            "elapsedS": elapsed_s,
            "result": info.get("result").cloned().unwrap_or(Value::Null),
        },
    })
}

pub fn build_poll_foreign_refusal(fn_name: &str, refused: &[String]) -> Value {
    let authority = if fn_name == "kill" {
        "stop only background commands (bg_* handles) it started itself; stopping other work is \
         its coordinator's authority. Nothing was stopped."
    } else {
        "poll only background commands (bg_* handles) it started itself; waiting on another \
         agent, task or command could deadlock its coordinator. Nothing was read or waited on."
    };
    json!({
        "code": "background_handle_not_owned",
        "retryable": false,
        "message": format!("{fn_name} refused {}: a delegated worker can {authority}", refused.join(", ")),
        "next_action": "Pass only bg_* ids from your own run_command(background=true) receipts; poll with no id lists them. Report any other handle in your final result for your coordinator.",
        "source": if fn_name == "kill" { "Kill" } else { "Poll" },
    })
}

pub fn format_kill_handle_outcome(
    handle_id: &str,
    kind: &str,
    status: &str,
    killed_ok: bool,
    cancelled_pending: bool,
) -> Value {
    let (line, killed) = match kind {
        "command" => {
            if status == "completed" {
                (format!("{handle_id}: already finished."), false)
            } else if killed_ok {
                (
                    format!("{handle_id}: kill signalled (background command; process tree receives SIGTERM then SIGKILL)."),
                    true,
                )
            } else {
                (format!("{handle_id}: could not be killed."), false)
            }
        }
        "swarm" => {
            if matches!(status, "completed" | "failed" | "cancelled") {
                (format!("{handle_id}: already finished ({status})."), false)
            } else if status == "pending" && cancelled_pending {
                (
                    format!("{handle_id}: cancelled before it started (swarm agent)."),
                    true,
                )
            } else if !matches!(status, "running" | "retrying") {
                let st = if status.is_empty() { "pending" } else { status };
                (
                    format!("{handle_id}: cannot kill — the agent is {st}, not running. The whole swarm stops with the task's Stop."),
                    false,
                )
            } else if killed_ok {
                (format!("{handle_id}: kill signalled (swarm agent)."), true)
            } else {
                (format!("{handle_id}: could not be killed."), false)
            }
        }
        "task" => (
            format!("{handle_id}: cannot kill a task in another conversation from here — use that conversation's Stop control."),
            false,
        ),
        _ => (
            format!("{handle_id}: unknown handle. Call poll with no arguments to list what is running."),
            false,
        ),
    };
    json!({"line": line, "killed": killed})
}

fn background_completion_prefix(command_id: &str) -> String {
    format!(
        "<background-command id=\"{command_id}\" status=\"completed\">\n\
         A background command has finished. This is its authoritative result; do not rerun it \
         merely to obtain the exit status.\n\n"
    )
}

const BACKGROUND_COMPLETION_SUFFIX: &str = "\n</background-command>";

pub fn background_completion_body<'a>(command_id: &str, payload: &'a str) -> Option<&'a str> {
    payload.strip_prefix(&background_completion_prefix(command_id))?
        .strip_suffix(BACKGROUND_COMPLETION_SUFFIX)
}

pub fn build_background_completion_envelope(
    command_id: &str,
    command: &str,
    result: &str,
    status_fields: &Value,
) -> Value {
    let body = if result.is_empty() {
        format!("$ {command}\n\n[no result returned]")
    } else {
        result.to_string()
    };
    let payload = format!(
        "{}{body}{BACKGROUND_COMPLETION_SUFFIX}", background_completion_prefix(command_id),
    );
    let mut record = Map::new();
    record.insert(
        "commandId".to_string(),
        Value::String(truncate_chars(command_id, 128)),
    );
    record.insert("status".to_string(), Value::String("completed".to_string()));
    record.insert(
        "command".to_string(),
        Value::String(truncate_chars(command, 2000)),
    );
    record.insert(
        "resultPreview".to_string(),
        Value::String(truncate_chars(result, 2000)),
    );
    record.insert(
        "resultTruncated".to_string(),
        Value::Bool(result.chars().count() > 2000),
    );
    if let Some(obj) = status_fields.as_object() {
        for (k, v) in obj {
            record.insert(k.clone(), v.clone());
        }
    }
    let rec_val = Value::Object(record);
    json!({
        "payload": payload,
        "record": rec_val,
        "item": {
            "value": payload,
            "mode": "background-command",
            "priority": "next",
            "commandId": command_id,
            "command": command,
            "backgroundCommand": rec_val,
        },
    })
}

// ── misc/_human.py and misc/_agents.py helpers ──────────────────────────────

pub fn requests_nonblocking(fn_args: &Value) -> bool {
    match fn_args.get("blocking") {
        Some(Value::Bool(false)) => true,
        Some(Value::String(st)) => st.trim().eq_ignore_ascii_case("false"),
        _ => false,
    }
}

pub fn build_ask_human_batch_summary(questions: &[Value]) -> String {
    let mut summary = String::from("Multiple questions (batch form):");
    for (i, q) in questions.iter().enumerate() {
        let qtext = truncate_chars(&s(q.get("question")), 200);
        summary.push_str(&format!("\n{}. {qtext}", i + 1));
    }
    summary
}

pub fn clip_human_text(text: &str, limit: usize) -> String {
    if text.is_empty() || text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub fn build_todo_write_meta(
    todos: &[Value],
    state: &Value,
    outcome: &Value,
    tool_content: &str,
) -> Value {
    let total = todos.len();
    let done = todos
        .iter()
        .filter(|t| t.get("status").and_then(Value::as_str) == Some("completed"))
        .count();
    let in_prog = todos
        .iter()
        .filter(|t| t.get("status").and_then(Value::as_str) == Some("in_progress"))
        .count();
    let rejected = truthy(outcome.get("rejected"));
    let no_op = truthy(outcome.get("no_op"));
    let badge = if rejected {
        "rejected".to_string()
    } else if no_op {
        "unchanged".to_string()
    } else if total > 0 {
        format!("{done}/{total}")
    } else {
        "cleared".to_string()
    };
    let title = if total > 0 {
        format!("Checklist · {done}/{total} done")
    } else {
        "Checklist cleared".to_string()
    };
    let mut extra = Map::new();
    extra.insert("todos".to_string(), Value::Array(todos.to_vec()));
    extra.insert("todoState".to_string(), state.clone());
    extra.insert("todoNoop".to_string(), Value::Bool(no_op));
    extra.insert("todoRejected".to_string(), Value::Bool(rejected));
    extra.insert(
        "todoRejectReason".to_string(),
        Value::String(s(outcome.get("reason"))),
    );
    extra.insert(
        "todoUpdateCount".to_string(),
        state.get("update_count").cloned().unwrap_or(json!(0)),
    );
    extra.insert(
        "todoExplanation".to_string(),
        Value::String(s(state.get("explanation"))),
    );
    if let Some(board) = outcome
        .get("publication")
        .and_then(|p| p.get("coordinatorProgress"))
        .filter(|v| truthy(Some(v)))
    {
        extra.insert("coordinatorProgress".to_string(), board.clone());
    }
    json!({
        "total": total,
        "done": done,
        "in_prog": in_prog,
        "title": title,
        "snippet": truncate_chars(tool_content, 200),
        "badge": badge,
        "extra": Value::Object(extra),
    })
}

pub fn compute_swarm_badge(fn_name: &str, fn_args: &Value) -> String {
    match fn_name {
        "spawn_agents" => {
            let n = fn_args
                .get("agents")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            format!("{n} agents")
        }
        "await_agents" => {
            let n = fn_args
                .get("ids")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            if n > 0 {
                format!("await {n}")
            } else {
                "await all".to_string()
            }
        }
        "get_agent_result" => {
            if let Some(arr) = fn_args.get("agent_ids").and_then(Value::as_array) {
                if arr.len() > 1 {
                    return format!("{} results", arr.len());
                }
                if let Some(first) = arr.first() {
                    return truncate_chars(&s(Some(first)), 8);
                }
            }
            let aid = s(fn_args.get("agent_id"));
            let label = if aid.is_empty() { "?" } else { aid.as_str() };
            truncate_chars(label, 8)
        }
        "store_artifact" => "store".to_string(),
        "read_artifact" => "read".to_string(),
        "list_artifacts" => "list".to_string(),
        _ => "swarm".to_string(),
    }
}

pub fn extract_spawn_launch_receipt(tool_content: &str) -> Value {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(tool_content) else {
        return Value::Null;
    };
    if map.get("status").and_then(Value::as_str) != Some("async_launched") {
        return Value::Null;
    }
    let Some(Value::Array(agents)) = map.get("agents") else {
        return Value::Null;
    };
    json!({"status": "async_launched", "agents": agents})
}

// ── RPC entry points ────────────────────────────────────────────────────────

pub fn rpc_build_gateway_receipt_from_round(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_gateway_receipt_from_round(
        payload.get("call").unwrap_or(&Value::Null),
        payload.get("row").unwrap_or(&Value::Null),
        payload.get("delivered_output").unwrap_or(&Value::Null),
        as_i64(payload.get("duration_ms")).unwrap_or(0),
        payload.get("approval").unwrap_or(&Value::Null),
        payload.get("internal_delivery").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_build_batch_rejected_receipts(payload: &Value) -> Result<Value, RpcError> {
    let prepared = payload
        .get("prepared")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(build_batch_rejected_receipts(
        &prepared,
        payload.get("first_error").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_mint_program_run_record(payload: &Value) -> Result<Value, RpcError> {
    let used_ids: Vec<String> = payload
        .get("used_ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();
    Ok(mint_program_run_record(
        &s(payload.get("provider_call_id")),
        &s(payload.get("source")),
        &used_ids,
        payload.get("t_start").unwrap_or(&Value::Null),
        as_i64(payload.get("max_source_bytes")).unwrap_or(0),
        as_i64(payload.get("max_calls")).unwrap_or(0),
        as_i64(payload.get("max_output_bytes")).unwrap_or(0),
    ))
}

pub fn rpc_merge_capability_availability(payload: &Value) -> Result<Value, RpcError> {
    let evidence = payload
        .get("evidence")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(merge_capability_availability(
        payload.get("result").unwrap_or(&Value::Null),
        &evidence,
        truthy(payload.get("is_browser")),
    ))
}

pub fn rpc_evaluate_repeated_search_notice(payload: &Value) -> Result<Value, RpcError> {
    Ok(evaluate_repeated_search_notice(
        payload.get("result").unwrap_or(&Value::Null),
        as_i64(payload.get("repeat")).unwrap_or(0),
    ))
}

pub fn rpc_build_program_error_envelope_spec(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_program_error_envelope_spec(
        payload.get("error").unwrap_or(&Value::Null),
        payload.get("input_shapes").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_build_remote_run_command_meta(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_remote_run_command_meta(
        payload.get("result").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_build_fabric_tool_args(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_fabric_tool_args(
        &s(payload.get("access_kind")),
        &s(payload.get("fn_name")),
        payload.get("fn_args").unwrap_or(&Value::Null),
        &s(payload.get("rel_inside")),
    ))
}

pub fn rpc_build_batch_gate_skip_note(payload: &Value) -> Result<Value, RpcError> {
    let paths: Vec<String> = payload
        .get("paths")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();
    Ok(Value::String(build_batch_gate_skip_note(
        &s(payload.get("kind")),
        payload.get("skipped").and_then(Value::as_u64).unwrap_or(0) as usize,
        &paths,
    )))
}

pub fn rpc_format_check_background_result(payload: &Value) -> Result<Value, RpcError> {
    let live = payload
        .get("live_commands")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(format_check_background_result(
        &s(payload.get("command_id")),
        payload.get("info").unwrap_or(&Value::Null),
        &live,
        payload.get("wait_s").and_then(Value::as_f64).unwrap_or(0.0),
        payload
            .get("wait_cap_s")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        &s(payload.get("cap_advice")),
    ))
}

pub fn rpc_build_poll_foreign_refusal(payload: &Value) -> Result<Value, RpcError> {
    let refused: Vec<String> = payload
        .get("refused")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| s(Some(v))).collect())
        .unwrap_or_default();
    Ok(build_poll_foreign_refusal(
        &s(payload.get("fn_name")),
        &refused,
    ))
}

pub fn rpc_format_kill_handle_outcome(payload: &Value) -> Result<Value, RpcError> {
    Ok(format_kill_handle_outcome(
        &s(payload.get("handle_id")),
        &s(payload.get("kind")),
        &s(payload.get("status")),
        truthy(payload.get("killed_ok")),
        truthy(payload.get("cancelled_pending")),
    ))
}

pub fn rpc_build_background_completion_envelope(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_background_completion_envelope(
        &s(payload.get("command_id")),
        &s(payload.get("command")),
        &s(payload.get("result")),
        payload.get("status_fields").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_requests_nonblocking(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::Bool(requests_nonblocking(
        payload.get("fn_args").unwrap_or(&Value::Null),
    )))
}

pub fn rpc_build_ask_human_batch_summary(payload: &Value) -> Result<Value, RpcError> {
    let questions = payload
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(Value::String(build_ask_human_batch_summary(&questions)))
}

pub fn rpc_clip_human_text(payload: &Value) -> Result<Value, RpcError> {
    let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(2000) as usize;
    Ok(Value::String(clip_human_text(
        &s(payload.get("text")),
        limit,
    )))
}

pub fn rpc_build_todo_write_meta(payload: &Value) -> Result<Value, RpcError> {
    let todos = payload
        .get("todos")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(build_todo_write_meta(
        &todos,
        payload.get("state").unwrap_or(&Value::Null),
        payload.get("outcome").unwrap_or(&Value::Null),
        &s(payload.get("tool_content")),
    ))
}

pub fn rpc_compute_swarm_badge(payload: &Value) -> Result<Value, RpcError> {
    Ok(Value::String(compute_swarm_badge(
        &s(payload.get("fn_name")),
        payload.get("fn_args").unwrap_or(&Value::Null),
    )))
}

pub fn rpc_extract_spawn_launch_receipt(payload: &Value) -> Result<Value, RpcError> {
    Ok(extract_spawn_launch_receipt(
        &s(payload.get("tool_content")),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mint_program_run_dedupes_id() {
        let rec = mint_program_run_record(
            "call_1",
            "execute_program",
            &["call_1".to_string()],
            &json!(100),
            1000,
            20,
            4096,
        );
        assert_eq!(rec["callId"], "call_1__tofu_local_2");
        assert_eq!(rec["gatewayCallId"], "call_1");
    }

    #[test]
    fn swarm_badge_and_human_helpers() {
        assert_eq!(
            compute_swarm_badge("spawn_agents", &json!({"agents": [1, 2, 3]})),
            "3 agents"
        );
        assert!(requests_nonblocking(&json!({"blocking": "False"})));
        assert!(!requests_nonblocking(&json!({"blocking": true})));
        assert_eq!(clip_human_text("abcdef", 4), "abc…");
    }
}
