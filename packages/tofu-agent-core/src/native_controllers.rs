//! Pure-Rust stateless-step native stdio protocol controllers.
//!
//! Mirrors `_ApprovalControl`, `_ProgressControl`, `_CheckpointControl`,
//! `_RoundControl`, `_TextControl`, `_TerminalControl`, `NativeProcessClient`
//! frame classification / shutdown planning, `ModelControl`, and
//! `NativeToolControl` from `lib/agent_core/native_process.py`,
//! `lib/agent_core/native_model_control.py`, and
//! `lib/agent_core/native_tool_control.py`.
//!
//! Each step accepts compact controller state plus the incoming wire frame and
//! returns `{state_patch, reply_frame, reply_encoded, ...}` so Python wrappers
//! apply `self.__dict__.update(patch)` without losing direct test attribute
//! mutability.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::archive_policy::encode_bounded_frame;
use crate::limits::parse_exact_u64;
use crate::native_protocol::{
    approval_proof, checkpoint_state_digest, reconciled_tool_observations,
    validate_approval_request_frame, validate_checkpoint_account_identity,
    validate_checkpoint_state_identity, validate_model_content, validate_model_control_request,
    validate_model_dispatch_headers, validate_model_pricing, validate_round_identity,
    validate_terminal_committed_schema, validate_terminal_retry_schema, validate_text_delta_frame,
    validate_usage_summary, APPROVAL_AUTHORITIES,
};
use crate::runtime_helpers::{
    validate_checkpoint_disposition, validate_checkpoint_frame, validate_progress_observation,
    validate_progress_request_frame, validate_round_request_frame, validate_round_settlement_frame,
    validate_terminal_frame,
};
use crate::CoreError;

fn proc_err(msg: impl Into<String>) -> CoreError {
    CoreError::typed("NativeProcessError", msg)
}

fn persist_err(msg: impl Into<String>) -> CoreError {
    CoreError::typed("NativePersistenceError", msg)
}

fn str_f<'a>(p: &'a Map<String, Value>, key: &str) -> &'a str {
    p.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt_str_f<'a>(p: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    p.get(key).and_then(Value::as_str)
}

fn bool_f(p: &Map<String, Value>, key: &str, default: bool) -> bool {
    p.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn u64_f(p: &Map<String, Value>, key: &str, default: u64) -> u64 {
    p.get(key).and_then(Value::as_u64).unwrap_or(default)
}

fn i64_f(p: &Map<String, Value>, key: &str, default: i64) -> i64 {
    p.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn parse_string_set(val: Option<&Value>) -> HashSet<String> {
    val.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn is_py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n
            .as_i64()
            .map(|i| i != 0)
            .or_else(|| n.as_u64().map(|u| u != 0))
            .or_else(|| n.as_f64().map(|f| f != 0.0))
            .unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

// ── _ApprovalControl ─────────────────────────────────────────────────

pub fn approval_step_begin(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let value = p.get("value").unwrap_or(&Value::Null);
    let protocol_version = str_f(p, "protocol_version");
    let owner = u64_f(p, "owner", 0);
    let task_id = str_f(p, "task_id");
    let epoch = str_f(p, "epoch");
    let ordinal = u64_f(p, "ordinal", 0);
    let tools = p
        .get("tools")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let pending_ids = parse_string_set(p.get("pending_call_ids"));
    let pending_count = u64_f(p, "pending_count", 0) as usize;
    let pending_bytes = u64_f(p, "pending_bytes", 0) as usize;
    let max_receipts = u64_f(p, "max_receipts", 0) as usize;
    let max_identity_bytes = u64_f(p, "max_identity_bytes", 0) as usize;

    let proof = validate_approval_request_frame(
        value,
        protocol_version,
        owner,
        task_id,
        epoch,
        ordinal,
        &tools,
        &pending_ids,
        pending_count,
        pending_bytes,
        max_receipts,
        max_identity_bytes,
    )?;

    let obj = value.as_object().unwrap();
    let remaining_seconds = obj
        .get("remaining_ms")
        .and_then(parse_exact_u64)
        .map(|ms| (ms as f64) / 1000.0);
    let arguments_json = serde_json::to_string(obj.get("arguments").unwrap_or(&Value::Null))
        .map_err(|_| proc_err("native approval arguments cannot be serialized"))?;
    let caller_json = serde_json::to_string(obj.get("caller").unwrap_or(&Value::Null))
        .map_err(|_| proc_err("native approval caller cannot be serialized"))?;

    let cancel_frame = json!({
        "version": protocol_version,
        "type": "cancel",
    });
    let cancel_encoded = p
        .get("frame_bytes")
        .and_then(Value::as_u64)
        .and_then(|limit| encode_bounded_frame(&cancel_frame, limit as usize).ok());

    Ok(json!({
        "proof": proof,
        "request_id": obj.get("request_id").cloned().unwrap_or(Value::Null),
        "call_id": obj.get("call_id").cloned().unwrap_or(Value::Null),
        "name": obj.get("name").cloned().unwrap_or(Value::Null),
        "arguments_json": arguments_json,
        "caller_json": caller_json,
        "remaining_seconds": remaining_seconds,
        "cancel_encoded": cancel_encoded,
        "state_patch": {
            "ordinal": ordinal + 1,
        },
    }))
}

pub fn approval_step_finish(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let protocol_version = str_f(p, "protocol_version");
    let request_id = p.get("request_id").cloned().unwrap_or(Value::Null);
    let call_id = str_f(p, "call_id");
    let proof = str_f(p, "proof");
    let cancelled = bool_f(p, "cancelled", false);
    let had_exception = bool_f(p, "had_exception", false);
    let pending_bytes = u64_f(p, "pending_bytes", 0);
    let frame_bytes = u64_f(p, "frame_bytes", 0) as usize;
    let raw_decision = p.get("decision").unwrap_or(&Value::Null);

    let mut invalid_decision_error: Option<&'static str> = None;
    let mut effective_failed = had_exception;
    let mut decision: String = if had_exception {
        "failed".to_owned()
    } else {
        match raw_decision.as_str() {
            Some(d) if d == "denied" || APPROVAL_AUTHORITIES.contains(&d) => d.to_owned(),
            _ => {
                invalid_decision_error =
                    Some("native approval requires a declared authority or denial");
                effective_failed = true;
                "failed".to_owned()
            }
        }
    };

    if cancelled {
        decision = "denied".to_owned();
    }

    let store_pending = APPROVAL_AUTHORITIES.contains(&decision.as_str());
    let mut state_patch = Map::new();
    if effective_failed {
        state_patch.insert("failed".into(), Value::Bool(true));
    }
    let new_bytes = if store_pending {
        let b = pending_bytes.saturating_add(proof.len() as u64);
        state_patch.insert("bytes".into(), Value::from(b));
        b
    } else {
        pending_bytes
    };

    let reply_frame = json!({
        "version": protocol_version,
        "type": "approval_decision",
        "request_id": request_id,
        "decision": decision,
    });
    let (reply_encoded, encode_error) = if frame_bytes > 0 {
        match encode_bounded_frame(&reply_frame, frame_bytes) {
            Ok(s) => (Some(s), None),
            Err(e) => (None, Some(e.message)),
        }
    } else {
        (None, None)
    };

    Ok(json!({
        "decision": decision,
        "effective_failed": effective_failed,
        "invalid_decision_error": invalid_decision_error,
        "store_pending": store_pending,
        "call_id": call_id,
        "proof": proof,
        "new_bytes": new_bytes,
        "state_patch": state_patch,
        "reply_frame": reply_frame,
        "reply_encoded": reply_encoded,
        "encode_error": encode_error,
    }))
}

pub fn approval_consume(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let value = p.get("value").unwrap_or(&Value::Null);
    let vobj = value
        .as_object()
        .ok_or_else(|| proc_err("native tool has no exact unused host approval"))?;
    let tools = p
        .get("tools")
        .and_then(Value::as_object)
        .ok_or_else(|| proc_err("native tool has no exact unused host approval"))?;
    let name = vobj
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreError::typed("KeyError", "name"))?;
    let tool = tools
        .get(name)
        .and_then(Value::as_object)
        .ok_or_else(|| CoreError::typed("KeyError", name))?;

    if tool.get("permission").and_then(Value::as_str) == Some("read") {
        if vobj.get("call_id").is_some_and(|v| !v.is_null()) {
            return Err(proc_err("read tool carries an unexpected approval"));
        }
        return Ok(json!({
            "valid": true,
            "pop_call_id": Value::Null,
            "new_bytes": u64_f(p, "pending_bytes", 0),
            "error": Value::Null,
        }));
    }

    let pending_bytes = u64_f(p, "pending_bytes", 0);
    let call_id = vobj.get("call_id").and_then(Value::as_str);
    let stored_proof = call_id.and_then(|cid| {
        p.get("pending")
            .and_then(Value::as_object)
            .and_then(|m| m.get(cid))
            .and_then(Value::as_str)
    });
    let new_bytes = match stored_proof {
        Some(pr) => pending_bytes.saturating_sub(pr.len() as u64),
        None => pending_bytes,
    };
    let expected = approval_proof(
        vobj.get("name").unwrap_or(&Value::Null),
        vobj.get("arguments").unwrap_or(&Value::Null),
        vobj.get("caller").unwrap_or(&Value::Null),
    );
    let valid = stored_proof.is_some_and(|pr| pr == expected);
    Ok(json!({
        "valid": valid,
        "pop_call_id": if stored_proof.is_some() { call_id.map(str::to_owned) } else { None },
        "new_bytes": new_bytes,
        "error": if valid { Value::Null } else { Value::String("native tool has no exact unused host approval".into()) },
    }))
}

// ── _ProgressControl ─────────────────────────────────────────────────

pub fn progress_step_begin(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let value = p.get("value").unwrap_or(&Value::Null);
    let protocol_version = str_f(p, "protocol_version");
    let owner = u64_f(p, "owner", 0);
    let task_id = str_f(p, "task_id");

    validate_round_identity(value, protocol_version, owner, task_id)?;
    validate_progress_request_frame(
        value,
        bool_f(p, "has_pending_round", false),
        bool_f(p, "settled_progress_ready", false),
        i64_f(p, "next_round", 0),
        p.get("settled_round").and_then(Value::as_i64),
        i64_f(p, "last_progress_round", -1),
    )?;

    let obj = value.as_object().unwrap();
    let round = obj.get("round").and_then(parse_exact_u64).unwrap_or(0);
    let tool_calls = obj.get("tool_calls").and_then(parse_exact_u64).unwrap_or(0);
    let request_id = obj
        .get("request_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let deadline = p.get("settled_deadline").and_then(parse_exact_u64);
    let now_ns = u64_f(p, "now_monotonic_ns", 0);
    let expired = deadline.is_some_and(|dl| now_ns >= dl);

    Ok(json!({
        "round": round,
        "tool_calls": tool_calls,
        "request_id": request_id,
        "expired": expired,
        "state_patch": {
            "last_round": round,
        },
        "default_observation": {
            "worldVersion": "",
            "evidenceIds": [],
            "resultEvidenceComplete": false,
            "verification": "",
            "nonretryableFailureSignatures": [],
        },
    }))
}

pub fn progress_step_finish(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let protocol_version = str_f(p, "protocol_version");
    let request_id = str_f(p, "request_id");
    let result = p.get("result").unwrap_or(&Value::Null);
    let signal_set = bool_f(p, "signal_set", false);
    let frame_bytes = u64_f(p, "frame_bytes", 0) as usize;

    let candidate = validate_progress_observation(result)?;
    let accepted = !signal_set;
    let reply_frame = json!({
        "version": protocol_version,
        "type": "progress_decision",
        "request_id": request_id,
        "accepted": accepted,
        "observation": candidate,
    });
    let reply_encoded = encode_bounded_frame(&reply_frame, frame_bytes)?;
    Ok(json!({
        "accepted": accepted,
        "observation": candidate,
        "reply_frame": reply_frame,
        "reply_encoded": reply_encoded,
    }))
}

// ── _CheckpointControl ───────────────────────────────────────────────

pub fn checkpoint_step_begin(p: &Map<String, Value>) -> Result<Value, CoreError> {
    if bool_f(p, "has_failure", false) {
        return Err(proc_err("native checkpoint authority previously failed"));
    }
    let value = p.get("value").unwrap_or(&Value::Null);
    let protocol_version = str_f(p, "protocol_version");
    let owner = u64_f(p, "owner", 0);
    let task_id = str_f(p, "task_id");
    let epoch = str_f(p, "epoch");
    let binding = str_f(p, "binding");

    validate_round_identity(value, protocol_version, owner, task_id)?;
    let vobj = value
        .as_object()
        .ok_or_else(|| proc_err("native checkpoint action invalid"))?;
    let action = vobj.get("action").and_then(Value::as_str).unwrap_or("");
    let state = vobj.get("state");
    let has_state = state.is_some_and(|s| !s.is_null());

    let mut frame_params = Map::new();
    frame_params.insert(
        "binding".into(),
        vobj.get("binding").cloned().unwrap_or(Value::Null),
    );
    frame_params.insert(
        "epoch".into(),
        vobj.get("epoch").cloned().unwrap_or(Value::Null),
    );
    frame_params.insert("expected_binding".into(), Value::String(binding.to_owned()));
    frame_params.insert("expected_epoch".into(), Value::String(epoch.to_owned()));
    frame_params.insert(
        "has_pending_round".into(),
        Value::Bool(bool_f(p, "has_pending_round", false)),
    );
    frame_params.insert("action".into(), Value::String(action.to_owned()));
    frame_params.insert(
        "round".into(),
        vobj.get("round").cloned().unwrap_or(Value::Null),
    );
    frame_params.insert("has_state".into(), Value::Bool(has_state));
    frame_params.insert("loaded".into(), Value::Bool(bool_f(p, "loaded", false)));
    frame_params.insert(
        "inflight".into(),
        p.get("inflight").cloned().unwrap_or(Value::Null),
    );
    frame_params.insert("next_round".into(), Value::from(u64_f(p, "next_round", 0)));
    frame_params.insert(
        "pending_tools".into(),
        Value::Bool(bool_f(p, "pending_tools", false)),
    );
    frame_params.insert(
        "pending_round".into(),
        p.get("pending_round").cloned().unwrap_or(Value::Null),
    );
    frame_params.insert(
        "settled_round".into(),
        p.get("settled_round").cloned().unwrap_or(Value::Null),
    );
    frame_params.insert(
        "settled_progress_ready".into(),
        Value::Bool(bool_f(p, "settled_progress_ready", false)),
    );
    frame_params.insert(
        "has_progress".into(),
        Value::Bool(bool_f(p, "has_progress", false)),
    );
    frame_params.insert(
        "progress_last_round".into(),
        Value::from(i64_f(p, "progress_last_round", -1)),
    );
    let recovery_digest = opt_str_f(p, "recovery_digest");
    frame_params.insert(
        "has_recovery_digest".into(),
        Value::Bool(recovery_digest.is_some()),
    );
    frame_params.insert(
        "deadline_monotonic_ns".into(),
        vobj.get("deadline_monotonic_ns")
            .cloned()
            .unwrap_or(Value::Null),
    );
    validate_checkpoint_frame(&frame_params)?;

    let number = vobj.get("round").and_then(parse_exact_u64).unwrap_or(0);
    let mut state_patch = Map::new();
    match action {
        "load" => {
            state_patch.insert("loaded".into(), Value::Bool(true));
        }
        "pending" => {
            let st = state.unwrap_or(&Value::Null);
            validate_checkpoint_state_identity(st, owner, task_id, epoch, binding)?;
            let st_obj = st.as_object().unwrap();
            if st_obj.get("next_round").and_then(parse_exact_u64) != Some(number + 1)
                || st_obj.get("tools_pending") != Some(&Value::Bool(true))
            {
                return Err(proc_err("native pending checkpoint round differs"));
            }
        }
        "reconcile" => {
            let st = state.unwrap_or(&Value::Null);
            validate_checkpoint_state_identity(st, owner, task_id, epoch, binding)?;
            if Some(checkpoint_state_digest(st).as_str()) != recovery_digest {
                return Err(proc_err(
                    "native tool reconciliation changed its restored state",
                ));
            }
        }
        "complete" => {
            let st = state.unwrap_or(&Value::Null);
            validate_checkpoint_state_identity(st, owner, task_id, epoch, binding)?;
            let st_obj = st.as_object().unwrap();
            if st_obj.get("next_round").and_then(parse_exact_u64) != Some(number + 1)
                || st_obj.contains_key("tools_pending")
            {
                return Err(proc_err("native checkpoint completion round differs"));
            }
        }
        _ => {}
    }

    let deadline = vobj.get("deadline_monotonic_ns").and_then(parse_exact_u64);
    let now_ns = u64_f(p, "now_monotonic_ns", 0);
    let expired = deadline.is_some_and(|dl| now_ns >= dl);

    Ok(json!({
        "action": action,
        "round": number,
        "deadline": deadline,
        "expired": expired,
        "state_patch": state_patch,
    }))
}

pub fn checkpoint_validate_capture(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let stage = str_f(p, "stage");
    let task_id = str_f(p, "task_id");
    let protocol_version = str_f(p, "protocol_version");
    let frame_bytes = u64_f(p, "frame_bytes", 0) as usize;
    let actor_usage = bool_f(p, "actor_usage", false);
    let tree_usage = bool_f(p, "tree_usage", false);
    let priced = bool_f(p, "priced", false);

    let probe_encode = |state_obj: &Map<String, Value>| -> Result<(), CoreError> {
        let probe = json!({
            "version": protocol_version,
            "type": "checkpoint_decision",
            "request_id": format!("{task_id}-checkpoint-load-0"),
            "accepted": true,
            "disposition": "continue",
            "state": Value::Object(state_obj.clone()),
        });
        encode_bounded_frame(&probe, frame_bytes)?;
        Ok(())
    };

    match stage {
        "pre" => {
            let st = p
                .get("state")
                .and_then(Value::as_object)
                .ok_or_else(|| proc_err("native completion requires checkpoint state"))?;
            if st.contains_key("shared_model_account") || st.contains_key("model_account") {
                return Err(proc_err(
                    "native completion cannot invent shared account state",
                ));
            }
            Ok(Value::Bool(true))
        }
        "account" => {
            let st = p
                .get("state")
                .and_then(Value::as_object)
                .ok_or_else(|| proc_err("native completion requires checkpoint state"))?;
            let captured = p.get("captured").unwrap_or(&Value::Null);
            validate_checkpoint_account_identity(captured, actor_usage, task_id)?;
            if captured
                .as_object()
                .is_some_and(|o| o.contains_key("root_tokens"))
                && !tree_usage
            {
                return Err(proc_err(
                    "tree checkpoint requires explicit tree usage admission",
                ));
            }
            let mut merged = st.clone();
            merged.insert("shared_model_account".into(), captured.clone());
            if priced {
                if st.contains_key("host_fee_projection") {
                    return Err(proc_err("native completion cannot invent fee state"));
                }
            } else {
                probe_encode(&merged)?;
            }
            Ok(json!({ "state": Value::Object(merged) }))
        }
        "fees" => {
            let fees = p
                .get("fees")
                .and_then(Value::as_object)
                .ok_or_else(|| proc_err("native fee capture must return a mapping"))?;
            if fees.get("child_rounds").is_some_and(is_py_truthy) && !tree_usage {
                return Err(proc_err(
                    "child fee checkpoint requires tree usage admission",
                ));
            }
            let st = p
                .get("state")
                .and_then(Value::as_object)
                .ok_or_else(|| proc_err("native fee checkpoint requires state"))?;
            let mut merged = st.clone();
            merged.insert("host_fee_projection".into(), Value::Object(fees.clone()));
            probe_encode(&merged)?;
            Ok(json!({ "state": Value::Object(merged) }))
        }
        _ => Err(proc_err("native checkpoint capture stage invalid")),
    }
}

pub fn checkpoint_validate_load(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let result = p.get("result").unwrap_or(&Value::Null);
    if result.is_null() {
        return Ok(Value::Bool(true));
    }
    let owner = u64_f(p, "owner", 0);
    let task_id = str_f(p, "task_id");
    let epoch = str_f(p, "epoch");
    let binding = str_f(p, "binding");
    let pending_tools = bool_f(p, "pending_tools", false);
    let has_model = bool_f(p, "has_model", false);
    let actor_usage = bool_f(p, "actor_usage", false);
    let tree_usage = bool_f(p, "tree_usage", false);

    validate_checkpoint_state_identity(result, owner, task_id, epoch, binding)?;
    let obj = result.as_object().unwrap();
    if let Some(tp) = obj.get("tools_pending") {
        if *tp != Value::Bool(true) || !pending_tools {
            return Err(proc_err(
                "native pending recovery requires explicit reconciliation policy",
            ));
        }
    }
    if has_model {
        let acct = obj.get("shared_model_account").unwrap_or(&Value::Null);
        validate_checkpoint_account_identity(acct, actor_usage, task_id)?;
        let has_root_tokens = acct
            .as_object()
            .is_some_and(|o| o.contains_key("root_tokens"));
        let has_child_rounds = obj
            .get("host_fee_projection")
            .and_then(Value::as_object)
            .and_then(|o| o.get("child_rounds"))
            .is_some_and(is_py_truthy);
        if (has_root_tokens || has_child_rounds) && !tree_usage {
            return Err(proc_err(
                "tree checkpoint restore requires explicit tree usage admission",
            ));
        }
    }
    Ok(Value::Bool(true))
}

pub fn checkpoint_step_finish(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let action = str_f(p, "action");
    let number = u64_f(p, "number", 0);
    let request_id = str_f(p, "request_id");
    let protocol_version = str_f(p, "protocol_version");
    let owner = u64_f(p, "owner", 0);
    let task_id = str_f(p, "task_id");
    let epoch = str_f(p, "epoch");
    let binding = str_f(p, "binding");
    let state = p.get("state");
    let result = p.get("result").unwrap_or(&Value::Null);
    let recovery_digest = opt_str_f(p, "recovery_digest");
    let deadline = p.get("deadline").and_then(parse_exact_u64);
    let signal_set = bool_f(p, "signal_set", false);
    let frame_bytes = u64_f(p, "frame_bytes", 0) as usize;

    let mut ckpt_patch = Map::new();
    let mut rounds_patch = Map::new();
    let mut disposition = "continue".to_owned();
    let mut loaded: Option<Value> = None;
    let mut observations: Option<Value> = None;

    match action {
        "load" => {
            if !result.is_null() {
                validate_checkpoint_state_identity(result, owner, task_id, epoch, binding)?;
                let obj = result.as_object().unwrap();
                let next_r = obj.get("next_round").and_then(parse_exact_u64).unwrap_or(0);
                rounds_patch.insert("next_round".into(), Value::from(next_r));
                if obj.get("tools_pending") == Some(&Value::Bool(true)) {
                    let pending_r = next_r.saturating_sub(1);
                    ckpt_patch.insert("inflight".into(), Value::from(pending_r));
                    ckpt_patch.insert("pending_round".into(), Value::from(pending_r));
                    ckpt_patch.insert(
                        "recovery_digest".into(),
                        Value::String(checkpoint_state_digest(result)),
                    );
                    rounds_patch.insert("settled_round".into(), Value::from(pending_r));
                    rounds_patch.insert("settled_progress_ready".into(), Value::Bool(false));
                    rounds_patch.insert(
                        "settled_deadline".into(),
                        deadline.map(Value::from).unwrap_or(Value::Null),
                    );
                }
                loaded = Some(result.clone());
            }
        }
        "begin" => {
            if !result.is_null() {
                return Err(CoreError::type_err(
                    "native checkpoint begin must return None",
                ));
            }
            ckpt_patch.insert("inflight".into(), Value::from(number));
        }
        "pending" => {
            if !result.is_null() {
                return Err(CoreError::type_err(
                    "native pending checkpoint must return None",
                ));
            }
            ckpt_patch.insert("pending_round".into(), Value::from(number));
        }
        "reconcile" => {
            let Some(st) = state.filter(|s| !s.is_null()) else {
                return Err(proc_err("native tool reconciliation requires state"));
            };
            if Some(checkpoint_state_digest(st).as_str()) != recovery_digest {
                return Err(proc_err("native reconciler changed its restored state"));
            }
            let obs = reconciled_tool_observations(st, result)?;
            observations = Some(obs);
            ckpt_patch.insert("recovery_digest".into(), Value::Null);
            rounds_patch.insert("settled_progress_ready".into(), Value::Bool(true));
        }
        _ => {
            let Some(d) = result
                .as_str()
                .filter(|s| matches!(*s, "continue" | "suspend"))
            else {
                return Err(CoreError::type_err("native checkpoint disposition invalid"));
            };
            disposition = d.to_owned();
            ckpt_patch.insert("inflight".into(), Value::Null);
            ckpt_patch.insert("pending_round".into(), Value::Null);
        }
    }

    let accepted = !signal_set;
    let mut reply_map = Map::new();
    reply_map.insert("version".into(), Value::String(protocol_version.to_owned()));
    reply_map.insert("type".into(), Value::String("checkpoint_decision".into()));
    reply_map.insert("request_id".into(), Value::String(request_id.to_owned()));
    reply_map.insert("accepted".into(), Value::Bool(accepted));
    reply_map.insert("disposition".into(), Value::String(disposition.clone()));
    if let Some(ref l) = loaded {
        reply_map.insert("state".into(), l.clone());
    }
    if let Some(ref obs) = observations {
        reply_map.insert("tool_observations".into(), obs.clone());
    }
    let reply_frame = Value::Object(reply_map);
    match encode_bounded_frame(&reply_frame, frame_bytes) {
        Ok(encoded) => {
            if action == "complete" && accepted {
                ckpt_patch.insert("suspended".into(), Value::Bool(disposition == "suspend"));
            }
            Ok(json!({
                "ok": true,
                "ckpt_patch": ckpt_patch,
                "rounds_patch": rounds_patch,
                "accepted": accepted,
                "disposition": disposition,
                "loaded": loaded,
                "observations": observations,
                "reply_frame": reply_frame,
                "reply_encoded": encoded,
            }))
        }
        Err(e) => Ok(json!({
            "ok": false,
            "error_type": e.error_type,
            "error": e.message,
            "ckpt_patch": ckpt_patch,
            "rounds_patch": rounds_patch,
        })),
    }
}

// ── _RoundControl ────────────────────────────────────────────────────

pub fn round_step_begin(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let value = p.get("value").unwrap_or(&Value::Null);
    let protocol_version = str_f(p, "protocol_version");
    let owner = u64_f(p, "owner", 0);
    let task_id = str_f(p, "task_id");

    validate_round_identity(value, protocol_version, owner, task_id)?;
    let frame_type = value
        .as_object()
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");

    match frame_type {
        "checkpoint_request" => {
            if !bool_f(p, "has_checkpoint", false) {
                return Err(proc_err("native checkpoint policy missing"));
            }
            Ok(json!({ "route": "checkpoint", "state_patch": {} }))
        }
        "progress_request" => {
            if !bool_f(p, "has_progress", false) {
                return Err(proc_err("native progress policy missing"));
            }
            Ok(json!({ "route": "progress", "state_patch": {} }))
        }
        "round_request" => {
            let next_round = u64_f(p, "next_round", 0);
            validate_round_request_frame(
                value,
                bool_f(p, "has_pending", false),
                next_round,
                bool_f(p, "prepare_history", false),
            )?;
            Ok(json!({
                "route": "round_request",
                "state_patch": {
                    "next_round": next_round + 1,
                },
            }))
        }
        _ => Ok(json!({ "route": "round_settled", "state_patch": {} })),
    }
}

pub fn round_validate_prep(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let protocol_version = str_f(p, "protocol_version");
    let request_id = str_f(p, "request_id");
    let prepare_tools = bool_f(p, "prepare_tools", false);
    let is_round_preparation = bool_f(p, "is_round_preparation", false);
    let preparation_bytes = u64_f(p, "preparation_bytes", 0) as usize;
    let prepared_messages = p.get("prepared_messages").unwrap_or(&Value::Null);
    let prepared_tools = p.get("prepared_tools");

    if prepare_tools {
        let tools_ok = is_round_preparation
            && prepared_tools
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().all(Value::is_object));
        if !tools_ok {
            return Err(CoreError::type_err(
                "native tool preparation must return canonical history and tools",
            ));
        }
    }
    let msgs = prepared_messages
        .as_array()
        .filter(|arr| arr.iter().all(Value::is_object))
        .ok_or_else(|| CoreError::type_err("native preparation must return canonical messages"))?;

    let mut frame = Map::new();
    frame.insert("version".into(), Value::String(protocol_version.to_owned()));
    frame.insert("type".into(), Value::String("round_decision".into()));
    frame.insert("request_id".into(), Value::String(request_id.to_owned()));
    frame.insert("approved".into(), Value::Bool(true));
    frame.insert("messages".into(), prepared_messages.clone());
    if prepare_tools {
        frame.insert(
            "wire_tools".into(),
            prepared_tools.cloned().unwrap_or(Value::Null),
        );
    }
    let encoded = encode_bounded_frame(&Value::Object(frame), preparation_bytes)?;
    Ok(json!({
        "history_messages": msgs.len(),
        "encoded": encoded,
    }))
}

pub fn round_finish_reserve(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let approved_val = p.get("approved").unwrap_or(&Value::Null);
    let Some(approved) = approved_val.as_bool() else {
        return Ok(json!({
            "ok": false,
            "error_class": "NativeRoundError",
            "error": "native round admission must return bool",
        }));
    };
    let protocol_version = str_f(p, "protocol_version");
    let request_id = str_f(p, "request_id");
    let prepare_history = bool_f(p, "prepare_history", false);
    let prepare_tools = bool_f(p, "prepare_tools", false);

    let mut state_patch = Map::new();
    if approved {
        state_patch.insert("attempted".into(), Value::Bool(false));
    }
    let mut reply = Map::new();
    reply.insert("version".into(), Value::String(protocol_version.to_owned()));
    reply.insert("type".into(), Value::String("round_decision".into()));
    reply.insert("request_id".into(), Value::String(request_id.to_owned()));
    reply.insert("approved".into(), Value::Bool(approved));
    if prepare_history && approved {
        if let Some(msgs) = p.get("prepared") {
            reply.insert("messages".into(), msgs.clone());
        }
    }
    if prepare_tools && approved {
        if let Some(tools) = p.get("prepared_tools") {
            reply.insert("wire_tools".into(), tools.clone());
        }
    }
    let reply_frame = Value::Object(reply);
    let reply_encoded = p
        .get("frame_bytes")
        .and_then(Value::as_u64)
        .map(|limit| encode_bounded_frame(&reply_frame, limit as usize))
        .transpose()?;

    Ok(json!({
        "ok": true,
        "approved": approved,
        "set_pending": approved,
        "state_patch": state_patch,
        "reply_frame": reply_frame,
        "reply_encoded": reply_encoded,
    }))
}

pub fn round_settlement_begin(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let value = p.get("value").unwrap_or(&Value::Null);
    validate_round_settlement_frame(
        value,
        opt_str_f(p, "pending_request_id"),
        p.get("pending_round").and_then(Value::as_u64),
    )?;
    let kind = value
        .as_object()
        .and_then(|o| o.get("evidence"))
        .and_then(Value::as_object)
        .and_then(|e| e.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let need_tool_order = bool_f(p, "concurrent_tools", false) && kind == "returned";
    Ok(json!({
        "need_tool_order": need_tool_order,
        "state_patch": {
            "attempted": true,
        },
    }))
}

pub fn round_settlement_finish(p: &Map<String, Value>) -> Result<Value, CoreError> {
    if !bool_f(p, "result_is_none", false) {
        return Err(CoreError::type_err(
            "native settlement callback must return None",
        ));
    }
    let need_tool_order = bool_f(p, "need_tool_order", false);
    let tool_order_plan = p.get("tool_order_plan").filter(|v| !v.is_null());
    if need_tool_order && tool_order_plan.is_none() {
        return Err(CoreError::type_err(
            "concurrent native dispatch requires the settled call order",
        ));
    }
    let protocol_version = str_f(p, "protocol_version");
    let request_id = str_f(p, "request_id");
    let pending_round = u64_f(p, "pending_round", 0);
    let pending_deadline = p.get("pending_deadline").cloned().unwrap_or(Value::Null);
    let evidence = p.get("evidence").and_then(Value::as_object);
    let settled_progress_ready = evidence.is_some_and(|e| {
        e.get("kind").and_then(Value::as_str) == Some("returned")
            && e.get("provider_state").and_then(Value::as_str) == Some("provider_finished")
    });

    let mut ack = Map::new();
    ack.insert("version".into(), Value::String(protocol_version.to_owned()));
    ack.insert("type".into(), Value::String("round_ack".into()));
    ack.insert("request_id".into(), Value::String(request_id.to_owned()));
    ack.insert("accepted".into(), Value::Bool(true));
    if let Some(plan) = tool_order_plan {
        ack.insert("tool_order".into(), plan.clone());
    }
    let ack_frame = Value::Object(ack);
    let ack_encoded = p
        .get("frame_bytes")
        .and_then(Value::as_u64)
        .map(|limit| encode_bounded_frame(&ack_frame, limit as usize))
        .transpose()?;

    Ok(json!({
        "ack_frame": ack_frame,
        "ack_encoded": ack_encoded,
        "state_patch": {
            "settled_progress_ready": settled_progress_ready,
            "settled_round": pending_round,
            "settled_deadline": pending_deadline,
        },
    }))
}

// ── _TextControl ─────────────────────────────────────────────────────

pub fn text_step(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let phase = str_f(p, "phase");
    match phase {
        "begin" => {
            let value = p.get("value").unwrap_or(&Value::Null);
            let (seq, bytes) = validate_text_delta_frame(
                value,
                str_f(p, "protocol_version"),
                u64_f(p, "owner", 0),
                str_f(p, "task_id"),
                u64_f(p, "last_sequence", 0),
                u64_f(p, "accumulated_bytes", 0),
                p.get("byte_limit").and_then(Value::as_u64),
            )?;
            let failed = bool_f(p, "failed", false);
            Ok(json!({
                "sequence": seq,
                "should_invoke": !failed,
                "state_patch": {
                    "bytes": bytes,
                    "sequence": seq,
                },
            }))
        }
        "finish" => {
            let protocol_version = str_f(p, "protocol_version");
            let request_id = p.get("request_id").cloned().unwrap_or(Value::Null);
            let had_exception = bool_f(p, "had_exception", false);
            let result_is_none = bool_f(p, "result_is_none", true);
            let already_failed = bool_f(p, "failed", false);
            let frame_bytes = u64_f(p, "frame_bytes", 0) as usize;

            let mut invalid_result_error: Option<&'static str> = None;
            let mut new_failed = already_failed || had_exception;
            if !already_failed && !had_exception && !result_is_none {
                invalid_result_error = Some("native text callback must return None");
                new_failed = true;
            }
            let mut state_patch = Map::new();
            if new_failed {
                state_patch.insert("failed".into(), Value::Bool(true));
            }
            let ack_frame = json!({
                "version": protocol_version,
                "type": "text_ack",
                "request_id": request_id,
                "accepted": !new_failed,
            });
            let (ack_encoded, encode_error) = if frame_bytes > 0 {
                match encode_bounded_frame(&ack_frame, frame_bytes) {
                    Ok(s) => (Some(s), None),
                    Err(e) => (None, Some(e.message)),
                }
            } else {
                (None, None)
            };
            Ok(json!({
                "new_failed": new_failed,
                "invalid_result_error": invalid_result_error,
                "state_patch": state_patch,
                "ack_frame": ack_frame,
                "ack_encoded": ack_encoded,
                "encode_error": encode_error,
            }))
        }
        _ => Err(proc_err("native text step phase invalid")),
    }
}

// ── _TerminalControl ─────────────────────────────────────────────────

pub fn terminal_step_begin(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let value = p.get("value").unwrap_or(&Value::Null);
    let vobj = value
        .as_object()
        .ok_or_else(|| persist_err("native persistence identity/order differs"))?;
    let protocol_version = str_f(p, "protocol_version");
    let owner = u64_f(p, "owner", 0);
    let task_id = str_f(p, "task_id");
    let operation = str_f(p, "operation");
    let ordinal = u64_f(p, "ordinal", 0);
    let limit = u64_f(p, "limit", 0);
    let accepted = bool_f(p, "accepted", false);

    let mut frame_check = Map::new();
    for k in [
        "version",
        "owner_user_id",
        "task_id",
        "request_id",
        "attempt",
        "type",
    ] {
        frame_check.insert(k.into(), vobj.get(k).cloned().unwrap_or(Value::Null));
    }
    frame_check.insert(
        "event".into(),
        if vobj.get("event").is_some_and(Value::is_object) {
            Value::Object(Map::new())
        } else {
            vobj.get("event").cloned().unwrap_or(Value::Null)
        },
    );
    frame_check.insert(
        "receipt".into(),
        if vobj.get("receipt").is_some_and(Value::is_object) {
            Value::Object(Map::new())
        } else {
            vobj.get("receipt").cloned().unwrap_or(Value::Null)
        },
    );
    let mut vt_params = Map::new();
    vt_params.insert("frame".into(), Value::Object(frame_check));
    vt_params.insert(
        "protocol_version".into(),
        Value::String(protocol_version.to_owned()),
    );
    vt_params.insert("owner".into(), Value::from(owner));
    vt_params.insert("task_id".into(), Value::String(task_id.to_owned()));
    vt_params.insert("operation".into(), Value::String(operation.to_owned()));
    vt_params.insert("ordinal".into(), Value::from(ordinal));
    vt_params.insert("limit".into(), Value::from(limit));
    vt_params.insert("accepted".into(), Value::Bool(accepted));
    validate_terminal_frame(&vt_params)?;

    let retry_reference = bool_f(p, "retry_reference", false);
    let retry_ready = bool_f(p, "retry_ready", false);
    let has_frozen = bool_f(p, "has_frozen", false);
    let frozen_status = opt_str_f(p, "frozen_status");
    let has_checkpoint = bool_f(p, "has_checkpoint", false);
    let checkpoint_suspended = bool_f(p, "checkpoint_suspended", false);
    let usage_summary = bool_f(p, "usage_summary", false);
    let frame_bytes = u64_f(p, "frame_bytes", 0) as usize;

    let mut state_patch = Map::new();
    state_patch.insert("retry_ready".into(), Value::Bool(false));
    state_patch.insert("ordinal".into(), Value::from(ordinal + 1));

    if vobj.get("type").and_then(Value::as_str) == Some("terminal_retry") {
        if !retry_reference
            || !retry_ready
            || !has_frozen
            || !validate_terminal_retry_schema(value)
            || vobj.get("status").and_then(Value::as_str) != frozen_status
        {
            return Err(persist_err("native terminal retry reference differs"));
        }
        validate_checkpoint_disposition(
            has_checkpoint,
            checkpoint_suspended,
            p.get("frozen_suspended"),
            frozen_status,
        )?;
        return Ok(json!({
            "use_frozen": true,
            "state_patch": state_patch,
        }));
    }

    if retry_reference && ordinal > 0 {
        return Err(persist_err("selected terminal retry reference missing"));
    }
    let suspended = vobj.get("checkpoint_suspended");
    let event_val = vobj.get("event").unwrap_or(&Value::Null);
    let event_status = event_val
        .as_object()
        .and_then(|e| e.get("status"))
        .and_then(Value::as_str);
    validate_checkpoint_disposition(
        has_checkpoint,
        checkpoint_suspended,
        suspended,
        event_status,
    )?;

    let summary = vobj.get("usage_summary");
    let expected_summary = usage_summary && event_status == Some("done");
    if (expected_summary && !summary.is_some_and(Value::is_object))
        || (!expected_summary && vobj.contains_key("usage_summary"))
    {
        return Err(persist_err(
            "native terminal usage projection selection differs",
        ));
    }
    if expected_summary {
        validate_usage_summary(summary.unwrap())
            .map_err(|_| persist_err("native terminal usage projection invalid"))?;
    }
    let summary_str = if expected_summary {
        Some(encode_bounded_frame(summary.unwrap(), frame_bytes)?)
    } else {
        None
    };
    let event_str = encode_bounded_frame(event_val, frame_bytes)?;
    let receipt_str =
        encode_bounded_frame(vobj.get("receipt").unwrap_or(&Value::Null), frame_bytes)?;

    if has_frozen {
        let same = opt_str_f(p, "frozen_event_str") == Some(event_str.as_str())
            && opt_str_f(p, "frozen_receipt_str") == Some(receipt_str.as_str())
            && p.get("frozen_suspended").unwrap_or(&Value::Null)
                == suspended.unwrap_or(&Value::Null)
            && opt_str_f(p, "frozen_summary_str") == summary_str.as_deref();
        if !same {
            return Err(persist_err(
                "native persistence retry changed frozen candidate",
            ));
        }
    }

    state_patch.insert(
        "frozen_status".into(),
        event_val
            .as_object()
            .and_then(|e| e.get("status"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    Ok(json!({
        "use_frozen": false,
        "event_str": event_str,
        "receipt_str": receipt_str,
        "suspended": suspended.cloned().unwrap_or(Value::Null),
        "summary_str": summary_str,
        "state_patch": state_patch,
    }))
}

pub fn terminal_step_finish(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let protocol_version = str_f(p, "protocol_version");
    let operation = str_f(p, "operation");
    let ordinal = u64_f(p, "ordinal", 0);
    let limit = u64_f(p, "limit", 0);
    let had_exception = bool_f(p, "had_exception", false);
    let frame_bytes = u64_f(p, "frame_bytes", 0) as usize;
    let raw_decision = p.get("decision").unwrap_or(&Value::Null);

    let mut decision_error_type: Option<&'static str> = None;
    let mut decision_error_msg: Option<&'static str> = None;
    let decision_str = raw_decision.as_str().unwrap_or("");

    if !had_exception {
        if !matches!(
            raw_decision.as_str(),
            Some("accepted" | "retry" | "rejected")
        ) {
            decision_error_type = Some("TypeError");
            decision_error_msg = Some("native persistence requires accepted/retry/rejected");
        } else if decision_str == "retry" && ordinal >= limit {
            decision_error_type = Some("NativePersistenceError");
            decision_error_msg = Some("native persistence retry bound exhausted");
        }
    }

    let effective_failure = had_exception || decision_error_msg.is_some();
    let ack_accepted = !effective_failure && decision_str == "accepted";
    let ack_retry = !effective_failure && decision_str == "retry";
    let rejected = !effective_failure && decision_str == "rejected";

    let ack_frame = json!({
        "version": protocol_version,
        "type": "terminal_ack",
        "request_id": operation,
        "attempt": ordinal,
        "accepted": ack_accepted,
        "retry": ack_retry,
    });
    let ack_encoded = encode_bounded_frame(&ack_frame, frame_bytes)?;

    Ok(json!({
        "ack_frame": ack_frame,
        "ack_encoded": ack_encoded,
        "decision_error_type": decision_error_type,
        "decision_error": decision_error_msg,
        "rejected": rejected,
        "state_patch": {
            "accepted": ack_accepted,
            "retry_ready": ack_retry,
        },
    }))
}

pub fn terminal_resolve_reference(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let frame = p.get("frame").unwrap_or(&Value::Null);
    let completion_reference = bool_f(p, "completion_reference", false);
    let accepted = bool_f(p, "accepted", false);
    let frozen_event_str = opt_str_f(p, "frozen_event_str");
    let protocol_version = str_f(p, "protocol_version");
    let owner = u64_f(p, "owner", 0);
    let task_id = str_f(p, "task_id");
    let operation = str_f(p, "operation");
    let ordinal = u64_f(p, "ordinal", 0);

    let fobj = frame.as_object();
    let valid_auth = completion_reference
        && accepted
        && frozen_event_str.is_some()
        && validate_terminal_committed_schema(frame)
        && fobj.is_some_and(|f| {
            f.get("version").and_then(Value::as_str) == Some(protocol_version)
                && f.get("owner_user_id").and_then(parse_exact_u64) == Some(owner)
                && f.get("task_id").and_then(Value::as_str) == Some(task_id)
                && f.get("request_id").and_then(Value::as_str) == Some(operation)
                && f.get("attempt").and_then(parse_exact_u64) == Some(ordinal)
        });
    if !valid_auth {
        return Err(persist_err("native terminal reference authority differs"));
    }

    let event: Value = serde_json::from_str(frozen_event_str.unwrap())
        .map_err(|_| persist_err("native terminal reference outcome differs"))?;
    let frame_status = fobj.unwrap().get("status").and_then(Value::as_str);
    let ev_obj = event.as_object();
    if frame_status != ev_obj.and_then(|e| e.get("status")).and_then(Value::as_str)
        || ev_obj.and_then(|e| e.get("type")).and_then(Value::as_str) != frame_status
    {
        return Err(persist_err("native terminal reference outcome differs"));
    }
    Ok(event)
}

pub fn terminal_confirm(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let accepted = bool_f(p, "accepted", false);
    let frozen_event_str = opt_str_f(p, "frozen_event_str");
    if !accepted || frozen_event_str.is_none() {
        return Err(persist_err(
            "native terminal preceded or differs from persisted candidate",
        ));
    }
    let event = p.get("event").unwrap_or(&Value::Null);
    let frame_bytes = u64_f(p, "frame_bytes", 0) as usize;
    let encoded = encode_bounded_frame(event, frame_bytes)?;
    if Some(encoded.as_str()) != frozen_event_str {
        return Err(persist_err(
            "native terminal preceded or differs from persisted candidate",
        ));
    }
    Ok(Value::Bool(true))
}

// ── NativeProcessClient frame dispatch & shutdown ────────────────────

pub fn client_classify_frame(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let value = p.get("value").unwrap_or(&Value::Null);
    let closing = bool_f(p, "closing", false);
    let has_model = bool_f(p, "has_model", false);
    let model_has_pending = bool_f(p, "model_has_pending", false);
    let model_has_failure = bool_f(p, "model_has_failure", false);
    let has_terminal = bool_f(p, "has_terminal", false);
    let terminal_completion_reference = bool_f(p, "terminal_completion_reference", false);
    let has_approvals = bool_f(p, "has_approvals", false);
    let has_text = bool_f(p, "has_text", false);
    let has_rounds = bool_f(p, "has_rounds", false);
    let rounds_has_pending = bool_f(p, "rounds_has_pending", false);

    if closing {
        let Some(obj) = value.as_object() else {
            return Ok(json!({ "action": "ignore" }));
        };
        let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
        let action = match ty {
            "model_request" => {
                if !has_model {
                    return Err(proc_err("missing model policy during close"));
                }
                "model"
            }
            "approval_request" => {
                if !has_approvals {
                    return Err(proc_err("missing approval policy during close"));
                }
                "approval"
            }
            "text_delta" => {
                if !has_text {
                    return Err(proc_err("missing text consumer during close"));
                }
                "text"
            }
            "round_request" | "round_settled" | "progress_request" | "checkpoint_request" => {
                if !has_rounds {
                    return Err(proc_err("missing round policy during close"));
                }
                "round"
            }
            "terminal_request" | "terminal_retry" => {
                if !has_terminal {
                    return Err(persist_err("missing persistence policy during close"));
                }
                "terminal"
            }
            "terminal_committed" => {
                if !has_terminal {
                    return Err(persist_err(
                        "missing terminal reference policy during close",
                    ));
                }
                "terminal_committed"
            }
            _ => "ignore",
        };
        return Ok(json!({ "action": action }));
    }

    let obj = value
        .as_object()
        .ok_or_else(|| proc_err("native output must be an object"))?;
    let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
    let settle_tools = ty != "tool_request";

    match ty {
        "tool_request" => Ok(json!({ "action": "tool", "settle_tools": false })),
        "model_request" => {
            if !has_model {
                return Err(proc_err("native model policy was not supplied"));
            }
            Ok(json!({ "action": "model", "settle_tools": settle_tools }))
        }
        "terminal_request" | "terminal_retry" => Ok(json!({
            "action": "terminal",
            "settle_tools": settle_tools,
            "model_preceded_error": has_model && model_has_pending && !model_has_failure,
            "need_model_abandon": has_model && model_has_pending && model_has_failure,
            "missing_terminal": !has_terminal,
        })),
        "approval_request" => {
            if !has_approvals {
                return Err(proc_err("native approval policy was not supplied"));
            }
            Ok(json!({ "action": "approval", "settle_tools": settle_tools }))
        }
        "text_delta" => {
            if !has_text {
                return Err(proc_err("native text consumer was not supplied"));
            }
            Ok(json!({ "action": "text", "settle_tools": settle_tools }))
        }
        "round_request" | "round_settled" | "progress_request" | "checkpoint_request" => {
            if !has_rounds {
                return Err(proc_err("native round policy was not supplied"));
            }
            Ok(json!({ "action": "round", "settle_tools": settle_tools }))
        }
        _ => {
            if has_model && model_has_pending && !model_has_failure {
                return Err(proc_err("native terminal preceded model settlement"));
            }
            if has_model && model_has_failure {
                return Ok(json!({
                    "action": "raise_model_failure",
                    "settle_tools": settle_tools,
                }));
            }
            if has_rounds && rounds_has_pending {
                return Err(proc_err("native terminal preceded round settlement"));
            }
            if ty == "terminal_committed" {
                if !has_terminal {
                    return Err(persist_err("native terminal reference requires a policy"));
                }
                return Ok(json!({
                    "action": "terminal_committed",
                    "settle_tools": settle_tools,
                }));
            }
            if has_terminal && terminal_completion_reference {
                return Err(persist_err("selected native terminal reference missing"));
            }
            Ok(json!({
                "action": "terminal_event",
                "settle_tools": settle_tools,
            }))
        }
    }
}

pub fn client_validate_terminal_exit(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let phase = str_f(p, "phase");
    match phase {
        "pre_wait" => {
            let value = p.get("value").unwrap_or(&Value::Null);
            let obj = value
                .as_object()
                .ok_or_else(|| proc_err("native terminal event is invalid"))?;
            let status = obj.get("status").and_then(Value::as_str);
            let ty = obj.get("type").and_then(Value::as_str);
            if !matches!(status, Some("done" | "error" | "aborted")) || ty != status {
                return Err(proc_err("native terminal event is invalid"));
            }
            Ok(json!({ "status": status.unwrap() }))
        }
        "post_wait" => {
            let status = str_f(p, "status");
            let exit_code = p.get("exit_code").and_then(Value::as_i64);
            let ok_status = matches!(status, "done" | "aborted");
            if (exit_code == Some(0)) != ok_status {
                return Err(proc_err("native terminal and process exit differ"));
            }
            if bool_f(p, "has_checkpoint_failure", false) {
                return Ok(json!({
                    "ok": false,
                    "raise_class": "NativeRoundError",
                    "source": "checkpoint",
                    "message": "native checkpoint policy failed",
                }));
            }
            if bool_f(p, "has_progress_failure", false) {
                return Ok(json!({
                    "ok": false,
                    "raise_class": "NativeRoundError",
                    "source": "progress",
                    "message": "native progress observation callback failed",
                }));
            }
            if bool_f(p, "has_preparation_failure", false) {
                return Ok(json!({
                    "ok": false,
                    "raise_class": "NativeRoundError",
                    "source": "preparation",
                    "message": "native round preparation callback failed",
                }));
            }
            if bool_f(p, "has_tool_failure", false) {
                return Ok(json!({
                    "ok": false,
                    "raise_class": "NativeToolError",
                    "source": "tool",
                    "message": "native host tool callback failed",
                }));
            }
            Ok(json!({ "ok": true }))
        }
        _ => Err(proc_err("native terminal exit validation phase invalid")),
    }
}

pub fn client_shutdown_plan(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let has_rounds = bool_f(p, "has_rounds", false);
    let has_terminal = bool_f(p, "has_terminal", false);
    let has_text = bool_f(p, "has_text", false);
    let has_approvals = bool_f(p, "has_approvals", false);
    let has_model = bool_f(p, "has_model", false);
    let frame_bytes = u64_f(p, "frame_bytes", 0);
    let text_limit = p.get("text_limit").and_then(Value::as_u64);

    let line_mode = has_rounds || has_terminal || has_text || has_approvals || has_model;
    let parse_frames = has_rounds || has_terminal || has_text || has_approvals || has_model;
    let close_bytes = if has_text {
        text_limit.map(|tl| frame_bytes.saturating_mul(1u64.saturating_add(tl)))
    } else {
        Some(frame_bytes)
    };

    let process_running = bool_f(p, "process_running", false);
    let has_stdin = bool_f(p, "has_stdin", false);
    let any_failed = bool_f(p, "tool_failed", false)
        || bool_f(p, "text_failed", false)
        || bool_f(p, "approvals_failed", false);
    let send_cancel = process_running && has_stdin && !any_failed;
    let close_stdin_after_cancel = send_cancel && !line_mode;

    let cancel_encoded = if send_cancel {
        let cancel_frame = json!({
            "version": str_f(p, "protocol_version"),
            "type": "cancel",
        });
        encode_bounded_frame(&cancel_frame, frame_bytes as usize).ok()
    } else {
        None
    };

    Ok(json!({
        "line_mode": line_mode,
        "parse_frames": parse_frames,
        "close_bytes": close_bytes,
        "send_cancel": send_cancel,
        "close_stdin_after_cancel": close_stdin_after_cancel,
        "cancel_encoded": cancel_encoded,
    }))
}

// ── ModelControl ─────────────────────────────────────────────────────

pub fn model_step_begin(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let value = p.get("value").unwrap_or(&Value::Null);
    let protocol_version = str_f(p, "protocol_version");
    let owner = u64_f(p, "owner", 0);
    let task_id = str_f(p, "task_id");
    let unbounded_ack = bool_f(p, "unbounded_ack", false);
    let next_ordinal = u64_f(p, "next_ordinal", 1);
    let dispatch_attempted = bool_f(p, "dispatch_attempted", false);
    let has_failure = bool_f(p, "has_failure", false);
    let closing = bool_f(p, "closing", false);

    let pending = p
        .get("pending_tuple")
        .and_then(Value::as_array)
        .and_then(|a| {
            if a.len() == 4 {
                Some((
                    a[0].as_u64()?,
                    a[1].as_u64()?,
                    a[2].as_u64()?,
                    a[3].as_u64()?,
                ))
            } else {
                None
            }
        });

    let validated = validate_model_control_request(
        value,
        protocol_version,
        owner,
        task_id,
        unbounded_ack,
        pending,
        next_ordinal,
    )?;
    let action = validated
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let vobj = value.as_object().unwrap();

    let mut pre_state_patch = Map::new();
    let mut create_pending = false;
    let mut effective_dispatch_attempted = dispatch_attempted;
    if action == "reserve" {
        create_pending = true;
        pre_state_patch.insert("next_ordinal".into(), Value::from(next_ordinal + 1));
        pre_state_patch.insert("dispatch_attempted".into(), Value::Bool(false));
        effective_dispatch_attempted = false;
    }

    let mut enter_state_patch = Map::new();
    let mut callback_error: Option<&'static str> = None;
    let mut settlement_unsent = false;
    let mut usage_json: Option<String> = None;

    match action.as_str() {
        "reserve" => {
            if closing || has_failure {
                callback_error = Some("native model reservation closing");
            } else {
                enter_state_patch.insert("reserve_entered".into(), Value::Bool(true));
            }
        }
        "dispatch" => {
            if closing || has_failure || effective_dispatch_attempted {
                callback_error = Some("native model dispatch refused");
            } else {
                enter_state_patch.insert("dispatch_attempted".into(), Value::Bool(true));
            }
        }
        _ => {
            let unsent_val = vobj.get("unsent");
            let usage_val = vobj.get("usage");
            let valid_types = unsent_val.is_some_and(Value::is_boolean)
                && usage_val.is_some_and(|u| u.is_null() || u.is_object());
            if !valid_types {
                callback_error = Some("native model settlement differs");
            } else if effective_dispatch_attempted && unsent_val == Some(&Value::Bool(true)) {
                callback_error = Some("native sent model cannot be voided");
            } else {
                let raw_unsent = unsent_val.and_then(Value::as_bool).unwrap_or(false);
                settlement_unsent = raw_unsent || !effective_dispatch_attempted;
                if let Some(u) = usage_val.filter(|v| !v.is_null()) {
                    usage_json = Some(
                        serde_json::to_string(u)
                            .map_err(|_| proc_err("native model settlement differs"))?,
                    );
                }
            }
        }
    }

    Ok(json!({
        "action": action,
        "expires": vobj.get("expires_monotonic_ns").cloned().unwrap_or(Value::Null),
        "create_pending": create_pending,
        "pre_state_patch": pre_state_patch,
        "enter_state_patch": enter_state_patch,
        "callback_error": callback_error,
        "settlement_unsent": settlement_unsent,
        "usage_json": usage_json,
    }))
}

pub fn model_step_finish(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let action = str_f(p, "action");
    let protocol_version = str_f(p, "protocol_version");
    let request_id = p.get("request_id").cloned().unwrap_or(Value::Null);
    let expires = p.get("expires").and_then(parse_exact_u64);
    let now_ns = u64_f(p, "now_monotonic_ns", 0);
    let had_exception = bool_f(p, "had_exception", false);
    let cancelled = bool_f(p, "cancelled", false);
    let pricing = bool_f(p, "pricing", false);
    let has_settlement = bool_f(p, "has_settlement", false);
    let settlement_unsent = bool_f(p, "settlement_unsent", false);
    let min_out = u64_f(p, "minimum_output_tokens", 0);
    let max_out = u64_f(p, "max_output_tokens", 0);
    let frame_bytes = u64_f(p, "frame_bytes", 0) as usize;

    let mut validation_error_class: Option<&'static str> = None;
    let mut validation_error_msg: Option<&'static str> = None;
    let mut output_tokens: Option<u64> = None;
    let mut headers: Option<Value> = None;
    let mut price: Option<Value> = None;

    if !had_exception {
        let result_kind = str_f(p, "result_kind");
        match (action, result_kind) {
            ("reserve", "int") => match p.get("result_int").and_then(parse_exact_u64) {
                Some(n) if n >= min_out && n <= max_out => {
                    output_tokens = Some(n);
                }
                _ => {
                    validation_error_class = Some("TypeError");
                    validation_error_msg = Some("native model output admission differs");
                }
            },
            ("reserve", _) => {
                validation_error_class = Some("TypeError");
                validation_error_msg = Some("native model output admission differs");
            }
            ("dispatch", "dispatch") => {
                let hval = p.get("result_headers").unwrap_or(&Value::Null);
                match validate_model_dispatch_headers(hval) {
                    Ok(()) => headers = Some(hval.clone()),
                    Err(e) => {
                        validation_error_class = Some(e.error_type);
                        validation_error_msg = Some("native dispatch headers invalid");
                    }
                }
            }
            ("settle", "pricing") => {
                if !pricing || !has_settlement || settlement_unsent {
                    validation_error_class = Some("TypeError");
                    validation_error_msg = Some("native pricing requires explicit sent settlement");
                } else {
                    let pval = p.get("result_price").unwrap_or(&Value::Null);
                    match validate_model_pricing(pval) {
                        Ok(()) => price = Some(pval.clone()),
                        Err(_) => {
                            validation_error_class = Some("NativePricingError");
                            validation_error_msg = Some("native resolved price validation failed");
                        }
                    }
                }
            }
            (_, "none") => {}
            _ => {
                validation_error_class = Some("TypeError");
                validation_error_msg = Some("native model callback result differs");
            }
        }
    }

    let ok_result = !had_exception && validation_error_msg.is_none();
    let clear_pending = ok_result && action == "settle";
    let accepted = ok_result && !(action != "settle" && cancelled);
    let should_send = expires.is_none_or(|exp| now_ns < exp);

    let mut reply_map = Map::new();
    reply_map.insert("version".into(), Value::String(protocol_version.to_owned()));
    reply_map.insert("type".into(), Value::String("model_decision".into()));
    reply_map.insert("request_id".into(), request_id);
    reply_map.insert("accepted".into(), Value::Bool(accepted));
    if accepted && action == "reserve" {
        if let Some(o) = output_tokens {
            reply_map.insert("output_tokens".into(), Value::from(o));
        }
    }
    if accepted && action == "dispatch" {
        if let Some(ref h) = headers {
            reply_map.insert("headers".into(), h.clone());
        }
    }
    if accepted && action == "settle" {
        if let Some(ref pr) = price {
            reply_map.insert("price".into(), pr.clone());
        }
    }
    if !accepted {
        let effective_failure_kind = opt_str_f(p, "failure_kind").or(validation_error_class);
        if effective_failure_kind == Some("ModelBudgetExceeded") {
            if let Some(reason) = opt_str_f(p, "failure_budget_reason") {
                reply_map.insert("error".into(), json!({ "kind": reason }));
            }
        } else if effective_failure_kind == Some("NativePricingError") {
            reply_map.insert("error".into(), json!({ "kind": "model_pricing" }));
        }
    }
    let reply_frame = Value::Object(reply_map);
    let reply_encoded = if should_send && frame_bytes > 0 {
        Some(encode_bounded_frame(&reply_frame, frame_bytes)?)
    } else {
        None
    };

    Ok(json!({
        "accepted": accepted,
        "clear_pending": clear_pending,
        "validation_error_class": validation_error_class,
        "validation_error": validation_error_msg,
        "should_send": should_send,
        "reply_frame": reply_frame,
        "reply_encoded": reply_encoded,
    }))
}

pub fn model_check_checkpoint_capture(
    has_pending: bool,
    has_failure: bool,
) -> Result<Value, CoreError> {
    if has_pending || has_failure {
        return Err(proc_err("shared checkpoint preceded model settlement"));
    }
    Ok(Value::Bool(true))
}

pub fn model_check_checkpoint_restore(
    has_pending: bool,
    has_failure: bool,
    next_ordinal: u64,
    state: &Value,
) -> Result<Value, CoreError> {
    if has_pending || has_failure || next_ordinal != 1 {
        return Err(proc_err(
            "shared checkpoint load must precede model admission",
        ));
    }
    let Some(obj) = state.as_object() else {
        return Err(proc_err("shared checkpoint account missing or mixed"));
    };
    if obj.get("model_account").is_some_and(|v| !v.is_null())
        || !obj
            .get("shared_model_account")
            .is_some_and(Value::is_object)
    {
        return Err(proc_err("shared checkpoint account missing or mixed"));
    }
    Ok(Value::Bool(true))
}

// ── NativeToolControl ────────────────────────────────────────────────

pub fn tool_prepare_result_frame(p: &Map<String, Value>) -> Result<Value, CoreError> {
    let protocol_version = str_f(p, "protocol_version");
    let request_id = p.get("request_id").cloned().unwrap_or(Value::Null);
    let content = p.get("content").unwrap_or(&Value::Null);
    let content_is_str = bool_f(p, "content_is_str", content.is_string());
    let tool_feedback = opt_str_f(p, "tool_feedback").unwrap_or("text");
    let had_error = bool_f(p, "had_error", false);
    let frame_bytes = u64_f(p, "frame_bytes", 0) as usize;
    let tool_frame_bytes = u64_f(p, "tool_frame_bytes", frame_bytes as u64) as usize;

    let mut validation_error_type: Option<&'static str> = None;
    let mut validation_error_msg: Option<String> = None;
    if !content_is_str {
        if tool_feedback != "multimodal" {
            validation_error_type = Some("TypeError");
            validation_error_msg = Some("native tool callback must return text".to_owned());
        } else if let Err(e) = validate_model_content(content) {
            validation_error_type = Some(e.error_type);
            validation_error_msg = Some(e.message);
        }
    }

    let failed = had_error || validation_error_msg.is_some();
    let final_content = if failed {
        Value::String(String::new())
    } else {
        content.clone()
    };

    let mut reply_map = Map::new();
    reply_map.insert("version".into(), Value::String(protocol_version.to_owned()));
    reply_map.insert("type".into(), Value::String("tool_result".into()));
    reply_map.insert("request_id".into(), request_id);
    reply_map.insert("content".into(), final_content);
    if failed {
        reply_map.insert("failed".into(), Value::Bool(true));
    }
    let reply_frame = Value::Object(reply_map);
    let limit = frame_bytes.min(tool_frame_bytes);
    let reply_encoded = encode_bounded_frame(&reply_frame, limit)?;

    Ok(json!({
        "failed": failed,
        "validation_error_type": validation_error_type,
        "validation_error": validation_error_msg,
        "reply_frame": reply_frame,
        "reply_encoded": reply_encoded,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_step_lifecycle_and_consume() {
        let begin_p = json!({
            "value": {
                "version": "v1",
                "type": "approval_request",
                "request_id": "task-1-approval-0",
                "owner_user_id": 7,
                "task_id": "task-1",
                "epoch": "ep-1",
                "ordinal": 0,
                "call_id": "c-1",
                "name": "write_file",
                "arguments": {"path": "a.txt"},
                "remaining_ms": 1500,
            },
            "protocol_version": "v1",
            "owner": 7,
            "task_id": "task-1",
            "epoch": "ep-1",
            "ordinal": 0,
            "tools": {"write_file": {"permission": "write"}},
            "pending_call_ids": [],
            "pending_count": 0,
            "pending_bytes": 0,
            "max_receipts": 4,
            "max_identity_bytes": 4096,
            "frame_bytes": 4096,
        });
        let b = approval_step_begin(begin_p.as_object().unwrap()).unwrap();
        assert_eq!(b["state_patch"]["ordinal"], json!(1));
        assert_eq!(b["remaining_seconds"], json!(1.5));
        let proof = b["proof"].as_str().unwrap().to_owned();

        let fin_p = json!({
            "protocol_version": "v1",
            "request_id": "req-1",
            "call_id": "c-1",
            "proof": proof,
            "decision": "human",
            "cancelled": false,
            "had_exception": false,
            "pending_bytes": 0,
            "frame_bytes": 4096,
        });
        let f = approval_step_finish(fin_p.as_object().unwrap()).unwrap();
        assert_eq!(f["store_pending"], json!(true));
        assert_eq!(f["decision"], json!("human"));
        assert!(f["reply_encoded"].as_str().unwrap().ends_with('\n'));

        let consume_p = json!({
            "value": {"name": "write_file", "arguments": {"path": "a.txt"}, "call_id": "c-1"},
            "tools": {"write_file": {"permission": "write"}},
            "pending": {"c-1": proof},
            "pending_bytes": proof.len(),
        });
        let c = approval_consume(consume_p.as_object().unwrap()).unwrap();
        assert_eq!(c["valid"], json!(true));
        assert_eq!(c["pop_call_id"], json!("c-1"));
        assert_eq!(c["new_bytes"], json!(0));
    }

    #[test]
    fn client_classify_and_shutdown_plan() {
        let p = json!({
            "value": {"type": "round_request"},
            "closing": false,
            "has_rounds": true,
        });
        let res = client_classify_frame(p.as_object().unwrap()).unwrap();
        assert_eq!(res["action"], json!("round"));
        assert_eq!(res["settle_tools"], json!(true));

        let sp = json!({
            "has_rounds": false,
            "has_terminal": false,
            "has_text": false,
            "has_approvals": false,
            "has_model": false,
            "frame_bytes": 1024,
            "process_running": true,
            "has_stdin": true,
            "protocol_version": "v1",
        });
        let plan = client_shutdown_plan(sp.as_object().unwrap()).unwrap();
        assert_eq!(plan["line_mode"], json!(false));
        assert_eq!(plan["send_cancel"], json!(true));
        assert_eq!(plan["close_stdin_after_cancel"], json!(true));
        assert!(plan["cancel_encoded"].as_str().unwrap().contains("cancel"));
    }

    #[test]
    fn tool_prepare_result_frame_enforces_text_vs_multimodal() {
        let bad = json!({
            "protocol_version": "v1",
            "request_id": "r1",
            "content": [{"type": "text", "text": "hi"}],
            "content_is_str": false,
            "tool_feedback": "text",
            "had_error": false,
            "frame_bytes": 1024,
            "tool_frame_bytes": 512,
        });
        let res = tool_prepare_result_frame(bad.as_object().unwrap()).unwrap();
        assert_eq!(res["failed"], json!(true));
        assert_eq!(res["validation_error_type"], json!("TypeError"));

        let ok = json!({
            "protocol_version": "v1",
            "request_id": "r1",
            "content": [{"type": "text", "text": "hi"}],
            "content_is_str": false,
            "tool_feedback": "multimodal",
            "had_error": false,
            "frame_bytes": 1024,
            "tool_frame_bytes": 512,
        });
        let res2 = tool_prepare_result_frame(ok.as_object().unwrap()).unwrap();
        assert_eq!(res2["failed"], json!(false));
    }

    #[test]
    fn round_text_terminal_and_model_steps() {
        let rb = round_step_begin(
            json!({
                "value": {
                    "version": "v1",
                    "type": "round_request",
                    "request_id": "t1-round-0",
                    "owner_user_id": 7,
                    "task_id": "t1",
                    "round": 0,
                    "history_messages": 1,
                },
                "protocol_version": "v1",
                "owner": 7,
                "task_id": "t1",
                "has_pending": false,
                "next_round": 0,
                "prepare_history": false,
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(rb["route"], json!("round_request"));
        assert_eq!(rb["state_patch"]["next_round"], json!(1));

        let rfin = round_finish_reserve(
            json!({
                "protocol_version": "v1",
                "request_id": "t1-round-0",
                "approved": true,
                "frame_bytes": 4096,
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(rfin["ok"], json!(true));
        assert_eq!(rfin["set_pending"], json!(true));

        let sb = round_settlement_begin(
            json!({
                "value": {
                    "request_id": "t1-round-0-settle",
                    "round": 0,
                    "evidence": {"kind": "returned", "provider_state": "provider_finished"},
                },
                "pending_request_id": "t1-round-0",
                "pending_round": 0,
                "concurrent_tools": true,
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(sb["need_tool_order"], json!(true));

        let sf = round_settlement_finish(
            json!({
                "protocol_version": "v1",
                "request_id": "t1-round-0-settle",
                "pending_round": 0,
                "evidence": {"kind": "returned", "provider_state": "provider_finished"},
                "result_is_none": true,
                "need_tool_order": true,
                "tool_order_plan": {"c1": []},
                "frame_bytes": 4096,
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(sf["state_patch"]["settled_progress_ready"], json!(true));

        let tb = terminal_step_begin(
            json!({
                "value": {
                    "version": "v1",
                    "type": "terminal_request",
                    "owner_user_id": 7,
                    "task_id": "t1",
                    "request_id": "op-1",
                    "attempt": 1,
                    "event": {"type": "done", "status": "done"},
                    "receipt": {"ok": true},
                },
                "protocol_version": "v1",
                "owner": 7,
                "task_id": "t1",
                "operation": "op-1",
                "ordinal": 0,
                "limit": 3,
                "accepted": false,
                "frame_bytes": 4096,
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(tb["use_frozen"], json!(false));
        assert_eq!(tb["state_patch"]["ordinal"], json!(1));

        let tf = terminal_step_finish(
            json!({
                "protocol_version": "v1",
                "operation": "op-1",
                "ordinal": 1,
                "limit": 3,
                "decision": "accepted",
                "had_exception": false,
                "frame_bytes": 4096,
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(tf["state_patch"]["accepted"], json!(true));

        let tc = terminal_confirm(
            json!({
                "event": {"type": "done", "status": "done"},
                "accepted": true,
                "frozen_event_str": tb["event_str"],
                "frame_bytes": 4096,
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(tc, json!(true));

        assert!(model_check_checkpoint_capture(false, false).is_ok());
        assert!(model_check_checkpoint_capture(true, false).is_err());
        assert!(model_check_checkpoint_restore(
            false,
            false,
            1,
            &json!({"shared_model_account": {"tokens": 0}}),
        )
        .is_ok());
    }
}
