//! Wave 4 pure-Rust manager domain operations (`lib/tasks_pkg/manager/*`).
//!
//! Stateless JSON-in/JSON-out ops covering `_stream.py`, `_persist.py`,
//! `_registry.py`, `_maintenance.py`, `_events.py`, `_sync.py`,
//! `_provider_ingress_guard.py` (init/backoff/finalize ONLY, never per-event),
//! `_pending_resume.py`, `prepared.py`, `_floor_retry_stream.py`, and `_recovery.py`.

use std::collections::HashSet;

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::{RpcError, RpcResult};
use crate::manager::{advance_phase_snapshot, waiting_phase_fields};
use crate::manager_ops::{project_running_conversation_tasks, project_running_tasks};
use crate::wave3_ops::{
    build_limit_learned_detail, build_model_request_start_fields, build_observer_isolation_receipt,
    build_waiting_model_phase, compute_event_envelope_defaults,
};

const TERMINAL_STATUSES: &[&str] = &["done", "error", "aborted", "interrupted"];
const PHASE_ADVANCE_EVENT_TYPES: &[&str] = &[
    "phase",
    "delta",
    "compaction_done",
    "tool_start",
    "done",
    "error",
    "aborted",
];
const LIVE_ROUND_STATUSES: &[&str] = &[
    "queued",
    "searching",
    "executing",
    "pending_approval",
    "awaiting_human",
    "awaiting_stdin",
];

fn s(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(st)) => st.clone(),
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

fn is_strict_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    }
}

fn to_i64_floor_zero(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64))
            .unwrap_or(0),
        Some(Value::String(st)) => st
            .trim()
            .parse::<i64>()
            .or_else(|_| st.trim().parse::<f64>().map(|f| f.trunc() as i64))
            .unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

fn to_f64_or(v: Option<&Value>, default: f64) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
        Some(Value::String(st)) => st.trim().parse::<f64>().unwrap_or(default),
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        _ => default,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn is_lower_hex(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// ── 1. manager/_stream.py ───────────────────────────────────────────────────

pub fn rpc_abort_request_attribution(payload: &Value) -> RpcResult<Value> {
    let error_type_name = s(payload.get("error_type_name"));
    if !matches!(
        error_type_name.as_str(),
        "AbortedError" | "CancelledError" | "EventDeliveryCancelled" | "GeneratorExit"
    ) {
        return Ok(json!({
            "status": "failed",
            "error_kind": Value::Null,
            "error_detail": Value::Null,
            "unregistered_reason": false,
        }));
    }
    let reason = s(payload.get("abort_reason"));
    let reason_detail = s(payload.get("abort_reason_detail"));
    match reason.as_str() {
        "storage_authority_integrity"
        | "storage_frame_overflow"
        | "turn_attempt_stale_fence"
        | "conversation_attempt_stale_fence"
        | "worker_lease_lost" => Ok(json!({
            "status": "failed",
            "error_kind": "storage_fence",
            "error_detail": format!(
                "A server-side storage consistency fence stopped the in-flight request (internal abort reason: {reason}); this was not a manual stop or a model/network failure."
            ),
            "unregistered_reason": false,
        })),
        "dispatch_grant_revoked" | "dispatch_authority_lost" => {
            let base = format!(
                "Project dispatch authority stopped this task before its next model or tool call ({reason}); this was not a manual stop."
            );
            let detail = if reason_detail.is_empty() {
                base
            } else {
                format!("{base} {reason_detail}")
            };
            Ok(json!({
                "status": "failed",
                "error_kind": reason,
                "error_detail": detail,
                "unregistered_reason": false,
            }))
        }
        "hallucination_loop" => Ok(json!({
            "status": "failed",
            "error_kind": "tool_loop",
            "error_detail": "The unattended tool-loop breaker stopped the in-flight request; this was not a manual stop.",
            "unregistered_reason": false,
        })),
        "awaiting_user_action" => Ok(json!({
            "status": "failed",
            "error_kind": "tool_call_rejected",
            "error_detail": "The user-action guard stopped the in-flight request; this was not a manual stop.",
            "unregistered_reason": false,
        })),
        "legacy_autopilot_retired" => Ok(json!({
            "status": "failed",
            "error_kind": "bad_request",
            "error_detail": "The retired Legacy Autopilot stopped the in-flight request; this was not a manual stop.",
            "unregistered_reason": false,
        })),
        ""
        | "user_abort"
        | "attempt_stopped_by_user"
        | "send_abort_race"
        | "conversation_deleted"
        | "human_stop"
        | "superseded_by_human"
        | "superseded_by_new_task"
        | "real_message_preempts_vu"
        | "server_shutdown"
        | "restart_recovery"
        | "lead_hold"
        | "stuck_no_progress" => Ok(json!({
            "status": "aborted",
            "error_kind": Value::Null,
            "error_detail": Value::Null,
            "unregistered_reason": false,
        })),
        _ => Ok(json!({
            "status": "aborted",
            "error_kind": Value::Null,
            "error_detail": Value::Null,
            "unregistered_reason": true,
        })),
    }
}

pub fn rpc_advance_transport_wait_beat(payload: &Value) -> RpcResult<Value> {
    let raw_kind = s(payload.get("status_kind"));
    let has_started_output = truthy(payload.get("has_started_output"));
    let status_kind = if !raw_kind.is_empty() {
        raw_kind
    } else if has_started_output {
        "stream_stalled".to_string()
    } else {
        "waiting_event".to_string()
    };
    let elapsed_fallback = payload.get("elapsed");
    let request_elapsed = payload
        .get("request_elapsed_s")
        .filter(|v| !v.is_null())
        .or(elapsed_fallback);
    let semantic_idle = payload
        .get("semantic_idle_s")
        .filter(|v| !v.is_null())
        .or(elapsed_fallback);
    let secs = to_i64_floor_zero(request_elapsed).max(0);
    let idle_secs = to_i64_floor_zero(semantic_idle).max(0);

    let attempt_model = s(payload.get("attempt_model"));
    let model = s(payload.get("model"));
    let label = if !attempt_model.is_empty() {
        attempt_model
    } else {
        model
    };

    let tool_name = s(payload.get("tool_name"));
    let tool_call_elapsed_s = to_i64_floor_zero(payload.get("tool_call_elapsed_s"));
    let tool_call_id = s(payload.get("tool_call_id"));
    let tool_call_count = to_i64_floor_zero(payload.get("tool_call_count"));
    let cooldown_cause = s(payload.get("cooldown_cause"));
    let cooldown_until = to_f64_or(payload.get("cooldown_until"), 0.0);
    let requires_user_action = truthy(payload.get("requires_user_action"));
    let reset_clock = s(payload.get("reset_clock"));
    let now_epoch = to_f64_or(payload.get("now_epoch"), 0.0);

    let fields = waiting_phase_fields(
        &status_kind,
        &tool_name,
        tool_call_elapsed_s,
        &cooldown_cause,
        cooldown_until,
        requires_user_action,
        &reset_clock,
        now_epoch,
        &label,
        secs,
        idle_secs,
    );

    let tool_call = if status_kind == "preparing_tool_call" {
        Some(json!([tool_call_id, tool_call_count]))
    } else {
        None
    };
    let announced = payload.get("announced_tool_call").filter(|v| !v.is_null());
    let bypass_budget = match (&tool_call, announced) {
        (Some(tc), Some(prev)) => tc != prev,
        (Some(_), None) => true,
        (None, _) => false,
    };
    let new_announced = if bypass_budget {
        tool_call.clone().unwrap_or(Value::Null)
    } else {
        announced.cloned().unwrap_or(Value::Null)
    };

    let mut phase_kwargs = Map::new();
    phase_kwargs.insert(
        "detail".to_string(),
        fields
            .get("detail")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    phase_kwargs.insert(
        "detailKey".to_string(),
        fields
            .get("detailKey")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    phase_kwargs.insert(
        "detailArgs".to_string(),
        fields
            .get("detailArgs")
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    phase_kwargs.insert("model".to_string(), Value::String(label.clone()));
    if tool_call.is_some() && !tool_call_id.is_empty() {
        phase_kwargs.insert("toolCallId".to_string(), Value::String(tool_call_id));
    }

    Ok(json!({
        "status_kind": status_kind,
        "label": label,
        "secs": secs,
        "idle_secs": idle_secs,
        "phase": fields.get("phase").cloned().unwrap_or_else(|| json!("waiting_model")),
        "useWaitPhaseFields": fields.get("useWaitPhaseFields").and_then(Value::as_bool).unwrap_or(false),
        "detailKey": fields.get("detailKey").cloned().unwrap_or_else(|| json!("")),
        "detail": fields.get("detail").cloned().unwrap_or_else(|| json!("")),
        "detailArgs": fields.get("detailArgs").cloned().unwrap_or_else(|| json!({})),
        "phase_kwargs": Value::Object(phase_kwargs),
        "bypass_budget": bypass_budget,
        "new_announced_tool_call": new_announced,
        "budget_signature": ["transport_wait", status_kind, cooldown_cause],
    }))
}

pub fn rpc_prepare_model_request_start(payload: &Value) -> RpcResult<Value> {
    let max_429 = payload.get("max_429_attempts").and_then(Value::as_i64);
    let policy_max_429 = payload
        .get("policy_max_429_attempts")
        .and_then(Value::as_i64);
    let effective_max_429 = match (max_429, policy_max_429) {
        (Some(m), Some(a)) => Some(m.min(a)),
        (None, Some(a)) => Some(a),
        (m, None) => m,
    };

    let ordinal = match payload.get("prev_ordinal") {
        Some(Value::Number(n)) => {
            n.as_i64()
                .or_else(|| n.as_f64().map(|f| f.trunc() as i64))
                .unwrap_or(0)
                + 1
        }
        Some(Value::String(st)) => st.trim().parse::<i64>().unwrap_or(0) + 1,
        Some(Value::Bool(b)) => i64::from(*b) + 1,
        _ => 1,
    };
    let attempt_raw = {
        let a1 = s(payload.get("attempt_id"));
        if !a1.is_empty() {
            a1
        } else {
            let a2 = s(payload.get("public_attempt_id"));
            if !a2.is_empty() {
                a2
            } else {
                let tid = s(payload.get("task_id"));
                if !tid.is_empty() {
                    tid
                } else {
                    "task".to_string()
                }
            }
        }
    };
    let attempt_token = truncate_chars(&attempt_raw, 80);
    let span_id = format!("model:{attempt_token}:{ordinal}");

    let tag = s(payload.get("tag"));
    let digits: String = tag.chars().filter(char::is_ascii_digit).collect();
    let round_num: Option<i64> = if digits.is_empty() {
        None
    } else {
        digits.parse::<i64>().ok()
    };
    let attended = truthy(payload.get("attended"));
    let check_probe_quota_reset = round_num == Some(1) && attended;

    let model = {
        let m = s(payload.get("model"));
        if m.is_empty() {
            "?".to_string()
        } else {
            m
        }
    };
    let provider_id = s(payload.get("provider_id"));
    let start_event_fields = build_model_request_start_fields(&json!({
        "span_id": span_id,
        "model": model,
        "provider_id": provider_id,
        "tag": tag,
        "round_num": round_num,
    }));
    let waiting_phase_fields = build_waiting_model_phase(&model);

    let rotate_log = payload
        .get("rotate_signal")
        .and_then(Value::as_array)
        .filter(|a| a.len() >= 2)
        .map(|a| {
            let pfx = s(payload.get("pfx"));
            format!(
                "{pfx} stream-recovery rotate: avoiding {}:{} for this dispatch",
                s(a.first()),
                s(a.get(1))
            )
        });

    Ok(json!({
        "effective_max_429_attempts": effective_max_429,
        "ordinal": ordinal,
        "span_id": span_id,
        "round_num": round_num,
        "check_probe_quota_reset": check_probe_quota_reset,
        "start_event_fields": start_event_fields,
        "waiting_phase_fields": waiting_phase_fields,
        "rotate_log": rotate_log,
    }))
}

pub fn rpc_build_provider_attempt_event(payload: &Value) -> RpcResult<Value> {
    let kind = s(payload.get("kind"));
    let prev_ordinal = payload
        .get("prev_ordinal")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let attempt_ordinal = if kind == "start" {
        prev_ordinal + 1
    } else {
        prev_ordinal
    };
    let mut fields = payload
        .get("fields")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    fields.insert(
        "parentSpanId".to_string(),
        Value::String(s(payload.get("parent_span_id"))),
    );
    fields.insert("attempt".to_string(), json!(attempt_ordinal));
    fields.insert(
        "requestTag".to_string(),
        Value::String(truncate_chars(&s(payload.get("tag")), 80)),
    );
    if let Some(rn) = payload.get("round_num").and_then(Value::as_i64) {
        fields.insert("roundNum".to_string(), json!(rn));
    }

    let event_type = if kind == "start" {
        "model_request_start"
    } else {
        "model_request_complete"
    };
    let logical_model = s(payload.get("logical_model"));
    let attempt_model = s(fields.get("model"));
    let waiting_phase = if kind == "start"
        && attempt_ordinal == 1
        && !attempt_model.is_empty()
        && attempt_model != logical_model
    {
        Some(build_waiting_model_phase(&attempt_model))
    } else {
        None
    };

    Ok(json!({
        "attempt_ordinal": attempt_ordinal,
        "event_type": event_type,
        "event_fields": Value::Object(fields),
        "waiting_phase": waiting_phase,
    }))
}

pub fn rpc_fold_ingress_observation(payload: &Value) -> RpcResult<Value> {
    let totals = payload.get("totals").and_then(Value::as_object);
    let get_t = |k: &str| -> i64 {
        totals
            .and_then(|m| m.get(k))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    let mut dispatches = get_t("dispatches");
    let mut deferred_events = get_t("deferred_events");
    let mut deferred_checkpoints = get_t("deferred_checkpoints");
    let mut dropped_events = get_t("dropped_events");
    let mut delivery_failures = get_t("delivery_failures");
    let diagnostic_failures = get_t("diagnostic_failures")
        + payload
            .get("add_diagnostic_failures")
            .and_then(Value::as_i64)
            .unwrap_or(0);
    let mut flush_incomplete = totals
        .and_then(|m| m.get("flush_incomplete"))
        .is_some_and(|v| truthy(Some(v)));
    let mut boundary_observers_pending = totals
        .and_then(|m| m.get("boundary_observers_pending"))
        .is_some_and(|v| truthy(Some(v)));

    if payload
        .get("increment_dispatch")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        dispatches += 1;
    }

    if let Some(receipt) = payload.get("receipt").and_then(Value::as_object) {
        let r_dropped = to_i64_floor_zero(receipt.get("droppedEvents"));
        let r_failures = to_i64_floor_zero(receipt.get("deliveryFailures"));
        let r_deferred_events = to_i64_floor_zero(receipt.get("deferredEvents"));
        let r_deferred_cp = to_i64_floor_zero(receipt.get("deferredCheckpoints"));
        dropped_events += r_dropped;
        delivery_failures += r_failures;
        flush_incomplete |= truthy(receipt.get("flushIncomplete"));
        deferred_events += r_deferred_events;
        deferred_checkpoints += r_deferred_cp;
        if r_deferred_cp > 0 {
            boundary_observers_pending = true;
        }
    }

    let next_totals = json!({
        "dispatches": dispatches,
        "deferred_events": deferred_events,
        "deferred_checkpoints": deferred_checkpoints,
        "dropped_events": dropped_events,
        "delivery_failures": delivery_failures,
        "diagnostic_failures": diagnostic_failures,
        "flush_incomplete": flush_incomplete,
        "boundary_observers_pending": boundary_observers_pending,
    });

    let observer_isolation = if dispatches > 0 {
        build_observer_isolation_receipt(&next_totals)
    } else {
        Value::Null
    };

    Ok(json!({
        "totals": next_totals,
        "observer_isolation": observer_isolation,
    }))
}

pub fn rpc_settle_stream_completion(payload: &Value) -> RpcResult<Value> {
    let usage_obj = payload.get("usage").and_then(Value::as_object);
    let dispatch = usage_obj
        .and_then(|u| u.get("_dispatch"))
        .and_then(Value::as_object);

    let new_provider_id = dispatch
        .and_then(|d| d.get("provider_id"))
        .filter(|v| truthy(Some(v)))
        .cloned();
    let route_snapshot = dispatch
        .and_then(|d| d.get("route_snapshot"))
        .filter(|v| v.is_object())
        .cloned();

    let task_provider_id = s(payload.get("task_provider_id"));
    let effective_provider = new_provider_id
        .as_ref()
        .map(|v| s(Some(v)))
        .filter(|st| !st.is_empty())
        .or(if task_provider_id.is_empty() {
            None
        } else {
            Some(task_provider_id)
        })
        .unwrap_or_else(|| "?".to_string());

    let prefix = s(payload.get("prefix"));
    let model = s(payload.get("model"));
    let conv_id = s(payload.get("conv_id"));
    let finish_reason = s(payload.get("finish_reason"));

    let (limit_learned_detail, limit_learned_log) = match usage_obj
        .and_then(|u| u.get("_model_limit_learned"))
        .and_then(Value::as_object)
    {
        Some(info) if !info.is_empty() => {
            let lm = s(info.get("model"));
            let old_l = to_i64_floor_zero(info.get("old_limit"));
            let new_l = to_i64_floor_zero(info.get("new_limit"));
            let detail = build_limit_learned_detail("max_tokens", &lm, old_l, new_l);
            let log = format!(
                "{prefix} ⚙️ Model limit auto-learned and user notified: {lm} max_tokens={new_l}"
            );
            (Some(detail), Some(log))
        }
        _ => (None, None),
    };

    let msg_obj = payload.get("message").and_then(Value::as_object);
    let content_chars = msg_obj
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .map(|st| st.chars().count())
        .unwrap_or(0);
    let thinking_chars = msg_obj
        .and_then(|m| m.get("reasoning_content"))
        .and_then(Value::as_str)
        .map(|st| st.chars().count())
        .unwrap_or(0);
    let tool_calls_len = msg_obj
        .and_then(|m| m.get("tool_calls"))
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let picked = match dispatch.and_then(|d| d.get("route_selection_ms")) {
        Some(Value::Number(n)) => n.to_string(),
        _ => "-".to_string(),
    };
    let completion_log = format!(
        "{prefix} conv={conv_id} stream_llm_response complete: finish_reason={finish_reason} model={model} provider={effective_provider} content={content_chars}chars thinking={thinking_chars}chars tool_calls={tool_calls_len} route_selection_ms={picked}"
    );

    let is_verified_complete = truthy(payload.get("is_verified_complete"));
    let request_status = if is_verified_complete {
        "succeeded"
    } else {
        "failed"
    };
    let served_logical_model = dispatch
        .and_then(|d| d.get("logical_model"))
        .filter(|v| truthy(Some(v)))
        .map(|v| s(Some(v)))
        .unwrap_or_else(|| model.clone());
    let has_effective_prompt_tokens =
        usage_obj.is_some_and(|u| truthy(u.get("effective_prompt_tokens")));

    Ok(json!({
        "provider_id": new_provider_id,
        "route_snapshot": route_snapshot,
        "limit_learned_detail": limit_learned_detail,
        "limit_learned_log": limit_learned_log,
        "completion_log": completion_log,
        "request_status": request_status,
        "served_logical_model": served_logical_model,
        "has_effective_prompt_tokens": has_effective_prompt_tokens,
    }))
}

// ── 2. manager/_persist.py ──────────────────────────────────────────────────

pub fn rpc_evaluate_checkpoint_witness(payload: &Value) -> RpcResult<Value> {
    let current_value = payload.get("current_record").and_then(Value::as_object);
    let current_status = current_value
        .and_then(|m| m.get("status"))
        .and_then(Value::as_str);
    let status = s(payload.get("status"));
    let is_conv_attempt = truthy(payload.get("is_conversation_attempt"));
    let task_tag = s(payload.get("task_tag"));
    let attempt_id = s(payload.get("attempt_id"));

    let mut log_level: Option<&'static str> = None;
    let mut log_message: Option<String> = None;

    if current_status == Some("interrupted") {
        if !is_conv_attempt {
            return Ok(json!({
                "ok": false,
                "log_level": "warning",
                "log_message": format!("[Task {task_tag}] task result fenced after recovery"),
            }));
        }
        log_level = Some("info");
        log_message = Some(format!(
            "[Task {task_tag}] attempt {attempt_id} claims the task result recovery interrupted"
        ));
    } else if matches!(status.as_str(), "pending" | "running")
        && !matches!(current_status, None | Some("pending" | "running"))
    {
        let cs = current_status.unwrap_or("");
        return Ok(json!({
            "ok": false,
            "log_level": "warning",
            "log_message": format!("[Task {task_tag}] nonterminal checkpoint cannot regress {cs}"),
        }));
    }

    let expected_version = current_value
        .and_then(|m| m.get("version"))
        .map(|v| to_i64_floor_zero(Some(v)))
        .unwrap_or(0);
    let mut tombstones = Map::new();
    if let Some(cv) = current_value {
        for key in ["abort_requested_at", "abort_source"] {
            if let Some(v) = cv.get(key) {
                tombstones.insert(key.to_string(), v.clone());
            }
        }
    }

    Ok(json!({
        "ok": true,
        "expected_version": expected_version,
        "tombstones": Value::Object(tombstones),
        "log_level": log_level,
        "log_message": log_message,
    }))
}

pub fn rpc_build_checkpoint_payload(payload: &Value) -> RpcResult<Value> {
    let mut value = Map::new();
    value.insert(
        "task_id".to_string(),
        payload.get("task_id").cloned().unwrap_or(Value::Null),
    );
    value.insert(
        "conv_id".to_string(),
        payload.get("conv_id").cloned().unwrap_or(Value::Null),
    );
    value.insert(
        "user_id".to_string(),
        payload.get("user_id").cloned().unwrap_or(Value::Null),
    );
    value.insert(
        "content".to_string(),
        payload.get("content").cloned().unwrap_or(Value::Null),
    );
    value.insert(
        "thinking".to_string(),
        payload.get("thinking").cloned().unwrap_or(Value::Null),
    );
    value.insert(
        "error".to_string(),
        payload.get("error_json").cloned().unwrap_or(Value::Null),
    );
    value.insert(
        "status".to_string(),
        payload.get("status").cloned().unwrap_or(Value::Null),
    );
    value.insert(
        "tool_rounds".to_string(),
        payload.get("tr_json").cloned().unwrap_or(Value::Null),
    );
    value.insert(
        "metadata".to_string(),
        payload.get("meta_json").cloned().unwrap_or(Value::Null),
    );
    value.insert(
        "segments".to_string(),
        payload.get("segments_json").cloned().unwrap_or(Value::Null),
    );
    value.insert(
        "created_at".to_string(),
        json!(payload
            .get("created_at_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0)),
    );
    value.insert(
        "completed_at".to_string(),
        json!(payload
            .get("written_at_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0)),
    );

    if let Some(hwm) = payload
        .get("cache_prefix_hwm_candidate")
        .filter(|v| !v.is_null())
    {
        let field = s(payload.get("hwm_field"));
        if !field.is_empty() {
            value.insert(field, hwm.clone());
        }
    }
    if let Some(lr) = payload
        .get("last_turn_cache_read_candidate")
        .filter(|v| !v.is_null())
    {
        let field = s(payload.get("last_read_field"));
        if !field.is_empty() {
            value.insert(field, lr.clone());
        }
    }
    if let Some(bl) = payload
        .get("cache_baseline_candidate")
        .filter(|v| !v.is_null())
    {
        let field = s(payload.get("baseline_field"));
        if !field.is_empty() {
            value.insert(field, bl.clone());
        }
    }
    if let Some(tombstones) = payload.get("tombstones").and_then(Value::as_object) {
        for key in ["abort_requested_at", "abort_source"] {
            if let Some(v) = tombstones.get(key) {
                value.insert(key.to_string(), v.clone());
            }
        }
    }

    let value_val = Value::Object(value);
    let mut cp = Map::new();
    cp.insert(
        "key".to_string(),
        payload.get("task_id").cloned().unwrap_or(Value::Null),
    );
    cp.insert("value".to_string(), value_val.clone());
    cp.insert(
        "expected_version".to_string(),
        json!(payload
            .get("expected_version")
            .and_then(Value::as_i64)
            .unwrap_or(0)),
    );
    cp.insert(
        "guard_contract".to_string(),
        payload
            .get("guard_contract")
            .cloned()
            .unwrap_or(Value::Null),
    );
    cp.insert(
        "require_parent".to_string(),
        Value::Bool(truthy(payload.get("require_parent"))),
    );
    if let Some(pub_args) = payload.get("publication_args").and_then(Value::as_object) {
        for (k, v) in pub_args {
            cp.insert(k.clone(), v.clone());
        }
    }
    if truthy(payload.get("cache_settings_requested")) {
        if let Some(cc) = payload
            .get("cache_settings_contract")
            .filter(|v| !v.is_null())
        {
            cp.insert("cache_settings_contract".to_string(), cc.clone());
        }
    }

    let command_id = format!("task-checkpoint:{}", Uuid::new_v4().simple());
    Ok(json!({
        "value": value_val,
        "checkpoint_payload": Value::Object(cp),
        "command_id": command_id,
    }))
}

pub fn rpc_classify_checkpoint_storage_error(payload: &Value) -> RpcResult<Value> {
    let code = s(payload.get("code"));
    if code == "database_conflict" {
        return Ok(json!({"action": "conflict_rewitness"}));
    }
    if !matches!(
        code.as_str(),
        "database_busy" | "database_timeout" | "database_unavailable"
    ) {
        return Ok(json!({"action": "reraise"}));
    }
    let best_effort = truthy(payload.get("best_effort"));
    let attempt = payload.get("attempt").and_then(Value::as_i64).unwrap_or(0);
    let max_attempts = payload
        .get("maximum_attempts")
        .and_then(Value::as_i64)
        .unwrap_or(5);
    let transient_attempt = if best_effort { 1 } else { attempt + 1 };
    let transient_limit = if best_effort { 1 } else { max_attempts };

    if best_effort {
        return Ok(json!({
            "action": "break_transient",
            "transient_attempt": transient_attempt,
            "transient_limit": transient_limit,
            "delay_s": Value::Null,
        }));
    }
    if attempt + 1 < max_attempts {
        let mut delay = 0.05 * (attempt + 1) as f64;
        if let Some(rem) = payload.get("remaining_deadline_s").and_then(Value::as_f64) {
            delay = delay.min(rem.max(0.0));
        }
        return Ok(json!({
            "action": "sleep_retry",
            "transient_attempt": transient_attempt,
            "transient_limit": transient_limit,
            "delay_s": delay,
        }));
    }
    Ok(json!({
        "action": "exhausted_transient",
        "transient_attempt": transient_attempt,
        "transient_limit": transient_limit,
        "delay_s": Value::Null,
    }))
}

pub fn rpc_classify_terminal_result_diagnostic(payload: &Value) -> RpcResult<Value> {
    let status = s(payload.get("status"));
    let content_len = payload
        .get("content_len")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let thinking_len = payload
        .get("thinking_len")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let has_error = truthy(payload.get("has_error"));
    let error_str = s(payload.get("error_str"));
    let aborted = truthy(payload.get("aborted"));
    let task_tag = s(payload.get("task_tag"));
    let conv_id = s(payload.get("conv_id"));
    let finish_reason = {
        let fr = s(payload.get("finish_reason"));
        if fr.is_empty() {
            "unknown".to_string()
        } else {
            fr
        }
    };
    let model = {
        let m = s(payload.get("model"));
        if m.is_empty() {
            "?".to_string()
        } else {
            m
        }
    };
    let provider = {
        let p = s(payload.get("provider_id"));
        if p.is_empty() {
            "?".to_string()
        } else {
            p
        }
    };

    if status == "done" && content_len == 0 && thinking_len == 0 && !has_error && !aborted {
        return Ok(json!({
            "level": "warning",
            "kind": "empty_result",
            "message": format!(
                "[Task {task_tag}] conv={conv_id} ⚠️ PERSISTING EMPTY RESULT — task completed with no content, no thinking, no error. finishReason={finish_reason} model={model} provider={provider}. This likely indicates a stream that never received LLM tokens."
            ),
        }));
    }
    if status == "done" && content_len == 0 && thinking_len > 0 {
        return Ok(json!({
            "level": "warning",
            "kind": "thinking_only",
            "message": format!(
                "[Task {task_tag}] conv={conv_id} ⚠️ PERSISTING THINKING-ONLY result — content is empty but thinking has {thinking_len} chars. finishReason={finish_reason} model={model} provider={provider}. The LLM may have been interrupted after thinking but before generating content."
            ),
        }));
    }
    let err_disp = if has_error && !error_str.is_empty() {
        error_str
    } else {
        "none".to_string()
    };
    Ok(json!({
        "level": "info",
        "kind": "normal",
        "message": format!(
            "[Task {task_tag}] conv={conv_id} Persisting result: status={status} content={content_len}chars thinking={thinking_len}chars finishReason={finish_reason} model={model} provider={provider} error={err_disp}"
        ),
    }))
}

// ── 3. manager/_registry.py ─────────────────────────────────────────────────

pub fn rpc_build_initial_task_fields(payload: &Value) -> RpcResult<Value> {
    let conv_id = payload.get("conv_id").cloned().unwrap_or_else(|| json!(""));
    let owner_user_id = payload
        .get("owner_user_id")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tenant_id = s(payload.get("tenant_id"));
    let config = payload.get("config").and_then(Value::as_object);
    let last_user_query = s(payload.get("last_user_query"));
    let msg_count = payload
        .get("msg_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let require_durable_cancellation = truthy(payload.get("require_durable_cancellation"));
    let t_created_monotonic = to_f64_or(payload.get("t_created_monotonic"), 0.0);

    let mut runtime_meta = Map::new();
    runtime_meta.insert("convId".to_string(), conv_id.clone());
    runtime_meta.insert("msg_count".to_string(), json!(msg_count));
    if require_durable_cancellation {
        runtime_meta.insert("requireDurableCancellation".to_string(), Value::Bool(true));
    }
    runtime_meta.insert("userId".to_string(), json!(owner_user_id));

    let cfg_str = |key: &str, default: &str| -> String {
        config
            .and_then(|c| c.get(key))
            .filter(|v| truthy(Some(v)))
            .map(|v| s(Some(v)))
            .unwrap_or_else(|| default.to_string())
    };
    let checkpoint_images: Vec<Value> = config
        .and_then(|c| c.get("checkpointImages"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mcp_image_bytes: i64 = checkpoint_images
        .iter()
        .filter_map(Value::as_object)
        .map(|item| {
            let kb = to_f64_or(item.get("sizeKB"), 0.0);
            ((kb * 1024.0).trunc() as i64).max(0)
        })
        .sum();

    let task_fields = json!({
        "convId": conv_id,
        "_userId": owner_user_id,
        "_tenant_id": tenant_id,
        "_profileScope": owner_user_id.to_string(),
        "_assistantMsgId": cfg_str("assistantMsgId", ""),
        "_turnId": cfg_str("_turnId", ""),
        "_attemptId": cfg_str("_attemptId", ""),
        "_turnActor": cfg_str("_turnActor", "assistant"),
        "_turnKind": cfg_str("_turnKind", "reply"),
        "status": "pending",
        "content": "",
        "thinking": "",
        "error": Value::Null,
        "aborted": false,
        "toolRounds": [],
        "_mcpImages": checkpoint_images,
        "_mcpImageBytes": mcp_image_bytes,
        "_contentEpoch": 0,
        "finishReason": Value::Null,
        "usage": Value::Null,
        "toolSummary": Value::Null,
        "phase": Value::Null,
        "_t_created_monotonic": t_created_monotonic,
        "lastUserQuery": last_user_query,
        "_initial_msg_count": msg_count,
        "_premature_retry_count_phase": 0,
    });

    Ok(json!({
        "runtime_meta": Value::Object(runtime_meta),
        "task_fields": task_fields,
    }))
}

pub fn rpc_resolve_routed_model_id(payload: &Value) -> RpcResult<Value> {
    let sel_model_id = s(payload.get("selection_model_id"));
    if !sel_model_id.is_empty() {
        return Ok(Value::String(sel_model_id));
    }
    if let Some(offering) = payload
        .get("first_candidate_offering")
        .and_then(Value::as_object)
    {
        if let Some(mid) = offering
            .get("model")
            .and_then(Value::as_object)
            .and_then(|m| m.get("model_id"))
            .filter(|v| truthy(Some(v)))
        {
            return Ok(Value::String(s(Some(mid))));
        }
        if let Some(pid) = offering.get("pending_model_id").filter(|v| truthy(Some(v))) {
            return Ok(Value::String(s(Some(pid))));
        }
    }
    Ok(Value::String(s(payload.get("provider_offering_id"))))
}

pub fn rpc_project_running_tasks_batch(payload: &Value) -> RpcResult<Value> {
    let mode = s(payload.get("mode"));
    let durable = payload
        .get("durable_rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let raw_tasks = payload
        .get("raw_tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let filter_uid = is_strict_int(payload.get("filter_user_id"));
    let now = to_f64_or(payload.get("now"), 0.0);

    if mode == "conversation_map" {
        let mut local_rows = Vec::new();
        for t in &raw_tasks {
            let Some(obj) = t.as_object() else {
                continue;
            };
            let status = s(obj.get("status"));
            let conv_id = s(obj.get("convId"));
            let uid = is_strict_int(obj.get("user_id"));
            if status != "running"
                || truthy(obj.get("aborted"))
                || conv_id.is_empty()
                || truthy(obj.get("is_carrier"))
                || filter_uid.is_some_and(|want| uid != Some(want))
                || truthy(obj.get("wedged"))
            {
                continue;
            }
            local_rows.push(json!({
                "taskId": s(obj.get("id")),
                "convId": conv_id,
                "created_at": obj.get("created_at").and_then(Value::as_f64).unwrap_or(now),
            }));
        }
        return Ok(project_running_conversation_tasks(
            &durable,
            &local_rows,
            now,
        ));
    }

    let protected_steps = payload
        .get("protected_steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let exclude_conv_id = s(payload.get("exclude_conv_id"));
    let mut local_rows = Vec::new();
    for t in &raw_tasks {
        let Some(obj) = t.as_object() else {
            continue;
        };
        let status = s(obj.get("status"));
        if !matches!(status.as_str(), "pending" | "running")
            || truthy(obj.get("aborted"))
            || truthy(obj.get("is_carrier"))
        {
            continue;
        }
        let uid = is_strict_int(obj.get("user_id"));
        if filter_uid.is_some_and(|want| uid != Some(want)) {
            continue;
        }
        if status == "running" && truthy(obj.get("wedged")) {
            continue;
        }
        local_rows.push(json!({
            "taskId": s(obj.get("id")),
            "convId": s(obj.get("convId")),
            "userId": obj.get("user_id").cloned().unwrap_or(Value::Null),
            "created_at": obj.get("created_at").and_then(Value::as_f64).unwrap_or(now),
            "waitingFor": obj.get("waitingFor").cloned().unwrap_or(Value::Null),
        }));
    }
    Ok(project_running_tasks(
        &durable,
        &local_rows,
        &protected_steps,
        &exclude_conv_id,
        now,
    ))
}

// ── 4. manager/_maintenance.py ──────────────────────────────────────────────

pub fn rpc_build_reap_verdict_actions(payload: &Value) -> RpcResult<Value> {
    let state = s(payload.get("state"));
    let reason = s(payload.get("reason"));
    let task_id = s(payload.get("task_id"));
    let conv_id = s(payload.get("conv_id"));
    let now = to_f64_or(payload.get("now"), 0.0);

    if state == "explained" {
        let log_message = if reason == "provider" {
            let marker_since = to_f64_or(payload.get("marker_since"), 0.0);
            let explained_at = to_f64_or(payload.get("explained_at"), 0.0);
            if marker_since > explained_at {
                let marker_model = {
                    let m = s(payload.get("marker_model"));
                    if m.is_empty() {
                        "?".to_string()
                    } else {
                        m
                    }
                };
                let reset_clock = s(payload.get("reset_clock"));
                Some(format!(
                    "[Task {task_id}] conv={conv_id} waiting on provider quota/limit (model={marker_model} until {reset_clock}) — not reaping"
                ))
            } else {
                None
            }
        } else {
            None
        };
        return Ok(json!({
            "action": "explained",
            "set_explained_at": now,
            "log_message": log_message,
        }));
    }

    if state == "interrupt" {
        let command_silence = to_f64_or(payload.get("command_silence"), 0.0);
        let pid_val = payload.get("pid").cloned().unwrap_or(Value::Null);
        let pid_disp = if pid_val.is_null() {
            "None".to_string()
        } else {
            s(Some(&pid_val))
        };
        let note = format!("no output for {}s", command_silence.trunc() as i64);
        let log_message = format!(
            "[Task {task_id}] conv={conv_id} ⚠️ run_command pid={pid_disp} silent for {command_silence:.0}s — interrupting that command; the task and its other commands remain live"
        );
        return Ok(json!({
            "action": "interrupt",
            "cmd_interrupt": {
                "source": "watchdog",
                "ts": now,
                "note": note,
                "pid": pid_val,
            },
            "log_message": log_message,
        }));
    }

    if state == "wedged" {
        if truthy(payload.get("is_child")) {
            return Ok(json!({"action": "wedged_child"}));
        }
        let silent_seconds = to_f64_or(payload.get("silent_seconds"), 0.0);
        let had_output = truthy(payload.get("had_output"));
        let model = s(payload.get("model"));
        let error_detail = format!(
            "Task made no progress for {} seconds and was terminated as wedged.",
            silent_seconds.trunc() as i64
        );
        return Ok(json!({
            "action": "wedged_root",
            "error_kwargs": {
                "kind": "worker_lost",
                "detail": error_detail,
                "model": model,
                "context": "stuck-task-reaper",
                "source": "lib.tasks_pkg.manager",
            },
            "task_updates": {
                "aborted": true,
                "_abort_timestamp": now,
                "_abort_reason": "stuck_no_progress",
                "status": "error",
                "_reap_had_output": had_output,
                "finishReason": "error",
                "finished_at": now,
            },
            "silent_seconds": silent_seconds,
        }));
    }

    Ok(json!({"action": "noop"}))
}

pub fn rpc_select_pending_terminal_retry_ids(payload: &Value) -> RpcResult<Value> {
    let limit = payload
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(32)
        .max(0) as usize;
    let empty = Vec::new();
    let tasks = payload
        .get("tasks")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let mut selected = Vec::new();
    for t in tasks {
        if selected.len() >= limit {
            break;
        }
        let Some(obj) = t.as_object() else {
            continue;
        };
        let status = s(obj.get("status"));
        if !truthy(obj.get("_terminalPersistencePending"))
            || !truthy(obj.get("_terminalPersistenceRetryReady"))
            || truthy(obj.get("_finalize_started_at"))
            || !TERMINAL_STATUSES.contains(&status.as_str())
        {
            continue;
        }
        selected.push(Value::String(s(obj.get("id"))));
    }
    Ok(Value::Array(selected))
}

pub fn rpc_format_orphan_summary(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let orphans = payload
        .get("orphans")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    if orphans.is_empty() {
        return Ok(json!({"count": 0, "warning": Value::Null}));
    }
    let max_age_secs = payload
        .get("max_age_secs")
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let oldest = orphans[0].as_object();
    let task_id = oldest.map(|o| s(o.get("task_id"))).unwrap_or_default();
    let conv_raw = oldest.map(|o| s(o.get("conv_id"))).unwrap_or_default();
    let conv_disp = if conv_raw.is_empty() { "-" } else { &conv_raw };
    let age_secs = oldest
        .and_then(|o| o.get("age_secs"))
        .map(|v| to_i64_floor_zero(Some(v)))
        .unwrap_or(0);
    let warning = format!(
        "[Manager] ⚠️ {} task_results row(s) orphaned at status=running (stale >{max_age_secs}s, absent from the live registry). Oldest: task={task_id} conv={conv_disp} age={age_secs}s. These have no terminal writer — a poll on them never resolves. Most are finished autopilot/inline CARRIERS, which have no terminal write path by design.",
        orphans.len()
    );
    Ok(json!({
        "count": orphans.len(),
        "warning": warning,
    }))
}

// ── 5. manager/_events.py ───────────────────────────────────────────────────

pub fn rpc_prepare_ordered_event(payload: &Value) -> RpcResult<Value> {
    let event = payload.get("event").unwrap_or(&Value::Null);
    let ev_obj = event.as_object();
    let event_type = ev_obj
        .and_then(|m| m.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let task_id = s(payload.get("task_id"));
    let attempt_id = s(payload.get("attempt_id"));
    let request_id = s(payload.get("request_id"));
    let conv_id = s(payload.get("conv_id"));
    let turn_id = s(payload.get("turn_id"));
    let is_conv_attempt = truthy(payload.get("is_conversation_attempt"));

    let event_defaults = compute_event_envelope_defaults(&json!({
        "producer_task": s(payload.get("producer_task")),
        "producer_attempt": s(payload.get("producer_attempt")),
        "task_id": task_id,
        "attempt_id": attempt_id,
        "request_id": request_id,
        "event_type": event_type,
        "content_epoch": payload.get("content_epoch").and_then(Value::as_i64).unwrap_or(0),
    }));

    let mut wire_defaults = Map::new();
    if let Some(ev) = ev_obj {
        for clock_key in ["executionAtMs", "executionOriginAtMs", "executionClockId"] {
            if let Some(v) = ev.get(clock_key) {
                wire_defaults.insert(clock_key.to_string(), v.clone());
            }
        }
    }
    let ev_defs_obj = event_defaults.as_object();
    for id_key in ["taskId", "attemptId"] {
        let effective = ev_obj
            .and_then(|m| m.get(id_key))
            .filter(|v| truthy(Some(v)))
            .or_else(|| {
                ev_defs_obj
                    .and_then(|d| d.get(id_key))
                    .filter(|v| truthy(Some(v)))
            });
        if let Some(v) = effective {
            wire_defaults.insert(id_key.to_string(), v.clone());
        }
    }
    if !request_id.is_empty() {
        wire_defaults.insert("requestId".to_string(), Value::String(request_id));
    }
    if is_conv_attempt {
        wire_defaults.insert("conversationId".to_string(), Value::String(conv_id));
        wire_defaults.insert("turnId".to_string(), Value::String(turn_id));
    }

    let phase_update = if PHASE_ADVANCE_EVENT_TYPES.contains(&event_type) {
        advance_phase_snapshot(
            payload.get("current_phase").filter(|v| !v.is_null()),
            payload
                .get("interrupted_by_compaction")
                .filter(|v| !v.is_null()),
            event,
            payload
                .get("observed_at")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        )
    } else {
        json!({
            "changed": false,
            "installsPhaseSnapshot": false,
        })
    };

    Ok(json!({
        "event_defaults": event_defaults,
        "wire_defaults": Value::Object(wire_defaults),
        "phase_update": phase_update,
    }))
}

pub fn rpc_should_emit_power_of_two_throttle(payload: &Value) -> RpcResult<Value> {
    let prev = to_i64_floor_zero(payload.get("prev_count")).max(0);
    let count = prev + 1;
    let should_log = count == 1 || (count & (count - 1)) == 0;
    Ok(json!({
        "count": count,
        "should_log": should_log,
    }))
}

// ── 6. manager/_sync.py ─────────────────────────────────────────────────────

pub fn rpc_plan_partial_checkpoint(payload: &Value) -> RpcResult<Value> {
    let has_content = match payload.get("has_content") {
        Some(v) => truthy(Some(v)),
        None => !s(payload.get("content")).is_empty(),
    };
    let has_thinking = match payload.get("has_thinking") {
        Some(v) => truthy(Some(v)),
        None => !s(payload.get("thinking")).is_empty(),
    };
    let force = truthy(payload.get("force"));
    let has_inflight = match payload.get("has_inflight_round").and_then(Value::as_bool) {
        Some(b) => b,
        None => payload
            .get("rounds")
            .and_then(Value::as_array)
            .is_some_and(|rounds| {
                rounds.iter().any(|r| {
                    r.as_object()
                        .and_then(|o| o.get("status"))
                        .and_then(Value::as_str)
                        .is_some_and(|st| LIVE_ROUND_STATUSES.contains(&st))
                })
            }),
    };

    if !has_content && !has_thinking && !force && !has_inflight {
        return Ok(json!({"action": "skip_empty"}));
    }

    let sampled = truthy(payload.get("sampled"));
    let is_conv_attempt = truthy(payload.get("is_conversation_attempt"));
    if sampled && is_conv_attempt {
        return Ok(json!({"action": "mirror_only"}));
    }

    let content_epoch = payload
        .get("content_epoch")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut metadata = Map::new();
    metadata.insert("contentEpoch".to_string(), json!(content_epoch));
    if is_conv_attempt {
        metadata.insert(
            "turnId".to_string(),
            Value::String(s(payload.get("turn_id"))),
        );
        metadata.insert(
            "attemptId".to_string(),
            Value::String(s(payload.get("attempt_id"))),
        );
    }
    for (src, dst) in [
        ("model", "model"),
        ("preset", "preset"),
        ("thinking_depth", "thinkingDepth"),
    ] {
        if let Some(v) = payload.get(src).filter(|v| truthy(Some(v))) {
            metadata.insert(dst.to_string(), v.clone());
        }
    }
    if let Some(ts) = payload.get("todo_state").filter(|v| truthy(Some(v))) {
        metadata.insert("todoState".to_string(), ts.clone());
    }

    let has_lane = truthy(payload.get("has_lane"));
    let delivery_mode = if has_lane && force && !sampled {
        "fenced_lane"
    } else if has_lane {
        "queued_lane"
    } else {
        "direct"
    };
    let log_verb = if delivery_mode == "queued_lane" {
        "Queued"
    } else {
        "Saved"
    };

    Ok(json!({
        "action": "checkpoint",
        "metadata": Value::Object(metadata),
        "delivery_mode": delivery_mode,
        "log_verb": log_verb,
    }))
}

// ── 7. manager/_provider_ingress_guard.py (init/backoff/finalize ONLY) ──────

pub fn rpc_ingress_guard_init_state(payload: &Value) -> RpcResult<Value> {
    if truthy(payload.get("already_active")) {
        return Err(RpcError::runtime_error(
            "provider ingress isolation already active for this task",
        ));
    }
    if truthy(payload.get("is_child")) && truthy(payload.get("has_delivery_error")) {
        return Err(RpcError::runtime_error("Child ingress already failed"));
    }
    let span_id = s(payload.get("span_id"));
    let task_id = s(payload.get("task_id"));
    let raw_token = if !span_id.is_empty() {
        span_id
    } else if !task_id.is_empty() {
        task_id
    } else {
        "provider".to_string()
    };
    let token = truncate_chars(&raw_token, 200);
    let started_at = to_f64_or(payload.get("started_at"), 0.0);

    Ok(json!({
        "token": token,
        "state": {
            "contract": "tofu.provider-ingress-isolation/v1",
            "token": token,
            "active": true,
            "startedAt": started_at,
            "completedAt": Value::Null,
            "deferredEvents": 0,
            "deferredCheckpoints": 0,
            "firstDeferredSeq": Value::Null,
            "lastDeferredSeq": Value::Null,
            "eventTypes": [],
            "deliveredEvents": 0,
            "droppedEvents": 0,
            "deliveryFailures": 0,
            "flushIncomplete": false,
        },
    }))
}

pub fn rpc_ingress_guard_backoff_s(payload: &Value) -> RpcResult<Value> {
    let delivery_attempt = payload
        .get("delivery_attempt")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let base_delay_s = to_f64_or(payload.get("base_delay_s"), 0.1);
    let max_delay_s = to_f64_or(payload.get("max_delay_s"), 1.0);
    let max_attempts = payload
        .get("max_attempts")
        .and_then(Value::as_i64)
        .unwrap_or(8);

    let can_retry = delivery_attempt + 1 < max_attempts;
    let exp = delivery_attempt.clamp(0, 30) as i32;
    let delay_s = (base_delay_s * 2.0_f64.powi(exp)).min(max_delay_s);
    Ok(json!({
        "can_retry": can_retry,
        "delay_s": delay_s,
        "attempt_num": delivery_attempt + 1,
        "max_attempts": max_attempts,
    }))
}

pub fn rpc_ingress_guard_finalize_receipt(payload: &Value) -> RpcResult<Value> {
    let token = s(payload.get("token"));
    let Some(state_obj) = payload.get("state").and_then(Value::as_object) else {
        return Err(RpcError::runtime_error(
            "provider ingress isolation token mismatch",
        ));
    };
    if state_obj.get("token").and_then(Value::as_str) != Some(token.as_str()) {
        return Err(RpcError::runtime_error(
            "provider ingress isolation token mismatch",
        ));
    }

    let completed_at = to_f64_or(payload.get("completed_at"), 0.0);
    let flush_timed_out = truthy(payload.get("flush_timed_out"));
    let is_child = truthy(payload.get("is_child"));

    let mut receipt = Map::new();
    for (k, v) in state_obj {
        if !matches!(k.as_str(), "queue" | "worker" | "stop") {
            receipt.insert(k.clone(), v.clone());
        }
    }
    receipt.insert("active".to_string(), Value::Bool(false));
    receipt.insert("completedAt".to_string(), json!(completed_at));
    if flush_timed_out {
        receipt.insert("flushIncomplete".to_string(), Value::Bool(true));
    }

    let child_failed = is_child
        && (truthy(receipt.get("flushIncomplete"))
            || truthy(receipt.get("deliveryFailures"))
            || truthy(receipt.get("droppedEvents")));

    Ok(json!({
        "receipt": Value::Object(receipt),
        "child_failed": child_failed,
    }))
}

// ── 8. manager/_pending_resume.py ───────────────────────────────────────────

pub fn parse_pending_resume_raw(raw: Option<&Value>) -> Value {
    let Some(val) = raw.filter(|v| !v.is_null()) else {
        return json!({"status": "empty", "payload": Value::Null, "delete_corrupt": false});
    };
    let Some(raw_str) = val.as_str() else {
        return json!({"status": "corrupt", "payload": Value::Null, "delete_corrupt": true});
    };
    if raw_str.is_empty() {
        return json!({"status": "empty", "payload": Value::Null, "delete_corrupt": false});
    }
    let Ok(parsed) = serde_json::from_str::<Value>(raw_str) else {
        return json!({"status": "corrupt", "payload": Value::Null, "delete_corrupt": true});
    };
    let Some(mut obj) = parsed.as_object().cloned() else {
        return json!({"status": "invalid", "payload": Value::Null, "delete_corrupt": false});
    };
    let Some(cids) = obj.get("conversationIds").and_then(Value::as_array) else {
        return json!({"status": "invalid", "payload": Value::Null, "delete_corrupt": false});
    };
    let filtered: Vec<Value> = cids
        .iter()
        .filter_map(|cid| {
            let as_s = match cid {
                Value::Null => String::new(),
                Value::String(st) => st.clone(),
                other => s(Some(other)),
            };
            if as_s.trim().is_empty() {
                None
            } else {
                Some(Value::String(as_s))
            }
        })
        .collect();
    if filtered.is_empty() {
        return json!({"status": "empty", "payload": Value::Null, "delete_corrupt": false});
    }
    obj.insert("conversationIds".to_string(), Value::Array(filtered));
    json!({
        "status": "ok",
        "payload": Value::Object(obj),
        "delete_corrupt": false,
    })
}

pub fn rpc_parse_pending_resume(payload: &Value) -> RpcResult<Value> {
    Ok(parse_pending_resume_raw(payload.get("raw")))
}

pub fn rpc_dismiss_pending_resume_ids(payload: &Value) -> RpcResult<Value> {
    let Some(conv_ids) = payload.get("conversation_ids").and_then(Value::as_array) else {
        return Ok(json!({"action": "delete", "corrupt": false}));
    };
    let mut dismissed: HashSet<String> = HashSet::new();
    for cid in conv_ids {
        let trimmed = s(Some(cid)).trim().to_string();
        if !trimmed.is_empty() {
            dismissed.insert(trimmed);
        }
    }
    if dismissed.is_empty() {
        return Ok(json!({"action": "noop", "corrupt": false}));
    }

    let parsed = parse_pending_resume_raw(payload.get("raw_current"));
    if parsed.get("delete_corrupt").and_then(Value::as_bool) == Some(true) {
        return Ok(json!({"action": "delete", "corrupt": true}));
    }
    if parsed.get("status").and_then(Value::as_str) != Some("ok") {
        return Ok(json!({"action": "noop", "corrupt": false}));
    }
    let current = parsed.get("payload").and_then(Value::as_object);
    let existing = current
        .and_then(|m| m.get("conversationIds"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let remaining: Vec<String> = existing
        .into_iter()
        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
        .filter(|cid| !dismissed.contains(cid))
        .collect();
    if remaining.is_empty() {
        return Ok(json!({"action": "delete", "corrupt": false}));
    }
    let reason = {
        let r = current
            .map(|m| s(m.get("interruptedReason")))
            .unwrap_or_default();
        if r.is_empty() {
            "server_restart".to_string()
        } else {
            r
        }
    };
    let now = to_f64_or(payload.get("now"), 0.0);
    let store_obj = json!({
        "version": 1,
        "interruptedReason": reason,
        "recordedAt": now,
        "conversationIds": remaining,
    });
    let serialized = serde_json::to_string(&store_obj)
        .map_err(|e| RpcError::value_error(format!("pending resume serialize failed: {e}")))?;
    Ok(json!({
        "action": "store",
        "corrupt": false,
        "serialized": serialized,
        "remaining": remaining,
        "reason": reason,
    }))
}

// ── 9. manager/prepared.py ──────────────────────────────────────────────────

pub fn rpc_validate_interrupted_birth(payload: &Value) -> RpcResult<Value> {
    let task_id = s(payload.get("task_id"));
    let user_id = is_strict_int(payload.get("user_id"));
    let birth_version = payload
        .get("birth_version")
        .and_then(Value::as_i64)
        .ok_or_else(|| {
            RpcError::value_error("startup did not retire the unchanged pending birth")
        })?;
    let expected_version = birth_version + 1;

    let Some(compact) = payload.get("compact").and_then(Value::as_object) else {
        return Err(RpcError::value_error(
            "startup did not retire the unchanged pending birth",
        ));
    };
    if compact.is_empty()
        || compact.get("task_id").and_then(Value::as_str) != Some(task_id.as_str())
        || is_strict_int(compact.get("user_id")) != user_id
        || user_id.is_none()
        || compact.get("conv_id").and_then(Value::as_str) != Some("")
        || compact.get("status").and_then(Value::as_str) != Some("interrupted")
        || is_strict_int(compact.get("version")) != Some(expected_version)
    {
        return Err(RpcError::value_error(
            "startup did not retire the unchanged pending birth",
        ));
    }

    let check_row = payload.get("stage").and_then(Value::as_str) != Some("compact")
        && payload.get("row").is_some();
    if check_row {
        let row = payload.get("row").and_then(Value::as_object);
        let value = row.and_then(|r| r.get("value")).and_then(Value::as_object);
        let row_version = row.and_then(|r| is_strict_int(r.get("version")));
        let valid_row = match value {
            Some(v) => {
                let reason = v.get("interruptedReason").and_then(Value::as_str);
                row_version == Some(expected_version)
                    && is_strict_int(v.get("user_id")) == user_id
                    && v.get("task_id").and_then(Value::as_str) == Some(task_id.as_str())
                    && v.get("conv_id").and_then(Value::as_str) == Some("")
                    && v.get("status").and_then(Value::as_str) == Some("interrupted")
                    && matches!(
                        reason,
                        Some("server_restart" | "process_killed" | "manual_restart")
                    )
                    && !truthy(v.get("abort_requested_at"))
                    && !truthy(v.get("abort_source"))
                    && !truthy(v.get("content"))
                    && !truthy(v.get("thinking"))
                    && !truthy(v.get("error"))
                    && !truthy(v.get("tool_rounds"))
            }
            None => false,
        };
        if !valid_row {
            return Err(RpcError::value_error(
                "retired task has changed, cancellation or execution evidence",
            ));
        }
    }

    Ok(json!({"ok": true}))
}

pub fn rpc_validate_prepared_restore(payload: &Value) -> RpcResult<Value> {
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("all");
    let task_id = s(payload.get("task_id"));
    let input_digest = s(payload.get("input_digest"));
    let user_id = is_strict_int(payload.get("user_id"));

    if stage != "existing" {
        let valid_task_id = task_id
            .strip_prefix("prepared-")
            .is_some_and(|hex| is_lower_hex(hex, 48));
        let valid_digest = is_lower_hex(&input_digest, 64);
        let cfg_uid = is_strict_int(payload.get("config_user_id"));
        if !valid_task_id || !valid_digest || user_id.is_none() || cfg_uid != user_id {
            return Err(RpcError::value_error("invalid prepared task identity"));
        }
    }

    if let Some(existing) = payload.get("existing").and_then(Value::as_object) {
        let existing_digest = if existing.contains_key("_preparedRestorationInputDigest") {
            existing.get("_preparedRestorationInputDigest")
        } else {
            existing.get("_preparedInputDigest")
        };
        let valid_existing = is_strict_int(existing.get("_userId")) == user_id
            && user_id.is_some()
            && existing.get("status").and_then(Value::as_str) == Some("pending")
            && !truthy(existing.get("_workerStartedAt"))
            && !truthy(existing.get("aborted"))
            && existing_digest.and_then(Value::as_str) == Some(input_digest.as_str());
        if !valid_existing {
            return Err(RpcError::value_error(
                "prepared carrier identity or lifecycle changed",
            ));
        }
    }

    Ok(json!({"ok": true}))
}

// ── 10. manager/_floor_retry_stream.py ──────────────────────────────────────

pub fn rpc_converge_floor_retry_state(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("converge");
    let discarded = payload
        .get("discarded_billing")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    if mode == "error_usage" {
        let mut known = payload
            .get("usage")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if !discarded.is_empty() {
            let mut merged = known
                .get("_extra_billing_rounds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            merged.extend(discarded);
            known.insert("_extra_billing_rounds".to_string(), Value::Array(merged));
        }
        return Ok(json!({
            "known_usage": if known.is_empty() { Value::Null } else { Value::Object(known) },
        }));
    }

    let adopted = truthy(payload.get("adopted"));
    let pfx = s(payload.get("pfx"));

    let mut new_content: Option<String> = None;
    let mut new_thinking: Option<String> = None;
    let mut residue_entry: Option<Value> = None;
    let mut converge_log: Option<String> = None;

    if adopted {
        let base_c = s(payload.get("round_base_content"));
        let base_t = s(payload.get("round_base_thinking"));
        let msg_c = s(payload.get("msg_content"));
        let msg_t = s(payload.get("msg_reasoning"));
        let cur_c = s(payload.get("current_content"));
        let cur_t = s(payload.get("current_thinking"));
        let existing_residue_len = payload
            .get("existing_residue_len")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;

        let nc = format!("{base_c}{msg_c}");
        let nt = format!("{base_t}{msg_t}");
        if (!cur_c.is_empty() || !cur_t.is_empty()) && existing_residue_len < 8 {
            residue_entry = Some(json!({"content": cur_c, "thinking": cur_t}));
        }
        converge_log = Some(format!(
            "{pfx} [FloorRetry] converged task content/thinking from adopted resend (content={}chars thinking={}chars) — prevents first-attempt residue from being persisted",
            nc.chars().count(),
            nt.chars().count()
        ));
        new_content = Some(nc);
        new_thinking = Some(nt);
    }

    let mut updated_usage: Option<Value> = None;
    let mut billing_tags: Vec<String> = Vec::new();
    let mut billing_log: Option<String> = None;

    if !discarded.is_empty() {
        if let Some(mut u_obj) = payload.get("usage").and_then(Value::as_object).cloned() {
            let mut merged = u_obj
                .get("_extra_billing_rounds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for item in &discarded {
                billing_tags.push(s(item.get("tag")));
            }
            merged.extend(discarded);
            u_obj.insert("_extra_billing_rounds".to_string(), Value::Array(merged));
            let tags_repr = format!(
                "[{}]",
                billing_tags
                    .iter()
                    .map(|t| format!("'{}'", t.replace('\\', "\\\\").replace('\'', "\\'")))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            billing_log = Some(format!(
                "{pfx} [FloorRetry] preserved {} discarded-but-billed attempt(s) for honest cost accounting: tags={tags_repr}",
                billing_tags.len()
            ));
            updated_usage = Some(Value::Object(u_obj));
        }
    }

    Ok(json!({
        "adopted": adopted,
        "new_content": new_content,
        "new_thinking": new_thinking,
        "residue_entry": residue_entry,
        "converge_log": converge_log,
        "updated_usage": updated_usage,
        "billing_tags": billing_tags,
        "billing_log": billing_log,
    }))
}

// ── 11. manager/_recovery.py ────────────────────────────────────────────────

pub fn rpc_fold_recovery_rows(payload: &Value) -> RpcResult<Value> {
    let result_obj = payload.get("result").and_then(Value::as_object);
    let cursor = s(payload.get("cursor"));
    let mut recovered_tasks = payload
        .get("recovered_tasks")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut conversation_ids: Vec<String> = payload
        .get("conversation_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let mut seen: HashSet<String> = conversation_ids.iter().cloned().collect();
    let mut recovered_rows: Vec<Value> = payload
        .get("recovered_rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let round_index = payload
        .get("round_index")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let max_rounds = payload
        .get("max_rounds")
        .and_then(Value::as_i64)
        .unwrap_or(256);

    if let Some(rows) = result_obj
        .and_then(|r| r.get("recovered"))
        .and_then(Value::as_array)
    {
        recovered_tasks += rows.len() as i64;
        for row in rows {
            let Some(ro) = row.as_object() else {
                continue;
            };
            let cid = s(ro.get("conversationId"));
            if !cid.is_empty() && seen.insert(cid.clone()) {
                conversation_ids.push(cid.clone());
                recovered_rows.push(json!({
                    "taskId": s(ro.get("taskId")),
                    "conversationId": cid,
                }));
            }
        }
    }

    let remaining = result_obj.is_some_and(|r| truthy(r.get("remaining")));
    if !remaining {
        return Ok(json!({
            "done": true,
            "next_cursor": cursor,
            "recovered_tasks": recovered_tasks,
            "conversation_ids": conversation_ids,
            "recovered_rows": recovered_rows,
        }));
    }

    let next_cursor = result_obj.map(|r| s(r.get("nextKey"))).unwrap_or_default();
    if next_cursor.is_empty() || next_cursor == cursor {
        return Err(RpcError::runtime_error(
            "Task-result recovery cursor did not advance",
        ));
    }
    if round_index + 1 >= max_rounds {
        return Err(RpcError::runtime_error(
            "Task-result recovery exceeded its bounded round cap",
        ));
    }
    Ok(json!({
        "done": false,
        "next_cursor": next_cursor,
        "recovered_tasks": recovered_tasks,
        "conversation_ids": conversation_ids,
        "recovered_rows": recovered_rows,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abort_attribution_classifies_all_initiators() {
        let non_abort = rpc_abort_request_attribution(&json!({
            "error_type_name": "RuntimeError",
            "abort_reason": "user_abort",
        }))
        .unwrap();
        assert_eq!(non_abort["status"], "failed");
        assert!(non_abort["error_kind"].is_null());

        let fence = rpc_abort_request_attribution(&json!({
            "error_type_name": "AbortedError",
            "abort_reason": "worker_lease_lost",
        }))
        .unwrap();
        assert_eq!(fence["status"], "failed");
        assert_eq!(fence["error_kind"], "storage_fence");
        assert!(fence["error_detail"]
            .as_str()
            .unwrap()
            .contains("worker_lease_lost"));

        let dispatch = rpc_abort_request_attribution(&json!({
            "error_type_name": "AbortedError",
            "abort_reason": "dispatch_grant_revoked",
            "abort_reason_detail": "by coordinator",
        }))
        .unwrap();
        assert_eq!(dispatch["error_kind"], "dispatch_grant_revoked");
        assert!(dispatch["error_detail"]
            .as_str()
            .unwrap()
            .ends_with("by coordinator"));

        let guard = rpc_abort_request_attribution(&json!({
            "error_type_name": "CancelledError",
            "abort_reason": "hallucination_loop",
        }))
        .unwrap();
        assert_eq!(guard["error_kind"], "tool_loop");

        let person = rpc_abort_request_attribution(&json!({
            "error_type_name": "AbortedError",
            "abort_reason": "user_abort",
        }))
        .unwrap();
        assert_eq!(person["status"], "aborted");
        assert_eq!(person["unregistered_reason"], false);
    }

    #[test]
    fn transport_wait_beat_and_prepare_start() {
        let beat = rpc_advance_transport_wait_beat(&json!({
            "status_kind": "preparing_tool_call",
            "tool_name": "read_file",
            "tool_call_elapsed_s": 5,
            "tool_call_id": "tc1",
            "tool_call_count": 1,
            "announced_tool_call": null,
            "model": "claude-sonnet",
        }))
        .unwrap();
        assert_eq!(beat["bypass_budget"], true);
        assert_eq!(beat["phase_kwargs"]["toolCallId"], "tc1");
        assert_eq!(beat["new_announced_tool_call"], json!(["tc1", 1]));

        let prep = rpc_prepare_model_request_start(&json!({
            "task_id": "t1",
            "attempt_id": "att1",
            "prev_ordinal": 2,
            "tag": "R1",
            "model": "m1",
            "max_429_attempts": 10,
            "policy_max_429_attempts": 3,
            "attended": true,
            "rotate_signal": ["k1", "m1"],
            "pfx": "[Task t1][R1]",
        }))
        .unwrap();
        assert_eq!(prep["effective_max_429_attempts"], 3);
        assert_eq!(prep["ordinal"], 3);
        assert_eq!(prep["span_id"], "model:att1:3");
        assert_eq!(prep["round_num"], 1);
        assert_eq!(prep["check_probe_quota_reset"], true);
        assert!(prep["rotate_log"].as_str().unwrap().contains("k1:m1"));
    }

    #[test]
    fn provider_attempt_ingress_and_completion() {
        let ev = rpc_build_provider_attempt_event(&json!({
            "kind": "start",
            "prev_ordinal": 0,
            "fields": {"model": "fallback-m"},
            "parent_span_id": "model:a:1",
            "tag": "R2",
            "round_num": 2,
            "logical_model": "primary-m",
        }))
        .unwrap();
        assert_eq!(ev["attempt_ordinal"], 1);
        assert_eq!(ev["event_type"], "model_request_start");
        assert!(ev["waiting_phase"].is_object());

        let folded = rpc_fold_ingress_observation(&json!({
            "totals": {"dispatches": 0},
            "increment_dispatch": true,
            "receipt": {"deferredEvents": 4, "deferredCheckpoints": 1, "droppedEvents": 0, "deliveryFailures": 0, "flushIncomplete": false},
        }))
        .unwrap();
        assert_eq!(folded["totals"]["dispatches"], 1);
        assert_eq!(folded["totals"]["boundary_observers_pending"], true);
        assert_eq!(folded["observer_isolation"]["deferredEvents"], 4);

        let settled = rpc_settle_stream_completion(&json!({
            "usage": {
                "_dispatch": {"provider_id": "p2", "logical_model": "m2", "route_selection_ms": 12},
                "_model_limit_learned": {"model": "m2", "old_limit": 4096, "new_limit": 8192},
            },
            "message": {"content": "hello", "reasoning_content": "", "tool_calls": []},
            "finish_reason": "stop",
            "model": "m1",
            "task_provider_id": "p1",
            "conv_id": "c1",
            "prefix": "[T]",
            "is_verified_complete": true,
        }))
        .unwrap();
        assert_eq!(settled["provider_id"], "p2");
        assert_eq!(settled["request_status"], "succeeded");
        assert_eq!(settled["served_logical_model"], "m2");
        assert!(settled["completion_log"]
            .as_str()
            .unwrap()
            .contains("content=5chars"));
    }

    #[test]
    fn persist_witness_payload_errors_and_diagnostics() {
        let fenced = rpc_evaluate_checkpoint_witness(&json!({
            "current_record": {"status": "interrupted", "version": 3},
            "status": "running",
            "is_conversation_attempt": false,
            "task_tag": "t1",
        }))
        .unwrap();
        assert_eq!(fenced["ok"], false);

        let ok_w = rpc_evaluate_checkpoint_witness(&json!({
            "current_record": {"status": "running", "version": 4, "abort_source": "user"},
            "status": "done",
            "is_conversation_attempt": true,
            "task_tag": "t1",
        }))
        .unwrap();
        assert_eq!(ok_w["ok"], true);
        assert_eq!(ok_w["expected_version"], 4);
        assert_eq!(ok_w["tombstones"]["abort_source"], "user");

        let built = rpc_build_checkpoint_payload(&json!({
            "task_id": "t1",
            "conv_id": "c1",
            "user_id": 7,
            "content": "hi",
            "thinking": "",
            "status": "done",
            "created_at_ms": 1000,
            "written_at_ms": 2000,
            "expected_version": 4,
            "guard_contract": "v1",
            "require_parent": true,
            "tombstones": {"abort_source": "user"},
        }))
        .unwrap();
        assert!(built["command_id"]
            .as_str()
            .unwrap()
            .starts_with("task-checkpoint:"));
        assert_eq!(built["value"]["abort_source"], "user");

        let err = rpc_classify_checkpoint_storage_error(&json!({
            "code": "database_busy",
            "best_effort": false,
            "attempt": 1,
            "maximum_attempts": 5,
            "remaining_deadline_s": 0.08,
        }))
        .unwrap();
        assert_eq!(err["action"], "sleep_retry");
        assert!((err["delay_s"].as_f64().unwrap() - 0.08).abs() < 1e-9);

        let diag = rpc_classify_terminal_result_diagnostic(&json!({
            "status": "done",
            "content_len": 0,
            "thinking_len": 42,
            "has_error": false,
            "aborted": false,
            "task_tag": "t1",
            "conv_id": "c1",
            "finish_reason": "stop",
            "model": "m1",
            "provider_id": "p1",
        }))
        .unwrap();
        assert_eq!(diag["kind"], "thinking_only");
        assert_eq!(diag["level"], "warning");
    }

    #[test]
    fn registry_maintenance_events_and_sync_ops() {
        let init = rpc_build_initial_task_fields(&json!({
            "conv_id": "c1",
            "owner_user_id": 9,
            "tenant_id": "ten1",
            "config": {"checkpointImages": [{"sizeKB": 2.5}], "_turnId": "turn1"},
            "last_user_query": "hi",
            "msg_count": 3,
            "require_durable_cancellation": true,
            "t_created_monotonic": 12.5,
        }))
        .unwrap();
        assert_eq!(init["task_fields"]["_mcpImageBytes"], 2560);
        assert_eq!(init["runtime_meta"]["requireDurableCancellation"], true);

        let mid = rpc_resolve_routed_model_id(&json!({
            "selection_model_id": null,
            "first_candidate_offering": {"model": {"model_id": "m-off"}},
            "provider_offering_id": "off-1",
        }))
        .unwrap();
        assert_eq!(mid, json!("m-off"));

        let batch = rpc_project_running_tasks_batch(&json!({
            "mode": "conversation_map",
            "durable_rows": [],
            "raw_tasks": [
                {"id": "t1", "convId": "c1", "status": "running", "aborted": false, "is_carrier": false, "user_id": 1, "wedged": false, "created_at": 10.0},
                {"id": "t2", "convId": "c2", "status": "running", "aborted": false, "is_carrier": true, "user_id": 1, "wedged": false, "created_at": 10.0},
            ],
            "filter_user_id": 1,
            "now": 20.0,
        }))
        .unwrap();
        assert_eq!(batch, json!({"c1": "t1"}));

        let reap = rpc_build_reap_verdict_actions(&json!({
            "state": "interrupt",
            "task_id": "t1",
            "conv_id": "c1",
            "pid": 1234,
            "command_silence": 95.4,
            "now": 100.0,
        }))
        .unwrap();
        assert_eq!(reap["action"], "interrupt");
        assert_eq!(reap["cmd_interrupt"]["note"], "no output for 95s");

        let retries = rpc_select_pending_terminal_retry_ids(&json!({
            "tasks": [
                {"id": "a", "_terminalPersistencePending": true, "_terminalPersistenceRetryReady": true, "status": "done"},
                {"id": "b", "_terminalPersistencePending": true, "_terminalPersistenceRetryReady": true, "_finalize_started_at": 1.0, "status": "done"},
            ],
            "limit": 10,
        }))
        .unwrap();
        assert_eq!(retries, json!(["a"]));

        let orphan = rpc_format_orphan_summary(&json!({
            "orphans": [{"task_id": "t9", "conv_id": "", "age_secs": 4000}],
            "max_age_secs": 3600,
        }))
        .unwrap();
        assert_eq!(orphan["count"], 1);
        assert!(orphan["warning"].as_str().unwrap().contains("conv=-"));

        let ordered = rpc_prepare_ordered_event(&json!({
            "event": {"type": "phase", "phase": "working", "detail": "go", "executionAtMs": 55},
            "task_id": "t1",
            "attempt_id": "att1",
            "request_id": "req1",
            "conv_id": "c1",
            "turn_id": "turn1",
            "is_conversation_attempt": true,
            "observed_at": 55,
        }))
        .unwrap();
        assert_eq!(ordered["wire_defaults"]["turnId"], "turn1");
        assert_eq!(ordered["wire_defaults"]["executionAtMs"], 55);
        assert_eq!(ordered["phase_update"]["installsPhaseSnapshot"], true);

        let thr = rpc_should_emit_power_of_two_throttle(&json!({"prev_count": 3})).unwrap();
        assert_eq!(thr, json!({"count": 4, "should_log": true}));
        let thr2 = rpc_should_emit_power_of_two_throttle(&json!({"prev_count": 4})).unwrap();
        assert_eq!(thr2, json!({"count": 5, "should_log": false}));

        let sync_plan = rpc_plan_partial_checkpoint(&json!({
            "content": "hello",
            "thinking": "",
            "content_epoch": 2,
            "force": false,
            "sampled": false,
            "is_conversation_attempt": true,
            "turn_id": "turn1",
            "attempt_id": "att1",
            "model": "m1",
            "has_lane": true,
        }))
        .unwrap();
        assert_eq!(sync_plan["action"], "checkpoint");
        assert_eq!(sync_plan["delivery_mode"], "queued_lane");
        assert_eq!(sync_plan["log_verb"], "Queued");
    }

    #[test]
    fn partial_checkpoint_bounded_flags_avoid_shipping_content() {
        let empty = rpc_plan_partial_checkpoint(&json!({
            "has_content": false,
            "has_thinking": false,
            "force": false,
        }))
        .unwrap();
        assert_eq!(empty["action"], "skip_empty");

        let prose = rpc_plan_partial_checkpoint(&json!({
            "has_content": true,
            "has_thinking": false,
            "force": false,
        }))
        .unwrap();
        assert_eq!(prose["action"], "checkpoint");

        let thinking_only = rpc_plan_partial_checkpoint(&json!({
            "has_content": false,
            "has_thinking": true,
            "force": false,
        }))
        .unwrap();
        assert_eq!(thinking_only["action"], "checkpoint");
    }

    #[test]
    fn ingress_guard_pending_resume_prepared_floor_and_recovery() {
        let init = rpc_ingress_guard_init_state(&json!({
            "span_id": "s1",
            "task_id": "t1",
            "already_active": false,
            "is_child": false,
            "started_at": 10.0,
        }))
        .unwrap();
        assert_eq!(init["token"], "s1");
        assert!(rpc_ingress_guard_init_state(&json!({"already_active": true})).is_err());

        let bo = rpc_ingress_guard_backoff_s(&json!({"delivery_attempt": 3})).unwrap();
        assert_eq!(bo["can_retry"], true);
        assert!((bo["delay_s"].as_f64().unwrap() - 0.8).abs() < 1e-9);

        let fin = rpc_ingress_guard_finalize_receipt(&json!({
            "state": {"token": "s1", "active": true, "droppedEvents": 1, "queue": "internal"},
            "token": "s1",
            "is_child": true,
            "flush_timed_out": false,
            "completed_at": 20.0,
        }))
        .unwrap();
        assert_eq!(fin["child_failed"], true);
        assert!(fin["receipt"].get("queue").is_none());

        let parsed = rpc_parse_pending_resume(&json!({
            "raw": "{\"conversationIds\":[\"c1\",\" \",\"c2\"],\"interruptedReason\":\"process_killed\"}"
        }))
        .unwrap();
        assert_eq!(parsed["status"], "ok");
        assert_eq!(parsed["payload"]["conversationIds"], json!(["c1", "c2"]));

        let dis = rpc_dismiss_pending_resume_ids(&json!({
            "conversation_ids": ["c1"],
            "raw_current": "{\"conversationIds\":[\"c1\",\"c2\"],\"interruptedReason\":\"process_killed\"}",
            "now": 50.0,
        }))
        .unwrap();
        assert_eq!(dis["action"], "store");
        assert_eq!(dis["remaining"], json!(["c2"]));

        let valid_tid = format!("prepared-{}", "a".repeat(48));
        let valid_dig = "0".repeat(64);
        assert!(rpc_validate_prepared_restore(&json!({
            "task_id": valid_tid,
            "input_digest": valid_dig,
            "user_id": 5,
            "config_user_id": 5,
            "existing": {"_userId": 5, "status": "pending", "_preparedInputDigest": valid_dig},
        }))
        .is_ok());
        assert!(rpc_validate_prepared_restore(&json!({
            "task_id": "bad",
            "input_digest": valid_dig,
            "user_id": 5,
            "config_user_id": 5,
        }))
        .is_err());

        assert!(rpc_validate_interrupted_birth(&json!({
            "task_id": "t1",
            "user_id": 5,
            "birth_version": 1,
            "compact": {"task_id": "t1", "user_id": 5, "conv_id": "", "status": "interrupted", "version": 2},
            "row": {"version": 2, "value": {"task_id": "t1", "user_id": 5, "conv_id": "", "status": "interrupted", "interruptedReason": "server_restart"}},
        }))
        .is_ok());

        let conv = rpc_converge_floor_retry_state(&json!({
            "adopted": true,
            "pfx": "[T]",
            "round_base_content": "base-",
            "round_base_thinking": "",
            "msg_content": "new",
            "msg_reasoning": "think",
            "current_content": "old",
            "current_thinking": "",
            "existing_residue_len": 0,
            "usage": {"input_tokens": 10},
            "discarded_billing": [{"tag": "R1-FLOOR-DISCARDED-primary", "model": "m1", "usage": {}}],
        }))
        .unwrap();
        assert_eq!(conv["new_content"], "base-new");
        assert_eq!(conv["residue_entry"]["content"], "old");
        assert_eq!(
            conv["updated_usage"]["_extra_billing_rounds"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let rec = rpc_fold_recovery_rows(&json!({
            "result": {"recovered": [{"taskId": "t1", "conversationId": "c1"}, {"taskId": "t2", "conversationId": "c1"}], "remaining": true, "nextKey": "k2"},
            "cursor": "k1",
            "recovered_tasks": 0,
            "conversation_ids": [],
            "recovered_rows": [],
            "round_index": 0,
        }))
        .unwrap();
        assert_eq!(rec["done"], false);
        assert_eq!(rec["next_cursor"], "k2");
        assert_eq!(rec["recovered_tasks"], 2);
        assert_eq!(rec["conversation_ids"], json!(["c1"]));
    }
}
