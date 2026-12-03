//! Pure-Rust lifecycle, delivery profiling, replay policy, request inspector assembly,
//! streaming tool validation, workspace config rewriting, human-gate codecs,
//! invocation effect validation, and leaf pure-domain helpers (Domain 10).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::model_and_replay;
use crate::request_inspector::canonical_json;

const PORTABLE_DRIFT_FIELDS: &[&str] = &[
    "model",
    "provider_id",
    "providerId",
    "preset",
    "thinkingDepth",
    "modelRef",
    "preferredProviderId",
    "routing",
    "thinkingEnabled",
    "defaultThinkingDepth",
];

const MODEL_IDENTITY_FIELDS: &[&str] = &["model", "modelRef"];

const TURN_PROJECTION_PUBLIC_FIELDS: &[&str] = &[
    "usage",
    "apiRounds",
    "todoState",
    "waitingOn",
    "modifiedFiles",
    "modifiedFileList",
    "model",
    "preset",
    "thinkingDepth",
    "provider_id",
    "routeSnapshot",
];

const STREAMABLE_TOOLS: &[&str] = &[
    "read_files",
    "search_files",
    "grep_search",
    "find_files",
    "list_dir",
    "web_search",
    "fetch_url",
];

const PROJECT_READ_TOOLS: &[&str] = &[
    "read_files",
    "search_files",
    "grep_search",
    "find_files",
    "list_dir",
];

const INTERNAL_TOOL_PREFIXES: &[&str] = &["antml:", "anthropic.", "__"];

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        // ── Event delivery profile ──
        "lifecycle_and_delivery.delivery_profile_init_state" => {
            delivery_profile_init_state(payload)
        }
        "lifecycle_and_delivery.delivery_profile_record_stage" => {
            delivery_profile_record_stage(payload)
        }
        "lifecycle_and_delivery.delivery_profile_attempt_end" => {
            delivery_profile_attempt_end(payload)
        }
        "lifecycle_and_delivery.delivery_profile_publication" => {
            delivery_profile_publication(payload)
        }
        "lifecycle_and_delivery.delivery_profile_finish_sample" => {
            delivery_profile_finish_sample(payload)
        }
        "lifecycle_and_delivery.delivery_profile_oldest_active" => {
            delivery_profile_oldest_active(payload)
        }
        // ── Model replay ──
        "lifecycle_and_delivery.replay_mode_flags" => replay_mode_flags(payload),
        "lifecycle_and_delivery.replay_portable_drift_values" => {
            replay_portable_drift_values(payload)
        }
        "lifecycle_and_delivery.replay_build_history_headers" => {
            replay_build_history_headers(payload)
        }
        "lifecycle_and_delivery.replay_proof_pin" => replay_proof_pin(payload),
        "lifecycle_and_delivery.replay_evaluate_restore_checkpoint" => {
            replay_evaluate_restore_checkpoint(payload)
        }
        "lifecycle_and_delivery.replay_validate_retained_text" => {
            replay_validate_retained_text(payload)
        }
        "lifecycle_and_delivery.replay_prepare_completed_eval" => {
            replay_prepare_completed_eval(payload)
        }
        // ── Durable chat replay ──
        "lifecycle_and_delivery.durable_replay_normalize_snapshot" => {
            durable_replay_normalize_snapshot(payload)
        }
        "lifecycle_and_delivery.durable_replay_build_page_inputs" => {
            durable_replay_build_page_inputs(payload)
        }
        "lifecycle_and_delivery.durable_replay_check_bound_attempt" => {
            durable_replay_check_bound_attempt(payload)
        }
        "lifecycle_and_delivery.durable_replay_merge_turn_projection" => {
            durable_replay_merge_turn_projection(payload)
        }
        // ── Model config ──
        "lifecycle_and_delivery.model_config_validate_explicit_tools" => {
            model_config_validate_explicit_tools(payload)
        }
        "lifecycle_and_delivery.model_config_explicit_authority_maps" => {
            model_config_explicit_authority_maps(payload)
        }
        "lifecycle_and_delivery.model_config_plan_restrictions" => {
            model_config_plan_restrictions(payload)
        }
        "lifecycle_and_delivery.model_config_project_wire_provenance" => {
            model_config_project_wire_provenance(payload)
        }
        // ── Request inspector ──
        "lifecycle_and_delivery.inspector_child_sources" => inspector_child_sources(payload),
        "lifecycle_and_delivery.inspector_child_belongs" => inspector_child_belongs(payload),
        "lifecycle_and_delivery.inspector_assemble_fold_log" => {
            inspector_assemble_fold_log(payload)
        }
        "lifecycle_and_delivery.inspector_merge_conv_tasks" => inspector_merge_conv_tasks(payload),
        // ── Streaming tool executor ──
        "lifecycle_and_delivery.streaming_validate_tool_call_ready" => {
            streaming_validate_tool_call_ready(payload)
        }
        "lifecycle_and_delivery.streaming_match_announced_orphans" => {
            streaming_match_announced_orphans(payload)
        }
        "lifecycle_and_delivery.streaming_prefetch_plan" => streaming_prefetch_plan(payload),
        "lifecycle_and_delivery.streaming_callback_identity_plan" => {
            streaming_callback_identity_plan(payload)
        }
        "lifecycle_and_delivery.streaming_fetch_metadata" => streaming_fetch_metadata(payload),
        // ── Workspace delivery ──
        "lifecycle_and_delivery.workspace_task_outcome" => workspace_task_outcome(payload),
        "lifecycle_and_delivery.workspace_merge_binding_row" => {
            workspace_merge_binding_row(payload)
        }
        "lifecycle_and_delivery.workspace_rewrite_bound_config" => {
            workspace_rewrite_bound_config(payload)
        }
        "lifecycle_and_delivery.workspace_target_refusal_check" => {
            workspace_target_refusal_check(payload)
        }
        // ── Human gates ──
        "lifecycle_and_delivery.human_gate_encode_request_flag" => {
            human_gate_encode_request_flag(payload)
        }
        "lifecycle_and_delivery.human_gate_parse_durable_scope" => {
            human_gate_parse_durable_scope(payload)
        }
        "lifecycle_and_delivery.human_gate_check_pending_owner" => {
            human_gate_check_pending_owner(payload)
        }
        "lifecycle_and_delivery.human_gate_encode_answer_payload" => {
            human_gate_encode_answer_payload(payload)
        }
        "lifecycle_and_delivery.human_gate_decode_answer_payload" => {
            human_gate_decode_answer_payload(payload)
        }
        "lifecycle_and_delivery.human_gate_validate_response" => {
            human_gate_validate_response(payload)
        }
        "lifecycle_and_delivery.human_gate_find_durable_guidance_response" => {
            human_gate_find_durable_guidance_response(payload)
        }
        // ── Invocation effects, worker binding, requirement source ──
        "lifecycle_and_delivery.invocation_parse_effect_rows" => {
            invocation_parse_effect_rows(payload)
        }
        "lifecycle_and_delivery.invocation_apply_child_effect_receipt" => {
            invocation_apply_child_effect_receipt(payload)
        }
        "lifecycle_and_delivery.invocation_validate_checkpoint_ack" => {
            invocation_validate_checkpoint_ack(payload)
        }
        "lifecycle_and_delivery.invocation_validate_effect_batch" => {
            invocation_validate_effect_batch(payload)
        }
        "lifecycle_and_delivery.worker_validate_identity" => worker_validate_identity(payload),
        "lifecycle_and_delivery.worker_validate_entry_and_lineage" => {
            worker_validate_entry_and_lineage(payload)
        }
        "lifecycle_and_delivery.requirement_validate_source" => {
            requirement_validate_source(payload)
        }
        // ── Leaf pure-domain helpers ──
        "lifecycle_and_delivery.workspace_ref_filter_links" => workspace_ref_filter_links(payload),
        "lifecycle_and_delivery.workspace_ref_build_ui_fence" => {
            workspace_ref_build_ui_fence(payload)
        }
        "lifecycle_and_delivery.native_compile_application_profile" => {
            native_compile_application_profile(payload)
        }
        "lifecycle_and_delivery.native_validate_and_strip_wire_tools" => {
            native_validate_and_strip_wire_tools(payload)
        }
        "lifecycle_and_delivery.attachments_partition" => attachments_partition(payload),
        "lifecycle_and_delivery.explained_wait_select" => explained_wait_select(payload),
        "lifecycle_and_delivery.tool_hooks_refusal" => tool_hooks_refusal(payload),
        "lifecycle_and_delivery.working_tool_sources_paginate" => {
            working_tool_sources_paginate(payload)
        }
        "lifecycle_and_delivery.working_tool_sources_match_quote_spans" => {
            working_tool_sources_match_quote_spans(payload)
        }
        "lifecycle_and_delivery.message_input_select_whole" => message_input_select_whole(payload),
        _ => {
            if let Some(res) = crate::deep_costs_lifecycle::dispatch_lifecycle(op, payload)? {
                return Ok(res);
            }
            Err(RpcError::value_error(format!(
                "unknown lifecycle_and_delivery op: {op}"
            )))
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  Common helpers
// ═══════════════════════════════════════════════════════════════════════════

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn value_as_i128(v: &Value) -> Option<i128> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i as i128)
            } else {
                n.as_u64().map(|u| u as i128)
            }
        }
        _ => None,
    }
}

fn value_as_u64_saturating(v: &Value) -> u64 {
    match v {
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                u
            } else if let Some(i) = n.as_i64() {
                i.max(0) as u64
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() && f > 0.0 {
                    f as u64
                } else {
                    0
                }
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn value_as_strict_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

fn nonnegative_ms(v: Option<&Value>) -> i64 {
    let Some(val) = v else {
        return 0;
    };
    match val {
        Value::Null => 0,
        Value::Bool(b) => i64::from(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.max(0)
            } else if let Some(u) = n.as_u64() {
                (u.min(i64::MAX as u64)) as i64
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    (f as i64).max(0)
                } else {
                    0
                }
            } else {
                0
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                0
            } else {
                trimmed.parse::<i64>().unwrap_or(0).max(0)
            }
        }
        _ => 0,
    }
}

fn extract_tool_schema_name(tool: &Value) -> String {
    if let Some(obj) = tool.as_object() {
        if let Some(fn_name) = obj
            .get("function")
            .and_then(Value::as_object)
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
        {
            if !fn_name.is_empty() {
                return fn_name.to_string();
            }
        }
        if let Some(name) = obj.get("name").and_then(Value::as_str) {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    String::new()
}

fn escape_json_ascii(raw_json: &str) -> String {
    let mut out = String::with_capacity(raw_json.len());
    for ch in raw_json.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let cp = ch as u32;
            if cp <= 0xFFFF {
                out.push_str(&format!("\\u{:04x}", cp));
            } else {
                let adj = cp - 0x10000;
                let hi = 0xD800 + (adj >> 10);
                let lo = 0xDC00 + (adj & 0x3FF);
                out.push_str(&format!("\\u{:04x}\\u{:04x}", hi, lo));
            }
        }
    }
    out
}

// ═══════════════════════════════════════════════════════════════════════════
//  1. Event Delivery Profile
// ═══════════════════════════════════════════════════════════════════════════

fn record_stage_row_in_place(row: &mut Map<String, Value>, nanos: i128) -> bool {
    if nanos < 0 {
        return false;
    }
    let n = nanos.min(u64::MAX as i128) as u64;
    let count = value_as_u64_saturating(row.get("count").unwrap_or(&Value::Null)).saturating_add(1);
    let total =
        value_as_u64_saturating(row.get("totalNanos").unwrap_or(&Value::Null)).saturating_add(n);
    let max_n = value_as_u64_saturating(row.get("maxNanos").unwrap_or(&Value::Null)).max(n);
    let bucket = if n <= 1 {
        0usize
    } else {
        ((64 - (n - 1).leading_zeros()) as usize).min(63)
    };
    row.insert("count".into(), json!(count));
    row.insert("totalNanos".into(), json!(total));
    row.insert("maxNanos".into(), json!(max_n));
    if let Some(hist) = row
        .get_mut("log2NanosHistogram")
        .and_then(Value::as_array_mut)
    {
        if bucket < hist.len() {
            let prev = value_as_u64_saturating(&hist[bucket]);
            hist[bucket] = json!(prev.saturating_add(1));
        }
    }
    true
}

fn delivery_profile_init_state(payload: &Value) -> RpcResult<Value> {
    let mut stages = Map::new();
    if let Some(anchors) = payload.get("anchors").and_then(Value::as_array) {
        for anchor in anchors {
            if let Some(name) = anchor.as_str() {
                stages.insert(
                    name.to_string(),
                    json!({
                        "count": 0,
                        "totalNanos": 0,
                        "maxNanos": 0,
                        "log2NanosHistogram": vec![0u64; 64],
                    }),
                );
            }
        }
    }
    let mut attempt_outcomes = Map::new();
    if let Some(outcomes) = payload.get("attempt_outcomes").and_then(Value::as_array) {
        for o in outcomes {
            if let Some(name) = o.as_str() {
                attempt_outcomes.insert(
                    name.to_string(),
                    json!({
                        "count": 0,
                        "totalNanos": 0,
                        "maxNanos": 0,
                    }),
                );
            }
        }
    }
    Ok(json!({
        "stages": stages,
        "outcomes": {"committed": 0, "revoked": 0},
        "attempt_outcomes": attempt_outcomes,
    }))
}

fn delivery_profile_record_stage(payload: &Value) -> RpcResult<Value> {
    let mut row = payload
        .get("row")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value_error("row must be an object"))?;
    let nanos = payload
        .get("nanos")
        .and_then(value_as_i128)
        .ok_or_else(|| RpcError::value_error("nanos must be an integer"))?;
    let ok = record_stage_row_in_place(&mut row, nanos);
    Ok(json!({
        "invalid": !ok,
        "row": row,
    }))
}

fn delivery_profile_attempt_end(payload: &Value) -> RpcResult<Value> {
    let mut stage_row = payload
        .get("stage_row")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value_error("stage_row must be an object"))?;
    let mut attempt_outcomes = payload
        .get("attempt_outcomes")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value_error("attempt_outcomes must be an object"))?;
    let start = payload
        .get("start")
        .and_then(value_as_i128)
        .ok_or_else(|| RpcError::value_error("start must be an integer"))?;
    let now = payload
        .get("now")
        .and_then(value_as_i128)
        .ok_or_else(|| RpcError::value_error("now must be an integer"))?;
    let failed = payload.get("failed").map(is_truthy).unwrap_or(false);
    let duration = now - start;
    let valid = record_stage_row_in_place(&mut stage_row, duration);

    let mut outcome = match payload.get("outcome").and_then(Value::as_str) {
        Some(s) => s.to_string(),
        None => {
            if failed {
                "other_failure".to_string()
            } else {
                "ok".to_string()
            }
        }
    };
    if !attempt_outcomes.contains_key(&outcome) {
        outcome = "other_failure".to_string();
    }
    if duration >= 0 {
        let d = duration.min(u64::MAX as i128) as u64;
        if let Some(row) = attempt_outcomes
            .get_mut(&outcome)
            .and_then(Value::as_object_mut)
        {
            let count =
                value_as_u64_saturating(row.get("count").unwrap_or(&Value::Null)).saturating_add(1);
            let total = value_as_u64_saturating(row.get("totalNanos").unwrap_or(&Value::Null))
                .saturating_add(d);
            let max_n = value_as_u64_saturating(row.get("maxNanos").unwrap_or(&Value::Null)).max(d);
            row.insert("count".into(), json!(count));
            row.insert("totalNanos".into(), json!(total));
            row.insert("maxNanos".into(), json!(max_n));
        }
    }
    let wall_delta = if duration > 0 {
        duration.min(u64::MAX as i128) as u64
    } else {
        0
    };
    Ok(json!({
        "invalid": !valid,
        "stage_row": stage_row,
        "attempt_outcomes": attempt_outcomes,
        "wall_delta": wall_delta,
    }))
}

fn delivery_profile_publication(payload: &Value) -> RpcResult<Value> {
    let frames = payload
        .get("frames")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("frames must be a list"))?;
    let target_seq = payload
        .get("sequence")
        .ok_or_else(|| RpcError::value_error("sequence required"))?;
    let ack_ns = payload.get("ack_ns").and_then(value_as_i128);
    let visibility_start = payload
        .get("visibility_start")
        .and_then(value_as_i128)
        .ok_or_else(|| RpcError::value_error("visibility_start must be int"))?;
    let callback_start = payload.get("callback_start").and_then(value_as_i128);
    let end = payload
        .get("end")
        .and_then(value_as_i128)
        .ok_or_else(|| RpcError::value_error("end must be int"))?;
    let mut stages = payload
        .get("stages")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value_error("stages must be an object"))?;

    let accepted = frames.iter().find_map(|pair| {
        let arr = pair.as_array()?;
        if arr.len() >= 2 && &arr[0] == target_seq {
            value_as_i128(&arr[1])
        } else {
            None
        }
    });
    let (Some(accepted_ns), Some(ack)) = (accepted, ack_ns) else {
        return Ok(json!({
            "valid": false,
            "invalid_count": 1,
            "stages": stages,
            "accept_to_end": null,
        }));
    };

    let mut invalid_count = 0u64;
    let mut rec = |name: &str, delta: i128| {
        if let Some(row) = stages.get_mut(name).and_then(Value::as_object_mut) {
            if !record_stage_row_in_place(row, delta) {
                invalid_count += 1;
            }
        }
    };
    rec("ack_to_visibility", visibility_start - ack);
    rec(
        "visibility_update",
        callback_start.unwrap_or(end) - visibility_start,
    );
    if let Some(cb) = callback_start {
        rec("publish_callback", end - cb);
        rec("accept_to_publish", end - accepted_ns);
    }
    let accept_to_end = (end - accepted_ns).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    Ok(json!({
        "valid": true,
        "invalid_count": invalid_count,
        "stages": stages,
        "accept_to_end": accept_to_end,
    }))
}

fn delivery_profile_finish_sample(payload: &Value) -> RpcResult<Value> {
    let mut slow = payload
        .get("slow")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let sample = payload
        .get("sample")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("sample must be an object"))?;
    let outcome = payload.get("outcome").and_then(Value::as_str).unwrap_or("");
    let max_slow = payload
        .get("max_slow_samples")
        .and_then(Value::as_u64)
        .unwrap_or(32) as usize;

    let first_frame_ns = sample
        .get("first_frame_ns")
        .and_then(value_as_i128)
        .unwrap_or(0);
    let ack_ns = sample.get("ack_ns").and_then(value_as_i128);
    let accepted_to_ack: Value = match ack_ns {
        Some(a) => json!((a - first_frame_ns).clamp(i64::MIN as i128, i64::MAX as i128) as i64),
        None => Value::Null,
    };

    let row = json!({
        "sample": sample.get("number").cloned().unwrap_or(json!(0)),
        "events": sample.get("events").cloned().unwrap_or(json!(0)),
        "attempts": sample.get("attempts").cloned().unwrap_or(json!(0)),
        "failedAttempts": sample.get("failed_attempts").cloned().unwrap_or(json!(0)),
        "enteredPublishCallbacks": sample.get("published").cloned().unwrap_or(json!(0)),
        "publishErrors": sample.get("publish_errors").cloned().unwrap_or(json!(0)),
        "outcome": outcome,
        "attemptWallNanos": sample.get("attempt_wall_ns").cloned().unwrap_or(json!(0)),
        "attemptGapNanos": sample.get("attempt_gap_ns").cloned().unwrap_or(json!(0)),
        "maxAcceptToPublishNanos": sample.get("max_publish_ns").cloned().unwrap_or(json!(0)),
        "acceptedToAckNanos": accepted_to_ack,
    });
    slow.push(row);
    slow.sort_by(|a, b| {
        let key = |v: &Value| -> i128 {
            let p = v
                .get("maxAcceptToPublishNanos")
                .and_then(value_as_i128)
                .unwrap_or(0);
            let k = v
                .get("acceptedToAckNanos")
                .and_then(value_as_i128)
                .unwrap_or(0);
            p.max(k)
        };
        key(b).cmp(&key(a))
    });
    slow.truncate(max_slow);
    Ok(Value::Array(slow))
}

fn delivery_profile_oldest_active(payload: &Value) -> RpcResult<Value> {
    let mut active = payload
        .get("active_samples")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let now = payload.get("now").and_then(value_as_i128).unwrap_or(0);
    let max_slow = payload
        .get("max_slow_samples")
        .and_then(Value::as_u64)
        .unwrap_or(32) as usize;

    active.sort_by_key(|s| s.get("first_frame_ns").and_then(value_as_i128).unwrap_or(0));
    let oldest: Vec<Value> = active
        .into_iter()
        .take(max_slow)
        .map(|s| {
            let first_ns = s.get("first_frame_ns").and_then(value_as_i128).unwrap_or(0);
            let age = (now - first_ns).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
            json!({
                "sample": s.get("number").cloned().unwrap_or(json!(0)),
                "events": s.get("events").cloned().unwrap_or(json!(0)),
                "attempts": s.get("attempts").cloned().unwrap_or(json!(0)),
                "ageNanos": age,
                "persistenceStarted": s.get("persistence_started").map(is_truthy).unwrap_or(false),
            })
        })
        .collect();
    Ok(Value::Array(oldest))
}

// ═══════════════════════════════════════════════════════════════════════════
//  2. Model Replay
// ═══════════════════════════════════════════════════════════════════════════

fn has_resume_data_cfg(cfg: &Map<String, Value>) -> bool {
    [
        "checkpointToolRounds",
        "contentPrefix",
        "resumePrefill",
        "_resumeSource",
    ]
    .iter()
    .any(|k| cfg.get(*k).map(is_truthy).unwrap_or(false))
}

fn supports_completed_publication_cfg(cfg: &Map<String, Value>) -> bool {
    !["flowId", "flowBuiltin", "flowDefinition", "toolHistory"]
        .iter()
        .any(|k| cfg.get(*k).map(is_truthy).unwrap_or(false))
}

fn is_portable_drift_list(drift: &[String]) -> bool {
    !drift.is_empty()
        && drift
            .iter()
            .all(|name| PORTABLE_DRIFT_FIELDS.contains(&name.as_str()))
}

fn replay_mode_flags(payload: &Value) -> RpcResult<Value> {
    let cfg = payload
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let has_validated_context = payload
        .get("has_validated_context")
        .map(is_truthy)
        .unwrap_or(false);
    let has_resume = has_resume_data_cfg(&cfg);
    let supports_pub = supports_completed_publication_cfg(&cfg);
    let publishes = supports_pub && !cfg.get("autopilot").map(is_truthy).unwrap_or(false);
    let supports_restore = supports_pub && (has_validated_context || !has_resume);
    Ok(json!({
        "has_resume_data": has_resume,
        "supports_completed_publication": supports_pub,
        "publishes_completed_checkpoint": publishes,
        "supports_prefix_restore": supports_restore,
    }))
}

fn replay_portable_drift_values(payload: &Value) -> RpcResult<Value> {
    let cached = payload.get("cached");
    let drift: Vec<String> = payload
        .get("drift")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let fields = cached
        .and_then(Value::as_object)
        .and_then(|c| c.get("policyFields"))
        .and_then(Value::as_array);
    let old_map = fields.and_then(|arr| {
        if arr.len() == 4 {
            arr[2].as_object()
        } else {
            None
        }
    });
    let Some(old_obj) = old_map else {
        let mut out = Map::new();
        if drift.is_empty() {
            out.insert("portablePolicy".into(), json!("unrecorded"));
        } else {
            for name in drift {
                out.insert(name, json!("unrecorded"));
            }
        }
        return Ok(Value::Object(out));
    };
    let current = payload
        .get("current_fields_map")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut out = Map::new();
    for name in drift {
        if PORTABLE_DRIFT_FIELDS.contains(&name.as_str()) {
            let old_val = old_obj.get(&name).cloned().unwrap_or(Value::Null);
            let cur_val = current.get(&name).cloned().unwrap_or(Value::Null);
            out.insert(name, json!([old_val, cur_val]));
        }
    }
    Ok(Value::Object(out))
}

fn replay_build_history_headers(payload: &Value) -> RpcResult<Value> {
    let covered = payload.get("covered").and_then(Value::as_i64).unwrap_or(0);
    let row_headers = payload
        .get("row_headers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let expected_count = payload.get("expected_count").and_then(Value::as_u64);

    let headers: Vec<Value> = if covered == 0 {
        row_headers
    } else if let (Some(ch), Some(ph)) = (
        payload.get("cached_headers").and_then(Value::as_array),
        payload
            .get("cached_publisher_header")
            .and_then(Value::as_array),
    ) {
        let mut combined = Vec::with_capacity(ch.len() + 1 + row_headers.len());
        combined.extend(ch.iter().cloned());
        combined.push(Value::Array(ph.clone()));
        combined.extend(row_headers);
        combined
    } else {
        return Ok(Value::Null);
    };

    if expected_count == Some(headers.len() as u64) {
        Ok(Value::Array(headers))
    } else {
        Ok(Value::Null)
    }
}

fn replay_proof_pin(payload: &Value) -> RpcResult<Value> {
    let covered = payload.get("covered").cloned().unwrap_or(Value::Null);
    let continuation_val = if payload
        .get("has_continuation")
        .map(is_truthy)
        .unwrap_or(false)
    {
        json!([
            payload
                .get("continuation_proof")
                .cloned()
                .unwrap_or(Value::Null),
            payload
                .get("continuation_turns")
                .cloned()
                .unwrap_or(Value::Null),
        ])
    } else {
        Value::Null
    };
    let input_turn_id = payload.get("input_turn_id");
    let turn_headers: Vec<Value> = payload
        .get("turn_headers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|row| {
                    let mut items = row.as_array().cloned().unwrap_or_default();
                    if items.len() >= 5
                        && input_turn_id.is_some()
                        && Some(&items[0]) == input_turn_id
                    {
                        items[4] = Value::Null;
                    }
                    Value::Array(items)
                })
                .collect()
        })
        .unwrap_or_default();
    let fp_payload = json!({
        "value": {
            "covered": covered,
            "continuation": continuation_val,
            "turns": turn_headers,
        }
    });
    let fingerprint = model_and_replay::dispatch("model_and_replay.digest", &fp_payload)?;
    let include_pin = payload.get("build_pin").map(is_truthy).unwrap_or(false);
    if !include_pin {
        return Ok(json!({"fingerprint": fingerprint}));
    }
    let pin = json!({
        "targetTurnId": payload.get("target_turn_id").cloned().unwrap_or(Value::Null),
        "inputTurnId": input_turn_id.cloned().unwrap_or(Value::Null),
        "inputRevision": payload.get("input_revision").cloned().unwrap_or(Value::Null),
        "history": fingerprint,
    });
    Ok(json!({
        "fingerprint": fingerprint,
        "pin": pin,
    }))
}

fn replay_evaluate_restore_checkpoint(payload: &Value) -> RpcResult<Value> {
    let has_validated = payload
        .get("has_validated_context")
        .map(is_truthy)
        .unwrap_or(false);
    let detached = payload.get("detached").map(is_truthy).unwrap_or(false);
    let resume = payload.get("resume").map(is_truthy).unwrap_or(false);
    let target_turn_id = payload.get("target_turn_id");

    let Some(cached) = payload.get("cached").and_then(Value::as_object) else {
        let reason = payload
            .get("validated_context_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        let status = match reason {
            "history_changed"
            | "terminal_changed"
            | "legacy_proof"
            | "checkpoint_not_before_target"
            | "replay_disabled" => reason,
            _ => "checkpoint_missing",
        };
        return Ok(json!({
            "ok": false,
            "status": status,
            "log_history_change": reason == "history_changed" && !detached,
        }));
    };

    if resume {
        let terminal = cached
            .get("turns")
            .and_then(Value::as_array)
            .and_then(|arr| arr.last());
        if let Some(Value::Array(term_arr)) = terminal {
            if !term_arr.is_empty() && Some(&term_arr[0]) == target_turn_id {
                return Ok(json!({
                    "ok": false,
                    "status": "checkpoint_not_before_target",
                }));
            }
        }
    }

    if let Some(proof) = cached.get("historyProof") {
        let valid_v2 = proof
            .as_object()
            .and_then(|p| p.get("version"))
            .and_then(value_as_strict_int)
            == Some(2);
        if !valid_v2 {
            return Ok(json!({"ok": false, "status": "legacy_proof"}));
        }
        if !has_validated {
            return Ok(json!({"ok": false, "status": "proof_requires_authority"}));
        }
    }

    let policy_digest = payload
        .get("policy_digest")
        .and_then(Value::as_str)
        .unwrap_or("");
    let effort_policy = payload
        .get("effort_policy")
        .and_then(Value::as_str)
        .unwrap_or("");
    let portable_policy = payload
        .get("portable_policy")
        .and_then(Value::as_str)
        .unwrap_or("");
    let drift: Vec<String> = payload
        .get("drift")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let mut same_policy = cached.get("policy").and_then(Value::as_str) == Some(policy_digest);
    let same_effort_policy = !effort_policy.is_empty()
        && cached.get("effortPolicy").and_then(Value::as_str) == Some(effort_policy);
    let mut same_prefix_policy = same_policy || same_effort_policy;
    let mut policy_equivalent = false;
    if !same_prefix_policy && drift.is_empty() {
        same_policy = true;
        same_prefix_policy = true;
        policy_equivalent = true;
    }

    let drift_is_portable = is_portable_drift_list(&drift);
    let portable = !same_prefix_policy
        && (drift_is_portable
            || cached.get("portablePolicy").and_then(Value::as_str) == Some(portable_policy));
    if !same_prefix_policy && !portable {
        return Ok(json!({
            "ok": false,
            "status": "policy_changed",
            "drift": drift,
            "policy_equivalent": policy_equivalent,
        }));
    }

    let prior = cached
        .get("turns")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let legacy_prefix = has_validated && !cached.contains_key("historyProof");
    let witnesses = if legacy_prefix {
        payload
            .get("rows_prefix_witnesses")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else {
        payload
            .get("witnesses")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    if (!has_validated || legacy_prefix)
        && (prior.is_empty()
            || witnesses.len() < prior.len()
            || witnesses[..prior.len()] != prior[..])
    {
        return Ok(json!({
            "ok": false,
            "status": "authority_changed",
            "drift": drift,
            "policy_equivalent": policy_equivalent,
        }));
    }

    let Some(raw_messages) = cached.get("messages").and_then(Value::as_array) else {
        return Ok(json!({
            "ok": false,
            "status": "invalid_checkpoint",
            "drift": drift,
            "policy_equivalent": policy_equivalent,
        }));
    };
    let last_is_assistant = raw_messages
        .last()
        .and_then(Value::as_object)
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        == Some("assistant");
    if raw_messages.is_empty() || !last_is_assistant {
        return Ok(json!({
            "ok": false,
            "status": "invalid_checkpoint",
            "drift": drift,
            "policy_equivalent": policy_equivalent,
        }));
    }

    let mut messages = raw_messages.clone();
    let mut keep_media = false;
    if portable {
        keep_media = cached
            .get("policyFields")
            .and_then(Value::as_array)
            .is_some()
            && drift_is_portable
            && !drift
                .iter()
                .any(|d| MODEL_IDENTITY_FIELDS.contains(&d.as_str()));
        let proj = model_and_replay::dispatch(
            "model_and_replay.portable_projection",
            &json!({
                "messages": messages,
                "keep_media": keep_media,
                "keep_historical_context": false,
            }),
        )?;
        if proj["projected"].is_null() {
            return Ok(json!({
                "ok": false,
                "status": "nonportable_checkpoint",
                "drift": drift,
                "policy_equivalent": policy_equivalent,
                "refusal": proj["refusal"],
                "keep_media": keep_media,
            }));
        }
        messages = proj["projected"].as_array().cloned().unwrap_or_default();
    }

    if !detached {
        for msg in &mut messages {
            if let Some(obj) = msg.as_object_mut() {
                if obj.get("role").and_then(Value::as_str) == Some("assistant")
                    && (obj
                        .get("thinking_signature")
                        .map(is_truthy)
                        .unwrap_or(false)
                        || obj
                            .get("_anthropic_content_blocks")
                            .map(is_truthy)
                            .unwrap_or(false))
                {
                    obj.insert("_reasoning_continuity".into(), json!("completed_turn"));
                }
            }
        }
    }

    let status = if portable {
        "restored_portable"
    } else if !same_policy && same_effort_policy {
        "restored_effort"
    } else {
        "restored"
    };
    let covered = if !detached && (!has_validated || legacy_prefix) {
        prior.len()
    } else {
        0
    };

    Ok(json!({
        "ok": true,
        "status": status,
        "drift": drift,
        "policy_equivalent": policy_equivalent,
        "portable": portable,
        "same_policy": same_policy,
        "same_effort_policy": same_effort_policy,
        "same_prefix_policy": same_prefix_policy,
        "keep_media": keep_media,
        "messages": messages,
        "covered": covered,
        "prior_len": prior.len(),
    }))
}

fn replay_validate_retained_text(payload: &Value) -> RpcResult<Value> {
    let status = payload
        .get("context_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_cont_key = payload
        .get("has_continuation_key")
        .map(is_truthy)
        .unwrap_or(false);
    let cached = payload.get("cached");
    let covered = payload.get("covered").and_then(value_as_strict_int);
    let rows_len = payload.get("rows_len").and_then(Value::as_i64).unwrap_or(0);

    if status == "checkpoint_missing"
        && has_cont_key
        && cached.map(Value::is_null).unwrap_or(true)
        && covered == Some(0)
    {
        return Ok(json!({"verdict": "verified_absent"}));
    }
    let Some(cached_obj) = cached.and_then(Value::as_object) else {
        return Ok(json!({"verdict": "indeterminate"}));
    };
    let Some(cov) = covered else {
        return Ok(json!({"verdict": "indeterminate"}));
    };
    if status != "available" || !(0 < cov && cov < rows_len) {
        return Ok(json!({"verdict": "indeterminate"}));
    }
    if !payload.get("encode_ok").map(is_truthy).unwrap_or(false) {
        return Ok(json!({"verdict": "indeterminate"}));
    }
    let Some(proof) = cached_obj.get("historyProof").and_then(Value::as_object) else {
        return Ok(json!({"verdict": "indeterminate"}));
    };
    let version_ok = proof.get("version").and_then(value_as_strict_int) == Some(2);
    let count_ok = proof.get("count").and_then(value_as_strict_int) == Some(cov - 1);
    let first_turn = cached_obj
        .get("turns")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let witness_ok = first_turn.is_some() && first_turn == payload.get("covered_witness");
    if !version_ok || !count_ok || !witness_ok {
        return Ok(json!({"verdict": "indeterminate"}));
    }
    if payload
        .get("has_nested_media")
        .map(is_truthy)
        .unwrap_or(false)
    {
        return Ok(json!({"verdict": "indeterminate"}));
    }
    let Some(messages) = cached_obj.get("messages").and_then(Value::as_array) else {
        return Ok(json!({"verdict": "indeterminate"}));
    };
    let bad_msg = messages.iter().any(|m| {
        let Some(obj) = m.as_object() else {
            return true;
        };
        if obj
            .get("_modelImageSources")
            .map(is_truthy)
            .unwrap_or(false)
            || obj.get("attachments").map(is_truthy).unwrap_or(false)
        {
            return true;
        }
        match obj.get("content") {
            None => false,
            Some(Value::String(_)) => false,
            Some(_) => true,
        }
    });
    if bad_msg {
        return Ok(json!({"verdict": "indeterminate"}));
    }
    Ok(json!({"verdict": "candidate"}))
}

fn replay_prepare_completed_eval(payload: &Value) -> RpcResult<Value> {
    let cfg = payload
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let has_resume = has_resume_data_cfg(&cfg);
    let supports_pub = supports_completed_publication_cfg(&cfg);

    let checks = [
        (
            "missing_base",
            !payload.get("base_is_list").map(is_truthy).unwrap_or(false),
        ),
        (
            "missing_identity",
            !payload.get("owner_present").map(is_truthy).unwrap_or(false)
                || !payload.get("conv_id").map(is_truthy).unwrap_or(false)
                || !payload.get("turn_id").map(is_truthy).unwrap_or(false),
        ),
        ("unsupported_mode", !supports_pub),
        (
            "unverified_resume_context",
            has_resume && payload.get("resume_context_hydrated") != Some(&Value::Bool(true)),
        ),
        (
            "failed_or_aborted",
            payload.get("task_error").map(is_truthy).unwrap_or(false)
                || payload.get("task_aborted").map(is_truthy).unwrap_or(false),
        ),
        (
            "unverified_inbox_delivery",
            payload
                .get("unverified_inbox_delivery")
                .map(is_truthy)
                .unwrap_or(false),
        ),
        (
            "multi_turn_run",
            payload
                .get("visible_run_turn_ids")
                .map(is_truthy)
                .unwrap_or(false),
        ),
    ];
    for (reason, blocked) in checks {
        if blocked {
            return Ok(json!({"ok": false, "reason": reason}));
        }
    }

    let mut messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(closing) = payload.get("closing_message") {
        if !closing.is_null() {
            messages.push(closing.clone());
        }
    }
    let last_obj = messages.last().and_then(Value::as_object);
    if last_obj.and_then(|m| m.get("role")).and_then(Value::as_str) != Some("assistant") {
        return Ok(json!({"ok": false, "reason": "missing_final_model_message"}));
    }
    let last = last_obj.unwrap();
    if has_resume {
        let task_content = payload
            .get("task_content")
            .cloned()
            .unwrap_or_else(|| json!(""));
        let msg_content = last.get("content").cloned().unwrap_or(Value::Null);
        if msg_content != task_content {
            return Ok(json!({"ok": false, "reason": "resume_content_unrepresented"}));
        }
    }
    if last.get("tool_calls").map(is_truthy).unwrap_or(false)
        || last.get("function_call").map(is_truthy).unwrap_or(false)
    {
        return Ok(json!({"ok": false, "reason": "unfinished_tool_batch"}));
    }

    let cfg_model = cfg.get("model");
    let task_model = payload.get("task_model");
    let switched = cfg_model.map(is_truthy).unwrap_or(false) && task_model != cfg_model;
    if switched {
        let proj = model_and_replay::dispatch(
            "model_and_replay.portable_projection",
            &json!({
                "messages": messages,
                "keep_media": false,
                "keep_historical_context": true,
            }),
        )?;
        if proj["projected"].is_null() {
            return Ok(json!({"ok": false, "reason": "model_changed_during_run"}));
        }
        messages = proj["projected"].as_array().cloned().unwrap_or_default();
    }

    let turn_id = payload.get("turn_id").cloned().unwrap_or(Value::Null);
    let mut turns = payload
        .get("base")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    turns.push(json!([turn_id, "0".repeat(64)]));

    let mut candidate = Map::new();
    candidate.insert(
        "policy".into(),
        payload.get("policy_digest").cloned().unwrap_or(Value::Null),
    );
    candidate.insert(
        "policyFields".into(),
        payload
            .get("ingress_fields")
            .cloned()
            .unwrap_or(Value::Null),
    );
    candidate.insert(
        "portablePolicy".into(),
        payload
            .get("portable_policy")
            .cloned()
            .unwrap_or(Value::Null),
    );
    candidate.insert(
        "effortPolicy".into(),
        payload.get("effort_policy").cloned().unwrap_or(Value::Null),
    );
    candidate.insert("turns".into(), Value::Array(turns));
    candidate.insert("messages".into(), Value::Array(messages));
    candidate.insert(
        "toolLatch".into(),
        payload.get("tool_latch").cloned().unwrap_or(Value::Null),
    );

    let mut needs_full_context = false;
    if let Some(hp) = payload.get("history_proof") {
        if is_truthy(hp) {
            let eligible = payload
                .get("proof_eligible")
                .map(is_truthy)
                .unwrap_or(false);
            let has_media = payload.get("has_any_media").map(is_truthy).unwrap_or(false);
            if eligible && !has_media {
                candidate.insert("historyProof".into(), hp.clone());
                if let Some(headers) = payload.get("history_headers").and_then(Value::as_array) {
                    candidate.insert("historyHeaders".into(), Value::Array(headers.clone()));
                    candidate.insert(
                        "publisherHeader".into(),
                        json!([
                            turn_id,
                            Value::Null,
                            "completed",
                            payload.get("attempt_id").cloned().unwrap_or(Value::Null),
                            Value::Null,
                        ]),
                    );
                }
            } else {
                needs_full_context = true;
            }
        }
    }

    Ok(json!({
        "ok": true,
        "switched": switched,
        "needs_full_context": needs_full_context,
        "candidate": candidate,
    }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  3. Durable Chat Replay
// ═══════════════════════════════════════════════════════════════════════════

fn durable_replay_normalize_snapshot(payload: &Value) -> RpcResult<Value> {
    let value = payload
        .get("value")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let record_updated = nonnegative_ms(payload.get("record_updated_at_ms"));

    let mut metadata_warning: Option<String> = None;
    let metadata: Map<String, Value> = match value.get("metadata") {
        Some(Value::Object(m)) => m.clone(),
        Some(Value::String(s)) => {
            if s.trim().is_empty() {
                Map::new()
            } else {
                match serde_json::from_str::<Value>(s) {
                    Ok(Value::Object(m)) => m,
                    Ok(_) => Map::new(),
                    Err(e) => {
                        metadata_warning = Some(e.to_string());
                        Map::new()
                    }
                }
            }
        }
        _ => Map::new(),
    };

    let status = match value.get("status") {
        Some(v) if is_truthy(v) => match v {
            Value::String(s) => s.to_lowercase(),
            other => other.to_string().to_lowercase(),
        },
        _ => "running".to_string(),
    };
    let created_at_ms = nonnegative_ms(value.get("created_at"));
    let completed_at_ms = nonnegative_ms(value.get("completed_at"));
    let updated_at_ms = if record_updated != 0 {
        record_updated
    } else if completed_at_ms != 0 {
        completed_at_ms
    } else {
        created_at_ms
    };
    let conv_id = match value.get("conv_id") {
        Some(Value::String(s)) => s.clone(),
        Some(v) if is_truthy(v) => v.to_string(),
        _ => String::new(),
    };
    let content = value
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let thinking = value
        .get("thinking")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    Ok(json!({
        "status": status,
        "conv_id": conv_id,
        "content": content,
        "thinking": thinking,
        "metadata": metadata,
        "metadata_warning": metadata_warning,
        "created_at_ms": created_at_ms,
        "updated_at_ms": updated_at_ms,
        "completed_at_ms": completed_at_ms,
    }))
}

fn durable_replay_build_page_inputs(payload: &Value) -> RpcResult<Value> {
    let requested = payload
        .get("requested_cursor")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let base_cursor = payload
        .get("base_cursor")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let boundary = payload.get("boundary").and_then(Value::as_i64).unwrap_or(0);
    let effective = base_cursor.max(requested.min(boundary));

    let mut events = Vec::new();
    if let Some(rows) = payload.get("rows").and_then(Value::as_array) {
        for row in rows {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let seq = obj
                .get("event_id")
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                })
                .ok_or_else(|| RpcError::value_error("event_id must be integer"))?;
            if seq < effective || seq >= boundary {
                continue;
            }
            let Some(ev_payload) = obj.get("payload").and_then(Value::as_object) else {
                return Err(RpcError::value_error(format!(
                    "durable task event {seq} is not an object"
                )));
            };
            let mut ev = ev_payload.clone();
            ev.insert("seq".into(), json!(seq));
            events.push(Value::Object(ev));
        }
    }

    let created_at_ms = payload
        .get("created_at_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let updated_at_ms = payload
        .get("updated_at_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let completed_at_ms = payload
        .get("completed_at_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let terminal = payload.get("terminal").map(is_truthy).unwrap_or(false);

    let mut extras = Map::new();
    extras.insert(
        "taskId".into(),
        payload.get("task_id").cloned().unwrap_or(json!("")),
    );
    extras.insert("createdAt".into(), json!(created_at_ms));
    extras.insert(
        "updatedAt".into(),
        json!(if updated_at_ms != 0 {
            updated_at_ms
        } else {
            created_at_ms
        }),
    );
    if let Some(meta) = payload.get("metadata").and_then(Value::as_object) {
        if let Some(req_id) = meta.get("requestId") {
            if is_truthy(req_id) {
                extras.insert("requestId".into(), req_id.clone());
            }
        }
        if let Some(model) = meta.get("model") {
            if is_truthy(model) {
                extras.insert("model".into(), model.clone());
            }
        }
    }
    if terminal {
        extras.insert("finishedAt".into(), json!(completed_at_ms));
        if let Some(err) = payload.get("error") {
            if !err.is_null() {
                extras.insert("error".into(), err.clone());
            }
        }
    }

    Ok(json!({
        "effective": effective,
        "cursor_reset": effective != requested,
        "events": events,
        "extras": extras,
    }))
}

fn durable_replay_check_bound_attempt(payload: &Value) -> RpcResult<Value> {
    let terminal = payload.get("terminal").map(is_truthy).unwrap_or(false);
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");

    if terminal && status != "interrupted" {
        return Ok(json!({"eligible": false, "matched": false}));
    }
    let meta = payload.get("metadata").and_then(Value::as_object);
    let turn_id = meta
        .and_then(|m| m.get("turnId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let attempt_id = meta
        .and_then(|m| m.get("attemptId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if conv_id.is_empty() || turn_id.is_empty() || attempt_id.is_empty() {
        return Ok(json!({"eligible": false, "matched": false}));
    }

    let Some(attempt) = payload.get("attempt").and_then(Value::as_object) else {
        return Ok(json!({
            "eligible": true,
            "turn_id": turn_id,
            "attempt_id": attempt_id,
            "matched": false,
        }));
    };
    let attempt_status = attempt.get("status").and_then(Value::as_str).unwrap_or("");
    let status_ok = if terminal {
        attempt_status == status
    } else {
        attempt_status == "pending" || attempt_status == "running"
    };
    let matched = attempt.get("taskId").and_then(Value::as_str) == Some(task_id)
        && attempt.get("turnId").and_then(Value::as_str) == Some(turn_id)
        && attempt.get("conversationId").and_then(Value::as_str) == Some(conv_id)
        && status_ok;

    Ok(json!({
        "eligible": true,
        "turn_id": turn_id,
        "attempt_id": attempt_id,
        "matched": matched,
    }))
}

fn durable_replay_merge_turn_projection(payload: &Value) -> RpcResult<Value> {
    let attempt = payload
        .get("attempt")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("attempt must be an object"))?;
    let turn = payload
        .get("turn")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("turn must be an object"))?;
    if turn.get("currentAttemptId") != attempt.get("attemptId") {
        return Ok(json!({"matched": false}));
    }
    let projection = turn
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut metadata = payload
        .get("metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for field in TURN_PROJECTION_PUBLIC_FIELDS {
        if let Some(val) = projection.get(*field) {
            metadata.insert((*field).to_string(), val.clone());
        }
    }
    let snapshot_updated = nonnegative_ms(payload.get("snapshot_updated_at_ms"));
    let turn_updated = nonnegative_ms(turn.get("updatedAt"));
    let status = attempt
        .get("status")
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_else(|| {
            attempt
                .get("status")
                .map(|v| v.to_string())
                .unwrap_or_default()
        });
    let content = projection
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let thinking = projection
        .get("thinking")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(json!({
        "matched": true,
        "status": status,
        "content": content,
        "thinking": thinking,
        "metadata": metadata,
        "updated_at_ms": snapshot_updated.max(turn_updated),
    }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  4. Model Config
// ═══════════════════════════════════════════════════════════════════════════

const PROTECTED_GATEWAY_TOOLS: &[&str] = &[
    "search_tools",
    "execute",
    "execute_tools",
    "execute_program",
];

fn is_explicit_custom_tool_disabled(name: &str, disabled: &[String]) -> bool {
    let clean_name = name.trim();
    if clean_name.is_empty() || PROTECTED_GATEWAY_TOOLS.contains(&clean_name) || disabled.is_empty()
    {
        return false;
    }
    let derived_mcp_server = clean_name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .map(|(server, _)| server)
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
            if "custom".eq_ignore_ascii_case(ns)
                || (!derived_mcp_server.is_empty() && derived_mcp_server.eq_ignore_ascii_case(ns))
                || (ns == "mcp" && clean_name.starts_with("mcp__"))
            {
                return true;
            }
        }
    }
    false
}

fn model_config_validate_explicit_tools(payload: &Value) -> RpcResult<Value> {
    let explicit = payload
        .get("explicit_tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let disabled_tools: Vec<String> = payload
        .get("disabled_tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mut has_valid_explicit = false;
    let mut ok_indices = Vec::new();
    let mut dropped_indices = Vec::new();
    let mut caller_names = BTreeSet::new();
    for (i, item) in explicit.iter().enumerate() {
        let valid = item.as_object().is_some_and(|obj| {
            obj.get("function").map(is_truthy).unwrap_or(false)
                || obj.get("type").and_then(Value::as_str) == Some("function")
        });
        if valid {
            has_valid_explicit = true;
            let name = extract_tool_schema_name(item);
            if !disabled_tools.is_empty()
                && is_explicit_custom_tool_disabled(&name, &disabled_tools)
            {
                continue;
            }
            ok_indices.push(i);
            if !name.is_empty() {
                caller_names.insert(name);
            }
        } else {
            dropped_indices.push(i);
        }
    }
    Ok(json!({
        "has_valid_explicit": has_valid_explicit,
        "ok_indices": ok_indices,
        "dropped_indices": dropped_indices,
        "caller_names": caller_names.into_iter().collect::<Vec<_>>(),
    }))
}

fn model_config_plan_restrictions(payload: &Value) -> RpcResult<Value> {
    let mut banned = BTreeSet::new();
    if let Some(arr) = payload.get("plan_dropped").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                banned.insert(s.to_string());
            }
        }
    }
    let mut restricted = Map::new();
    if let Some(arr) = payload.get("plan_kept").and_then(Value::as_array) {
        for schema in arr {
            let sname = extract_tool_schema_name(schema);
            if sname == "desktop_clipboard" || sname == "desktop_system_info" {
                restricted.insert(sname, schema.clone());
            }
        }
    }
    Ok(json!({
        "plan_banned_names": banned.into_iter().collect::<Vec<_>>(),
        "plan_restricted_schemas": restricted,
    }))
}

fn model_config_explicit_authority_maps(payload: &Value) -> RpcResult<Value> {
    let final_names: Vec<String> = payload
        .get("final_names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let caller_set: HashSet<String> = payload
        .get("caller_names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let plan_mode = payload.get("plan_mode").map(is_truthy).unwrap_or(false);

    let mut frontend_selected = BTreeSet::new();
    let mut ns_by_name = Map::new();
    let mut discovery_by_name = Map::new();
    let mut script_safe_by_name = Map::new();
    let mut search_text_by_name = Map::new();

    for name in &final_names {
        if caller_set.contains(name) {
            frontend_selected.insert(name.clone());
        }
        let is_plan_human = plan_mode && name == "ask_human";
        ns_by_name.insert(
            name.clone(),
            json!(if is_plan_human { "builtin" } else { "custom" }),
        );
        discovery_by_name.insert(name.clone(), json!("eager"));
        script_safe_by_name.insert(name.clone(), json!(false));
        search_text_by_name.insert(
            name.clone(),
            json!(if is_plan_human {
                "human guidance within the current turn"
            } else {
                "custom caller supplied tool"
            }),
        );
    }

    Ok(json!({
        "_frontendSelectedToolNames": frontend_selected.into_iter().collect::<Vec<_>>(),
        "_toolNamespaceByName": ns_by_name,
        "_executableToolNamespaceByName": ns_by_name,
        "_requiredDirectToolNames": [],
        "_toolDiscoveryPolicyByName": discovery_by_name,
        "_toolScriptSafeByName": script_safe_by_name,
        "_executableToolSearchTextByName": search_text_by_name,
    }))
}

fn model_config_project_wire_provenance(payload: &Value) -> RpcResult<Value> {
    let mut wire_names: Vec<String> = Vec::new();
    let mut wire_set: HashSet<String> = HashSet::new();
    if let Some(tools) = payload.get("tool_list").and_then(Value::as_array) {
        for tool in tools {
            let name = extract_tool_schema_name(tool);
            if !name.is_empty() && wire_set.insert(name.clone()) {
                wire_names.push(name);
            }
        }
    }
    let frontend_set: HashSet<String> = payload
        .get("frontend_selected")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let ns_map = payload
        .get("tool_namespace_by_name")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let disc_map = payload
        .get("discovery_policy_by_name")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let live_pins: Vec<String> = frontend_set
        .intersection(&wire_set)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut live_namespaces = Map::new();
    for (k, v) in &ns_map {
        if wire_set.contains(k) {
            live_namespaces.insert(k.clone(), v.clone());
        }
    }
    let mut live_discovery = Map::new();
    for name in &wire_names {
        let pol = disc_map
            .get(name)
            .cloned()
            .unwrap_or_else(|| json!("eager"));
        live_discovery.insert(name.clone(), pol);
    }

    let mut catalog_names = HashSet::new();
    let mut catalog_size = 0usize;
    if let Some(cat) = payload.get("executable_catalog").and_then(Value::as_array) {
        catalog_size = cat.len();
        for tool in cat {
            if let Some(obj) = tool.as_object() {
                if let Some(name) = obj
                    .get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                {
                    if !name.is_empty() {
                        catalog_names.insert(name.to_string());
                    }
                }
            }
        }
    }
    let searchable_count = catalog_names
        .iter()
        .filter(|name| {
            disc_map
                .get(*name)
                .and_then(Value::as_str)
                .unwrap_or("eager")
                == "searchable"
        })
        .count();

    Ok(json!({
        "_frontendSelectedToolNames": live_pins,
        "_toolNamespaceByName": live_namespaces,
        "_toolDiscoveryPolicyByName": live_discovery,
        "_toolSearchCatalogSize": catalog_size,
        "_toolSearchableCount": searchable_count,
        "_toolSearchMode": payload.get("tool_search_mode").cloned().unwrap_or(Value::Null),
    }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  5. Request Inspector
// ═══════════════════════════════════════════════════════════════════════════

fn summary_snapshot_count(record: &Map<String, Value>) -> i64 {
    nonnegative_ms(record.get("request_count"))
        + nonnegative_ms(record.get("state_count"))
        + nonnegative_ms(record.get("legacy_count"))
}

fn inspector_child_sources(payload: &Value) -> RpcResult<Value> {
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let max_children = payload
        .get("max_children")
        .and_then(Value::as_u64)
        .unwrap_or(32) as usize;
    let prefix = format!("{task_id}#agent:");
    let mut children: Vec<(i64, String)> = Vec::new();
    if let Some(records) = payload.get("summary_records").and_then(Value::as_array) {
        for rec in records {
            let Some(obj) = rec.as_object() else {
                continue;
            };
            let child_id = obj.get("task_id").and_then(Value::as_str).unwrap_or("");
            if !child_id.starts_with(&prefix) {
                continue;
            }
            if summary_snapshot_count(obj) > 0 {
                let first_ts = nonnegative_ms(obj.get("first_event_at_ms"));
                children.push((first_ts, child_id.to_string()));
            }
        }
    }
    children.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let truncated = children.len() > max_children;
    let child_ids: Vec<String> = children
        .into_iter()
        .take(max_children)
        .map(|(_, id)| id)
        .collect();
    Ok(json!({
        "child_ids": child_ids,
        "truncated": truncated,
    }))
}

fn inspector_child_belongs(payload: &Value) -> RpcResult<Value> {
    let child_task_id = payload
        .get("child_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let parent_task_id = payload
        .get("parent_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if child_task_id.is_empty() || parent_task_id.is_empty() {
        return Ok(json!({"valid_syntax": false, "belongs": false}));
    }
    let Some((parent, agent_id)) = child_task_id.split_once("#agent:") else {
        return Ok(json!({"valid_syntax": false, "belongs": false}));
    };
    if parent != parent_task_id || agent_id.is_empty() {
        return Ok(json!({"valid_syntax": false, "belongs": false}));
    }
    let Some(records) = payload.get("summary_records").and_then(Value::as_array) else {
        return Ok(json!({"valid_syntax": true, "belongs": false}));
    };
    for rec in records {
        let Some(obj) = rec.as_object() else {
            continue;
        };
        if obj.get("task_id").and_then(Value::as_str) == Some(child_task_id) {
            return Ok(json!({
                "valid_syntax": true,
                "belongs": summary_snapshot_count(obj) > 0,
            }));
        }
    }
    Ok(json!({"valid_syntax": true, "belongs": false}))
}

fn inspector_assemble_fold_log(payload: &Value) -> RpcResult<Value> {
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let mut requests = payload
        .get("requests")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut has_children = false;
    if let Some(batches) = payload.get("child_batches").and_then(Value::as_array) {
        has_children = !batches.is_empty();
        for batch in batches {
            let Some(obj) = batch.as_object() else {
                continue;
            };
            let child_id = obj.get("child_id").and_then(Value::as_str).unwrap_or("");
            if let Some(rows) = obj.get("requests").and_then(Value::as_array) {
                for row in rows {
                    let mut r = row.as_object().cloned().unwrap_or_default();
                    r.insert("sourceTaskId".into(), json!(child_id));
                    requests.push(Value::Object(r));
                }
            }
        }
    }
    if has_children {
        requests.sort_by(|a, b| {
            let ts_a = a.get("ts").and_then(Value::as_i64).unwrap_or(0);
            let ts_b = b.get("ts").and_then(Value::as_i64).unwrap_or(0);
            let src_a = a.get("sourceTaskId").and_then(Value::as_str).unwrap_or("");
            let src_b = b.get("sourceTaskId").and_then(Value::as_str).unwrap_or("");
            ts_a.cmp(&ts_b).then_with(|| src_a.cmp(src_b))
        });
    }

    let has_turn_tags = requests
        .iter()
        .any(|r| r.get("turn").map(is_truthy).unwrap_or(false));
    let events_available = payload
        .get("events_available")
        .map(is_truthy)
        .unwrap_or(false);
    let read_ok = payload.get("read_ok").map(is_truthy).unwrap_or(true);
    let child_limit_reached = payload
        .get("child_limit_reached")
        .map(is_truthy)
        .unwrap_or(false);
    let flow_seen = payload.get("flow_seen").map(is_truthy).unwrap_or(false);

    let read_bounds: Vec<Value> = payload
        .get("read_bounds")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter(|v| is_truthy(v)).cloned().collect())
        .unwrap_or_default();

    let mut out = Map::new();
    out.insert("taskId".into(), json!(task_id));
    out.insert("requestCount".into(), json!(requests.len()));
    let has_requests = !requests.is_empty();
    out.insert("requests".into(), Value::Array(requests));
    out.insert("eventsAvailable".into(), json!(events_available));
    if !read_ok {
        out.insert("readError".into(), json!(true));
    }
    if !read_bounds.is_empty() {
        let reason = read_bounds[0].get("reason").cloned().unwrap_or(Value::Null);
        out.insert("coverage".into(), json!("partial"));
        out.insert("coverageReason".into(), reason);
        out.insert("eventReadBounds".into(), Value::Array(read_bounds));
    } else if child_limit_reached {
        out.insert("coverage".into(), json!("partial"));
        out.insert("coverageReason".into(), json!("child-limit"));
    } else if flow_seen && has_requests && !has_turn_tags {
        out.insert("coverage".into(), json!("partial"));
        out.insert("coverageReason".into(), json!("flow-untagged"));
    } else {
        out.insert("coverage".into(), json!("full"));
    }
    Ok(Value::Object(out))
}

fn extract_live_user_preview(messages: &[Value]) -> Option<String> {
    for msg in messages.iter().rev() {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let text = match obj.get("content") {
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter_map(|b| {
                    let bo = b.as_object()?;
                    if bo.get("type").and_then(Value::as_str) == Some("text") {
                        Some(
                            bo.get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        )
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join(" "),
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        let sliced: String = text.chars().take(80).collect();
        let trimmed = sliced.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
        return None;
    }
    None
}

fn inspector_merge_conv_tasks(payload: &Value) -> RpcResult<Value> {
    let limit = payload
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(30)
        .clamp(1, 100) as usize;
    let before = payload.get("before").and_then(Value::as_i64);
    let fetch_limit = payload
        .get("fetch_limit")
        .and_then(Value::as_u64)
        .unwrap_or(60) as usize;

    let mut rows: HashMap<String, Value> = HashMap::new();
    let mut row_order: Vec<String> = Vec::new();
    let mut persisted_ids: HashSet<String> = HashSet::new();

    if before.is_none() {
        if let Some(live) = payload.get("live_tasks").and_then(Value::as_array) {
            for t in live {
                let Some(obj) = t.as_object() else {
                    continue;
                };
                let Some(tid) = obj.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let created_s = obj.get("created_at").and_then(Value::as_f64).unwrap_or(0.0);
                let mut row = Map::new();
                row.insert("taskId".into(), json!(tid));
                row.insert(
                    "status".into(),
                    obj.get("status")
                        .filter(|v| is_truthy(v))
                        .cloned()
                        .unwrap_or_else(|| json!("running")),
                );
                row.insert("createdAt".into(), json!((created_s * 1000.0) as i64));
                row.insert("completedAt".into(), Value::Null);
                row.insert("live".into(), json!(true));
                if let Some(turn_id) = obj.get("turn_id").and_then(Value::as_str) {
                    if !turn_id.is_empty() {
                        row.insert("turnId".into(), json!(turn_id));
                    }
                }
                if let Some(msgs) = obj.get("messages").and_then(Value::as_array) {
                    if let Some(preview) = extract_live_user_preview(msgs) {
                        row.insert("userPreview".into(), json!(preview));
                    }
                }
                if !rows.contains_key(tid) {
                    row_order.push(tid.to_string());
                }
                rows.insert(tid.to_string(), Value::Object(row));
            }
        }
    }

    if let Some(durable) = payload.get("durable_records").and_then(Value::as_array) {
        for rec in durable {
            let Some(obj) = rec.as_object() else {
                continue;
            };
            let tid = obj.get("task_id").and_then(Value::as_str).unwrap_or("");
            if tid.is_empty() || rows.contains_key(tid) {
                continue;
            }
            row_order.push(tid.to_string());
            rows.insert(
                tid.to_string(),
                json!({
                    "taskId": tid,
                    "status": obj.get("status").and_then(Value::as_str).unwrap_or(""),
                    "createdAt": nonnegative_ms(obj.get("created_at")),
                    "completedAt": obj.get("settled_at").cloned().unwrap_or(Value::Null),
                    "turnId": obj.get("turn_id").and_then(Value::as_str).unwrap_or(""),
                    "live": false,
                }),
            );
            persisted_ids.insert(tid.to_string());
        }
    }

    let legacy_records = payload
        .get("legacy_records")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let legacy_has_more = legacy_records.len() >= fetch_limit;
    for rec in &legacy_records {
        let Some(obj) = rec.as_object() else {
            continue;
        };
        let Some(tid) = obj.get("key").and_then(Value::as_str) else {
            continue;
        };
        if rows.contains_key(tid) {
            continue;
        }
        let created_at = nonnegative_ms(obj.get("created_at"));
        if let Some(b) = before {
            if created_at >= b {
                continue;
            }
        }
        row_order.push(tid.to_string());
        rows.insert(
            tid.to_string(),
            json!({
                "taskId": tid,
                "status": obj.get("status").filter(|v| is_truthy(v)).cloned().unwrap_or_else(|| json!("")),
                "createdAt": created_at,
                "completedAt": obj.get("completed_at").cloned().unwrap_or(Value::Null),
                "live": false,
            }),
        );
        persisted_ids.insert(tid.to_string());
    }

    let mut ordered: Vec<Value> = row_order
        .into_iter()
        .filter_map(|k| rows.remove(&k))
        .collect();
    ordered.sort_by(|a, b| {
        let ca = a.get("createdAt").and_then(Value::as_i64).unwrap_or(0);
        let cb = b.get("createdAt").and_then(Value::as_i64).unwrap_or(0);
        cb.cmp(&ca)
    });
    ordered.truncate(limit);

    let parent_ids: Vec<String> = ordered
        .iter()
        .filter_map(|t| t.get("taskId").and_then(Value::as_str).map(String::from))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let selected_persisted_count = ordered
        .iter()
        .filter(|t| !t.get("live").map(is_truthy).unwrap_or(false))
        .filter_map(|t| t.get("taskId").and_then(Value::as_str))
        .collect::<HashSet<_>>()
        .len();

    let durable_has_more = payload
        .get("durable_has_more")
        .map(is_truthy)
        .unwrap_or(false);
    let has_more =
        durable_has_more || legacy_has_more || persisted_ids.len() > selected_persisted_count;

    Ok(json!({
        "tasks": ordered,
        "parent_ids": parent_ids,
        "has_more": has_more,
    }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  6. Streaming Tool Executor
// ═══════════════════════════════════════════════════════════════════════════

fn streaming_validate_tool_call_ready(payload: &Value) -> RpcResult<Value> {
    let max_id_chars = payload
        .get("max_caller_id_chars")
        .and_then(Value::as_u64)
        .unwrap_or(512) as usize;
    let Some(tc) = payload.get("tool_call").and_then(Value::as_object) else {
        return Ok(json!({"accept": false}));
    };
    let Some(function) = tc.get("function").and_then(Value::as_object) else {
        return Ok(json!({"accept": false}));
    };
    let Some(fn_name) = function.get("name").and_then(Value::as_str) else {
        return Ok(json!({"accept": false}));
    };
    let Some(tc_id) = tc.get("id").and_then(Value::as_str) else {
        return Ok(json!({"accept": false}));
    };
    let Some(fn_args_raw) = function.get("arguments").and_then(Value::as_str) else {
        return Ok(json!({"accept": false}));
    };
    if fn_name.is_empty()
        || tc_id.is_empty()
        || fn_name.chars().count() > 512
        || tc_id.chars().count() > max_id_chars
    {
        return Ok(json!({"accept": false}));
    }
    if INTERNAL_TOOL_PREFIXES
        .iter()
        .any(|p| fn_name.starts_with(p))
    {
        return Ok(json!({"accept": false}));
    }

    let mut parse_error: Option<String> = None;
    let mut non_object_args = false;
    let mut contract_allows_prefetch = true;
    let fn_args: Value = if fn_args_raw.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str::<Value>(fn_args_raw) {
            Ok(Value::Object(m)) => Value::Object(m),
            Ok(_) => {
                non_object_args = true;
                contract_allows_prefetch = false;
                json!({})
            }
            Err(e) => {
                parse_error = Some(e.to_string());
                json!({})
            }
        }
    };

    let is_streamable = STREAMABLE_TOOLS.contains(&fn_name);
    let is_project_tool = PROJECT_READ_TOOLS.contains(&fn_name);
    let bind_sources =
        fn_name == "read_files" && fn_args.get("bind_sources") == Some(&Value::Bool(true));

    Ok(json!({
        "accept": true,
        "fn_name": fn_name,
        "tc_id": tc_id,
        "fn_args_raw": fn_args_raw,
        "fn_args": fn_args,
        "parse_error": parse_error,
        "non_object_args": non_object_args,
        "contract_allows_prefetch": contract_allows_prefetch,
        "is_streamable": is_streamable,
        "is_project_tool": is_project_tool,
        "bind_sources": bind_sources,
    }))
}

fn streaming_match_announced_orphans(payload: &Value) -> RpcResult<Value> {
    let mut final_occurrences: HashMap<String, Vec<Value>> = HashMap::new();
    if let Some(finals) = payload.get("final_occurrences").and_then(Value::as_array) {
        for item in finals {
            let Some(arr) = item.as_array() else {
                continue;
            };
            if arr.len() == 2 {
                if let Some(call_id) = arr[0].as_str() {
                    if !call_id.is_empty() && !arr[1].is_null() {
                        final_occurrences
                            .entry(call_id.to_string())
                            .or_default()
                            .push(arr[1].clone());
                    }
                }
            }
        }
    }

    let mut orphan_ids: Vec<String> = Vec::new();
    if let Some(announced) = payload.get("announced").and_then(Value::as_array) {
        for item in announced {
            let Some(arr) = item.as_array() else {
                continue;
            };
            if arr.len() < 2 {
                continue;
            }
            let Some(tc_id) = arr[0].as_str() else {
                continue;
            };
            let sig = &arr[1];
            let matched = if let Some(candidates) = final_occurrences.get_mut(tc_id) {
                if let Some(pos) = candidates.iter().position(|c| c == sig) {
                    candidates.remove(pos);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !matched {
                orphan_ids.push(tc_id.to_string());
            }
        }
    }

    Ok(json!({"orphan_ids": orphan_ids}))
}

/// Which read-only calls may be executed before the provider response ends.
///
/// This is the single admission policy the streaming executor consults: a
/// speculative call is submitted only when its contract allows prefetch, the
/// tool is concurrency-safe, both speculative hook and admission fences pass,
/// the source is not bound/remote, and a concrete target exists.
fn streaming_prefetch_plan(payload: &Value) -> RpcResult<Value> {
    const STREAMABLE_TOOLS: [&str; 7] = [
        "read_files",
        "search_files",
        "grep_search",
        "find_files",
        "list_dir",
        "web_search",
        "fetch_url",
    ];
    const PROJECT_READ_TOOLS: [&str; 5] = [
        "read_files",
        "search_files",
        "grep_search",
        "find_files",
        "list_dir",
    ];
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let flag = |key: &str| {
        payload
            .get(key)
            .map(is_truthy)
            .unwrap_or(false)
    };
    let bind_sources = fn_name == "read_files" && flag("bind_sources");
    let remote_project = PROJECT_READ_TOOLS.contains(&fn_name) && flag("remote_project");
    let prefetch = flag("contract_allows_prefetch")
        && STREAMABLE_TOOLS.contains(&fn_name)
        && flag("has_arguments")
        && flag("speculative_pre_hooks_safe")
        && flag("speculative_admission_safe")
        && !bind_sources
        && !remote_project
        && flag("has_executable_target");
    Ok(json!({ "prefetch": prefetch }))
}

/// Duplicate/conflict policy for one callback-visible streaming occurrence.
fn streaming_callback_identity_plan(payload: &Value) -> RpcResult<Value> {
    let tc_id = payload.get("tc_id").and_then(Value::as_str).unwrap_or("");
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let signature = payload
        .get("occurrence_signature")
        .cloned()
        .unwrap_or(Value::Null);
    let announced = payload
        .get("announced_signatures")
        .and_then(Value::as_object);
    let claimed: HashSet<String> = payload
        .get("claimed_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let action = if announced.is_some_and(|m| m.contains_key(tc_id)) {
        let prior = announced
            .and_then(|m| m.get(tc_id))
            .cloned()
            .unwrap_or(Value::Null);
        if prior == signature {
            "ignore_duplicate"
        } else {
            "remint_conflict"
        }
    } else if claimed.contains(tc_id) {
        "remint_claimed"
    } else {
        "claim"
    };
    let id_prefix = match action {
        "remint_conflict" => format!("stream_r{round_num}"),
        "remint_claimed" => format!("stream_retry_r{round_num}"),
        _ => String::new(),
    };
    Ok(json!({
        "action": action,
        "id_prefix": id_prefix,
    }))
}

fn streaming_fetch_metadata(payload: &Value) -> RpcResult<Value> {    let truncated = payload
        .get("source_truncated")
        .map(is_truthy)
        .unwrap_or(false)
        || payload
            .get("focused_trimmed")
            .map(is_truthy)
            .unwrap_or(false);
    let browser_unknown = payload
        .get("browser_status_unknown")
        .map(is_truthy)
        .unwrap_or(false);
    if !truncated && !browser_unknown {
        return Ok(Value::Null);
    }
    let mut meta = Map::new();
    if truncated {
        meta.insert("truncated".into(), json!(true));
    }
    if browser_unknown {
        meta.insert("browserHttpStatusUnknown".into(), json!(true));
    }
    Ok(Value::Object(meta))
}

// ═══════════════════════════════════════════════════════════════════════════
//  7. Workspace Delivery
// ═══════════════════════════════════════════════════════════════════════════

fn workspace_task_outcome(payload: &Value) -> RpcResult<Value> {
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    let aborted = payload.get("aborted").map(is_truthy).unwrap_or(false);
    let finish_reason = payload
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let verdict_status = payload
        .get("verdict_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    let verdict_cause = payload
        .get("verdict_cause")
        .and_then(Value::as_str)
        .unwrap_or("");
    let verdict_evidence = payload
        .get("verdict_evidence")
        .and_then(Value::as_str)
        .unwrap_or("");

    let task_out = if verdict_cause == "internal_fence_abort" {
        "failed"
    } else if aborted
        || status == "aborted"
        || status == "cancelled"
        || finish_reason == "aborted"
        || finish_reason == "cancelled"
    {
        "cancelled"
    } else if (status == "done" || status == "completed" || status == "success")
        && verdict_status == "completed"
    {
        "completed"
    } else {
        "failed"
    };

    let ws_out = if status == "interrupted" || verdict_evidence == "system_recovery" {
        "interrupted"
    } else {
        task_out
    };

    Ok(json!({
        "task_outcome": task_out,
        "workspace_outcome": ws_out,
    }))
}

fn workspace_merge_binding_row(payload: &Value) -> RpcResult<Value> {
    let result_val = payload.get("result");
    if result_val.map(Value::is_null).unwrap_or(true) {
        return Ok(json!({
            "ok": false,
            "error": "Workspace registration disappeared during binding",
        }));
    }
    let Some(res_obj) = result_val.and_then(Value::as_object) else {
        return Ok(json!({
            "ok": false,
            "error": "Workspace binding returned incomplete identity",
        }));
    };
    for key in ["canonicalRoot", "workspacePath", "workId"] {
        if !res_obj.get(key).map(is_truthy).unwrap_or(false) {
            return Ok(json!({
                "ok": false,
                "error": "Workspace binding returned incomplete identity",
            }));
        }
    }
    let str_val = |v: &Value| -> String {
        match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    };
    let mut row = Map::new();
    for key in ["canonicalRoot", "workspacePath", "workId"] {
        row.insert(key.into(), json!(str_val(&res_obj[key])));
    }
    let restored = payload.get("restored").map(is_truthy).unwrap_or(false);
    if let Some(durable) = payload.get("durable_runtime").and_then(Value::as_object) {
        for key in [
            "verification",
            "runtimePaths",
            "runtimePrepared",
            "publicationMode",
        ] {
            if restored && (key == "runtimePaths" || key == "runtimePrepared") {
                continue;
            }
            if let Some(v) = durable.get(key) {
                row.insert(key.into(), v.clone());
            }
        }
    }
    let ws_path = row.get("workspacePath").cloned().unwrap_or(Value::Null);
    if let Some(cached_repos) = payload.get("cached_repositories").and_then(Value::as_array) {
        for cached in cached_repos {
            let Some(co) = cached.as_object() else {
                continue;
            };
            if co.get("workspacePath") == Some(&ws_path) {
                for key in ["verification", "publicationMode"] {
                    if !row.contains_key(key) {
                        if let Some(v) = co.get(key) {
                            if is_truthy(v) {
                                row.insert(key.into(), v.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    let local_ws = payload
        .get("local_workspace_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expected_ws = payload
        .get("expected_workspace")
        .and_then(Value::as_str)
        .unwrap_or("");
    if local_ws != expected_ws {
        return Ok(json!({
            "ok": false,
            "error": "Workspace registration changed during binding",
        }));
    }
    let local_can = payload
        .get("local_canonical_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expected_can = payload
        .get("expected_canonical")
        .and_then(Value::as_str)
        .unwrap_or("");
    if local_can != expected_can {
        return Ok(json!({
            "ok": false,
            "error": "Workspace belongs to another project",
        }));
    }
    Ok(json!({"ok": true, "row": row}))
}

fn map_bound_path(
    original: &Value,
    resolved: &str,
    sorted_mappings: &[(String, String, String)],
    forbidden: &HashSet<String>,
    canonical: bool,
) -> Value {
    if resolved.is_empty() {
        return original.clone();
    }
    let p = Path::new(resolved);
    for (source, workspace, root) in sorted_mappings {
        if let Ok(suffix) = p.strip_prefix(Path::new(source)) {
            if let Some(first) = suffix.components().next() {
                if forbidden.contains(&first.as_os_str().to_string_lossy().to_string()) {
                    return original.clone();
                }
            }
            let base = if canonical { root } else { workspace };
            let joined = if suffix.as_os_str().is_empty() {
                Path::new(base).to_path_buf()
            } else {
                Path::new(base).join(suffix)
            };
            return json!(joined.to_string_lossy().to_string());
        }
    }
    original.clone()
}

fn workspace_rewrite_bound_config(payload: &Value) -> RpcResult<Value> {
    let config = payload
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let max_evidence = payload
        .get("max_evidence")
        .and_then(Value::as_u64)
        .unwrap_or(200) as usize;
    let forbidden: HashSet<String> = payload
        .get("forbidden_roots")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mut mappings: Vec<(String, String, String)> = payload
        .get("mappings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let a = m.as_array()?;
                    Some((
                        a.first()?.as_str()?.to_string(),
                        a.get(1)?.as_str()?.to_string(),
                        a.get(2)?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    mappings.sort_by_key(|a| std::cmp::Reverse(a.0.len()));

    let local_map: HashMap<String, String> = payload
        .get("resolved_paths")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let lookup_local = |v: &Value| -> String {
        v.as_str()
            .and_then(|s| local_map.get(s))
            .cloned()
            .unwrap_or_default()
    };

    let mut updated = config.clone();
    let mut pub_modes = Vec::new();
    if let Some(rows) = payload.get("rows").and_then(Value::as_array) {
        for row in rows.iter().take(max_evidence) {
            if let Some(ro) = row.as_object() {
                if let Some(pm) = ro.get("publicationMode").and_then(Value::as_object) {
                    if !pm.is_empty() {
                        let mut entry = Map::new();
                        entry.insert(
                            "canonicalRoot".into(),
                            ro.get("canonicalRoot").cloned().unwrap_or(Value::Null),
                        );
                        for (k, v) in pm {
                            entry.insert(k.clone(), v.clone());
                        }
                        pub_modes.push(Value::Object(entry));
                    }
                }
            }
        }
    }
    updated.insert("workspacePublicationModes".into(), Value::Array(pub_modes));

    if let Some(pp) = config.get("projectPath") {
        if is_truthy(pp) {
            let loc = lookup_local(pp);
            if !updated.contains_key("canonicalProjectPath") {
                updated.insert(
                    "canonicalProjectPath".into(),
                    map_bound_path(pp, &loc, &mappings, &forbidden, true),
                );
            }
            updated.insert(
                "projectPath".into(),
                map_bound_path(pp, &loc, &mappings, &forbidden, false),
            );
        }
    }
    if let Some(pps) = config.get("projectPaths").and_then(Value::as_array) {
        if !updated.contains_key("canonicalProjectPaths") {
            let canon: Vec<Value> = pps
                .iter()
                .map(|p| map_bound_path(p, &lookup_local(p), &mappings, &forbidden, true))
                .collect();
            updated.insert("canonicalProjectPaths".into(), Value::Array(canon));
        }
        let mapped_pps: Vec<Value> = pps
            .iter()
            .map(|p| map_bound_path(p, &lookup_local(p), &mappings, &forbidden, false))
            .collect();
        updated.insert("projectPaths".into(), Value::Array(mapped_pps));
    }
    if let Some(rops) = config.get("readOnlyPaths").and_then(Value::as_array) {
        let mapped_rops: Vec<Value> = rops
            .iter()
            .map(|p| map_bound_path(p, &lookup_local(p), &mappings, &forbidden, false))
            .collect();
        updated.insert("readOnlyPaths".into(), Value::Array(mapped_rops));
    }

    let mut dedup_rt = Vec::new();
    let mut seen_rt = HashSet::new();
    if let Some(rts) = payload.get("runtime_roots").and_then(Value::as_array) {
        for r in rts {
            if let Some(s) = r.as_str() {
                if seen_rt.insert(s.to_string()) {
                    dedup_rt.push(s.to_string());
                }
            }
        }
    }
    updated.insert(
        "workspaceRuntimeRoots".into(),
        Value::Array(dedup_rt.iter().map(|s| json!(s)).collect()),
    );

    let mut policy_out = Value::Null;
    let mut runtime_additions = Vec::new();
    if let Some(orig) = payload.get("original_policy").and_then(Value::as_object) {
        let orig_primary = orig.get("primaryPath").cloned().unwrap_or(Value::Null);
        let mapped_primary = map_bound_path(
            &orig_primary,
            &lookup_local(&orig_primary),
            &mappings,
            &forbidden,
            false,
        );
        let mut new_roots = Map::new();
        if let Some(orig_roots) = orig.get("roots").and_then(Value::as_object) {
            for (label, state) in orig_roots {
                if let Some(so) = state.as_object() {
                    let mut st = so.clone();
                    let sp = so.get("path").cloned().unwrap_or(Value::Null);
                    st.insert(
                        "path".into(),
                        map_bound_path(&sp, &lookup_local(&sp), &mappings, &forbidden, false),
                    );
                    new_roots.insert(label.clone(), Value::Object(st));
                }
            }
        }
        let mut used_labels: HashMap<String, String> = new_roots
            .iter()
            .filter_map(|(k, v)| {
                Some((
                    k.clone(),
                    v.get("path").and_then(Value::as_str)?.to_string(),
                ))
            })
            .collect();
        for rt in &dedup_rt {
            let mut label = Path::new(rt)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            while let Some(existing) = used_labels.get(&label) {
                if existing == rt {
                    break;
                }
                label.push_str("_runtime");
            }
            if used_labels.contains_key(&label) {
                continue;
            }
            used_labels.insert(label.clone(), rt.clone());
            runtime_additions.push(json!({"label": label, "path": rt}));
        }
        policy_out = json!({
            "primaryPath": mapped_primary,
            "roots": new_roots,
        });
    }

    Ok(json!({
        "updated_config": updated,
        "policy": policy_out,
        "runtime_additions": runtime_additions,
    }))
}

fn workspace_target_refusal_check(payload: &Value) -> RpcResult<Value> {
    let resolved = payload
        .get("resolved")
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some(rts) = payload.get("runtime_roots").and_then(Value::as_array) {
        let res_path = Path::new(resolved);
        for r in rts {
            if let Some(rs) = r.as_str() {
                if res_path.starts_with(Path::new(rs)) {
                    return Ok(json!(""));
                }
            }
        }
    }
    let Some(info) = payload.get("checkout_info").and_then(Value::as_array) else {
        return Ok(json!(""));
    };
    if info.len() < 2 {
        return Ok(json!(""));
    }
    let top = info[0].as_str().unwrap_or("");
    let canonical = info[1].as_str().unwrap_or("");
    let mut owned: HashMap<&str, &str> = HashMap::new();
    if let Some(rows) = payload.get("rows").and_then(Value::as_array) {
        for r in rows {
            if let (Some(c), Some(w)) = (
                r.get("canonicalRoot").and_then(Value::as_str),
                r.get("workspacePath").and_then(Value::as_str),
            ) {
                owned.insert(c, w);
            }
        }
    }
    if let Some(expected_ws) = owned.get(canonical) {
        if top != *expected_ws {
            return Ok(json!(
                "workspace-isolation: target is a canonical or peer checkout, not this task-owned worktree; no write was performed"
            ));
        }
    }
    Ok(json!(""))
}

// ═══════════════════════════════════════════════════════════════════════════
//  8. Human Gates
// ═══════════════════════════════════════════════════════════════════════════

fn human_gate_encode_request_flag(payload: &Value) -> RpcResult<Value> {
    let owner = payload
        .get("owner")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("owner must be integer"))?;
    if let Some(scope) = payload.get("durable_scope").and_then(Value::as_array) {
        if scope.len() == 2 {
            let encoded = serde_json::to_string(&json!({
                "owner": owner,
                "conversationId": scope[0],
                "turnId": scope[1],
            }))
            .map_err(|e| RpcError::value_error(e.to_string()))?;
            return Ok(json!(encoded));
        }
    }
    Ok(json!(owner.to_string()))
}

fn human_gate_parse_durable_scope(payload: &Value) -> RpcResult<Value> {
    let owner = payload
        .get("owner")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("owner must be integer"))?;
    let Some(raw) = payload.get("raw_value").and_then(Value::as_str) else {
        return Ok(Value::Null);
    };
    let Ok(Value::Object(marker)) = serde_json::from_str::<Value>(raw) else {
        return Ok(Value::Null);
    };
    if marker.get("owner").and_then(value_as_strict_int) != Some(owner) {
        return Ok(Value::Null);
    }
    let conv = marker
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let turn = marker.get("turnId").and_then(Value::as_str).unwrap_or("");
    if !conv.is_empty() && !turn.is_empty() {
        Ok(json!([conv, turn]))
    } else {
        Ok(Value::Null)
    }
}

fn human_gate_check_pending_owner(payload: &Value) -> RpcResult<Value> {
    let owner = payload
        .get("owner")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("owner must be integer"))?;
    let allow_missing = payload.get("allow_missing").map(is_truthy).unwrap_or(false);
    let pending = payload.get("pending_owner");
    if pending.map(Value::is_null).unwrap_or(true) {
        return Ok(json!(allow_missing));
    }
    let Some(s) = pending.and_then(Value::as_str) else {
        return Ok(json!(false));
    };
    if s == owner.to_string() {
        return Ok(json!(true));
    }
    let Ok(Value::Object(marker)) = serde_json::from_str::<Value>(s) else {
        return Ok(json!(false));
    };
    Ok(json!(
        marker.get("owner").and_then(value_as_strict_int) == Some(owner)
    ))
}

fn human_gate_encode_answer_payload(payload: &Value) -> RpcResult<Value> {
    let owner = payload
        .get("owner")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("owner must be integer"))?;
    let response = payload.get("response").cloned().unwrap_or(Value::Null);
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(16384) as usize;
    let encoded = serde_json::to_string(&json!({
        "owner": owner,
        "response": response,
    }))
    .map_err(|e| RpcError::value_error(e.to_string()))?;
    if encoded.len() > max_bytes {
        return Ok(json!({"ok": false, "too_large": true}));
    }
    Ok(json!({"ok": true, "payload": encoded}))
}

fn human_gate_decode_answer_payload(payload: &Value) -> RpcResult<Value> {
    let expected_owner = payload
        .get("expected_owner")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("expected_owner must be integer"))?;
    let Some(raw) = payload.get("raw").and_then(Value::as_str) else {
        return Ok(json!({"valid": false}));
    };
    let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(raw) else {
        return Ok(json!({"valid": false}));
    };
    let answer_owner = match doc.get("owner") {
        None | Some(Value::Null) => 0i64,
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) => i,
            None => return Ok(json!({"valid": false})),
        },
        Some(Value::String(s)) => {
            if s.is_empty() {
                0
            } else {
                match s.trim().parse::<i64>() {
                    Ok(i) => i,
                    Err(_) => return Ok(json!({"valid": false})),
                }
            }
        }
        Some(Value::Bool(b)) => i64::from(*b),
        _ => return Ok(json!({"valid": false})),
    };
    let response = doc.get("response").cloned().unwrap_or(Value::Null);
    Ok(json!({
        "valid": true,
        "owner_matches": answer_owner == expected_owner,
        "response": response,
    }))
}

fn human_gate_validate_response(payload: &Value) -> RpcResult<Value> {
    let gate = payload.get("gate").and_then(Value::as_str).unwrap_or("");
    let val = payload.get("value").unwrap_or(&Value::Null);
    let max_len = payload
        .get("max_length")
        .and_then(Value::as_u64)
        .unwrap_or(16384) as usize;
    match gate {
        "guidance" => {
            let Some(text) = val.as_str() else {
                return Ok(json!({
                    "ok": false,
                    "error_type": "BadRequest",
                    "message": "human guidance response must be a string",
                    "field": "response",
                }));
            };
            if text.trim().is_empty() {
                return Ok(json!({
                    "ok": false,
                    "error_type": "BadRequest",
                    "message": "human guidance response is required",
                    "field": "response",
                }));
            }
            if text.chars().count() > max_len {
                return Ok(json!({
                    "ok": false,
                    "error_type": "BadRequest",
                    "message": format!("human guidance response exceeds {max_len} characters"),
                    "field": "response",
                }));
            }
            Ok(json!({"ok": true}))
        }
        "stdin" => {
            if val.is_null() {
                return Ok(json!({"ok": true}));
            }
            let Some(text) = val.as_str() else {
                return Ok(json!({
                    "ok": false,
                    "error_type": "ValueError",
                    "message": "stdin input must be a string or null EOF",
                }));
            };
            if text.chars().count() > max_len {
                return Ok(json!({
                    "ok": false,
                    "error_type": "ValueError",
                    "message": format!("stdin input exceeds {max_len} characters"),
                }));
            }
            Ok(json!({"ok": true}))
        }
        "write_approval" => {
            if !val.is_boolean() {
                return Ok(json!({
                    "ok": false,
                    "error_type": "ValueError",
                    "message": "approved must be a boolean",
                }));
            }
            Ok(json!({"ok": true}))
        }
        _ => Err(RpcError::value_error(format!("unknown gate: {gate}"))),
    }
}

fn human_gate_find_durable_guidance_response(payload: &Value) -> RpcResult<Value> {
    let guidance_id = payload
        .get("guidance_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rounds = payload
        .get("turn")
        .and_then(Value::as_object)
        .and_then(|t| t.get("projection"))
        .and_then(Value::as_object)
        .and_then(|p| p.get("toolRounds"))
        .and_then(Value::as_array);
    if let Some(items) = rounds {
        for q in items {
            let Some(obj) = q.as_object() else {
                continue;
            };
            if obj.get("guidanceId").and_then(Value::as_str) == Some(guidance_id)
                && obj
                    .get("guidanceAnswerCommandId")
                    .map(is_truthy)
                    .unwrap_or(false)
            {
                if let Some(resp) = obj.get("guidanceResponse").and_then(Value::as_str) {
                    return Ok(json!(resp));
                }
            }
        }
    }
    Ok(Value::Null)
}

// ═══════════════════════════════════════════════════════════════════════════
//  9. Invocation Effects, Worker Binding & Requirement Source
// ═══════════════════════════════════════════════════════════════════════════

fn parse_effect_rows_inner(value: &Map<String, Value>) -> Result<Vec<Value>, &'static str> {
    let raw = match value.get("tool_rounds") {
        None | Some(Value::Null) => Value::String("[]".into()),
        Some(Value::String(s)) if s.is_empty() => Value::String("[]".into()),
        Some(v) => v.clone(),
    };
    let parsed = match raw {
        Value::String(s) => {
            serde_json::from_str::<Value>(&s).map_err(|_| "Child tool receipts are malformed")?
        }
        other => other,
    };
    let Some(arr) = parsed.as_array() else {
        return Err("Child tool receipts are malformed");
    };
    if !arr.iter().all(Value::is_object) {
        return Err("Child tool receipts are malformed");
    }
    Ok(arr.clone())
}

fn invocation_parse_effect_rows(payload: &Value) -> RpcResult<Value> {
    let value = payload
        .get("value")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match parse_effect_rows_inner(&value) {
        Ok(rows) => Ok(Value::Array(rows)),
        Err(msg) => Err(RpcError::value_error(msg)),
    }
}

fn invocation_apply_child_effect_receipt(payload: &Value) -> RpcResult<Value> {
    let mut value = payload
        .get("value")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value_error("value must be an object"))?;
    let completion_field = payload
        .get("completion_field")
        .and_then(Value::as_str)
        .unwrap_or("");
    if value.contains_key(completion_field) {
        return Ok(json!({
            "ok": false,
            "error": "Completed child cannot acquire new tool effects",
        }));
    }
    let child_inv = value.get("child_invocation").and_then(Value::as_object);
    if child_inv.and_then(|c| c.get("parent_task_id")) != payload.get("parent_task_id")
        || child_inv.and_then(|c| c.get("archive_scope")) != payload.get("archive_scope")
    {
        return Ok(json!({
            "ok": false,
            "error": "Child producer identity changed",
        }));
    }
    let mut rows = match parse_effect_rows_inner(&value) {
        Ok(r) => r,
        Err(msg) => return Err(RpcError::value_error(msg)),
    };
    let receipt = payload
        .get("receipt")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("receipt must be an object"))?;
    let receipt_eff = receipt
        .get("executionEffect")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("executionEffect required"))?;
    let operation = receipt_eff
        .get("operationId")
        .cloned()
        .unwrap_or(Value::Null);

    let matches: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(idx, prev)| {
            let prev_op = prev
                .get("executionEffect")
                .and_then(Value::as_object)
                .and_then(|e| e.get("operationId"));
            if prev_op == Some(&operation) {
                Some(idx)
            } else {
                None
            }
        })
        .collect();
    if matches.len() > 1 {
        return Ok(json!({
            "ok": false,
            "error": "Child occurrence identity is ambiguous",
        }));
    }
    if let Some(&idx) = matches.first() {
        let prev = rows[idx].as_object().unwrap();
        let old = prev
            .get("executionEffect")
            .and_then(Value::as_object)
            .ok_or_else(|| RpcError::value_error("existing receipt missing executionEffect"))?;
        for field in ["taskId", "toolName", "toolCallId", "roundNum"] {
            if prev.get(field) != receipt.get(field) {
                return Ok(json!({
                    "ok": false,
                    "error": "Child occurrence producer changed",
                }));
            }
        }
        let state_ok = old.get("state").and_then(Value::as_str) == Some("entered");
        let evidence_changed = old
            .iter()
            .any(|(k, v)| k != "state" && receipt_eff.get(k) != Some(v));
        if !state_ok || evidence_changed {
            return Ok(json!({
                "ok": false,
                "error": "Child occurrence evidence changed",
            }));
        }
        rows[idx] = Value::Object(receipt.clone());
    } else {
        rows.push(Value::Object(receipt.clone()));
    }

    let encoded_rows =
        serde_json::to_string(&rows).map_err(|e| RpcError::value_error(e.to_string()))?;
    value.insert("tool_rounds".into(), json!(encoded_rows));

    let has_proof = payload.get("has_proof").map(is_truthy).unwrap_or(false);
    let initial_entry = has_proof
        && receipt_eff.get("state").and_then(Value::as_str) == Some("entered")
        && receipt_eff
            .get("reconciliation")
            .map(Value::is_null)
            .unwrap_or(true);

    Ok(json!({
        "ok": true,
        "value": value,
        "initial_entry": initial_entry,
        "operation_id": operation,
    }))
}

fn invocation_validate_checkpoint_ack(payload: &Value) -> RpcResult<Value> {
    let Some(res) = payload.get("result").and_then(Value::as_object) else {
        return Ok(json!(false));
    };
    let guard_contract = payload.get("guard_contract");
    let initial_entry = payload.get("initial_entry").map(is_truthy).unwrap_or(false);
    let operation_id = payload.get("operation_id");
    let min_version = payload
        .get("expected_min_version")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ver = res.get("version").and_then(value_as_strict_int);
    let ok = res.get("owned") == Some(&Value::Bool(true))
        && res.get("guard_contract") == guard_contract
        && (!initial_entry || res.get("tool_effect_intent") == operation_id)
        && ver.is_some_and(|v| v >= min_version);
    Ok(json!(ok))
}

fn invocation_validate_effect_batch(payload: &Value) -> RpcResult<Value> {
    let checkpoint_unentered = payload.get("checkpoint_batch_unentered");
    let Some(unentered) = checkpoint_unentered.and_then(Value::as_bool) else {
        return Err(RpcError::value_error(
            "Unentered checkpoint inspection requires its original parent",
        ));
    };
    let expected_parent = payload.get("expected_parent_task_id");
    let has_expected_parent = expected_parent.map(is_truthy).unwrap_or(false);
    if unentered && !has_expected_parent {
        return Err(RpcError::value_error(
            "Unentered checkpoint inspection requires its original parent",
        ));
    }
    let before = payload
        .get("before")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("before must be an object"))?;
    let before_val = before
        .get("value")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("before.value must be an object"))?;
    let completion_field = payload
        .get("completion_field")
        .and_then(Value::as_str)
        .unwrap_or("");
    let reg_ver = payload.get("registration_version");
    let before_ver = before.get("version").and_then(value_as_strict_int);
    let parent_match = match expected_parent {
        None | Some(Value::Null) => true,
        Some(ep) => {
            before_val
                .get("child_invocation")
                .and_then(Value::as_object)
                .and_then(|c| c.get("parent_task_id"))
                == Some(ep)
        }
    };
    if before_ver.map(|v| v < 1).unwrap_or(true)
        || (reg_ver.map(Value::is_null).unwrap_or(true) && !has_expected_parent)
        || (reg_ver.is_some_and(|v| !v.is_null()) && before.get("version") != reg_ver)
        || !parent_match
        || before_val.contains_key(completion_field)
    {
        return Err(RpcError::value_error(
            "Child effect registration changed during inspection",
        ));
    }

    let rows = parse_effect_rows_inner(before_val).map_err(RpcError::value_error)?;
    let mut by_op: HashMap<String, Vec<Value>> = HashMap::new();
    for row in rows {
        let key = row
            .get("executionEffect")
            .and_then(Value::as_object)
            .and_then(|e| e.get("operationId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        by_op.entry(key).or_default().push(row);
    }

    let invocation_id = payload
        .get("invocation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let occurrences = payload
        .get("occurrences")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut items = Vec::with_capacity(occurrences.len());
    for occ in occurrences {
        let Some(arr) = occ.as_array() else {
            continue;
        };
        if arr.len() < 3 {
            continue;
        }
        let call_id = &arr[0];
        let op_id = arr[1].as_str().unwrap_or("");
        let round_num = &arr[2];
        let matches = by_op.get(op_id).cloned().unwrap_or_default();
        if unentered {
            if !matches.is_empty() {
                return Err(RpcError::value_error(
                    "Uncharged checkpoint batch has a contradictory entry receipt",
                ));
            }
            items.push(json!({
                "call_id": call_id,
                "operation_id": op_id,
                "unentered": true,
            }));
            continue;
        }
        if matches.len() != 1 {
            return Err(RpcError::value_error(
                "Child file occurrence differs from the pending checkpoint",
            ));
        }
        let m = matches[0].as_object().unwrap();
        let m_round = m.get("roundNum").and_then(value_as_strict_int);
        let occ_round = round_num.as_i64();
        if m.get("taskId").and_then(Value::as_str) != Some(invocation_id)
            || m.get("toolCallId") != Some(call_id)
            || m_round.is_none()
            || m_round != occ_round
        {
            return Err(RpcError::value_error(
                "Child file occurrence differs from the pending checkpoint",
            ));
        }
        items.push(json!({
            "call_id": call_id,
            "operation_id": op_id,
            "unentered": false,
            "matches": matches,
        }));
    }
    Ok(json!({"items": items}))
}

fn worker_validate_identity(payload: &Value) -> RpcResult<Value> {
    let task_kind = payload
        .get("task_kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let claim_payload = payload.get("claim_payload").and_then(Value::as_object);
    let attempt_id = payload.get("attempt_id").and_then(Value::as_str);
    let turn_id = payload.get("turn_id");
    let conversation_id = payload.get("conversation_id");

    let valid_identity = task_kind == "conversation-attempt"
        && claim_payload
            .and_then(|p| p.get("contract"))
            .and_then(Value::as_str)
            == Some("tofu.conversation-attempt-job/v1")
        && attempt_id.is_some_and(|a| !a.is_empty())
        && task_id == format!("conversation-attempt:{}", attempt_id.unwrap_or(""))
        && claim_payload
            .and_then(|p| p.get("attemptId"))
            .and_then(Value::as_str)
            == attempt_id
        && claim_payload.and_then(|p| p.get("turnId")) == turn_id
        && claim_payload.and_then(|p| p.get("conversationId")) == conversation_id;
    if !valid_identity {
        return Ok(json!({
            "ok": false,
            "error_type": "ValueError",
            "message": "conversation worker identity differs from accepted attempt",
        }));
    }
    let principals_equal = payload
        .get("principals_equal")
        .map(is_truthy)
        .unwrap_or(false);
    let payload_principal_matches =
        claim_payload.and_then(|p| p.get("principal")) == payload.get("principal_payload");
    if !principals_equal || !payload_principal_matches {
        return Ok(json!({
            "ok": false,
            "error_type": "PermissionError",
            "message": "conversation worker principal differs from accepted identity",
        }));
    }
    Ok(json!({"ok": true}))
}

fn worker_validate_entry_and_lineage(payload: &Value) -> RpcResult<Value> {
    let mode = payload.get("mode").and_then(Value::as_str).unwrap_or("");
    match mode {
        "record_entry" => {
            let started = payload.get("started").and_then(Value::as_object);
            let ok = payload.get("task_id") == payload.get("claim_task_id")
                && started.is_some_and(|s| {
                    s.get("status").and_then(Value::as_str) == Some("running")
                        && s.get("startedAt").is_some_and(|v| !v.is_null())
                        && s.get("taskId") == payload.get("task_id")
                        && s.get("attemptId") == payload.get("attempt_id")
                });
            if !ok {
                return Ok(json!({
                    "ok": false,
                    "error_type": "ValueError",
                    "message": "conversation worker entry differs from its claimed task",
                }));
            }
            Ok(json!({"ok": true}))
        }
        "share" => {
            let ok = payload.get("carrier_id") == payload.get("parent_id")
                && payload.get("carrier_conv_id") == payload.get("parent_conv_id")
                && payload.get("carrier_user_id") == payload.get("parent_user_id");
            if !ok {
                return Ok(json!({
                    "ok": false,
                    "error_type": "ValueError",
                    "message": "Worker claim carrier differs from its parent identity",
                }));
            }
            Ok(json!({"ok": true}))
        }
        "inherit" => {
            if !payload
                .get("principal_matches")
                .map(is_truthy)
                .unwrap_or(false)
            {
                return Ok(json!({
                    "ok": false,
                    "error_type": "PermissionError",
                    "message": "Worker child principal differs from its root",
                }));
            }
            let lineage_ok = payload.get("child_parent_task_id") == payload.get("parent_id")
                && payload.get("child_id") != payload.get("parent_id")
                && payload.get("child_conv_id") == payload.get("parent_conv_id")
                && payload.get("parent_conv_id") == payload.get("claim_conv_id");
            if !lineage_ok {
                return Ok(json!({
                    "ok": false,
                    "error_type": "ValueError",
                    "message": "Worker child lineage differs from its parent",
                }));
            }
            if payload
                .get("child_has_context")
                .map(is_truthy)
                .unwrap_or(false)
            {
                return Ok(json!({
                    "ok": false,
                    "error_type": "ValueError",
                    "message": "Worker child cannot replace existing execution authority",
                }));
            }
            Ok(json!({"ok": true}))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown worker validation mode: {mode}"
        ))),
    }
}

fn requirement_validate_source(payload: &Value) -> RpcResult<Value> {
    let src = payload
        .get("source")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("source must be an object"))?;
    let owner = src.get("owner").and_then(value_as_strict_int);
    let consumer_owner = payload.get("consumer_owner").and_then(value_as_strict_int);
    let src_tenant = src.get("tenant").and_then(Value::as_str);
    let principal_tenant = payload
        .get("principal_tenant")
        .and_then(Value::as_str)
        .unwrap_or("");
    let consumer_tenant = payload
        .get("consumer_tenant")
        .and_then(Value::as_str)
        .unwrap_or("");
    let identity_ok = ["conversation", "turn", "attempt", "task"].iter().all(|k| {
        src.get(*k)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    });
    let ok = owner.is_some()
        && owner == consumer_owner
        && src_tenant == Some(principal_tenant)
        && src_tenant == Some(consumer_tenant)
        && src.get("conversation") == payload.get("consumer_conv_id")
        && identity_ok;
    if !ok {
        return Ok(json!({
            "ok": false,
            "message": "Task requirement source scope mismatch",
        }));
    }
    Ok(json!({"ok": true}))
}

// ═══════════════════════════════════════════════════════════════════════════
//  10. Leaf Pure-Domain Helpers
// ═══════════════════════════════════════════════════════════════════════════

fn percent_decode_strict(input: &str) -> Result<String, ()> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let hex_val = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).map_err(|_| ())
}

fn has_url_scheme(s: &str) -> bool {
    let Some(colon) = s.find(':') else {
        return false;
    };
    if colon == 0 {
        return false;
    }
    let bytes = s.as_bytes();
    if !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    bytes[1..colon]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'-' || *b == b'.')
}

fn posix_suffix_lower(last_part: &str) -> String {
    let trimmed = last_part.trim_start_matches('.');
    if let Some(dot) = trimmed.rfind('.') {
        if dot > 0 && dot + 1 < trimmed.len() {
            return trimmed[dot..].to_lowercase();
        }
    }
    String::new()
}

fn workspace_ref_filter_links(payload: &Value) -> RpcResult<Value> {
    let extensions: HashSet<String> = payload
        .get("extensions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_lowercase()))
                .collect()
        })
        .unwrap_or_default();
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    if let Some(hrefs) = payload.get("hrefs").and_then(Value::as_array) {
        for href_val in hrefs {
            let href = href_val.as_str().unwrap_or("");
            // Replicate urllib.parse.urlsplit checks for scheme, netloc, query, fragment
            if href.is_empty()
                || href.contains('#')
                || href.contains('?')
                || href.starts_with("//")
                || has_url_scheme(href)
            {
                continue;
            }
            let Ok(path) = percent_decode_strict(href) else {
                continue;
            };
            if path.is_empty()
                || path.starts_with('/')
                || path.contains('\\')
                || path.contains(':')
                || path.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
            {
                continue;
            }
            // PurePosixPath(path).parts drops empty segments and single '.'
            let parts: Vec<&str> = path
                .split('/')
                .filter(|seg| !seg.is_empty() && *seg != ".")
                .collect();
            if parts.is_empty() || parts.iter().any(|p| p.starts_with('.')) {
                continue;
            }
            let suffix = posix_suffix_lower(parts.last().unwrap());
            if !extensions.contains(&suffix) {
                continue;
            }
            let joined = parts.join("/");
            if seen.insert(joined.clone()) {
                paths.push(joined);
            }
        }
    }
    Ok(json!(paths))
}

fn workspace_ref_build_ui_fence(payload: &Value) -> RpcResult<Value> {
    let receipts = payload
        .get("receipts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if receipts.is_empty() {
        return Ok(Value::Null);
    }
    let blocks: Vec<Value> = receipts
        .iter()
        .enumerate()
        .map(|(i, rec)| {
            let filename = rec.get("filename").cloned().unwrap_or(json!(""));
            let target_id = rec.get("id").cloned().unwrap_or(json!(""));
            json!({
                "type": "action_panel",
                "id": format!("output-{i}"),
                "title": filename,
                "actions": [
                    {"kind": "open_artifact", "label": "Open", "targetId": target_id},
                    {"kind": "download_artifact", "label": "Download", "targetId": target_id},
                ],
            })
        })
        .collect();
    let doc = json!({
        "version": 1,
        "title": "Workspace files",
        "blocks": blocks,
    });
    let compact = serde_json::to_string(&doc).map_err(|e| RpcError::value_error(e.to_string()))?;
    let ascii_json = escape_json_ascii(&compact);
    Ok(json!(format!("\n\n```tofu-ui\n{ascii_json}\n```\n")))
}

fn native_compile_application_profile(payload: &Value) -> RpcResult<Value> {
    let mut profile = payload
        .get("profile")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value_error("profile must be an object"))?;
    let req_bytes = profile.get("request_bytes").cloned().unwrap_or(json!(0));
    let frame_max = payload
        .get("frame_maximum")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let transport_frame = payload
        .get("transport_frame_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    profile.insert(
        "policy".into(),
        payload.get("http_policy").cloned().unwrap_or(Value::Null),
    );
    profile.insert(
        "model_control".into(),
        json!({"ack_ms": Value::Null, "pricing": true}),
    );
    profile.insert(
        "model_counter".into(),
        json!({
            "input_bytes": req_bytes,
            "text_bytes": req_bytes,
            "tool_json_bytes": req_bytes,
            "depth": payload.get("counter_depth").cloned().unwrap_or(Value::Null),
            "worker_stack_bytes": payload.get("counter_stack_bytes").cloned().unwrap_or(Value::Null),
        }),
    );
    profile.insert(
        "terminal_persistence".into(),
        json!({
            "ack_ms": Value::Null,
            "attempts": payload.get("persistence_attempts").cloned().unwrap_or(Value::Null),
            "frame_bytes": frame_max.min(transport_frame),
        }),
    );
    Ok(Value::Object(profile))
}

fn native_validate_and_strip_wire_tools(payload: &Value) -> RpcResult<Value> {
    let tools = payload
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let catalog: HashSet<String> = payload
        .get("catalog_names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let gateways: HashSet<String> = payload
        .get("gateway_names")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let mut out = Vec::with_capacity(tools.len());
    for tool in tools {
        let Some(mut obj) = tool.as_object().cloned() else {
            return Err(RpcError::value_error(
                "native wire projection requires declared function tools",
            ));
        };
        if obj.get("type").and_then(Value::as_str) != Some("function") {
            return Err(RpcError::value_error(
                "native wire projection requires declared function tools",
            ));
        }
        let fn_name = obj
            .get("function")
            .and_then(Value::as_object)
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !catalog.contains(fn_name) && !gateways.contains(fn_name) {
            return Err(RpcError::value_error(
                "native wire projection requires declared function tools",
            ));
        }
        if let Some(func) = obj.get_mut("function").and_then(Value::as_object_mut) {
            func.remove("x-tofu-freeform");
        }
        out.push(Value::Object(obj));
    }
    Ok(Value::Array(out))
}

fn attachments_partition(payload: &Value) -> RpcResult<Value> {
    let heading = payload
        .get("checklist_heading")
        .and_then(Value::as_str)
        .unwrap_or("");
    let prefix1 = format!("{heading}\n");
    let prefix2 = format!("<system-reminder>\n{heading}\n");
    let mut checklist = Vec::new();
    let mut optional = Vec::new();
    if let Some(items) = payload.get("attachments").and_then(Value::as_array) {
        for item in items {
            if let Some(text) = item.as_str() {
                if text.starts_with(&prefix1) || text.starts_with(&prefix2) {
                    checklist.push(text.to_string());
                } else {
                    optional.push(text.to_string());
                }
            }
        }
    }
    let optional_joined = if optional.is_empty() {
        Value::Null
    } else {
        json!(optional.join("\n\n"))
    };
    Ok(json!({
        "checklist": checklist,
        "optional_joined": optional_joined,
        "optional_count": optional.len(),
    }))
}

fn explained_wait_select(payload: &Value) -> RpcResult<Value> {
    if payload.get("provider").map(is_truthy).unwrap_or(false) {
        return Ok(json!("provider"));
    }
    if payload.get("storage").map(is_truthy).unwrap_or(false) {
        return Ok(json!("storage"));
    }
    if payload
        .get("workspace_admission")
        .map(is_truthy)
        .unwrap_or(false)
    {
        return Ok(json!("workspace-admission"));
    }
    if let Some(children) = payload.get("children").and_then(Value::as_array) {
        let has_live = children.iter().any(|c| {
            let Some(co) = c.as_object() else {
                return false;
            };
            !co.get("aborted").map(is_truthy).unwrap_or(false)
                && matches!(
                    co.get("status").and_then(Value::as_str),
                    Some("pending" | "running")
                )
        });
        if has_live {
            return Ok(json!("child-invocation"));
        }
    }
    if payload.get("device").map(is_truthy).unwrap_or(false) {
        return Ok(json!("device"));
    }
    if payload.get("filesystem").map(is_truthy).unwrap_or(false) {
        return Ok(json!("filesystem"));
    }
    Ok(json!(""))
}

fn tool_hooks_refusal(payload: &Value) -> RpcResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let detail = payload.get("detail").and_then(Value::as_str).unwrap_or("");
    match kind {
        "safety_failure" => Ok(json!({
            "action": "block",
            "message": format!("Tool blocked: the required safety policy for {tool_name} could not be evaluated. The tool was not executed."),
            "additional_context": "A safety pre-hook failed closed. Do not retry the identical call until the policy is readable and can be evaluated; independent work may continue.",
        })),
        "catastrophic_delete" => Ok(json!({
            "action": "block",
            "message": format!("Blocked catastrophic delete: {detail}"),
            "additional_context": "Re-issue run_command with a literal scoped path (a build/output folder under the project, or a path under /tmp). Do not retry the identical command.",
        })),
        "dangerous_command" => Ok(json!({
            "action": "block",
            "message": format!("Blocked dangerous command pattern: {detail}"),
            "additional_context": "This command is refused for safety. If you need the underlying result, find a non-destructive alternative that does not match this pattern, and do not retry the identical command.",
        })),
        "empty_result" => {
            let result = payload.get("result").and_then(Value::as_str).unwrap_or("");
            if result.trim().is_empty() {
                Ok(json!(format!("({tool_name} completed with no output)")))
            } else {
                Ok(Value::Null)
            }
        }
        _ => Err(RpcError::value_error(format!(
            "unknown tool_hooks refusal kind: {kind}"
        ))),
    }
}

fn working_tool_sources_paginate(payload: &Value) -> RpcResult<Value> {
    let mut rows: Vec<Value> = payload
        .get("descriptors")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    rows.reverse();
    let cursor = payload.get("cursor").and_then(Value::as_str).unwrap_or("");
    if !cursor.is_empty() {
        let pos = rows
            .iter()
            .position(|r| r.get("id").and_then(Value::as_str) == Some(cursor));
        let Some(idx) = pos else {
            return Err(RpcError::value_error(
                "Tool source cursor expired; request the latest source page",
            ));
        };
        rows = rows.split_off(idx + 1);
    }
    let page_size = payload
        .get("page_size")
        .and_then(Value::as_u64)
        .unwrap_or(20) as usize;
    let next_cursor = if rows.len() > page_size && page_size > 0 {
        rows[page_size - 1]
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        String::new()
    };
    rows.truncate(page_size);
    Ok(json!({
        "toolSources": rows,
        "toolSourcesNextCursor": next_cursor,
    }))
}

fn working_tool_sources_match_quote_spans(payload: &Value) -> RpcResult<Value> {
    let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
    let quote = payload.get("quote").and_then(Value::as_str).unwrap_or("");
    let quote_char_len = quote.chars().count();
    let provenance = payload
        .get("provenance")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut previous_key: Option<String> = payload
        .get("previous_key")
        .and_then(Value::as_str)
        .map(String::from);
    let mut previous_end: i64 = payload
        .get("previous_end")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut tail: String = payload
        .get("tail")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let encoded = content.as_bytes();
    let mut consumed = 0usize;

    for span in provenance {
        let Some(obj) = span.as_object() else {
            return Ok(json!({"status": "invalid"}));
        };
        let Some(seg_arr) = obj.get("segment").and_then(Value::as_array) else {
            return Ok(json!({"status": "invalid"}));
        };
        let mut segment_ints = Vec::with_capacity(seg_arr.len());
        for item in seg_arr {
            match value_as_strict_int(item) {
                Some(i) if i >= 0 => segment_ints.push(i),
                _ => return Ok(json!({"status": "invalid"})),
            }
        }
        let Some(start) = obj.get("start").and_then(value_as_strict_int) else {
            return Ok(json!({"status": "invalid"}));
        };
        let Some(end) = obj.get("end").and_then(value_as_strict_int) else {
            return Ok(json!({"status": "invalid"}));
        };
        if end <= start {
            return Ok(json!({"status": "invalid"}));
        }
        let span_len = (end - start) as usize;
        if consumed.saturating_add(span_len) > encoded.len() {
            return Ok(json!({"status": "invalid"}));
        }
        let Ok(piece) = std::str::from_utf8(&encoded[consumed..consumed + span_len]) else {
            return Ok(json!({"status": "invalid"}));
        };
        let key_obj = json!([
            obj.get("artifactRef").cloned().unwrap_or(Value::Null),
            segment_ints,
            obj.get("path").cloned().unwrap_or(Value::Null),
        ]);
        let key = canonical_json(&key_obj);
        if previous_key.as_deref() != Some(key.as_str()) || start != previous_end {
            tail.clear();
        }
        let candidate = format!("{tail}{piece}");
        if candidate.contains(quote) {
            return Ok(json!({"status": "found"}));
        }
        tail = if quote_char_len > 1 {
            let keep = quote_char_len - 1;
            let total_chars = candidate.chars().count();
            candidate
                .chars()
                .skip(total_chars.saturating_sub(keep))
                .collect()
        } else {
            String::new()
        };
        previous_key = Some(key);
        previous_end = end;
        consumed += span_len;
    }

    if consumed != encoded.len() {
        return Ok(json!({"status": "invalid"}));
    }

    Ok(json!({
        "status": "continue",
        "previous_key": previous_key,
        "previous_end": previous_end,
        "tail": tail,
    }))
}

fn message_input_select_whole(payload: &Value) -> RpcResult<Value> {
    let context_limit = payload
        .get("context_limit")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let estimated_total = payload
        .get("estimated_total_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let max_tokens = payload
        .get("max_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(4096);
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(24576);
    let max_messages = payload.get("max_messages").and_then(Value::as_i64);

    if let Some(mm) = max_messages {
        if mm <= 0 {
            return Ok(json!({"budget": 0, "selected_indices": []}));
        }
    }
    let headroom = context_limit - estimated_total - (context_limit / 4);
    let budget = max_tokens
        .min((context_limit / 16).max(0))
        .min(headroom.max(0));

    let mut selected_indices = Vec::new();
    let mut token_sum = 0i64;
    let mut byte_sum = 0i64;
    if let Some(items) = payload.get("items").and_then(Value::as_array) {
        for (idx, item) in items.iter().enumerate() {
            let b = item.get("bytes").and_then(Value::as_i64).unwrap_or(0);
            if byte_sum + b > max_bytes {
                continue;
            }
            let t = item.get("tokens").and_then(Value::as_i64).unwrap_or(0);
            if token_sum + t > budget {
                continue;
            }
            selected_indices.push(idx);
            byte_sum += b;
            token_sum += t;
            if let Some(mm) = max_messages {
                if selected_indices.len() as i64 >= mm {
                    break;
                }
            }
        }
    }
    Ok(json!({
        "budget": budget,
        "selected_indices": selected_indices,
    }))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Unit Tests
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_profile_histogram_handles_u64_high_bit() {
        let state = delivery_profile_init_state(&json!({
            "anchors": ["fifo_wait"],
            "attempt_outcomes": ["ok", "other_failure"],
        }))
        .unwrap();
        let mut row = state["stages"]["fifo_wait"].clone();
        for dur in [0u64, 1, 2, 3, 1u64 << 63] {
            let res = delivery_profile_record_stage(&json!({"row": row, "nanos": dur})).unwrap();
            assert_eq!(res["invalid"], false);
            row = res["row"].clone();
        }
        assert_eq!(row["count"], 5);
        let hist = row["log2NanosHistogram"].as_array().unwrap();
        assert_eq!(hist[0], 2);
        assert_eq!(hist[1], 1);
        assert_eq!(hist[2], 1);
        assert_eq!(hist[63], 1);

        let neg = delivery_profile_record_stage(&json!({"row": row, "nanos": -5})).unwrap();
        assert_eq!(neg["invalid"], true);
    }

    #[test]
    fn workspace_ref_filter_links_rejects_traversal_and_protocols() {
        let res = workspace_ref_filter_links(&json!({
            "hrefs": [
                "report.pdf",
                "sub/chart%201.png",
                "https://example.com/a.pdf",
                "../escape.pdf",
                ".hidden/a.pdf",
                "/abs/a.pdf",
                "a.txt",
                "report.pdf",
            ],
            "extensions": [".pdf", ".png"],
        }))
        .unwrap();
        assert_eq!(res, json!(["report.pdf", "sub/chart 1.png"]));
    }

    #[test]
    fn workspace_ref_ui_fence_escapes_non_ascii_single_line() {
        let fence = workspace_ref_build_ui_fence(&json!({
            "receipts": [{"id": "art-1", "filename": "报告.pdf"}],
        }))
        .unwrap();
        let s = fence.as_str().unwrap();
        assert!(s.starts_with("\n\n```tofu-ui\n"));
        assert!(s.ends_with("\n```\n"));
        assert!(s.is_ascii());
        assert!(s.contains("\\u62a5\\u544a.pdf"));
    }

    #[test]
    fn human_gate_codecs_round_trip() {
        let flag = human_gate_encode_request_flag(&json!({
            "owner": 7,
            "durable_scope": ["c1", "t1"],
        }))
        .unwrap();
        let parsed = human_gate_parse_durable_scope(&json!({
            "raw_value": flag,
            "owner": 7,
        }))
        .unwrap();
        assert_eq!(parsed, json!(["c1", "t1"]));

        let wrong = human_gate_parse_durable_scope(&json!({
            "raw_value": flag,
            "owner": 8,
        }))
        .unwrap();
        assert!(wrong.is_null());

        let ans = human_gate_encode_answer_payload(&json!({
            "owner": 7,
            "response": "yes",
            "max_bytes": 16384,
        }))
        .unwrap();
        assert_eq!(ans["ok"], true);
        let decoded = human_gate_decode_answer_payload(&json!({
            "raw": ans["payload"],
            "expected_owner": 7,
        }))
        .unwrap();
        assert_eq!(decoded["valid"], true);
        assert_eq!(decoded["owner_matches"], true);
        assert_eq!(decoded["response"], "yes");
    }

    #[test]
    fn working_tool_sources_cross_span_quote_matching() {
        let step1 = working_tool_sources_match_quote_spans(&json!({
            "content": "hello ",
            "provenance": [{"artifactRef": "a1", "segment": [0], "path": "p", "start": 0, "end": 6}],
            "quote": "lo world",
            "previous_key": null,
            "previous_end": 0,
            "tail": "",
        }))
        .unwrap();
        assert_eq!(step1["status"], "continue");
        let step2 = working_tool_sources_match_quote_spans(&json!({
            "content": "world!",
            "provenance": [{"artifactRef": "a1", "segment": [0], "path": "p", "start": 6, "end": 12}],
            "quote": "lo world",
            "previous_key": step1["previous_key"],
            "previous_end": step1["previous_end"],
            "tail": step1["tail"],
        }))
        .unwrap();
        assert_eq!(step2["status"], "found");
    }

    #[test]
    fn explained_wait_respects_priority() {
        let res = explained_wait_select(&json!({
            "provider": false,
            "storage": false,
            "workspace_admission": false,
            "children": [{"aborted": false, "status": "running"}],
            "device": true,
            "filesystem": true,
        }))
        .unwrap();
        assert_eq!(res, "child-invocation");
    }

    #[test]
    fn message_input_select_whole_skips_oversized_and_packs_small() {
        let res = message_input_select_whole(&json!({
            "context_limit": 100000,
            "estimated_total_tokens": 1000,
            "max_tokens": 100,
            "max_bytes": 50,
            "max_messages": 2,
            "items": [
                {"bytes": 60, "tokens": 10},
                {"bytes": 20, "tokens": 40},
                {"bytes": 20, "tokens": 70},
                {"bytes": 20, "tokens": 30},
            ],
        }))
        .unwrap();
        assert_eq!(res["selected_indices"], json!([1, 3]));
    }

    #[test]
    fn model_config_validate_explicit_tools_filters_disabled_and_preserves_valid_flag() {
        let res = model_config_validate_explicit_tools(&json!({
            "explicit_tools": [
                {"type": "function", "function": {"name": "custom_alpha"}},
                {"type": "function", "function": {"name": "search_tools"}},
                {"type": "function", "function": {"name": "mcp__github__list_issues"}},
                "malformed",
            ],
            "disabled_tools": ["custom_alpha", "search_tools", "mcp__github__*"],
        }))
        .unwrap();
        assert_eq!(res["has_valid_explicit"], true);
        assert_eq!(res["ok_indices"], json!([1]));
        assert_eq!(res["dropped_indices"], json!([3]));
        assert_eq!(res["caller_names"], json!(["search_tools"]));

        let all_disabled = model_config_validate_explicit_tools(&json!({
            "explicit_tools": [
                {"type": "function", "function": {"name": "custom_only"}},
            ],
            "disabled_tools": ["namespace:custom"],
        }))
        .unwrap();
        assert_eq!(all_disabled["has_valid_explicit"], true);
        assert_eq!(all_disabled["ok_indices"], json!([]));
        assert_eq!(all_disabled["caller_names"], json!([]));
    }

    #[test]
    fn model_config_plan_restrictions_extracts_sorted_bans_and_desktop_schemas() {
        let res = model_config_plan_restrictions(&json!({
            "plan_dropped": ["run_command", "write_file", "run_command"],
            "plan_kept": [
                {"type": "function", "function": {"name": "read_files"}},
                {"type": "function", "function": {"name": "desktop_clipboard", "description": "read-only"}},
                {"type": "function", "function": {"name": "desktop_system_info", "description": "info"}},
            ],
        }))
        .unwrap();
        assert_eq!(
            res["plan_banned_names"],
            json!(["run_command", "write_file"])
        );
        assert_eq!(
            res["plan_restricted_schemas"]["desktop_clipboard"]["function"]["description"],
            "read-only"
        );
        assert_eq!(
            res["plan_restricted_schemas"]["desktop_system_info"]["function"]["description"],
            "info"
        );
        assert!(res["plan_restricted_schemas"].get("read_files").is_none());
    }

    #[test]
    fn streaming_prefetch_and_callback_identity_plans() {
        let allow = streaming_prefetch_plan(&json!({
            "contract_allows_prefetch": true,
            "fn_name": "read_files",
            "has_arguments": true,
            "speculative_pre_hooks_safe": true,
            "speculative_admission_safe": true,
            "bind_sources": false,
            "remote_project": false,
            "has_executable_target": true,
        }))
        .unwrap();
        assert_eq!(allow["prefetch"], json!(true));

        let remote = streaming_prefetch_plan(&json!({
            "contract_allows_prefetch": true,
            "fn_name": "read_files",
            "has_arguments": true,
            "speculative_pre_hooks_safe": true,
            "speculative_admission_safe": true,
            "remote_project": true,
            "has_executable_target": true,
        }))
        .unwrap();
        assert_eq!(remote["prefetch"], json!(false));

        let bound = streaming_prefetch_plan(&json!({
            "contract_allows_prefetch": true,
            "fn_name": "read_files",
            "has_arguments": true,
            "speculative_pre_hooks_safe": true,
            "speculative_admission_safe": true,
            "bind_sources": true,
            "has_executable_target": true,
        }))
        .unwrap();
        assert_eq!(bound["prefetch"], json!(false));

        let new_call = streaming_callback_identity_plan(&json!({
            "tc_id": "c1",
            "occurrence_signature": ["a", "b", [1, 2]],
            "announced_signatures": {},
            "claimed_ids": [],
            "round_num": 3,
        }))
        .unwrap();
        assert_eq!(new_call["action"], json!("claim"));

        let duplicate = streaming_callback_identity_plan(&json!({
            "tc_id": "c1",
            "occurrence_signature": ["a", "b", [1, 2]],
            "announced_signatures": {"c1": ["a", "b", [1, 2]]},
            "claimed_ids": [],
            "round_num": 3,
        }))
        .unwrap();
        assert_eq!(duplicate["action"], json!("ignore_duplicate"));

        let conflict = streaming_callback_identity_plan(&json!({
            "tc_id": "c1",
            "occurrence_signature": ["a", "b", [9]],
            "announced_signatures": {"c1": ["a", "b", [1, 2]]},
            "claimed_ids": [],
            "round_num": 3,
        }))
        .unwrap();
        assert_eq!(conflict["action"], json!("remint_conflict"));
        assert_eq!(conflict["id_prefix"], json!("stream_r3"));

        let claimed = streaming_callback_identity_plan(&json!({
            "tc_id": "c1",
            "occurrence_signature": null,
            "announced_signatures": {},
            "claimed_ids": ["c1"],
            "round_num": 3,
        }))
        .unwrap();
        assert_eq!(claimed["action"], json!("remint_claimed"));
        assert_eq!(claimed["id_prefix"], json!("stream_retry_r3"));
    }
}
