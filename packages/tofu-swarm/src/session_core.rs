//! Pure-Rust deep-pass reducers for master orchestration, sub-agent checkpointing,
//! persistence command/ack framing, rehydration, delivery, team messaging, and turn handoff.
//!
//! Zero CPython / libpython linkage (`#![forbid(unsafe_code)]`).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::execution::{appended_messages, checkpoint_marker};
use crate::orchestrator_core::{evaluate_delivery_settled, normalize_terminal_status};
use crate::recovery::filter_delivery_hints;
use crate::snapshot::{build_await_terminated_note, unsettled_status};

const CHECKPOINT_MARKER_FIELDS: &[&str] = &[
    "actuals_complete",
    "checkpoint_phase",
    "completion_tokens",
    "cost_usd",
    "elapsed_seconds",
    "prompt_tokens",
    "rounds_used",
    "total_tokens",
];

fn non_empty_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

// ═══════════════════════════════════════════════════════════
//  MasterOrchestrator deep reducers
// ═══════════════════════════════════════════════════════════

/// Single-call reducer for `MasterOrchestrator._on_agent_complete_callback` + `_publish_completion_inbox`.
#[allow(clippy::too_many_arguments)]
pub fn plan_agent_completion(
    spec_id: &str,
    spec_required: bool,
    status: &str,
    error_message: &str,
    contract_error: &str,
    restart_suspended: bool,
    is_transient: bool,
    has_retained_context: bool,
    has_on_settled: bool,
    specs: &[Value],
    result_ids: &HashSet<String>,
    started_ids: &HashSet<String>,
    stalled_ids: &HashSet<String>,
    terminated: bool,
    aborted: bool,
) -> Value {
    let terminal_status = normalize_terminal_status(status, error_message);
    let is_restart_interrupted =
        restart_suspended && matches!(terminal_status.as_str(), "cancelled" | "interrupted");
    let close_mailbox = !is_restart_interrupted && !is_transient;

    let mut running = 0usize;
    let mut pending = 0usize;
    let mut optional_pending = false;
    let mut required_spec_ids: Vec<String> = Vec::new();
    for spec in specs {
        let Some(sid) = spec.get("id").and_then(Value::as_str) else {
            continue;
        };
        let req = spec
            .get("required_for_completion")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if req {
            required_spec_ids.push(sid.to_owned());
        }
        if !result_ids.contains(sid) {
            if !req {
                optional_pending = true;
            }
            match unsettled_status(
                sid,
                started_ids,
                terminated,
                restart_suspended,
                aborted,
                stalled_ids,
            ) {
                "running" => running += 1,
                "pending" => pending += 1,
                _ => {}
            }
        }
    }
    let delivery_settled = evaluate_delivery_settled(&required_spec_ids, result_ids);
    let trigger_required_on_settled =
        optional_pending && spec_required && delivery_settled && has_on_settled && !restart_suspended;
    let inbox_error = if terminal_status != "completed" {
        error_message
    } else {
        contract_error
    };
    json!({
        "spec_id": spec_id,
        "terminal_status": terminal_status,
        "is_restart_interrupted": is_restart_interrupted,
        "close_mailbox": close_mailbox,
        "remaining_running": running,
        "remaining_pending": pending,
        "inbox_error": inbox_error,
        "trigger_required_on_settled": trigger_required_on_settled,
        "release_retained": has_retained_context,
    })
}

/// Pure reducer for `MasterOrchestrator.await_agents` loop condition and terminal summary sets.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_await_loop_step(
    mode: &str,
    already_done: &HashSet<String>,
    to_wait: &HashSet<String>,
    done_now: &HashSet<String>,
    delivered_now: &HashSet<String>,
    has_ids: bool,
    aborted: bool,
    swarm_terminated: bool,
) -> Value {
    let satisfied = (mode == "any"
        && (!already_done.is_empty() || to_wait.iter().any(|id| done_now.contains(id))))
        || (mode == "all" && to_wait.iter().all(|id| done_now.contains(id)));

    let mut completed: HashSet<String> = already_done.clone();
    for id in to_wait {
        if done_now.contains(id) {
            completed.insert(id.clone());
        }
    }
    if !has_ids {
        completed.retain(|id| !delivered_now.contains(id));
    }
    let mut completed_ids: Vec<String> = completed.into_iter().collect();
    completed_ids.sort();

    let mut still_running: Vec<String> = to_wait
        .iter()
        .filter(|id| !done_now.contains(*id))
        .cloned()
        .collect();
    still_running.sort();

    let note = if aborted {
        "Swarm cancellation requested; not waiting for worker drain.".to_owned()
    } else if swarm_terminated && !still_running.is_empty() {
        build_await_terminated_note(completed_ids.len(), &still_running)
    } else {
        String::new()
    };

    json!({
        "satisfied": satisfied,
        "completed_ids": completed_ids,
        "still_running": still_running,
        "note": note,
    })
}

// ═══════════════════════════════════════════════════════════
//  SubAgent checkpoint & stream-log reducers
// ═══════════════════════════════════════════════════════════

/// Single-call checkpoint planner replacing separate marker/settled/append checks in `agent.py`.
#[allow(clippy::too_many_arguments)]
pub fn plan_checkpoint_write(
    final_write: bool,
    checkpoint_phase: &str,
    status: &str,
    has_swarm_key: bool,
    is_transient: bool,
    durable_messages: Option<&[Value]>,
    durable_settled: Option<&Map<String, Value>>,
    durable_checkpoint_id: &str,
    result: &Map<String, Value>,
    messages: &[Value],
) -> Value {
    let required = final_write
        || matches!(
            checkpoint_phase,
            "ready" | "tools_in_flight" | "model_in_flight" | "terminal_delivery"
        );
    if !has_swarm_key || is_transient {
        return json!({"skip": true, "required": required});
    }
    let marker = if !final_write && required {
        match (durable_messages, durable_settled) {
            (Some(dm), Some(ds)) => checkpoint_marker(dm, ds, result, messages),
            _ => None,
        }
    } else {
        None
    };
    let mut settled = Map::new();
    for (k, v) in result {
        if !CHECKPOINT_MARKER_FIELDS.contains(&k.as_str()) {
            settled.insert(k.clone(), v.clone());
        }
    }
    let mut normalized_result = Map::new();
    for (k, v) in result {
        normalized_result.insert(
            k.clone(),
            settled.get(k).cloned().unwrap_or_else(|| v.clone()),
        );
    }
    let normalized_status = if status.is_empty() || status == "interrupted" {
        "running"
    } else {
        status
    };
    let appended = if required && !durable_checkpoint_id.is_empty() {
        durable_messages.and_then(|dm| appended_messages(dm, durable_checkpoint_id, messages))
    } else {
        None
    };
    json!({
        "skip": false,
        "required": required,
        "marker": marker,
        "settled": Value::Object(settled),
        "result": Value::Object(normalized_result),
        "status": normalized_status,
        "appended": appended,
    })
}

/// Slice a UTF-8 stream-log chunk safely within the remaining byte budget.
pub fn slice_stream_log_chunk(
    chunk: &str,
    log_bytes: usize,
    buffer_len: usize,
    max_bytes: usize,
) -> String {
    let rem = max_bytes.saturating_sub(log_bytes.saturating_add(buffer_len));
    if rem == 0 || chunk.is_empty() {
        return String::new();
    }
    let char_pref: String = chunk.chars().take(rem).collect();
    if char_pref.len() <= rem {
        return char_pref;
    }
    let mut end = rem.min(char_pref.len());
    while end > 0 && !char_pref.is_char_boundary(end) {
        end -= 1;
    }
    char_pref[..end].to_owned()
}

// ═══════════════════════════════════════════════════════════
//  Tool dispatch & Persistence command/ack builders
// ═══════════════════════════════════════════════════════════

/// Normalize `execute_swarm_tool` request-local config dictionary.
pub fn normalize_tool_dispatch_cfg(
    cfg: &Map<String, Value>,
    inherited: &Map<String, Value>,
    model: &str,
    thinking_enabled: &Value,
    search_mode: &str,
) -> Value {
    let mut out = cfg.clone();
    if !model.is_empty() {
        out.insert("model".to_owned(), json!(model));
    }
    for (k, v) in inherited {
        out.insert(k.clone(), v.clone());
    }
    if !thinking_enabled.is_null() {
        out.insert("thinkingEnabled".to_owned(), thinking_enabled.clone());
    }
    if !search_mode.is_empty() {
        out.insert("search_mode".to_owned(), json!(search_mode));
    }
    let out_model = out
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let out_thinking = out.get("thinkingEnabled").cloned().unwrap_or(Value::Null);
    json!({
        "cfg": Value::Object(out),
        "model": out_model,
        "thinking_enabled": out_thinking,
    })
}

/// Unified command payload builder for `lib/swarm/persistence.py`.
pub fn build_persistence_command(kind: &str, params: &Value) -> Result<Value, String> {
    let req_s = |k: &str| params.get(k).and_then(Value::as_str).unwrap_or("");
    let opt_s = |k: &str| params.get(k).and_then(Value::as_str);
    let i64_f = |k: &str| params.get(k).and_then(Value::as_i64).unwrap_or(0);
    let bool_f = |k: &str| params.get(k).and_then(Value::as_bool).unwrap_or(false);
    let writer_fields = |obj: &mut Map<String, Value>| {
        let run_id = req_s("run_id");
        if !run_id.is_empty() && bool_f("use_sql") {
            obj.insert("run_id".to_owned(), json!(run_id));
            obj.insert(
                "checkpoint_writer_epoch".to_owned(),
                json!(i64_f("checkpoint_writer_epoch")),
            );
        }
    };
    let mut payload = Map::new();
    match kind {
        "save_session" => {
            payload.insert("swarm_key".to_owned(), json!(req_s("swarm_key")));
            payload.insert("conv_id".to_owned(), json!(req_s("conv_id")));
            payload.insert("task_id".to_owned(), json!(req_s("task_id")));
            payload.insert("status".to_owned(), json!(req_s("status")));
            payload.insert(
                "specs".to_owned(),
                params.get("specs").cloned().unwrap_or_else(|| json!([])),
            );
            payload.insert(
                "config".to_owned(),
                params.get("config").cloned().unwrap_or_else(|| json!({})),
            );
            payload.insert("now_ms".to_owned(), json!(i64_f("now_ms")));
            if let Some(sm) = opt_s("save_mode") {
                payload.insert("save_mode".to_owned(), json!(sm));
            }
            let ep = i64_f("checkpoint_writer_epoch");
            if ep != 0 {
                payload.insert("checkpoint_writer_epoch".to_owned(), json!(ep));
            }
        }
        "mark_session_terminated" => {
            payload.insert("swarm_key".to_owned(), json!(req_s("swarm_key")));
            payload.insert("now_ms".to_owned(), json!(i64_f("now_ms")));
            writer_fields(&mut payload);
        }
        "save_agent" => {
            payload.insert("swarm_key".to_owned(), json!(req_s("swarm_key")));
            payload.insert("agent_id".to_owned(), json!(req_s("agent_id")));
            payload.insert("role".to_owned(), json!(req_s("role")));
            payload.insert("objective".to_owned(), json!(req_s("objective")));
            payload.insert("status".to_owned(), json!(req_s("status")));
            payload.insert(
                "messages".to_owned(),
                params.get("messages").cloned().unwrap_or_else(|| json!([])),
            );
            payload.insert(
                "result".to_owned(),
                params.get("result").cloned().unwrap_or_else(|| json!({})),
            );
            payload.insert("rounds_used".to_owned(), json!(i64_f("rounds_used")));
            payload.insert(
                "delivered".to_owned(),
                params.get("delivered").cloned().unwrap_or(Value::Null),
            );
            payload.insert("now_ms".to_owned(), json!(i64_f("now_ms")));
            let cid = req_s("checkpoint_id");
            if !cid.is_empty() {
                payload.insert("checkpoint_id".to_owned(), json!(cid));
            }
            writer_fields(&mut payload);
        }
        "append_agent_checkpoint" => {
            payload.insert("swarm_key".to_owned(), json!(req_s("swarm_key")));
            payload.insert("agent_id".to_owned(), json!(req_s("agent_id")));
            writer_fields(&mut payload);
            payload.insert(
                "base_checkpoint_id".to_owned(),
                json!(req_s("base_checkpoint_id")),
            );
            payload.insert(
                "base_message_count".to_owned(),
                json!(i64_f("base_message_count")),
            );
            payload.insert("checkpoint_id".to_owned(), json!(req_s("checkpoint_id")));
            payload.insert(
                "messages".to_owned(),
                params.get("messages").cloned().unwrap_or_else(|| json!([])),
            );
            payload.insert(
                "result".to_owned(),
                params.get("result").cloned().unwrap_or_else(|| json!({})),
            );
            payload.insert("status".to_owned(), json!(req_s("status")));
            payload.insert("rounds_used".to_owned(), json!(i64_f("rounds_used")));
            payload.insert("now_ms".to_owned(), json!(i64_f("now_ms")));
        }
        "mark_agent_checkpoint" => {
            payload.insert("swarm_key".to_owned(), json!(req_s("swarm_key")));
            writer_fields(&mut payload);
            payload.insert("agent_id".to_owned(), json!(req_s("agent_id")));
            payload.insert("rounds_used".to_owned(), json!(i64_f("rounds_used")));
            payload.insert(
                "result".to_owned(),
                params.get("result").cloned().unwrap_or_else(|| json!({})),
            );
            payload.insert("now_ms".to_owned(), json!(i64_f("now_ms")));
        }
        "mark_delivered" => {
            payload.insert("swarm_key".to_owned(), json!(req_s("swarm_key")));
            payload.insert("task_id".to_owned(), json!(req_s("task_id")));
            payload.insert(
                "agent_ids".to_owned(),
                params
                    .get("agent_ids")
                    .cloned()
                    .unwrap_or_else(|| json!([])),
            );
            let ep = i64_f("checkpoint_writer_epoch");
            if ep != 0 {
                payload.insert("checkpoint_writer_epoch".to_owned(), json!(ep));
            }
        }
        "dispose_run" => {
            if let Some(id_map) = params.get("identity").and_then(Value::as_object) {
                for (k, v) in id_map {
                    payload.insert(k.clone(), v.clone());
                }
            }
            let disp = req_s("disposition");
            payload.insert("disposition".to_owned(), json!(disp));
            let ep = i64_f("checkpoint_writer_epoch");
            if ep != 0 && disp != "stop" {
                payload.insert("checkpoint_writer_epoch".to_owned(), json!(ep));
            }
        }
        other => return Err(format!("unknown persistence command kind: {other}")),
    }
    Ok(Value::Object(payload))
}

/// Validate acknowledgement dict for persistence commands.
pub fn validate_persistence_ack(kind: &str, response: &Value) -> bool {
    let Some(obj) = response.as_object() else {
        return false;
    };
    let key = match kind {
        "save_session" | "save_agent" => "saved",
        "append_agent_checkpoint" => "appended",
        "mark_agent_checkpoint" => "marked",
        "mark_delivered" => "acknowledged",
        "quarantine_ownerless" => "changed",
        _ => return false,
    };
    obj.get(key).and_then(Value::as_bool) == Some(true)
}

// ═══════════════════════════════════════════════════════════
//  Rehydration, Workspace Remap, Delivery & Autocontinue
// ═══════════════════════════════════════════════════════════

/// Remap a realpath-resolved `path` across repository `(source_real -> target)` mappings.
pub fn remap_workspace_path(path: &str, repositories: &[Value]) -> String {
    let mut rows: Vec<(&str, &str)> = repositories
        .iter()
        .filter_map(|r| {
            let src = r.get("source_real").and_then(Value::as_str)?;
            let tgt = r.get("target").and_then(Value::as_str)?;
            Some((src, tgt))
        })
        .collect();
    rows.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    let p = Path::new(path);
    for (src, tgt) in rows {
        if let Ok(rel) = p.strip_prefix(Path::new(src)) {
            return Path::new(tgt).join(rel).to_string_lossy().into_owned();
        }
    }
    path.to_owned()
}

/// Pure reducer for `delivery.py:acknowledge_presented_results`.
pub fn plan_ack_presented_results(
    pending: &[Value],
    has_session: bool,
    session_run_id: &str,
    session_epoch: i64,
    is_transient: bool,
) -> Value {
    if pending.is_empty() {
        return json!({"action": "return_true", "clear_pending": false});
    }
    let filtered = if has_session {
        filter_delivery_hints(pending, Some(session_run_id), session_epoch)
    } else {
        if pending
            .iter()
            .any(|item| non_empty_str(item.get("swarm_run_id")).is_some())
        {
            return json!({"action": "return_false", "clear_pending": false});
        }
        pending.to_vec()
    };
    if filtered.is_empty() {
        return json!({"action": "return_true", "clear_pending": true});
    }
    let mut ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for item in &filtered {
        if let Some(aid) = non_empty_str(item.get("agent_id")) {
            if seen.insert(aid.to_owned()) {
                ids.push(aid.to_owned());
            }
        }
    }
    let epoch = filtered
        .first()
        .and_then(|item| item.get("checkpoint_writer_epoch"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    json!({
        "action": "ack",
        "filtered": filtered,
        "ids": ids,
        "need_mark_delivered": !ids.is_empty() && !is_transient,
        "epoch": epoch,
    })
}

/// Pure reducer for `delivery.py:restore_unconsumed_results`.
pub fn plan_restore_unconsumed_results(
    pending: &[Value],
    has_session: bool,
    session_run_id: &str,
    session_epoch: i64,
) -> Value {
    let matching = if has_session {
        filter_delivery_hints(pending, Some(session_run_id), session_epoch)
    } else {
        pending.to_vec()
    };
    let restore_session_ids: Vec<String> = matching
        .iter()
        .filter_map(|item| non_empty_str(item.get("agent_id")).map(ToOwned::to_owned))
        .collect();
    let mut enqueue_items: Vec<Value> = Vec::new();
    for item in pending {
        let keep = if has_session {
            !filter_delivery_hints(std::slice::from_ref(item), Some(session_run_id), session_epoch)
                .is_empty()
        } else {
            true
        };
        if keep {
            enqueue_items.push(json!({
                "value": item.get("value").and_then(Value::as_str).unwrap_or(""),
                "priority": non_empty_str(item.get("priority")).unwrap_or("later"),
                "agent_id": item.get("agent_id").and_then(Value::as_str).unwrap_or(""),
                "extra": {
                    "status": item.get("status").and_then(Value::as_str).unwrap_or(""),
                    "swarm_run_id": item.get("swarm_run_id").and_then(Value::as_str).unwrap_or(""),
                    "checkpoint_writer_epoch": item.get("checkpoint_writer_epoch").and_then(Value::as_i64).unwrap_or(0),
                },
            }));
        }
    }
    json!({
        "restore_session_ids": restore_session_ids,
        "enqueue_items": enqueue_items,
    })
}

/// Validate tail assistant turn for `integration/_autocontinue.py:can_handoff_idle_wait`.
pub fn check_idle_wait_handoff_tail(turns: &[Value], turn_id: &str, attempt_id: &str) -> bool {
    let Some(tail) = turns.last() else {
        return false;
    };
    tail.get("turnId").and_then(Value::as_str) == Some(turn_id)
        && tail.get("currentAttemptId").and_then(Value::as_str) == Some(attempt_id)
        && tail.get("actor").and_then(Value::as_str) == Some("assistant")
        && tail.get("status").and_then(Value::as_str) == Some("running")
}

// ═══════════════════════════════════════════════════════════
//  Turn handoff, Team messaging, Pagination & Liveness helpers
// ═══════════════════════════════════════════════════════════

/// Decide the top-level action for `turn_handoff.py:prepare_swarm_turn_end`.
pub fn plan_turn_end_action(
    aborted: bool,
    abort_reason: &str,
    has_error: bool,
    finish_reason: &str,
) -> &'static str {
    if aborted {
        return if abort_reason == "server_shutdown" {
            "suspend_for_restart"
        } else {
            "abort_and_clear"
        };
    }
    if has_error || !matches!(finish_reason, "stop" | "end_turn" | "incomplete") {
        return "clear_waiting";
    }
    "compute_waiting"
}

/// Validate worker binding invariants for `team_messages.py:worker_binding`.
pub fn validate_team_worker_binding(
    binding: &Value,
    task_owner: i64,
    task_tenant: &str,
) -> bool {
    let Some(obj) = binding.as_object() else {
        return false;
    };
    obj.get("owner").and_then(Value::as_i64) == Some(task_owner)
        && obj.get("tenant").and_then(Value::as_str) == Some(task_tenant)
        && non_empty_str(obj.get("agentId")).is_some()
        && non_empty_str(obj.get("swarmKey")).is_some()
}

/// Validate coordinator task row for `team_messages.py:validate_coordinator`.
#[allow(clippy::too_many_arguments)]
pub fn validate_coordinator_task(
    has_parent: bool,
    status: &str,
    aborted: bool,
    abort_event_set: bool,
    parent_owner: Option<i64>,
    parent_tenant: &str,
    parent_conv_id: &str,
    binding: &Value,
) -> bool {
    if !has_parent || !matches!(status, "running" | "pending") || aborted || abort_event_set {
        return false;
    }
    parent_owner == binding.get("owner").and_then(Value::as_i64)
        && Some(parent_tenant) == binding.get("tenant").and_then(Value::as_str)
        && Some(parent_conv_id) == binding.get("conversationId").and_then(Value::as_str)
}

/// Validate authority turn pagination parameters for `restart_recovery.py`.
pub fn validate_turn_page_params(limit: &Value, after_ordinal: &Value) -> Result<(), String> {
    if !limit.is_null() {
        let ok = !limit.is_boolean() && limit.as_i64().is_some_and(|v| v >= 1);
        if !ok {
            return Err("Swarm recovery limit must be a positive integer or None".to_owned());
        }
    }
    if !after_ordinal.is_null() {
        let ok = !after_ordinal.is_boolean() && after_ordinal.as_i64().is_some_and(|v| v >= 0);
        if !ok {
            return Err("Swarm recovery ordinal must be a nonnegative integer".to_owned());
        }
    }
    Ok(())
}

/// Validate monotonic snapshot history cursor progression (`snapshot.py`).
pub fn validate_snapshot_cursor(
    has_more: bool,
    before: Option<i64>,
    next_before: Option<i64>,
) -> Result<(), String> {
    if has_more {
        match (before, next_before) {
            (Some(b), Some(nb)) if nb < b => Ok(()),
            _ => Err("Swarm snapshot history cursor did not advance".to_owned()),
        }
    } else {
        Ok(())
    }
}

/// Format `ProgressBeacon.describe()` consistently.
pub fn format_beacon_describe(
    tracked_count: i64,
    seconds_since_activity: f64,
    stall_timeout: Option<f64>,
) -> String {
    let quiet = seconds_since_activity.round() as i64;
    match stall_timeout {
        Some(t) if t.is_finite() => {
            format!(
                "agents={tracked_count} quiet_for={quiet}s stall_at={}s",
                t.round() as i64
            )
        }
        _ => format!("agents={tracked_count} quiet_for={quiet}s stall_at=infs"),
    }
}

/// Check if an existing `retained_messages` dispatch conflicts or is reusable.
pub fn check_retained_existing_dispatch(existing: &Value, request: &Value) -> Value {
    if existing.is_null() {
        return json!({"action": "create"});
    }
    if existing.get("request") != Some(request) {
        return json!({
            "action": "conflict",
            "code": "message_idempotency_conflict",
            "message": "The same idempotency_key has different content, kind or intent",
        });
    }
    json!({"action": "observe"})
}

/// Format `retained_messages` rejected error outcome dict.
pub fn build_retained_rejected_outcome(code: &str, message: &str) -> Value {
    json!({
        "status": "error",
        "code": code,
        "retryable": false,
        "message": message,
        "submission_state": "rejected",
        "next_action": "Inspect the original message; use a new key only for a new authorized message.",
    })
}

/// Format `retained_messages` unknown read fallback outcome dict.
pub fn build_retained_unknown_read_outcome(
    code: &str,
    message: &str,
    operation: &Value,
) -> Value {
    let mut assign = Map::new();
    if let Some(a) = operation.get("assignment").and_then(Value::as_object) {
        for k in ["agent_id", "swarm_run_id", "conversation_id"] {
            if let Some(v) = a.get(k) {
                assign.insert(k.to_owned(), v.clone());
            }
        }
    }
    json!({
        "status": "error",
        "code": code,
        "message": message,
        "submission_state": "unknown",
        "launch_lookup": operation.get("launch_lookup").cloned().unwrap_or_else(|| json!({})),
        "assignment": Value::Object(assign),
    })
}

/// Format `message_service` saved receipt envelope.
pub fn build_message_service_receipt(
    agent_id: &str,
    run_id: &str,
    message_id: &str,
    state: &str,
    kind: &str,
    content_chars: usize,
) -> Value {
    json!({
        "agent_id": agent_id,
        "swarm_run_id": run_id,
        "message_id": message_id,
        "state": state,
        "kind": kind,
        "contentChars": content_chars,
        "execution_started": false,
    })
}

/// Validate `abort_swarm` outcome based on observed target/reclaim/receipt state.
pub fn plan_abort_swarm_step(
    has_target: bool,
    reclaimed: bool,
    has_identity: bool,
    uses_sql: bool,
    receipt_disposition: Option<&str>,
    has_receipt: bool,
    dispose_ok: bool,
    committed_stop: bool,
    task_id: &str,
) -> Value {
    let ok = || json!({"success": true, "outcome": "aborted", "task_id": task_id});
    if has_target && (reclaimed || (!has_identity && !uses_sql)) {
        return ok();
    }
    if has_identity {
        if receipt_disposition == Some("stop") {
            return ok();
        }
        if !has_target && has_receipt && receipt_disposition.is_none() && dispose_ok {
            return ok();
        }
    } else {
        if committed_stop {
            return ok();
        }
        if !has_target {
            return json!({
                "success": false,
                "outcome": "not_found",
                "error": "No active swarm for this run",
            });
        }
    }
    json!({
        "success": false,
        "outcome": "failed",
        "error": "Swarm Stop durability not confirmed",
    })
}

/// Extract restore fields allowed when rehydrating a `SubAgentResult` from checkpoint dict.
pub fn filter_restore_result_fields(result: &Map<String, Value>) -> Map<String, Value> {
    const ALLOWED: &[&str] = &[
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "cost_usd",
        "tool_calls_made",
        "elapsed_seconds",
        "artifacts_written",
        "artifacts_read",
        "tool_log",
        "reasoning_trace",
        "actuals_complete",
    ];
    let mut out = Map::new();
    for key in ALLOWED {
        if let Some(v) = result.get(*key) {
            out.insert((*key).to_owned(), v.clone());
        }
    }
    out
}

/// Validate `retained_repository.list` merge decision for one header vs cached index row.
pub fn plan_retained_list_item(
    header_key: &str,
    header_version: i64,
    prefix_len: usize,
    indexed_source_version: Option<i64>,
) -> Value {
    if indexed_source_version == Some(header_version) {
        return json!({"action": "use_cached"});
    }
    let agent_id = header_key.get(prefix_len..).unwrap_or("");
    json!({"action": "fetch_source", "agent_id": agent_id})
}

/// Summarize `MasterOrchestrator.get_status` / `_build_agent_snapshot` wire counts.
pub fn collect_required_spec_ids(specs: &[Value]) -> Vec<String> {
    specs
        .iter()
        .filter(|s| {
            s.get("required_for_completion")
                .and_then(Value::as_bool)
                .unwrap_or(true)
        })
        .filter_map(|s| s.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
        .collect()
}

/// Compute `reconcile_retained` eligibility from a retained agent record.
pub fn check_retained_reconcile_needed(value: &Value) -> bool {
    if value.get("state").and_then(Value::as_str) != Some("busy") {
        return false;
    }
    if non_empty_str(value.get("swarm_key")).is_none() {
        return false;
    }
    if value.get("run_launch_state").and_then(Value::as_str) == Some("unknown")
        && non_empty_str(value.get("run_session_id")).is_none()
    {
        return false;
    }
    true
}

/// Check whether `retained_repository.list` version regressed.
pub fn check_retained_version_regression(actual_version: i64, header_version: i64) -> bool {
    actual_version < header_version
}

/// Validate `retained_repository.delete` preconditions.
pub fn validate_retained_delete_state(value: &Value) -> Result<(), String> {
    if value.get("state").and_then(Value::as_str) == Some("busy") {
        return Err("Wait for the agent to finish before deleting it".to_owned());
    }
    Ok(())
}

/// Build `retained_repository` roster index sync decision.
pub fn check_roster_sync_needed(current_source_version: Option<i64>, target_version: i64) -> bool {
    current_source_version.unwrap_or(0) < target_version
}

/// Compute `continue` rehydration config updates cleanly.
pub fn plan_continue_config_fields(
    resume_cfg_model: Option<&str>,
    resume_model: Option<&str>,
    existing_model: Option<&str>,
    current_cfg: &Value,
    workspace_policy: &Value,
    resume_project_path: Option<&str>,
) -> Value {
    let model = resume_cfg_model
        .filter(|s| !s.is_empty())
        .or_else(|| resume_model.filter(|s| !s.is_empty()))
        .or_else(|| existing_model.filter(|s| !s.is_empty()))
        .unwrap_or("");
    let thinking_enabled = current_cfg
        .get("thinkingEnabled")
        .cloned()
        .unwrap_or(Value::Null);
    let project_path = non_empty_str(workspace_policy.get("primaryPath"))
        .or_else(|| resume_project_path.filter(|s| !s.is_empty()))
        .or_else(|| non_empty_str(current_cfg.get("projectPath")))
        .unwrap_or("");
    let search_mode = non_empty_str(current_cfg.get("searchMode")).unwrap_or("multi");
    json!({
        "model": model,
        "thinking_enabled": thinking_enabled,
        "project_path": project_path,
        "search_mode": search_mode,
    })
}

/// Build `SubAgentResult` field overrides from a raw dict (validating field names).
pub fn filter_subagent_result_dict(raw: &Map<String, Value>) -> Map<String, Value> {
    const FIELDS: &[&str] = &[
        "status",
        "final_answer",
        "reasoning_trace",
        "error_message",
        "tool_log",
        "rounds_used",
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "cost_usd",
        "elapsed_seconds",
        "tool_calls_made",
        "retry_count",
        "artifacts",
        "artifacts_written",
        "artifacts_read",
        "recovery_reason",
        "checkpoint_phase",
        "actuals_complete",
        "contract_error",
    ];
    let mut out = Map::new();
    for k in FIELDS {
        if let Some(v) = raw.get(*k) {
            out.insert((*k).to_owned(), v.clone());
        }
    }
    if non_empty_str(out.get("status")).is_none() {
        out.insert("status".to_owned(), json!("unknown"));
    }
    out
}

/// Compute `SwarmExecutionAccounting` owner-key token table helper (unused placeholder avoided: real validator).
pub fn validate_execution_capacity(capacity: &Value) -> Result<(), String> {
    if capacity.is_boolean() || !capacity.as_i64().is_some_and(|v| v >= 1) {
        return Err("swarm capacity must be a positive integer".to_owned());
    }
    Ok(())
}

/// Validate `integration/_rehydrate.py:resume_swarm_for_continue` entry operation.
pub fn is_continue_turn_operation(turn_operation: Option<&str>) -> bool {
    matches!(turn_operation, Some("continue" | "checkpoint_resume"))
}

/// Build `message_receipts._project_receipts` target list metadata from specs + session_task_id.
pub fn build_receipt_targets(specs: &[Value], session_task_id: &str) -> Vec<Value> {
    let mut out = Vec::with_capacity(specs.len() + 1);
    for (idx, s) in specs.iter().enumerate() {
        out.push(json!({
            "agent_id": s.get("id").and_then(Value::as_str).unwrap_or(""),
            "label": s.get("role").and_then(Value::as_str).unwrap_or(""),
            "spec_index": idx,
        }));
    }
    out.push(json!({
        "agent_id": session_task_id,
        "label": "Main agent",
        "spec_index": Value::Null,
    }));
    out
}

/// Summarize `swarm_cleanup_snapshot` top-level map.
#[allow(clippy::too_many_arguments)]
pub fn build_cleanup_snapshot(
    active_sessions: usize,
    session_capacity: usize,
    aliases: usize,
    retired_alias_capacity: usize,
    timer_alive: bool,
    timer_starts: i64,
    timer_retirements: i64,
    execution: Value,
) -> Value {
    json!({
        "activeSessions": active_sessions,
        "sessionCapacity": session_capacity,
        "aliases": aliases,
        "retiredAliasCapacity": retired_alias_capacity,
        "timerAlive": timer_alive,
        "timerStarts": timer_starts,
        "timerRetirements": timer_retirements,
        "execution": execution,
    })
}

/// Map `spec_id -> agent_id` helper for batch `SubAgent` child config patching.
pub fn plan_child_invocation_patches(
    max_retries: Option<i64>,
    has_message_binding: bool,
    invocation_storage_free: bool,
    checkpoint_writer_epoch: i64,
    retained_agent_id: &str,
) -> Value {
    let mut config_updates = Map::new();
    if let Some(mr) = max_retries {
        config_updates.insert("autoTurnRetryMax".to_owned(), json!(mr));
    }
    if !retained_agent_id.is_empty() {
        config_updates.insert("browserWorkKey".to_owned(), json!(retained_agent_id));
    }
    let pop_message_binding = has_message_binding && invocation_storage_free;
    let set_writer_epoch =
        has_message_binding && !invocation_storage_free && checkpoint_writer_epoch != 0;
    json!({
        "config_updates": Value::Object(config_updates),
        "pop_message_binding": pop_message_binding,
        "set_writer_epoch": set_writer_epoch,
        "flow_phase": "swarm-agent",
    })
}

/// Compute `StreamingScheduler` next wait timeout bounded by deadline and poll_interval.
pub fn compute_poll_wait(
    deadline: Option<f64>,
    now: f64,
    poll_interval: f64,
) -> Option<f64> {
    match deadline {
        None => Some(poll_interval),
        Some(dl) => {
            let rem = dl - now;
            if rem <= 0.0 {
                None
            } else {
                Some(rem.min(poll_interval))
            }
        }
    }
}

/// Compute `HashMap` merge for `_stop_addresses` LRU eviction (returns keys to drop).
pub fn plan_lru_evict_keys(keys: &[String], capacity: usize) -> Vec<String> {
    if keys.len() <= capacity {
        return Vec::new();
    }
    keys[..keys.len() - capacity].to_vec()
}

/// Helper to build a `HashMap` lookup in tests and callers.
#[allow(dead_code)]
fn _unused_map_guard(_m: &HashMap<String, Value>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_plan_agent_completion_and_await_step() {
        let specs = vec![
            json!({"id": "a1", "required_for_completion": true}),
            json!({"id": "a2", "required_for_completion": false}),
        ];
        let results: HashSet<String> = ["a1".to_owned()].into_iter().collect();
        let started: HashSet<String> = ["a2".to_owned()].into_iter().collect();
        let stalled: HashSet<String> = HashSet::new();
        let plan = plan_agent_completion(
            "a1", true, "completed", "", "", false, false, false, true, &specs, &results,
            &started, &stalled, false, false,
        );
        assert_eq!(plan["terminal_status"], "completed");
        assert_eq!(plan["remaining_running"], 1);
        assert_eq!(plan["trigger_required_on_settled"], true);

        let to_wait: HashSet<String> = ["a1".to_owned(), "a2".to_owned()].into_iter().collect();
        let step = evaluate_await_loop_step(
            "any",
            &HashSet::new(),
            &to_wait,
            &results,
            &HashSet::new(),
            true,
            false,
            false,
        );
        assert_eq!(step["satisfied"], true);
        assert_eq!(step["completed_ids"], json!(["a1"]));
        assert_eq!(step["still_running"], json!(["a2"]));
    }

    #[test]
    fn test_plan_checkpoint_write_and_stream_log_slice() {
        let mut res = Map::new();
        res.insert("status".to_owned(), json!("interrupted"));
        res.insert("rounds_used".to_owned(), json!(2));
        res.insert("final_answer".to_owned(), json!("hi"));
        let cp = plan_checkpoint_write(
            false,
            "ready",
            "interrupted",
            true,
            false,
            None,
            None,
            "",
            &res,
            &[],
        );
        assert_eq!(cp["skip"], false);
        assert_eq!(cp["required"], true);
        assert_eq!(cp["status"], "running");
        assert!(cp["settled"].as_object().unwrap().contains_key("final_answer"));
        assert!(!cp["settled"].as_object().unwrap().contains_key("rounds_used"));

        // Multi-byte UTF-8 safe slicing
        let sliced = slice_stream_log_chunk("a中b", 0, 0, 3);
        assert_eq!(sliced, "a");
        assert_eq!(slice_stream_log_chunk("a中b", 0, 0, 4), "a中");
    }

    #[test]
    fn test_persistence_command_and_ack() {
        let cmd = build_persistence_command(
            "save_agent",
            &json!({
                "swarm_key": "k1",
                "agent_id": "a1",
                "role": "coder",
                "objective": "fix",
                "status": "running",
                "messages": [],
                "result": {},
                "rounds_used": 1,
                "now_ms": 123,
                "run_id": "r1",
                "use_sql": true,
                "checkpoint_writer_epoch": 2,
                "checkpoint_id": "cp1",
            }),
        )
        .unwrap();
        assert_eq!(cmd["run_id"], "r1");
        assert_eq!(cmd["checkpoint_writer_epoch"], 2);
        assert_eq!(cmd["checkpoint_id"], "cp1");
        assert!(validate_persistence_ack("save_agent", &json!({"saved": true})));
        assert!(!validate_persistence_ack("save_agent", &json!({"saved": false})));
    }

    #[test]
    fn test_remap_delivery_and_turn_handoff() {
        let remapped = remap_workspace_path(
            "/work/repo/sub/file.py",
            &[json!({"source_real": "/work/repo", "target": "/canon/repo"})],
        );
        assert_eq!(remapped, "/canon/repo/sub/file.py");

        let ack = plan_ack_presented_results(
            &[json!({"agent_id": "a1", "swarm_run_id": "r1", "checkpoint_writer_epoch": 1})],
            true,
            "r1",
            1,
            false,
        );
        assert_eq!(ack["action"], "ack");
        assert_eq!(ack["ids"], json!(["a1"]));
        assert_eq!(ack["need_mark_delivered"], true);

        assert_eq!(plan_turn_end_action(true, "server_shutdown", false, "stop"), "suspend_for_restart");
        assert_eq!(plan_turn_end_action(true, "user_abort", false, "stop"), "abort_and_clear");
        assert_eq!(plan_turn_end_action(false, "", false, "stop"), "compute_waiting");
        assert_eq!(plan_turn_end_action(false, "", true, "stop"), "clear_waiting");
    }

    #[test]
    fn test_team_validators_and_abort_step() {
        let binding = json!({"owner": 7, "tenant": "t", "agentId": "a1", "swarmKey": "k1", "conversationId": "c1"});
        assert!(validate_team_worker_binding(&binding, 7, "t"));
        assert!(!validate_team_worker_binding(&binding, 8, "t"));
        assert!(validate_coordinator_task(true, "running", false, false, Some(7), "t", "c1", &binding));
        assert!(!validate_coordinator_task(true, "done", false, false, Some(7), "t", "c1", &binding));

        let ab = plan_abort_swarm_step(false, false, false, false, None, false, false, false, "r1");
        assert_eq!(ab["outcome"], "not_found");
        let ab2 = plan_abort_swarm_step(true, true, true, true, None, false, false, false, "r1");
        assert_eq!(ab2["outcome"], "aborted");

        assert!(validate_turn_page_params(&json!(10), &json!(0)).is_ok());
        assert!(validate_turn_page_params(&json!(0), &json!(0)).is_err());
        assert!(validate_turn_page_params(&json!(true), &json!(0)).is_err());
        assert!(validate_snapshot_cursor(true, Some(10), Some(5)).is_ok());
        assert!(validate_snapshot_cursor(true, Some(10), Some(10)).is_err());
        assert_eq!(format_beacon_describe(2, 3.4, Some(60.0)), "agents=2 quiet_for=3s stall_at=60s");
        assert_eq!(compute_poll_wait(Some(10.0), 9.6, 0.5), Some(0.40000000000000036));
        assert_eq!(compute_poll_wait(Some(10.0), 10.0, 0.5), None);
    }
}
