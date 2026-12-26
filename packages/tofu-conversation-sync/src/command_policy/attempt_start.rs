use serde_json::{json, Map, Value};

use super::*;

/// Parse one dispatchable attempt row for `recover_dispatchable_attempts`.
pub fn parse_dispatchable_attempt_row(row: &Value) -> Result<Value, String> {
    let Some(obj) = row.as_object() else {
        return Err("Dispatchable attempt has an invalid shape".to_owned());
    };
    let (Some(turn), Some(attempt), Some(config)) = (
        obj.get("turn").and_then(Value::as_object),
        obj.get("attempt").and_then(Value::as_object),
        obj.get("config").and_then(Value::as_object),
    ) else {
        return Err("Dispatchable attempt has an invalid shape".to_owned());
    };
    let Some(user_id) = obj
        .get("userId")
        .and_then(Value::as_i64)
        .filter(|&id| id >= 1)
    else {
        return Err("Dispatchable attempt requires a positive owner userId".to_owned());
    };
    let mut runtime_config = config.clone();
    let req_started_ms = runtime_config.remove(ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY);
    let abort_after_ts = req_started_ms
        .as_ref()
        .and_then(|v| match v {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.parse::<f64>().ok(),
            _ => None,
        })
        .map(|ms| ms / 1000.0)
        .unwrap_or_else(|| {
            attempt
                .get("createdAt")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                / 1000.0
        });
    Ok(json!({
        "userId": user_id,
        "runtimeConfig": Value::Object(runtime_config),
        "abortAfterTs": abort_after_ts,
        "turn": Value::Object(turn.clone()),
        "attempt": Value::Object(attempt.clone()),
    }))
}

/// Check task_start flow/autopilot conflict and resume model-switch banner.
pub fn resolve_task_start_policy(config: &Map<String, Value>) -> Value {
    let flow_selected = is_truthy(config.get("flowDefinition"))
        || is_truthy(config.get("flowBuiltin"))
        || is_truthy(config.get("flowId"));
    let drop_autopilot = flow_selected && is_truthy(config.get("autopilot"));
    let switch_from = config
        .get(RESUME_MODEL_SWITCH_FROM_CONFIG_KEY)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let switch_to = config
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let announce_switch =
        !switch_from.is_empty() && !switch_to.is_empty() && switch_from != switch_to;
    json!({
        "flowSelected": flow_selected,
        "dropAutopilot": drop_autopilot,
        "announceSwitch": announce_switch,
        "switchFrom": switch_from,
        "switchTo": switch_to,
    })
}

/// Validate `create_attempt` request envelope (commandId, discardLaterTurnIds,
/// expectedProjectionRevision, live guidanceId vs standard attempt, config, humanResponse).
pub fn validate_create_attempt_request(
    data: &Map<String, Value>,
    owner_request: bool,
    max_live_response_len: usize,
) -> Result<Value, (String, String)> {
    let command_id = data
        .get("commandId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let operation = data
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if command_id.is_empty() {
        return Err(("commandId".to_owned(), "commandId required".to_owned()));
    }
    let discard_later_turn_ids = owner_discard_acknowledgement(data, owner_request)?;
    let expected = data.get("expectedProjectionRevision");
    if expected.is_none() || expected.is_some_and(Value::is_null) {
        return Err((
            "expectedProjectionRevision".to_owned(),
            "expectedProjectionRevision required".to_owned(),
        ));
    }
    let guidance_id = data.get("guidanceId").filter(|v| !v.is_null());
    if let Some(gid) = guidance_id {
        if operation != "answer_guidance" {
            return Err((
                "guidanceId".to_owned(),
                "guidanceId is only valid for answer_guidance".to_owned(),
            ));
        }
        let resp = data.get("humanResponse").and_then(Value::as_str);
        let resp_ok = resp
            .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= max_live_response_len);
        return Ok(json!({
            "mode": "live_guidance",
            "commandId": command_id,
            "operation": operation,
            "guidanceId": gid,
            "humanResponse": data.get("humanResponse").cloned().unwrap_or(Value::Null),
            "humanResponseValid": resp_ok,
        }));
    }
    if let Some(cfg) = data.get("config").filter(|v| !v.is_null()) {
        if !cfg.is_object() {
            return Err(("config".to_owned(), "config object required".to_owned()));
        }
    }
    let human_response = data.get("humanResponse").filter(|v| !v.is_null());
    if operation == "answer_guidance" {
        let Some(resp) = human_response.and_then(Value::as_str) else {
            return Err((
                "humanResponse".to_owned(),
                "humanResponse required for answer_guidance".to_owned(),
            ));
        };
        if resp.trim().is_empty() {
            return Err((
                "humanResponse".to_owned(),
                "humanResponse required for answer_guidance".to_owned(),
            ));
        }
        if resp.chars().count() > 32768 {
            return Err((
                "humanResponse".to_owned(),
                "humanResponse exceeds the 32768-character limit".to_owned(),
            ));
        }
    } else if human_response.is_some() {
        return Err((
            "humanResponse".to_owned(),
            "humanResponse is only valid for answer_guidance".to_owned(),
        ));
    }
    let setup = plan_create_attempt_setup(&operation, false);
    Ok(json!({
        "mode": "standard",
        "commandId": command_id,
        "operation": operation,
        "discardLaterTurnIds": discard_later_turn_ids,
        "humanResponse": human_response.cloned().unwrap_or(Value::Null),
        "dropConfigKeys": setup["dropConfigKeys"],
        "needsModelSwitch": setup["needsModelSwitch"],
        "needsAnswerGuidance": setup["needsAnswerGuidance"],
    }))
}

/// Assemble the restored runtime config fields for `restore_accepted_attempt_config`.
pub fn assemble_restored_attempt_config(
    accepted_config: &Map<String, Value>,
    turn: &Map<String, Value>,
    attempt: &Map<String, Value>,
    user_id: &Value,
) -> Map<String, Value> {
    let mut cfg = accepted_config.clone();
    cfg.remove(ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY);
    let tenant = accepted_config
        .get("_turnPrincipalTenantId")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    cfg.insert("_turnPrincipalTenantId".to_owned(), tenant);
    cfg.insert(
        "_turnId".to_owned(),
        turn.get("turnId").cloned().unwrap_or(Value::Null),
    );
    cfg.insert(
        "_attemptId".to_owned(),
        attempt.get("attemptId").cloned().unwrap_or(Value::Null),
    );
    cfg.insert(
        "_turnOperation".to_owned(),
        attempt.get("operation").cloned().unwrap_or(Value::Null),
    );
    cfg.insert(
        "_turnActor".to_owned(),
        turn.get("actor").cloned().unwrap_or(Value::Null),
    );
    cfg.insert(
        "_turnKind".to_owned(),
        turn.get("kind").cloned().unwrap_or(Value::Null),
    );
    cfg.insert("_turnOwnerUserId".to_owned(), user_id.clone());
    cfg.insert("excludeLast".to_owned(), Value::Bool(true));
    cfg.insert(
        "_unknownUsagePolicy".to_owned(),
        Value::String("continue".to_owned()),
    );
    cfg
}

/// Build `make_envelope` arguments for `attempt_start_error_envelope`.
pub fn build_attempt_start_error_spec(
    cause_detail: Option<&str>,
    cause_hint: Option<&str>,
    raw_error: Option<&str>,
) -> Value {
    match cause_detail {
        None => json!({
            "errorType": "task_start_failed",
            "kwargs": {
                "detail": "The durable attempt was created, but no executor task started.",
                "context": "turn-start",
                "source": "conversation-turn-command",
            }
        }),
        Some(detail) => json!({
            "errorType": "task_start_failed",
            "kwargs": {
                "detail": format!("The durable attempt was created, but no executor task started: {detail}"),
                "context": "turn-start",
                "source": "conversation-turn-command",
                "raw": raw_error.unwrap_or(""),
                "hint": cause_hint.map(Value::from).unwrap_or(Value::Null),
            }
        }),
    }
}

/// Plan `restore_accepted_attempt_config` stamping, binding verification, and resume flags.
pub fn plan_restore_accepted_attempt(
    accepted_config: &Map<String, Value>,
    turn: &Map<String, Value>,
    attempt: &Map<String, Value>,
    user_id: &Value,
    binding: Option<&[Value]>,
    pause_causes: &[String],
    has_checkpoint_modified_file_list: bool,
) -> Result<Value, String> {
    let op = attempt
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some(b) = binding {
        let expected = [
            attempt
                .get("conversationId")
                .cloned()
                .unwrap_or(Value::Null),
            attempt.get("turnId").cloned().unwrap_or(Value::Null),
            attempt.get("attemptId").cloned().unwrap_or(Value::Null),
        ];
        if b.len() != 3 || b != expected {
            return Err("Detect command references a different accepted attempt".to_owned());
        }
    }
    let stamped = assemble_restored_attempt_config(accepted_config, turn, attempt, user_id);
    let is_resume_op = matches!(op, "continue" | "checkpoint_resume" | "answer_guidance");
    let cause = turn
        .get("settlement")
        .and_then(Value::as_object)
        .and_then(|s| s.get("cause"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let needs_repeatable_cut =
        matches!(op, "continue" | "checkpoint_resume") && pause_causes.iter().any(|c| c == cause);
    Ok(json!({
        "stamped": Value::Object(stamped),
        "needsRepeatableCut": needs_repeatable_cut,
        "needsResumeDigest": is_resume_op,
        "needsJournalFileCarry": is_resume_op && !has_checkpoint_modified_file_list,
    }))
}

/// Plan `create_attempt` config cleanup, operation flags, and live-guidance shaping.
pub fn plan_create_attempt_setup(operation: &str, auto_translate: bool) -> Value {
    let is_resume_op = matches!(
        operation,
        "continue" | "checkpoint_resume" | "answer_guidance"
    );
    json!({
        "dropConfigKeys": [
            "_goalRecoverySourceRunId",
            "_goalRecoveryAbortAfterTs",
            ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY,
            "_deferredInputTranslation",
        ],
        "needsModelSwitch": is_resume_op,
        "needsAnswerGuidance": operation == "answer_guidance",
        "setDeferredTranslation": auto_translate,
    })
}

/// Plan `_start_accepted_attempt`: verify `_needsStart` / `attemptId` and clamp goal-recovery abort floor.
pub fn plan_attempt_start(
    result: &Map<String, Value>,
    request_config: &Map<String, Value>,
    abort_after_ts: Option<f64>,
    now_ts: f64,
) -> Result<Value, String> {
    if !is_truthy(result.get("_needsStart")) {
        return Ok(json!({"active": false}));
    }
    let attempt_id = result
        .get("attempt")
        .and_then(Value::as_object)
        .and_then(|a| a.get("attemptId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if attempt_id.is_empty() {
        return Err("Accepted attempt is missing its identity".to_owned());
    }
    let mut abort_ts = abort_after_ts;
    if is_truthy(request_config.get("_goalRecoverySourceRunId")) {
        if let Some(goal_ts) = request_config
            .get("_goalRecoveryAbortAfterTs")
            .and_then(Value::as_f64)
            .filter(|v| *v != 0.0)
        {
            abort_ts = Some(abort_ts.unwrap_or(now_ts).min(goal_ts));
        }
    }
    let conv_id = result
        .get("turn")
        .and_then(Value::as_object)
        .and_then(|t| t.get("conversationId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(json!({
        "active": true,
        "attemptId": attempt_id,
        "conversationId": conv_id,
        "abortAfterTs": abort_ts,
    }))
}

/// Plan task-start preparation policy, abort markers, autopilot drop, external runtime refusal,
/// and model-switch fallback event/task fields.
pub fn plan_task_start_preparation(
    config: &Map<String, Value>,
    aborted: bool,
    external_runtime: bool,
    has_flow_entry: bool,
    now_ts: f64,
    flow_selected_override: Option<bool>,
) -> Value {
    let pol = resolve_task_start_policy(config);
    let flow_selected = pol
        .get("flowSelected")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let effective_flow_selected = flow_selected_override.unwrap_or(flow_selected);
    let drop_autopilot = pol
        .get("dropAutopilot")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let announce_switch = pol
        .get("announceSwitch")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let abort_updates = if aborted {
        json!({
            "aborted": true,
            "_abort_timestamp": now_ts,
            "_abort_reason": "send_abort_race",
        })
    } else {
        json!({})
    };
    let ext_err = if external_runtime && has_flow_entry {
        json!({
            "code": "external_runtime_interactive_only",
            "message": "Antigravity (本机 CLI) 仅支持交互式普通对话，不支持工作流或 Goal Mode。",
            "hint": "请切换为标准对话模式，或改选模型路由中的 API 模型。\nAntigravity local CLI supports interactive standard chat turns only.",
        })
    } else {
        Value::Null
    };
    let (fallback_task_updates, fallback_event_kwargs) = if announce_switch {
        let from = pol.get("switchFrom").and_then(Value::as_str).unwrap_or("");
        let to = pol.get("switchTo").and_then(Value::as_str).unwrap_or("");
        (
            json!({
                "_fallback_from": from,
                "_fallback_model": to,
                "_fallback_kind": "user_switch",
                "_fallback_reason": "",
            }),
            json!({
                "fallbackModel": to,
                "fallbackFrom": from,
                "fallbackKind": "user_switch",
                "fallbackReason": "",
            }),
        )
    } else {
        (Value::Null, Value::Null)
    };
    let flow_task_updates = if has_flow_entry {
        let mut m = Map::new();
        m.insert("flow_mode".to_owned(), Value::Bool(true));
        m.insert("_flow_managed".to_owned(), Value::Bool(true));
        m.insert(
            "_flow_phase".to_owned(),
            Value::String("working".to_owned()),
        );
        m.insert("_flow_iteration".to_owned(), Value::from(0));
        if effective_flow_selected {
            m.insert(
                "_flow_projection".to_owned(),
                Value::String("flow".to_owned()),
            );
        }
        Value::Object(m)
    } else {
        json!({})
    };
    json!({
        "flowSelected": flow_selected,
        "dropAutopilot": drop_autopilot,
        "abortTaskUpdates": abort_updates,
        "externalRuntimeError": ext_err,
        "fallbackTaskUpdates": fallback_task_updates,
        "fallbackEventKwargs": fallback_event_kwargs,
        "flowTaskUpdates": flow_task_updates,
    })
}

/// Build `timing_identity` and `read_task` shell for `start_conversation_attempt_executor`.
pub fn plan_task_start_context(
    conv_id: &str,
    turn_id: Option<&Value>,
    attempt_id: Option<&Value>,
    owner_user_id: i64,
) -> Value {
    let att_str = attempt_id.and_then(Value::as_str).unwrap_or("");
    json!({
        "timingIdentity": {
            "conversation_id": conv_id,
            "turn_id": turn_id.cloned().unwrap_or(Value::Null),
            "attempt_id": attempt_id.cloned().unwrap_or(Value::Null),
            "user_id": owner_user_id,
        },
        "readTask": {
            "id": format!("conversation-context:{att_str}"),
            "convId": conv_id,
        },
    })
}
