//! Pure command-service, runtime file-change outcome, and task-start policy
//! helpers, ported from `lib/conversation_sync/command_service.py`,
//! `lib/conversation_sync/runtime.py`, and `lib/conversation_sync/task_start.py`.

use std::collections::{BTreeSet, HashSet};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::execution_identity::public_execution_fields;
use crate::settings_policy::public_conversation_defaults;

pub const ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY: &str = "_dispatchRequestStartedAtMs";
pub const DEFERRED_INPUT_TRANSLATION_CONFIG_KEY: &str = "_deferredInputTranslation";
pub const RESUME_MODEL_SWITCH_FROM_CONFIG_KEY: &str = "_resumeModelSwitchFrom";

const INTERNAL_GOAL_KEYS: &[&str] = &[
    "_goalObjective",
    "_goalRunId",
    "_goalRunStatus",
    "_goalRunReason",
    "_goalRunPolicy",
    "_goalContinuationCommand",
    "_goalRecoverySourceRunId",
    "_goalRecoveryAbortAfterTs",
];

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub fn durable_dispatch_config(
    config: &Map<String, Value>,
    request_started_at: f64,
) -> Map<String, Value> {
    let mut durable = config.clone();
    let ms = (request_started_at.max(0.0) * 1000.0) as i64;
    durable.insert(
        ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY.to_owned(),
        Value::from(ms),
    );
    durable
}

pub fn owner_discard_acknowledgement(
    data: &Map<String, Value>,
    owner_request: bool,
) -> Result<Option<Vec<String>>, (String, String)> {
    let Some(ack) = data.get("discardLaterTurnIds").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    if !owner_request {
        return Err((
            "discardLaterTurnIds".to_owned(),
            "Only the owner's own request can discard later Turns".to_owned(),
        ));
    }
    let Some(arr) = ack.as_array() else {
        return Err((
            "discardLaterTurnIds".to_owned(),
            "discardLaterTurnIds must list Turn ids".to_owned(),
        ));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str().filter(|s| !s.is_empty()) else {
            return Err((
                "discardLaterTurnIds".to_owned(),
                "discardLaterTurnIds must list Turn ids".to_owned(),
            ));
        };
        out.push(s.to_owned());
    }
    Ok(Some(out))
}

pub fn without_client_plan_authority(
    projection: &Map<String, Value>,
    reserved_keys: &BTreeSet<String>,
    allow_proposed_plan: bool,
) -> Map<String, Value> {
    let mut result = public_execution_fields(projection, reserved_keys);
    result.remove("planExecution");
    if !allow_proposed_plan {
        result.remove("proposedPlan");
    }
    result
}

pub fn steer_text_with_reply_quotes(text: &str, quotes: Option<&Value>) -> String {
    let Some(arr) = quotes.and_then(Value::as_array) else {
        return text.to_owned();
    };
    let blocks: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .filter(|q| !q.trim().is_empty())
        .map(|q| {
            // Match Python str.splitlines() over standard line breaks.
            let lines: Vec<String> = split_python_lines(q)
                .into_iter()
                .map(|line| format!("> {line}"))
                .collect();
            lines.join("\n")
        })
        .collect();
    if blocks.is_empty() {
        return text.to_owned();
    }
    format!("{}\n\n{text}", blocks.join("\n\n"))
}

fn split_python_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push(&s[start..i]);
            i += if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                2
            } else {
                1
            };
            start = i;
        } else if bytes[i] == b'\n' {
            out.push(&s[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        out.push(&s[start..]);
    }
    out
}

pub fn turn_holds_steer(turn: Option<&Value>, block_id: &str) -> bool {
    turn.and_then(Value::as_object)
        .and_then(|t| t.get("projection"))
        .and_then(Value::as_object)
        .and_then(|p| p.get("_userSteerInjects"))
        .and_then(Value::as_array)
        .is_some_and(|records| {
            records.iter().any(|r| {
                r.as_object()
                    .and_then(|o| o.get("blockId"))
                    .and_then(Value::as_str)
                    == Some(block_id)
            })
        })
}

/// Build the `make_envelope` arguments for `executor_start_error_envelope`
/// on `ModelRoutingError` kinds. Returns `None` if fallback to
/// `attempt_start_error_envelope` should be used (with optional model stamp).
pub fn model_routing_error_envelope_spec(
    kind: &str,
    raw_error: &str,
    config: &Map<String, Value>,
) -> Value {
    let model = config
        .get("modelRef")
        .and_then(Value::as_object)
        .and_then(|r| r.get("model_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| config.get("model").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();

    match kind {
        "model_route_unavailable" => json!({
            "kind": "envelope",
            "errorType": "task_start_failed",
            "kwargs": {
                "detail": "model_route_unavailable: no authorized, healthy Deployment satisfies the request.",
                "model": model,
                "context": "turn-start",
                "source": "conversation-turn-command",
                "hint": "请在模型设置中检查该模型的凭据授权、部署启用状态和所需能力，或切换到可用模型后重试。\nCheck credential authorization, enabled deployments and required capabilities in model settings, or select an available model and retry.",
            }
        }),
        "model_registration_incomplete" => json!({
            "kind": "envelope",
            "errorType": "task_start_failed",
            "kwargs": {
                "detail": "model_registration_incomplete: the selected model's registration metadata or a deployment's inference profile is incomplete, so no route was admitted.",
                "model": model,
                "context": "turn-start",
                "source": "conversation-turn-command",
                "raw": raw_error,
                "hint": "该模型已注册但某个部署的注册/推理资料不完整（如推理档位无法编译到声明的线上格式）。请在模型设置中查看该模型各部署的 registration_issues，补全或禁用损坏的部署后重试。\nThe model is registered but one of its deployments has incomplete registration/inference metadata (e.g. reasoning efforts that cannot compile to the declared wire format). Open Model settings, inspect the model's per-deployment registration_issues, then complete or disable the broken deployment and retry.",
            }
        }),
        "model_identity_pending" => json!({
            "kind": "envelope",
            "errorType": "task_start_failed",
            "kwargs": {
                "detail": "model_identity_pending: the selected model's identity is still pending confirmation on every provider, so no route was admitted.",
                "model": model,
                "context": "turn-start",
                "source": "conversation-turn-command",
                "raw": raw_error,
                "hint": "该模型身份尚未在任何服务商上确认。请在模型设置中确认该模型的身份/服务商映射后重试。\nThe model's identity is not yet confirmed on any provider. Confirm the model identity / provider mapping in Model settings, then retry.",
            }
        }),
        "model_not_found" => json!({
            "kind": "envelope",
            "errorType": "task_start_failed",
            "kwargs": {
                "detail": "model_not_found: the selected model is not registered in this installation's model catalogue (it may have been renamed to a dated checkpoint or retired), so no route was compiled.",
                "model": model,
                "context": "turn-start",
                "source": "conversation-turn-command",
                "raw": raw_error,
                "hint": "该会话固定的模型已不在当前模型目录中（可能已改名或退役），因此无法生成路由。请在模型选择器中改选当前已注册的模型后重试。\nThe model this conversation pins is not registered in this installation's model catalogue (it may have been renamed to a dated checkpoint or retired). Pick the currently registered model in the model picker, then retry.",
            }
        }),
        _ => json!({"kind": "fallback", "model": model}),
    }
}

/// Scrub internal goal/dispatch/translation keys from `config` for `create_turn`.
pub fn scrub_create_turn_config(config: &Map<String, Value>) -> Map<String, Value> {
    let mut out = config.clone();
    out.remove(ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY);
    for key in INTERNAL_GOAL_KEYS {
        out.remove(*key);
    }
    out.remove(DEFERRED_INPUT_TRANSLATION_CONFIG_KEY);
    out
}

/// Validate `create_turn` top-level `commandId`, `config`, and `config.model`.
pub fn validate_create_turn_input(data: &Map<String, Value>) -> Result<String, (String, String)> {
    let command_id = data.get("commandId").and_then(Value::as_str).unwrap_or("");
    if command_id.is_empty() {
        return Err(("commandId".to_owned(), "commandId required".to_owned()));
    }
    match data.get("config") {
        None | Some(Value::Null) => {}
        Some(Value::Object(cfg)) => {
            if let Some(model) = cfg.get("model") {
                if !model.is_null() && !model.is_string() {
                    return Err((
                        "config.model".to_owned(),
                        "config.model must be a model ID string; pass a structured reference as config.modelRef".to_owned(),
                    ));
                }
            }
        }
        _ => {
            return Err(("config".to_owned(), "config object required".to_owned()));
        }
    }
    Ok(command_id.to_owned())
}

/// Build sanitized `conversation_defaults` for `create_turn`, including
/// persisted interaction-mode settings and `<notranslate>/<nt>`-stripped title.
pub fn prepare_create_turn_defaults(
    raw_defaults: Option<&Value>,
    config: &Map<String, Value>,
    raw_message: Option<&Value>,
    plan_mode: bool,
    private_setting_keys: &BTreeSet<String>,
) -> Option<Map<String, Value>> {
    let defs_obj = raw_defaults.and_then(Value::as_object)?;
    let mut defaults = public_conversation_defaults(Some(defs_obj), private_setting_keys);
    let mut persisted_settings = defaults
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    persisted_settings.insert("planMode".to_owned(), Value::Bool(plan_mode));
    for (runtime_key, settings_key) in [
        ("autopilot", "autopilotEnabled"),
        ("activeFlow", "activeFlow"),
        ("imageGenMode", "imageGenMode"),
        ("delegateMode", "delegateMode"),
    ] {
        if let Some(val) = config.get(runtime_key) {
            persisted_settings.insert(settings_key.to_owned(), val.clone());
        }
    }
    defaults.insert("settings".to_owned(), Value::Object(persisted_settings));
    let has_title = is_truthy(defaults.get("title"));
    if !has_title {
        if let Some(msg) = raw_message.and_then(Value::as_object) {
            let raw_text = msg.get("text").and_then(Value::as_str).unwrap_or("");
            let re = Regex::new(r"(?i)</?(?:notranslate|nt)>").expect("valid static regex");
            let cleaned = re.replace_all(raw_text, "");
            if !cleaned.is_empty() {
                let char_count = cleaned.chars().count();
                let title = if char_count > 60 {
                    let prefix: String = cleaned.chars().take(60).collect();
                    format!("{prefix}...")
                } else {
                    cleaned.into_owned()
                };
                defaults.insert("title".to_owned(), Value::String(title));
            }
        }
    }
    Some(defaults)
}

/// Validate `append_settled_turn` request body and return normalized components.
pub fn normalize_append_settled_turn(
    data: &Map<String, Value>,
    reserved_keys: &BTreeSet<String>,
    private_setting_keys: &BTreeSet<String>,
) -> Result<Value, (String, String)> {
    let command_id = data.get("commandId").and_then(Value::as_str).unwrap_or("");
    if command_id.is_empty() {
        return Err(("commandId".to_owned(), "commandId required".to_owned()));
    }
    let actor = data.get("actor").and_then(Value::as_str).unwrap_or("");
    if actor.is_empty() {
        return Err(("actor".to_owned(), "actor required".to_owned()));
    }
    let Some(projection) = data.get("projection").and_then(Value::as_object) else {
        return Err((
            "projection".to_owned(),
            "projection object required".to_owned(),
        ));
    };
    let settlement = match data.get("settlement") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Object(m)) => Value::Object(m.clone()),
        _ => {
            return Err((
                "settlement".to_owned(),
                "settlement object required".to_owned(),
            ));
        }
    };
    let conv_defaults = match data.get("conversation") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Object(m)) => {
            Value::Object(public_conversation_defaults(Some(m), private_setting_keys))
        }
        _ => {
            return Err((
                "conversation".to_owned(),
                "conversation object required".to_owned(),
            ));
        }
    };
    let safe_projection = without_client_plan_authority(
        projection,
        reserved_keys,
        matches!(actor, "assistant" | "planner"),
    );
    Ok(json!({
        "commandId": command_id,
        "actor": actor,
        "projection": Value::Object(safe_projection),
        "settlement": settlement,
        "conversationDefaults": conv_defaults,
        "kind": data.get("kind").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("ingested"),
        "status": data.get("status").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("completed"),
        "createdAt": data.get("createdAt").cloned().unwrap_or(Value::Null),
        "laneId": data.get("laneId").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("main"),
        "runId": data.get("runId").and_then(Value::as_str).unwrap_or(""),
    }))
}

/// Validate `execute_plan` request inputs and source turn eligibility.
pub fn validate_execute_plan_request(data: &Map<String, Value>) -> Result<Value, (String, String)> {
    let command_id = data.get("commandId").and_then(Value::as_str).unwrap_or("");
    if command_id.is_empty() {
        return Err(("commandId".to_owned(), "commandId required".to_owned()));
    }
    let Some(expected) = data
        .get("expectedProjectionRevision")
        .filter(|v| !v.is_null())
    else {
        return Err((
            "expectedProjectionRevision".to_owned(),
            "expectedProjectionRevision required".to_owned(),
        ));
    };
    let plan_id = data.get("planId").and_then(Value::as_str).unwrap_or("");
    if plan_id.is_empty() {
        return Err(("planId".to_owned(), "planId required".to_owned()));
    }
    let context_mode = data
        .get("contextMode")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(context_mode, "current" | "fresh") {
        return Err((
            "contextMode".to_owned(),
            "contextMode must be current or fresh".to_owned(),
        ));
    }
    let raw_config = match data.get("config") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        _ => return Err(("config".to_owned(), "config object required".to_owned())),
    };
    Ok(json!({
        "commandId": command_id,
        "expectedProjectionRevision": expected,
        "planId": plan_id,
        "contextMode": context_mode,
        "config": Value::Object(raw_config),
    }))
}

pub fn validate_execute_plan_source(
    source: &Map<String, Value>,
    expected_revision: i64,
    expected_plan_id: &str,
) -> Result<Value, (String, String)> {
    let source_revision = source
        .get("projectionRevision")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if source_revision != expected_revision {
        return Err((
            "conflict:stale_projection".to_owned(),
            "The proposed plan changed before execution was accepted.".to_owned(),
        ));
    }
    let actor = source.get("actor").and_then(Value::as_str).unwrap_or("");
    if !matches!(actor, "assistant" | "planner") {
        return Err((
            "bad_request".to_owned(),
            "plan source must be an assistant or planner turn".to_owned(),
        ));
    }
    if source.get("status").and_then(Value::as_str) != Some("completed") {
        return Err((
            "bad_request".to_owned(),
            "plan source must be completed".to_owned(),
        ));
    }
    let Some(proposed_plan) = source
        .get("projection")
        .and_then(Value::as_object)
        .and_then(|p| p.get("proposedPlan"))
        .and_then(Value::as_object)
    else {
        return Err((
            "bad_request".to_owned(),
            "turn has no authoritative proposed plan".to_owned(),
        ));
    };
    let plan_id = proposed_plan
        .get("planId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if plan_id != expected_plan_id {
        return Err((
            "conflict:stale_projection".to_owned(),
            "The selected plan no longer matches the source turn.".to_owned(),
        ));
    }
    Ok(json!({
        "sourceRevision": source_revision,
        "planId": plan_id,
        "planText": proposed_plan.get("text").cloned().unwrap_or(Value::Null),
    }))
}

pub fn prepare_execute_plan_config(config: &Map<String, Value>) -> Map<String, Value> {
    let mut out = config.clone();
    out.remove("_goalRecoverySourceRunId");
    out.remove("_goalRecoveryAbortAfterTs");
    out.remove(ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY);
    out.insert("planMode".to_owned(), Value::Bool(false));
    out.insert("humanGuidanceEnabled".to_owned(), Value::Bool(true));
    out.insert("autopilot".to_owned(), Value::Bool(false));
    out.insert("autopilotEnabled".to_owned(), Value::Bool(false));
    out.insert("imageGenMode".to_owned(), Value::Bool(false));
    out.insert("activeFlow".to_owned(), Value::String(String::new()));
    for key in ["flowDefinition", "flowBuiltin", "flowId"] {
        out.remove(key);
    }
    out
}

/// Plan the file-changes CAS transition (`replay`, `pending_projection`, or error).
pub fn plan_file_changes_transition(
    operation: &str,
    command_id: &str,
    turn: &Map<String, Value>,
    local_undo_ok: bool,
) -> Result<Value, (String, String)> {
    let source_state = if operation == "undo" {
        "applied"
    } else {
        "undone"
    };
    let pending_state = if operation == "undo" {
        "undoing"
    } else {
        "redoing"
    };
    let target_state = if operation == "undo" {
        "undone"
    } else {
        "applied"
    };
    let projection = turn
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(raw_block) = projection.get("fileChanges").and_then(Value::as_object) else {
        return Err((
            "bad_request".to_owned(),
            "turn has no authoritative file changes block".to_owned(),
        ));
    };
    if !is_truthy(raw_block.get("files")) {
        return Err((
            "bad_request".to_owned(),
            "turn has no authoritative file changes block".to_owned(),
        ));
    }
    if raw_block.get("undoAvailable") == Some(&Value::Bool(false)) || !local_undo_ok {
        return Err((
            "bad_request".to_owned(),
            "Undo is unavailable for these file changes".to_owned(),
        ));
    }
    let state = raw_block
        .get("state")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("applied");
    let replay = raw_block.get("commandId").and_then(Value::as_str) == Some(command_id);
    if replay && state == target_state {
        return Ok(json!({
            "action": "idempotent_replay",
            "effect": raw_block.get("effect").cloned().unwrap_or(Value::Null),
            "sourceState": source_state,
            "targetState": target_state,
        }));
    }
    let block_task_id = raw_block
        .get("taskId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut needs_pending_write = false;
    let mut pending_projection = Value::Null;
    if !(replay && state == pending_state) {
        if state != source_state {
            return Err((
                "bad_request".to_owned(),
                format!("file changes are {state}; cannot {operation}"),
            ));
        }
        let mut next_block = raw_block.clone();
        next_block.insert("state".to_owned(), Value::String(pending_state.to_owned()));
        next_block.insert("commandId".to_owned(), Value::String(command_id.to_owned()));
        next_block.insert("error".to_owned(), Value::Null);
        let mut next_proj = projection;
        next_proj.insert("fileChanges".to_owned(), Value::Object(next_block));
        pending_projection = Value::Object(next_proj);
        needs_pending_write = true;
    }
    Ok(json!({
        "action": "proceed",
        "needsPendingWrite": needs_pending_write,
        "pendingProjection": pending_projection,
        "blockTaskId": block_task_id,
        "sourceState": source_state,
        "targetState": target_state,
    }))
}

/// Merge settled file-changes verdict into the current turn projection.
pub fn merge_file_changes_settlement(
    current: &Map<String, Value>,
    command_id: &str,
    state: &str,
    effect: Option<&Value>,
    error: Option<&Value>,
) -> Result<Map<String, Value>, String> {
    let mut projection = current
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(raw_block) = projection.get("fileChanges").and_then(Value::as_object) else {
        return Err("The file changes block disappeared before this command settled.".to_owned());
    };
    if raw_block.get("commandId").and_then(Value::as_str) != Some(command_id) {
        return Err("A newer file changes command replaced this command.".to_owned());
    }
    let mut block = raw_block.clone();
    block.insert("state".to_owned(), Value::String(state.to_owned()));
    if let Some(eff) = effect.filter(|v| !v.is_null()) {
        block.insert("effect".to_owned(), eff.clone());
    }
    if is_truthy(error) {
        block.insert("error".to_owned(), error.unwrap().clone());
    } else {
        block.remove("error");
    }
    projection.insert("fileChanges".to_owned(), Value::Object(block));
    Ok(projection)
}

/// Classify project file mutation result in `runtime._mutate_file_changes`.
pub fn classify_file_mutation_outcome(operation: &str, result: &Value) -> Value {
    let Some(outcome) = result.as_object() else {
        return json!({
            "kind": "fault",
            "message": "Project file command returned an invalid result",
        });
    };
    let failed: Vec<&Map<String, Value>> = outcome
        .get("details")
        .and_then(Value::as_object)
        .and_then(|d| d.get("failed"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    let reasons: String = failed
        .iter()
        .map(|row| {
            format!(
                "{}: {}",
                row.get("path")
                    .map(|v| v
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string()))
                    .unwrap_or_else(|| "None".to_owned()),
                row.get("reason")
                    .map(|v| v
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string()))
                    .unwrap_or_else(|| "None".to_owned()),
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    if failed
        .iter()
        .any(|row| row.get("refused") != Some(&Value::Bool(true)))
    {
        return json!({"kind": "fault", "message": format!("Could not {operation} {reasons}")});
    }
    if outcome.get("ok") == Some(&Value::Bool(false)) {
        if outcome.get("refused") != Some(&Value::Bool(true)) {
            return json!({
                "kind": "fault",
                "message": format!("Could not {operation} the turn's file changes: internal error"),
            });
        }
        let msg = outcome
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Project file command failed");
        return json!({"kind": "bad_request", "message": msg});
    }
    if operation == "undo" {
        if !failed.is_empty() {
            return json!({"kind": "bad_request", "message": format!("Could not undo {reasons}")});
        }
        if !is_truthy(outcome.get("undone")) {
            return json!({
                "kind": "bad_request",
                "message": "No recorded file changes remain to undo for this turn",
            });
        }
    }
    json!({"kind": "ok", "outcome": Value::Object(outcome.clone())})
}

/// Extract the `answer_guidance` anchor from a turn's `settlement.resumeOptions`.
pub fn answer_guidance_anchor(turn: &Map<String, Value>) -> Option<Value> {
    let options = turn
        .get("settlement")
        .and_then(Value::as_object)?
        .get("resumeOptions")
        .and_then(Value::as_array)?;
    for option in options {
        let Some(opt) = option.as_object() else {
            continue;
        };
        if opt.get("operation").and_then(Value::as_str) != Some("answer_guidance") {
            continue;
        }
        if let Some(anchor) = opt.get("anchor").and_then(Value::as_object) {
            if is_truthy(anchor.get("guidanceId")) {
                return Some(Value::Object(anchor.clone()));
            }
        }
    }
    None
}

/// Build the completed `ask_human` round for `_answer_guidance_executor_config`.
pub fn build_answered_guidance_round(
    gap_round: &Map<String, Value>,
    guidance_id: &str,
    response: &str,
) -> Value {
    let question = gap_round
        .get("guidanceQuestion")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_content = format!("Human response: {response}");
    let title: String = {
        let q: String = question.chars().take(2000).collect();
        if q.is_empty() {
            "Human Guidance".to_owned()
        } else {
            q
        }
    };
    let snippet: String = response.chars().take(2000).collect();
    let guidance_type = gap_round
        .get("guidanceType")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("free_text");
    let mut completed = gap_round.clone();
    completed.insert("status".to_owned(), Value::String("done".to_owned()));
    completed.insert(
        "toolContent".to_owned(),
        Value::String(tool_content.clone()),
    );
    completed.insert(
        "results".to_owned(),
        json!([{
            "toolName": "ask_human",
            "title": title,
            "snippet": snippet,
            "source": "HumanGuidance",
            "fetched": true,
            "fetchedChars": tool_content.chars().count(),
            "badge": "answered",
            "guidanceId": guidance_id,
            "question": question,
            "responseType": guidance_type,
            "userResponse": response,
        }]),
    );
    Value::Object(completed)
}

/// Carry `modifiedFileList` / `modifiedFiles` / `modifiedFilesTruncated` into resume config.
pub fn resume_checkpoint_file_fields(projection: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(files) = projection.get("modifiedFileList").and_then(Value::as_array) else {
        return out;
    };
    if files.is_empty() {
        return out;
    }
    let carried: Vec<Value> = files
        .iter()
        .filter(|item| match item {
            Value::Object(m) => !m.is_empty(),
            Value::String(s) => !s.is_empty(),
            _ => false,
        })
        .cloned()
        .collect();
    if carried.is_empty() {
        return out;
    }
    let count = match projection.get("modifiedFiles") {
        Some(Value::Number(n)) if !n.is_f64() => n
            .as_i64()
            .filter(|&c| c >= 0)
            .unwrap_or(carried.len() as i64),
        _ => carried.len() as i64,
    };
    out.insert(
        "checkpointModifiedFileList".to_owned(),
        Value::Array(carried),
    );
    if is_truthy(projection.get("modifiedFilesTruncated")) {
        out.insert(
            "checkpointModifiedFilesTruncated".to_owned(),
            Value::Bool(true),
        );
    }
    out.insert("checkpointModifiedFiles".to_owned(), Value::from(count));
    out
}

/// Carry `todoState`, `usage`, `usageComplete`, `apiRounds` into resume config.
pub fn resume_checkpoint_progress_fields(projection: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (src, dst) in [
        ("todoState", "checkpointTodoState"),
        ("usage", "checkpointUsage"),
        ("usageComplete", "checkpointUsageComplete"),
        ("apiRounds", "checkpointApiRounds"),
    ] {
        if let Some(val) = projection.get(src).filter(|v| !v.is_null()) {
            out.insert(dst.to_owned(), val.clone());
        }
    }
    out
}

/// Carry earlier attempts' display notes whose `attemptId` remains in `rounds`.
pub fn resume_checkpoint_note_fields(
    projection: &Map<String, Value>,
    rounds: &[Value],
) -> Map<String, Value> {
    let attempts: HashSet<&str> = rounds
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|r| r.get("attemptId").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .collect();
    let mut notes = Vec::new();
    if let Some(segments) = projection.get("segments").and_then(Value::as_array) {
        for seg in segments {
            let Some(so) = seg.as_object() else {
                continue;
            };
            if so.get("type").and_then(Value::as_str) != Some("system_note") {
                continue;
            }
            let Some(text) = so.get("text").and_then(Value::as_str) else {
                continue;
            };
            if let Some(aid) = so
                .get("attemptId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if !attempts.contains(aid) {
                    continue;
                }
            }
            let mut note = Map::new();
            note.insert(
                "kind".to_owned(),
                so.get("noteKind")
                    .filter(|v| is_truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| Value::String("system-intervention".to_owned())),
            );
            note.insert("text".to_owned(), Value::String(text.to_owned()));
            note.insert(
                "llmRound".to_owned(),
                so.get("llmRound").cloned().unwrap_or(Value::Null),
            );
            note.insert(
                "action".to_owned(),
                so.get("action")
                    .filter(|v| is_truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| Value::String("prompt".to_owned())),
            );
            for key in ["reason", "attemptId", "taskId", "blockId"] {
                if let Some(s) = so
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    note.insert(key.to_owned(), Value::String(s.to_owned()));
                }
            }
            notes.push(Value::Object(note));
        }
    }
    let mut out = Map::new();
    if !notes.is_empty() {
        out.insert("checkpointInjectedNotes".to_owned(), Value::Array(notes));
    }
    out
}

/// Merge resume checkpoint file, progress, and note fields together.
pub fn resume_checkpoint_carry_fields(
    projection: &Map<String, Value>,
    rounds: &[Value],
) -> Map<String, Value> {
    let mut out = resume_checkpoint_file_fields(projection);
    out.extend(resume_checkpoint_progress_fields(projection));
    out.extend(resume_checkpoint_note_fields(projection, rounds));
    out
}

/// Extract model switch source from parent turn's `contextSnapshot.snapshot.model`.
pub fn extract_resume_model_switch_from(parent_turn: Option<&Value>, new_model: &str) -> String {
    if new_model.is_empty() {
        return String::new();
    }
    let previous = parent_turn
        .and_then(Value::as_object)
        .and_then(|t| t.get("projection"))
        .and_then(Value::as_object)
        .and_then(|p| p.get("contextSnapshot"))
        .and_then(Value::as_object)
        .and_then(|c| c.get("snapshot"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !previous.is_empty() && previous != new_model {
        previous.to_owned()
    } else {
        String::new()
    }
}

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
    let user_id = obj.get("userId").and_then(Value::as_i64).unwrap_or(0);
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
    Ok(json!({
        "mode": "standard",
        "commandId": command_id,
        "operation": operation,
        "discardLaterTurnIds": discard_later_turn_ids,
        "humanResponse": human_response.cloned().unwrap_or(Value::Null),
    }))
}

/// Validate `answer_guidance` anchor / accepted replay response.
pub fn validate_answer_guidance_turn(
    answer_turn: &Map<String, Value>,
    accepted_answer: Option<&Value>,
    human_response: &str,
) -> Result<Value, (String, String)> {
    let anchor = answer_guidance_anchor(answer_turn);
    if let Some(acc) = accepted_answer.and_then(Value::as_object) {
        if acc.get("response").and_then(Value::as_str) != Some(human_response) {
            return Err((
                "humanResponse".to_owned(),
                "answer_guidance command already accepted a different response".to_owned(),
            ));
        }
        return Ok(json!({
            "answer": {
                "guidanceId": acc.get("guidanceId").and_then(Value::as_str).unwrap_or(""),
                "toolCallId": acc.get("toolCallId").and_then(Value::as_str).unwrap_or(""),
                "response": human_response,
            },
            "needsChoiceCheck": false,
        }));
    }
    let Some(anc) = anchor.and_then(|v| v.as_object().cloned()) else {
        return Err((
            "operation".to_owned(),
            "answer_guidance is not available for the current settlement".to_owned(),
        ));
    };
    Ok(json!({
        "answer": {
            "guidanceId": anc.get("guidanceId").and_then(Value::as_str).unwrap_or(""),
            "toolCallId": anc.get("toolCallId").and_then(Value::as_str).unwrap_or(""),
            "response": human_response,
        },
        "needsChoiceCheck": true,
    }))
}

/// Validate `update_turn` request parameters and collect authoritative plan fields to preserve.
pub fn validate_update_turn_request(
    body: &Map<String, Value>,
    current_projection: Option<&Value>,
) -> Result<Value, (String, String)> {
    let expected = body.get("expectedProjectionRevision");
    if expected.is_none() || expected.is_some_and(Value::is_null) {
        return Err((
            "expectedProjectionRevision".to_owned(),
            "expectedProjectionRevision required".to_owned(),
        ));
    }
    if !body.get("projection").is_some_and(Value::is_object) {
        return Err((
            "projection".to_owned(),
            "projection object required".to_owned(),
        ));
    }
    let mut preserved = Map::new();
    if let Some(cp) = current_projection.and_then(Value::as_object) {
        for field in ["proposedPlan", "planExecution"] {
            if let Some(v) = cp.get(field).filter(|v| v.is_object()) {
                preserved.insert(field.to_owned(), v.clone());
            }
        }
    }
    Ok(json!({"preservedPlanFields": Value::Object(preserved)}))
}

/// Prepare steer/queue delivery metadata for `_deliver_while_running`.
#[allow(clippy::too_many_arguments)]
pub fn prepare_deliver_while_running(
    data: &Map<String, Value>,
    input_projection: &Value,
    raw_message: &Value,
    conflict_turn: Option<&Value>,
    steer_block_prefix: &str,
) -> Value {
    let inject_mode = data
        .get("injectMode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if inject_mode != "steer" && inject_mode != "queue" {
        return json!({"active": false});
    }
    let user_message = input_projection.as_object();
    let command_id = data.get("commandId").and_then(Value::as_str).unwrap_or("");
    let block_id = format!("{steer_block_prefix}{command_id}");
    let attempt_id = conflict_turn
        .and_then(Value::as_object)
        .and_then(|t| t.get("currentAttemptId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let base_text = user_message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| input_projection.as_str().filter(|s| !s.is_empty()))
        .or_else(|| {
            raw_message
                .as_object()
                .and_then(|m| m.get("text"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    let steer_text =
        steer_text_with_reply_quotes(base_text, user_message.and_then(|m| m.get("replyQuotes")));
    let already_committed = turn_holds_steer(conflict_turn, &block_id);
    let pre_fallback = if inject_mode != "steer" {
        ""
    } else if steer_text.trim().is_empty() {
        "no_steer_text"
    } else if attempt_id.is_empty() {
        "no_live_attempt"
    } else {
        ""
    };
    json!({
        "active": true,
        "injectMode": inject_mode,
        "commandId": command_id,
        "blockId": block_id,
        "attemptId": attempt_id,
        "steerText": steer_text,
        "alreadyCommitted": already_committed,
        "preFallbackReason": pre_fallback,
    })
}

/// Build the `queue_binding` payload for `_deliver_while_running`.
#[allow(clippy::too_many_arguments)]
pub fn build_queue_binding_payload(
    raw_message: &Value,
    input_projection: &Value,
    steer_fallback_reason: &str,
    trusted_goal_objective: bool,
    kind_goal: &str,
    kind_real: &str,
    queue_id: &str,
    now_ms: i64,
) -> Value {
    let user_msg = input_projection.as_object();
    let mut queue_payload = if let Some(rm) = raw_message.as_object() {
        rm.clone()
    } else {
        let mut m = Map::new();
        let txt = user_msg
            .and_then(|u| u.get("content"))
            .filter(|v| is_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| {
                if input_projection.is_string() {
                    input_projection.clone()
                } else {
                    Value::String(String::new())
                }
            });
        m.insert("text".to_owned(), txt);
        m
    };
    if let Some(um) = user_msg {
        queue_payload.insert("_user_msg".to_owned(), Value::Object(um.clone()));
    }
    if !steer_fallback_reason.is_empty() {
        queue_payload.insert("_steerFallback".to_owned(), Value::Bool(true));
    }
    let goal_cont =
        trusted_goal_objective && is_truthy(user_msg.and_then(|u| u.get("_goalContinuation")));
    json!({
        "queueId": queue_id,
        "kind": if goal_cont { kind_goal } else { kind_real },
        "priority": 100,
        "createdAt": now_ms,
        "message": Value::Object(queue_payload),
    })
}

/// Validate `answer_guidance` gap round and parse journal resume timestamp floor.
pub fn validate_answer_guidance_gap_round(
    human_answer: &Value,
    gap_round: Option<&Value>,
    blocked_position: Option<usize>,
    blocked_reason: Option<&str>,
) -> Result<Value, String> {
    let Some(ans) = human_answer.as_object() else {
        return Err("answer_guidance requires a human answer".to_owned());
    };
    let response = ans.get("response").and_then(Value::as_str).unwrap_or("");
    let guidance_id = ans.get("guidanceId").and_then(Value::as_str).unwrap_or("");
    if response.is_empty() || guidance_id.is_empty() {
        return Err("answer_guidance requires a human answer".to_owned());
    }
    let Some(gap) = gap_round.and_then(Value::as_object) else {
        return Err("the interrupted question no longer matches this answer".to_owned());
    };
    if blocked_position.is_none()
        || blocked_reason != Some("missing_tool_result")
        || gap.get("toolName").and_then(Value::as_str) != Some("ask_human")
        || gap.get("status").and_then(Value::as_str) != Some("awaiting_human")
        || gap.get("guidanceId").and_then(Value::as_str) != Some(guidance_id)
    {
        return Err("the interrupted question no longer matches this answer".to_owned());
    }
    Ok(json!({"guidanceId": guidance_id, "response": response}))
}

/// Normalize `turn.createdAt` and `config.projectPath(s)` for journal resume file recovery.
pub fn normalize_journal_resume_floor(
    turn: &Map<String, Value>,
    config: &Map<String, Value>,
) -> Value {
    let raw_floor = match turn.get("createdAt") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    let floor = if raw_floor > 1e12 {
        raw_floor / 1000.0
    } else {
        raw_floor
    };
    let project_path = config
        .get("projectPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !floor.is_finite() || floor <= 0.0 || project_path.is_empty() {
        return json!({"active": false});
    }
    let project_paths = config
        .get("projectPaths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|v| is_truthy(Some(v)))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect::<Vec<_>>()
        });
    json!({
        "active": true,
        "floor": floor,
        "conversationId": turn.get("conversationId").and_then(Value::as_str).unwrap_or(""),
        "projectPath": project_path,
        "projectPaths": project_paths,
    })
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

/// Validate `create_turn` goal-recovery / review-continuity guards and abort floor.
#[allow(clippy::too_many_arguments)]
pub fn validate_create_turn_guards(
    autopilot: bool,
    input_has_goal_continuation: bool,
    request_started_at: f64,
    trusted_goal_objective: Option<&str>,
    trusted_goal_recovery_source: Option<&str>,
    trusted_goal_recovery_abort_after: Option<f64>,
    trusted_review_source_present: bool,
    trusted_dispatch_grant_created_at: Option<f64>,
    trusted_usage_recovery_revision_present: bool,
) -> Result<Value, String> {
    let trusted_goal_continuation =
        trusted_goal_objective.is_some_and(|s| !s.is_empty()) && input_has_goal_continuation;
    let mut updates = Map::new();
    let mut abort_ts = request_started_at;
    if let Some(src) = trusted_goal_recovery_source.filter(|s| !s.is_empty()) {
        if !trusted_goal_continuation || !autopilot {
            return Err("Goal recovery requires a trusted Goal continuation".to_owned());
        }
        updates.insert(
            "_goalRecoverySourceRunId".to_owned(),
            Value::String(src.to_owned()),
        );
        if let Some(ts) = trusted_goal_recovery_abort_after {
            updates.insert("_goalRecoveryAbortAfterTs".to_owned(), Value::from(ts));
            if ts != 0.0 && ts < abort_ts {
                abort_ts = ts;
            }
        }
    }
    if trusted_review_source_present && trusted_goal_recovery_source.is_none_or(|s| s.is_empty()) {
        return Err("Review continuity requires an accepted recovery source".to_owned());
    }
    if let Some(grant_ts) = trusted_dispatch_grant_created_at {
        if grant_ts < abort_ts {
            abort_ts = grant_ts;
        }
    }
    let strict_lane = trusted_goal_continuation
        || trusted_dispatch_grant_created_at.is_some()
        || trusted_usage_recovery_revision_present;
    Ok(json!({
        "trustedGoalContinuation": trusted_goal_continuation,
        "configUpdates": Value::Object(updates),
        "cancellationStartedAt": abort_ts,
        "strictLane": strict_lane,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steer_quotes_and_title_strip_match_python() {
        assert_eq!(
            steer_text_with_reply_quotes("go", Some(&json!(["line1\nline2", "   ", "q2"]))),
            "> line1\n> line2\n\n> q2\n\ngo"
        );
        let defs = prepare_create_turn_defaults(
            Some(&json!({"settings": {"theme": "dark", "_secret": 1}})),
            &json!({"autopilot": true}).as_object().unwrap().clone(),
            Some(&json!({"text": "<nt>Hello</nt> <NOTRANSLATE>World</NOTRANSLATE>"})),
            false,
            &["_secret".to_owned()].into_iter().collect(),
        )
        .unwrap();
        assert_eq!(defs["title"], "Hello World");
        assert!(defs["settings"].get("_secret").is_none());
        assert_eq!(defs["settings"]["autopilotEnabled"], true);
    }

    #[test]
    fn file_changes_transition_and_settlement() {
        let turn = json!({
            "projection": {
                "fileChanges": {
                    "state": "applied",
                    "files": [{"path": "a.py"}],
                    "taskId": "task-1"
                }
            }
        });
        let plan =
            plan_file_changes_transition("undo", "cmd-1", turn.as_object().unwrap(), true).unwrap();
        assert_eq!(plan["action"], "proceed");
        assert_eq!(plan["needsPendingWrite"], true);
        assert_eq!(plan["pendingProjection"]["fileChanges"]["state"], "undoing");
    }

    #[test]
    fn create_attempt_and_deliver_while_running_policies() {
        let bad = validate_create_attempt_request(
            json!({"commandId": "c1", "operation": "continue", "expectedProjectionRevision": 1, "humanResponse": "x"})
                .as_object()
                .unwrap(),
            false,
            100,
        );
        assert!(bad.is_err());

        let ok = validate_create_attempt_request(
            json!({"commandId": "c1", "operation": "answer_guidance", "expectedProjectionRevision": 1, "guidanceId": "g1", "humanResponse": "yes"})
                .as_object()
                .unwrap(),
            false,
            100,
        )
        .unwrap();
        assert_eq!(ok["mode"], "live_guidance");
        assert_eq!(ok["humanResponseValid"], true);

        let prep = prepare_deliver_while_running(
            json!({"injectMode": "steer", "commandId": "cmd-9"})
                .as_object()
                .unwrap(),
            &json!({"content": "do it", "replyQuotes": ["q1"]}),
            &Value::Null,
            Some(&json!({"currentAttemptId": "att-1"})),
            "injection:user-steer:",
        );
        assert_eq!(prep["active"], true);
        assert_eq!(prep["steerText"], "> q1\n\ndo it");
        assert_eq!(prep["blockId"], "injection:user-steer:cmd-9");
    }
}
