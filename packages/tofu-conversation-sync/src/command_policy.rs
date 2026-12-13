//! Pure command-service, runtime file-change outcome, and task-start policy
//! helpers, ported from `packages/tofu-conversation-sync/src`,
//! `packages/tofu-conversation-sync/src`, and `packages/tofu-conversation-sync/src`.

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

/// Extract authoritative plan fields (`proposedPlan`, `planExecution`) from a projection.
pub fn extract_preserved_plan_fields(current_projection: Option<&Value>) -> Map<String, Value> {
    let mut preserved = Map::new();
    if let Some(cp) = current_projection.and_then(Value::as_object) {
        for field in ["proposedPlan", "planExecution"] {
            if let Some(v) = cp.get(field).filter(|v| v.is_object()) {
                preserved.insert(field.to_owned(), v.clone());
            }
        }
    }
    preserved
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
    Ok(
        json!({"preservedPlanFields": Value::Object(extract_preserved_plan_fields(current_projection))}),
    )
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

/// Host-local file-change check matching `lib.project_mod.receipts.is_host_file_change`.
pub fn is_host_file_change(entry: &Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    let src_ok = match obj.get("source") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s == "local",
        _ => false,
    };
    let root = match obj.get("rootPath") {
        Some(Value::String(s)) => s.as_str(),
        _ => "",
    };
    src_ok && !root.starts_with("remote:")
}

/// Local undo availability matching `lib.conversation_sync.file_change_policy.local_undo_available`.
pub fn local_undo_available(files: &Value, truncated: bool) -> bool {
    if truncated {
        return false;
    }
    let Some(arr) = files.as_array() else {
        return false;
    };
    if arr.is_empty() {
        return false;
    }
    arr.iter().all(|row| {
        is_host_file_change(row)
            && row
                .as_object()
                .is_some_and(|o| o.get("undoAvailable") != Some(&Value::Bool(false)))
    })
}

/// Pure text check for `_owes_input_translation`.
pub fn owes_input_translation_text(projection: &Value) -> bool {
    let Some(obj) = projection.as_object() else {
        return false;
    };
    if is_truthy(obj.get("_translateDone")) {
        return false;
    }
    obj.get("content")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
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
#[allow(clippy::too_many_arguments)]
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

/// Assemble `create_turn_pair` kwargs for `create_turn` or `_deliver_while_running`.
#[allow(clippy::too_many_arguments)]
pub fn plan_create_turn_pair_args(
    data: &Map<String, Value>,
    command_id: &str,
    output_actor: &str,
    output_kind: &str,
    strict_lane: bool,
    request_started_at: f64,
    trusted_usage_recovery_revision: Option<i64>,
    expected_conversation_revision: Option<i64>,
    conversation_defaults: Option<&Value>,
    queue_binding: Option<&Value>,
) -> Value {
    let lane_id = data
        .get("laneId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    let run_id = data.get("runId").and_then(Value::as_str).unwrap_or("");
    let input_actor = data
        .get("inputActor")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("human");
    let input_kind = data
        .get("inputKind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("input");
    let mut kwargs = Map::new();
    kwargs.insert(
        "command_id".to_owned(),
        Value::String(command_id.to_owned()),
    );
    kwargs.insert("lane_id".to_owned(), Value::String(lane_id.to_owned()));
    kwargs.insert(
        "parent_turn_id".to_owned(),
        data.get("parentTurnId").cloned().unwrap_or(Value::Null),
    );
    kwargs.insert("kind".to_owned(), Value::String(output_kind.to_owned()));
    kwargs.insert(
        "output_actor".to_owned(),
        Value::String(output_actor.to_owned()),
    );
    kwargs.insert("run_id".to_owned(), Value::String(run_id.to_owned()));
    kwargs.insert(
        "input_actor".to_owned(),
        Value::String(input_actor.to_owned()),
    );
    kwargs.insert(
        "input_kind".to_owned(),
        Value::String(input_kind.to_owned()),
    );
    kwargs.insert(
        "conversation_defaults".to_owned(),
        conversation_defaults.cloned().unwrap_or(Value::Null),
    );
    kwargs.insert(
        "dispatch_mode".to_owned(),
        Value::String(crate::dispatch_contract::CONVERSATION_EXECUTOR_DISPATCH_MODE.to_owned()),
    );
    kwargs.insert(
        "input_presentation_id".to_owned(),
        Value::String(format!("{command_id}:input")),
    );
    kwargs.insert(
        "output_presentation_id".to_owned(),
        Value::String(format!("{command_id}:output")),
    );
    if let Some(qb) = queue_binding {
        kwargs.insert("queue_binding".to_owned(), qb.clone());
    } else {
        kwargs.insert(
            "require_parent_is_lane_tail".to_owned(),
            Value::Bool(is_truthy(data.get("requireParentIsLaneTail"))),
        );
        kwargs.insert(
            "expected_parent_projection_revision".to_owned(),
            trusted_usage_recovery_revision
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        kwargs.insert(
            "expected_conversation_revision".to_owned(),
            expected_conversation_revision
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        kwargs.insert(
            "require_parent_not_stopped".to_owned(),
            Value::Bool(is_truthy(data.get("requireParentNotStopped"))),
        );
        kwargs.insert("require_lane_idle".to_owned(), Value::Bool(strict_lane));
        kwargs.insert(
            "reject_if_human_queued".to_owned(),
            Value::Bool(strict_lane),
        );
    }
    let dispatch_patch = durable_dispatch_config(&Map::new(), request_started_at);
    json!({
        "kwargs": Value::Object(kwargs),
        "dispatchPatch": Value::Object(dispatch_patch),
    })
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

/// Validate `mutate_turn_file_changes` inputs and plan the transition in one pass.
pub fn plan_file_changes_command(
    operation: &str,
    body: &Map<String, Value>,
    turn: &Map<String, Value>,
    local_undo_override: Option<bool>,
) -> Value {
    if operation != "undo" && operation != "redo" {
        return json!({"ok": false, "kind": "value_error", "message": "invalid file changes operation"});
    }
    let command_id = body.get("commandId").and_then(Value::as_str).unwrap_or("");
    if command_id.is_empty() {
        return json!({"ok": false, "kind": "bad_request", "field": "commandId", "message": "commandId required"});
    }
    if body
        .get("expectedProjectionRevision")
        .is_none_or(Value::is_null)
    {
        return json!({"ok": false, "kind": "bad_request", "field": "expectedProjectionRevision", "message": "expectedProjectionRevision required"});
    }
    let local_undo_ok = local_undo_override.unwrap_or_else(|| {
        turn.get("projection")
            .and_then(Value::as_object)
            .and_then(|p| p.get("fileChanges"))
            .and_then(Value::as_object)
            .is_some_and(|fc| {
                let truncated = is_truthy(fc.get("truncated"));
                fc.get("files")
                    .is_some_and(|files| local_undo_available(files, truncated))
            })
    });
    match plan_file_changes_transition(operation, command_id, turn, local_undo_ok) {
        Ok(plan) => json!({
            "ok": true,
            "commandId": command_id,
            "plan": plan,
            "currentAttemptId": turn.get("currentAttemptId").and_then(Value::as_str).unwrap_or(""),
        }),
        Err((kind, msg)) => json!({"ok": false, "kind": kind, "message": msg}),
    }
}

/// Validate and normalize `create_lane` request body.
pub fn validate_create_lane_request(body: &Map<String, Value>) -> Result<Value, (String, String)> {
    let expected = body.get("expectedProjectionRevision");
    if expected.is_none() || expected.is_some_and(Value::is_null) {
        return Err((
            "expectedProjectionRevision".to_owned(),
            "expectedProjectionRevision required".to_owned(),
        ));
    }
    let str_or = |k: &str, default: &str| -> String {
        body.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default)
            .to_owned()
    };
    Ok(json!({
        "title": str_or("title", "Branch"),
        "anchor_text": str_or("anchorText", ""),
        "parent_selection": str_or("parentSelection", ""),
        "kind": str_or("kind", "branch"),
        "expected_projection_revision": expected.and_then(Value::as_i64).unwrap_or(0),
    }))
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

/// Shape committed or idempotent-replay steer response payload.
pub fn build_steer_response(
    committed: Option<&Map<String, Value>>,
    command_id: &str,
    block_id: &str,
    conversation_id: &str,
    already_committed: bool,
    fallback_revision: Option<i64>,
) -> Value {
    let mut out = Map::new();
    out.insert("steered".to_owned(), Value::Bool(true));
    if let Some(c) = committed {
        if already_committed {
            out.insert("idempotentReplay".to_owned(), Value::Bool(true));
        }
        let inj = c
            .get("injectionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(command_id);
        out.insert("injectionId".to_owned(), Value::String(inj.to_owned()));
        out.insert(
            "blockId".to_owned(),
            c.get("blockId").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "conversationId".to_owned(),
            Value::String(conversation_id.to_owned()),
        );
        out.insert(
            "conversationRevision".to_owned(),
            c.get("conversationRevision")
                .cloned()
                .unwrap_or(Value::Null),
        );
        if let Some(turn) = c.get("turn").filter(|v| !v.is_null()) {
            out.insert("latestTurn".to_owned(), turn.clone());
        }
    } else {
        out.insert("idempotentReplay".to_owned(), Value::Bool(true));
        out.insert(
            "injectionId".to_owned(),
            Value::String(command_id.to_owned()),
        );
        out.insert("blockId".to_owned(), Value::String(block_id.to_owned()));
        out.insert(
            "conversationId".to_owned(),
            Value::String(conversation_id.to_owned()),
        );
        out.insert(
            "conversationRevision".to_owned(),
            fallback_revision.map(Value::from).unwrap_or(Value::Null),
        );
    }
    Value::Object(out)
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

/// Assemble `execute_plan` `create_turn_pair` kwargs and dispatch config.
pub fn plan_execute_plan_turn_args(
    source: &Map<String, Value>,
    command_id: &str,
    turn_id: &str,
    handoff: &Value,
    request_started_at: f64,
) -> Value {
    let lane_id = source
        .get("laneId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    let dispatch_patch = durable_dispatch_config(&Map::new(), request_started_at);
    json!({
        "dispatchPatch": Value::Object(dispatch_patch),
        "kwargs": {
            "command_id": command_id,
            "input_projection": {"content": "", "planExecution": handoff},
            "lane_id": lane_id,
            "parent_turn_id": turn_id,
            "kind": "plan_execution_result",
            "output_actor": "assistant",
            "input_actor": "human",
            "input_kind": "plan_execution",
            "require_parent_is_lane_tail": true,
            "conversation_defaults": {
                "settings": {
                    "planMode": false,
                    "autopilotEnabled": false,
                    "activeFlow": "",
                    "imageGenMode": false,
                }
            },
            "dispatch_mode": crate::dispatch_contract::CONVERSATION_EXECUTOR_DISPATCH_MODE,
        }
    })
}

/// Consolidated Phase-2 planner for `create_turn`: validates guards, prepares
/// conversation defaults, resolves output identity, and builds `create_turn_pair` kwargs.
pub fn plan_create_turn_phase2(p: &Map<String, Value>) -> Result<Value, String> {
    let data = p
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing data".to_owned())?;
    let config_probe = p
        .get("config")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing config".to_owned())?;
    let command_id = p.get("command_id").and_then(Value::as_str).unwrap_or("");
    let request_started_at = p
        .get("request_started_at")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let guards = validate_create_turn_guards(
        config_probe.get("autopilot") == Some(&Value::Bool(true)),
        p.get("input_has_goal_continuation")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        request_started_at,
        p.get("trusted_goal_objective").and_then(Value::as_str),
        p.get("trusted_goal_recovery_source")
            .and_then(Value::as_str),
        p.get("trusted_goal_recovery_abort_after")
            .and_then(Value::as_f64),
        p.get("trusted_review_source_present")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        p.get("trusted_dispatch_grant_created_at")
            .and_then(Value::as_f64),
        p.get("trusted_usage_recovery_revision")
            .is_some_and(|v| !v.is_null()),
    )?;
    let private_keys: BTreeSet<String> = p
        .get("private_setting_keys")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let plan_mode = p.get("plan_mode").and_then(Value::as_bool).unwrap_or(false);
    let defaults = prepare_create_turn_defaults(
        p.get("raw_defaults").filter(|v| !v.is_null()),
        config_probe,
        p.get("raw_message").filter(|v| !v.is_null()),
        plan_mode,
        &private_keys,
    );
    let output_actor = p
        .get("output_actor_override")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            data.get("actor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("assistant");
    let output_kind = p
        .get("output_kind_override")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            data.get("kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("reply");
    let strict_lane = guards
        .get("strictLane")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pair = plan_create_turn_pair_args(
        data,
        command_id,
        output_actor,
        output_kind,
        strict_lane,
        request_started_at,
        p.get("trusted_usage_recovery_revision")
            .and_then(Value::as_i64),
        p.get("expected_conversation_revision")
            .and_then(Value::as_i64),
        None,
        None,
    );
    Ok(json!({
        "guards": guards,
        "conversationDefaults": defaults.map(Value::Object).unwrap_or(Value::Null),
        "outputActor": output_actor,
        "outputKind": output_kind,
        "pairKwargs": pair["kwargs"],
        "dispatchPatch": pair["dispatchPatch"],
    }))
}

/// Consolidated queued-delivery planner combining `build_queue_binding_payload`
/// and `plan_create_turn_pair_args` for `_deliver_while_running`.
pub fn plan_queued_delivery(p: &Map<String, Value>) -> Result<Value, String> {
    let data = p
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing data".to_owned())?;
    let qb = build_queue_binding_payload(
        p.get("raw_message").unwrap_or(&Value::Null),
        p.get("input_projection").unwrap_or(&Value::Null),
        p.get("steer_fallback_reason")
            .and_then(Value::as_str)
            .unwrap_or(""),
        p.get("trusted_goal_objective")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        p.get("kind_goal").and_then(Value::as_str).unwrap_or(""),
        p.get("kind_real").and_then(Value::as_str).unwrap_or(""),
        p.get("queue_id").and_then(Value::as_str).unwrap_or(""),
        p.get("now_ms").and_then(Value::as_i64).unwrap_or(0),
    );
    Ok(plan_create_turn_pair_args(
        data,
        p.get("command_id").and_then(Value::as_str).unwrap_or(""),
        p.get("output_actor")
            .and_then(Value::as_str)
            .unwrap_or("assistant"),
        p.get("output_kind")
            .and_then(Value::as_str)
            .unwrap_or("reply"),
        false,
        p.get("request_started_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        None,
        None,
        p.get("conversation_defaults").filter(|v| !v.is_null()),
        Some(&qb),
    ))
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
        assert_eq!(
            bad,
            Err((
                "humanResponse".to_owned(),
                "humanResponse is only valid for answer_guidance".to_owned()
            ))
        );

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

    #[test]
    fn local_undo_and_task_start_planners_match_contract() {
        assert!(local_undo_available(
            &json!([{"path": "a", "undoAvailable": 0}]),
            false
        ));
        assert!(!local_undo_available(
            &json!([{"path": "a", "undoAvailable": false}]),
            false
        ));
        assert!(!local_undo_available(
            &json!([{"path": "a", "source": "remote"}]),
            false
        ));
        assert!(!local_undo_available(
            &json!([{"path": "a", "rootPath": "remote:x"}]),
            false
        ));
        assert!(!local_undo_available(&json!([{"path": "a"}]), true));
        assert!(!local_undo_available(&json!([]), false));

        assert!(owes_input_translation_text(&json!({"content": "hi"})));
        assert!(!owes_input_translation_text(
            &json!({"content": "hi", "_translateDone": true})
        ));
        assert!(!owes_input_translation_text(&json!({"content": "   "})));

        let err_spec = build_attempt_start_error_spec(Some("timeout"), Some("retry"), Some("raw"));
        assert_eq!(err_spec["errorType"], "task_start_failed");
        assert_eq!(err_spec["kwargs"]["hint"], "retry");
        let err_no_hint = build_attempt_start_error_spec(Some("boom"), None, Some("raw"));
        assert_eq!(err_no_hint["kwargs"]["hint"], Value::Null);

        let start = plan_attempt_start(
            json!({"_needsStart": true, "turn": {"conversationId": "c1"}, "attempt": {"attemptId": "a1"}}).as_object().unwrap(),
            json!({"_goalRecoverySourceRunId": "r1", "_goalRecoveryAbortAfterTs": 50.0}).as_object().unwrap(),
            Some(100.0),
            120.0,
        ).unwrap();
        assert_eq!(start["active"], true);
        assert_eq!(start["abortAfterTs"], 50.0);

        let prep = plan_task_start_preparation(
            json!({"flowId": "f1", "autopilot": true, "_resumeModelSwitchFrom": "old", "model": "new"}).as_object().unwrap(),
            true,
            true,
            true,
            10.5,
            None,
        );
        assert_eq!(prep["flowSelected"], true);
        assert_eq!(prep["dropAutopilot"], true);
        assert_eq!(prep["abortTaskUpdates"]["_abort_reason"], "send_abort_race");
        assert_eq!(
            prep["externalRuntimeError"]["code"],
            "external_runtime_interactive_only"
        );
        assert_eq!(prep["fallbackEventKwargs"]["fallbackFrom"], "old");
        assert_eq!(prep["flowTaskUpdates"]["_flow_projection"], "flow");
        let prep_override = plan_task_start_preparation(
            json!({"flowId": "f1"}).as_object().unwrap(),
            false,
            false,
            true,
            1.0,
            Some(false),
        );
        assert!(prep_override["flowTaskUpdates"]
            .get("_flow_projection")
            .is_none());

        let lane = validate_create_lane_request(
            json!({"expectedProjectionRevision": 4, "title": ""})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(lane["title"], "Branch");
        assert_eq!(lane["expected_projection_revision"], 4);

        let restore = plan_restore_accepted_attempt(
            json!({}).as_object().unwrap(),
            json!({"turnId": "t1", "actor": "assistant", "kind": "reply", "settlement": {"cause": "restart_recovery"}}).as_object().unwrap(),
            json!({"conversationId": "c1", "turnId": "t1", "attemptId": "a1", "operation": "continue"}).as_object().unwrap(),
            &json!(7),
            Some(&[json!("c1"), json!("t1"), json!("a1")]),
            &["restart_recovery".to_owned()],
            false,
        ).unwrap();
        assert_eq!(restore["needsRepeatableCut"], true);
        assert_eq!(restore["needsResumeDigest"], true);
        assert_eq!(restore["needsJournalFileCarry"], true);

        let steer = build_steer_response(None, "cmd1", "blk1", "c1", true, Some(9));
        assert_eq!(steer["steered"], true);
        assert_eq!(steer["idempotentReplay"], true);
        assert_eq!(steer["conversationRevision"], 9);
    }

    #[test]
    fn phase2_planners_and_preserved_plan_fields() {
        let p2 = plan_create_turn_phase2(
            json!({
                "data": {"laneId": "main", "actor": "assistant", "kind": "reply"},
                "config": {"autopilot": true},
                "command_id": "cmd-2",
                "request_started_at": 100.0,
                "input_has_goal_continuation": true,
                "trusted_goal_objective": "ship it",
                "trusted_goal_recovery_source": "run-1",
                "trusted_goal_recovery_abort_after": 80.0,
                "raw_defaults": {"settings": {"theme": "dark", "_secret": 1}},
                "private_setting_keys": ["_secret"],
                "output_actor_override": "planner",
                "output_kind_override": "plan",
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(p2["guards"]["cancellationStartedAt"], 80.0);
        assert_eq!(p2["guards"]["strictLane"], true);
        assert_eq!(p2["outputActor"], "planner");
        assert_eq!(p2["outputKind"], "plan");
        assert_eq!(p2["pairKwargs"]["command_id"], "cmd-2");
        assert_eq!(p2["pairKwargs"]["require_lane_idle"], true);
        assert!(p2["conversationDefaults"]["settings"]
            .get("_secret")
            .is_none());

        let qd = plan_queued_delivery(
            json!({
                "data": {"laneId": "branch-1"},
                "raw_message": {"text": "next"},
                "input_projection": {"content": "next", "_goalContinuation": true},
                "steer_fallback_reason": "inbox_tombstoned",
                "trusted_goal_objective": true,
                "kind_goal": "goal_continuation",
                "kind_real": "real",
                "queue_id": "q-1",
                "now_ms": 1234,
                "command_id": "cmd-q",
                "output_actor": "assistant",
                "output_kind": "reply",
                "request_started_at": 10.0,
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(qd["kwargs"]["queue_binding"]["kind"], "goal_continuation");
        assert_eq!(
            qd["kwargs"]["queue_binding"]["message"]["_steerFallback"],
            true
        );

        let ctx = plan_task_start_context("c1", Some(&json!("t1")), Some(&json!("a1")), 7);
        assert_eq!(ctx["timingIdentity"]["user_id"], 7);
        assert_eq!(ctx["readTask"]["id"], "conversation-context:a1");

        let preserved = extract_preserved_plan_fields(Some(&json!({
            "proposedPlan": {"id": "p1"},
            "planExecution": {"status": "ok"},
            "other": 1
        })));
        assert_eq!(preserved.len(), 2);
        assert!(preserved.contains_key("proposedPlan"));
        assert!(preserved.contains_key("planExecution"));
    }

    #[test]
    fn owner_discard_routing_envelopes_scrubbing_and_create_turn_validation() {
        // durable_dispatch_config clamps negative timestamps to 0.
        let dur_neg = durable_dispatch_config(&Map::new(), -5.0);
        assert_eq!(
            dur_neg[ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY],
            0
        );
        let dur_pos = durable_dispatch_config(&Map::new(), 12.345);
        assert_eq!(
            dur_pos[ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY],
            12345
        );

        // owner_discard_acknowledgement enforces ownership and nonempty string Turn ids.
        assert_eq!(owner_discard_acknowledgement(&Map::new(), false), Ok(None));
        assert_eq!(
            owner_discard_acknowledgement(
                json!({"discardLaterTurnIds": ["t2"]}).as_object().unwrap(),
                false
            ),
            Err((
                "discardLaterTurnIds".to_owned(),
                "Only the owner's own request can discard later Turns".to_owned()
            ))
        );
        for bad in [
            json!({"discardLaterTurnIds": "t2"}),
            json!({"discardLaterTurnIds": [""]}),
            json!({"discardLaterTurnIds": [42]}),
        ] {
            assert_eq!(
                owner_discard_acknowledgement(bad.as_object().unwrap(), true),
                Err((
                    "discardLaterTurnIds".to_owned(),
                    "discardLaterTurnIds must list Turn ids".to_owned()
                ))
            );
        }
        assert_eq!(
            owner_discard_acknowledgement(
                json!({"discardLaterTurnIds": ["t2", "t3"]})
                    .as_object()
                    .unwrap(),
                true
            ),
            Ok(Some(vec!["t2".to_owned(), "t3".to_owned()]))
        );

        // model_routing_error_envelope_spec covers all 4 routing kinds + fallback and prefers modelRef.model_id.
        let cfg = json!({"model": "fallback-m", "modelRef": {"model_id": "pinned-m"}});
        for kind in [
            "model_route_unavailable",
            "model_registration_incomplete",
            "model_identity_pending",
            "model_not_found",
        ] {
            let env =
                model_routing_error_envelope_spec(kind, "raw-detail", cfg.as_object().unwrap());
            assert_eq!(env["kind"], "envelope");
            assert_eq!(env["errorType"], "task_start_failed");
            assert_eq!(env["kwargs"]["model"], "pinned-m");
            assert!(env["kwargs"]["detail"].as_str().unwrap().starts_with(kind));
        }
        assert_eq!(
            model_routing_error_envelope_spec(
                "other",
                "raw",
                json!({"model": "m1"}).as_object().unwrap()
            ),
            json!({"kind": "fallback", "model": "m1"})
        );

        // scrub_create_turn_config strips internal goal/dispatch/translation keys while keeping user keys.
        let scrubbed = scrub_create_turn_config(
            json!({
                "model": "m1",
                "_dispatchRequestStartedAtMs": 100,
                "_goalObjective": "x",
                "_goalRunId": "r1",
                "_goalRecoverySourceRunId": "r0",
                "_deferredInputTranslation": true
            })
            .as_object()
            .unwrap(),
        );
        assert_eq!(Value::Object(scrubbed), json!({"model": "m1"}));

        // validate_create_turn_input checks commandId, config object, and config.model string.
        assert_eq!(
            validate_create_turn_input(json!({}).as_object().unwrap()),
            Err(("commandId".to_owned(), "commandId required".to_owned()))
        );
        assert_eq!(
            validate_create_turn_input(
                json!({"commandId": "c1", "config": "bad"})
                    .as_object()
                    .unwrap()
            ),
            Err(("config".to_owned(), "config object required".to_owned()))
        );
        assert_eq!(
            validate_create_turn_input(
                json!({"commandId": "c1", "config": {"model": {"id": "x"}}})
                    .as_object()
                    .unwrap()
            ),
            Err((
                "config.model".to_owned(),
                "config.model must be a model ID string; pass a structured reference as config.modelRef".to_owned()
            ))
        );
        assert_eq!(
            validate_create_turn_input(
                json!({"commandId": "c1", "config": {"model": null}})
                    .as_object()
                    .unwrap()
            ),
            Ok("c1".to_owned())
        );

        // Long titles truncate at 60 chars with ellipsis; existing title is preserved.
        let long_text = "a".repeat(80);
        let defs = prepare_create_turn_defaults(
            Some(&json!({})),
            &Map::new(),
            Some(&json!({"text": long_text})),
            true,
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(defs["title"], format!("{}...", "a".repeat(60)));
        assert_eq!(defs["settings"]["planMode"], true);
        assert!(
            prepare_create_turn_defaults(None, &Map::new(), None, false, &BTreeSet::new())
                .is_none()
        );
    }

    #[test]
    fn append_settled_turn_and_execute_plan_enforce_authority_and_cas() {
        let reserved: BTreeSet<String> = ["_internal"].into_iter().map(str::to_owned).collect();
        let private: BTreeSet<String> = ["_secret"].into_iter().map(str::to_owned).collect();

        // normalize_append_settled_turn rejects missing fields and bad shapes.
        assert_eq!(
            normalize_append_settled_turn(json!({}).as_object().unwrap(), &reserved, &private),
            Err(("commandId".to_owned(), "commandId required".to_owned()))
        );
        assert_eq!(
            normalize_append_settled_turn(
                json!({"commandId": "c1"}).as_object().unwrap(),
                &reserved,
                &private
            ),
            Err(("actor".to_owned(), "actor required".to_owned()))
        );
        assert_eq!(
            normalize_append_settled_turn(
                json!({"commandId": "c1", "actor": "human", "projection": 5})
                    .as_object()
                    .unwrap(),
                &reserved,
                &private
            ),
            Err((
                "projection".to_owned(),
                "projection object required".to_owned()
            ))
        );
        assert_eq!(
            normalize_append_settled_turn(
                json!({"commandId": "c1", "actor": "human", "projection": {}, "settlement": 1})
                    .as_object()
                    .unwrap(),
                &reserved,
                &private
            ),
            Err((
                "settlement".to_owned(),
                "settlement object required".to_owned()
            ))
        );
        assert_eq!(
            normalize_append_settled_turn(
                json!({"commandId": "c1", "actor": "human", "projection": {}, "conversation": []})
                    .as_object()
                    .unwrap(),
                &reserved,
                &private
            ),
            Err((
                "conversation".to_owned(),
                "conversation object required".to_owned()
            ))
        );

        // Human turns strip both proposedPlan and planExecution; assistant turns keep proposedPlan only.
        let human_norm = normalize_append_settled_turn(
            json!({
                "commandId": "c1",
                "actor": "human",
                "projection": {"content": "hi", "proposedPlan": {"planId": "p1"}, "planExecution": {"x": 1}, "_internal": true},
                "conversation": {"settings": {"theme": "dark", "_secret": 1}}
            })
            .as_object()
            .unwrap(),
            &reserved,
            &private,
        )
        .unwrap();
        assert_eq!(human_norm["projection"], json!({"content": "hi"}));
        assert_eq!(
            human_norm["conversationDefaults"],
            json!({"settings": {"theme": "dark"}})
        );
        assert_eq!(human_norm["kind"], "ingested");
        assert_eq!(human_norm["status"], "completed");
        assert_eq!(human_norm["laneId"], "main");

        let asst_norm = normalize_append_settled_turn(
            json!({
                "commandId": "c2",
                "actor": "assistant",
                "projection": {"content": "plan", "proposedPlan": {"planId": "p1"}, "planExecution": {"x": 1}}
            })
            .as_object()
            .unwrap(),
            &reserved,
            &private,
        )
        .unwrap();
        assert_eq!(
            asst_norm["projection"]["proposedPlan"],
            json!({"planId": "p1"})
        );
        assert!(asst_norm["projection"].get("planExecution").is_none());

        // execute_plan request + source validation + config scrubbing + turn args.
        assert_eq!(
            validate_execute_plan_request(json!({}).as_object().unwrap()),
            Err(("commandId".to_owned(), "commandId required".to_owned()))
        );
        assert_eq!(
            validate_execute_plan_request(json!({"commandId": "c1"}).as_object().unwrap()),
            Err((
                "expectedProjectionRevision".to_owned(),
                "expectedProjectionRevision required".to_owned()
            ))
        );
        assert_eq!(
            validate_execute_plan_request(
                json!({"commandId": "c1", "expectedProjectionRevision": 2})
                    .as_object()
                    .unwrap()
            ),
            Err(("planId".to_owned(), "planId required".to_owned()))
        );
        assert_eq!(
            validate_execute_plan_request(
                json!({"commandId": "c1", "expectedProjectionRevision": 2, "planId": "p1", "contextMode": "bogus"})
                    .as_object()
                    .unwrap()
            ),
            Err((
                "contextMode".to_owned(),
                "contextMode must be current or fresh".to_owned()
            ))
        );
        assert_eq!(
            validate_execute_plan_request(
                json!({"commandId": "c1", "expectedProjectionRevision": 2, "planId": "p1", "contextMode": "fresh", "config": 9})
                    .as_object()
                    .unwrap()
            ),
            Err(("config".to_owned(), "config object required".to_owned()))
        );
        let req_ok = validate_execute_plan_request(
            json!({"commandId": "c1", "expectedProjectionRevision": 2, "planId": "p1", "contextMode": "current"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(req_ok["contextMode"], "current");

        let good_src = json!({
            "projectionRevision": 3,
            "actor": "planner",
            "status": "completed",
            "laneId": "lane-2",
            "projection": {"proposedPlan": {"planId": "p1", "text": "step 1"}}
        });
        assert_eq!(
            validate_execute_plan_source(good_src.as_object().unwrap(), 2, "p1"),
            Err((
                "conflict:stale_projection".to_owned(),
                "The proposed plan changed before execution was accepted.".to_owned()
            ))
        );
        assert_eq!(
            validate_execute_plan_source(good_src.as_object().unwrap(), 3, "p-other"),
            Err((
                "conflict:stale_projection".to_owned(),
                "The selected plan no longer matches the source turn.".to_owned()
            ))
        );
        let mut bad_actor = good_src.clone();
        bad_actor["actor"] = json!("human");
        assert_eq!(
            validate_execute_plan_source(bad_actor.as_object().unwrap(), 3, "p1"),
            Err((
                "bad_request".to_owned(),
                "plan source must be an assistant or planner turn".to_owned()
            ))
        );
        let mut running_src = good_src.clone();
        running_src["status"] = json!("running");
        assert_eq!(
            validate_execute_plan_source(running_src.as_object().unwrap(), 3, "p1"),
            Err((
                "bad_request".to_owned(),
                "plan source must be completed".to_owned()
            ))
        );
        let mut no_plan = good_src.clone();
        no_plan["projection"] = json!({});
        assert_eq!(
            validate_execute_plan_source(no_plan.as_object().unwrap(), 3, "p1"),
            Err((
                "bad_request".to_owned(),
                "turn has no authoritative proposed plan".to_owned()
            ))
        );
        let src_ok = validate_execute_plan_source(good_src.as_object().unwrap(), 3, "p1").unwrap();
        assert_eq!(src_ok["planText"], "step 1");

        let exec_cfg = prepare_execute_plan_config(
            json!({
                "model": "m1",
                "planMode": true,
                "autopilot": true,
                "flowId": "f1",
                "_goalRecoverySourceRunId": "r1"
            })
            .as_object()
            .unwrap(),
        );
        assert_eq!(exec_cfg["planMode"], false);
        assert_eq!(exec_cfg["humanGuidanceEnabled"], true);
        assert_eq!(exec_cfg["autopilot"], false);
        assert!(exec_cfg.get("flowId").is_none());
        assert!(exec_cfg.get("_goalRecoverySourceRunId").is_none());

        let turn_args = plan_execute_plan_turn_args(
            good_src.as_object().unwrap(),
            "cmd-ep",
            "t-plan",
            &json!({"planId": "p1"}),
            25.0,
        );
        assert_eq!(turn_args["kwargs"]["lane_id"], "lane-2");
        assert_eq!(turn_args["kwargs"]["require_parent_is_lane_tail"], true);
        assert_eq!(
            turn_args["dispatchPatch"][ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY],
            25000
        );
    }

    #[test]
    fn file_changes_undo_redo_settlement_and_mutation_outcomes() {
        // Invalid op / missing commandId / missing revision fail with exact kinds.
        let empty_turn = json!({});
        assert_eq!(
            plan_file_changes_command("delete", &Map::new(), empty_turn.as_object().unwrap(), None)
                ["kind"],
            "value_error"
        );
        assert_eq!(
            plan_file_changes_command("undo", &Map::new(), empty_turn.as_object().unwrap(), None)
                ["field"],
            "commandId"
        );
        assert_eq!(
            plan_file_changes_command(
                "undo",
                json!({"commandId": "c1"}).as_object().unwrap(),
                empty_turn.as_object().unwrap(),
                None
            )["field"],
            "expectedProjectionRevision"
        );

        // Full undo -> idempotent pending -> settlement -> idempotent replay -> redo cycle.
        let applied_turn = json!({
            "currentAttemptId": "att-1",
            "projection": {
                "fileChanges": {
                    "state": "applied",
                    "files": [{"path": "a.rs"}],
                    "taskId": "task-1"
                }
            }
        });
        // Cannot redo when already applied.
        assert_eq!(
            plan_file_changes_transition("redo", "c-redo", applied_turn.as_object().unwrap(), true),
            Err((
                "bad_request".to_owned(),
                "file changes are applied; cannot redo".to_owned()
            ))
        );
        // Undo unavailable refuses.
        assert_eq!(
            plan_file_changes_transition(
                "undo",
                "c-undo",
                applied_turn.as_object().unwrap(),
                false
            ),
            Err((
                "bad_request".to_owned(),
                "Undo is unavailable for these file changes".to_owned()
            ))
        );

        // Command planner computes local_undo_ok automatically from files.
        let cmd_ok = plan_file_changes_command(
            "undo",
            json!({"commandId": "c-undo", "expectedProjectionRevision": 1})
                .as_object()
                .unwrap(),
            applied_turn.as_object().unwrap(),
            None,
        );
        assert_eq!(cmd_ok["ok"], true);
        assert_eq!(cmd_ok["currentAttemptId"], "att-1");
        assert_eq!(cmd_ok["plan"]["needsPendingWrite"], true);

        let pending_turn = json!({"projection": cmd_ok["plan"]["pendingProjection"]});
        // Replaying the same commandId while undoing proceeds without rewriting pending state.
        let replay_pending =
            plan_file_changes_transition("undo", "c-undo", pending_turn.as_object().unwrap(), true)
                .unwrap();
        assert_eq!(replay_pending["action"], "proceed");
        assert_eq!(replay_pending["needsPendingWrite"], false);

        // Settlement fails when block disappeared or commandId was superseded.
        assert_eq!(
            merge_file_changes_settlement(
                json!({}).as_object().unwrap(),
                "c-undo",
                "undone",
                None,
                None
            ),
            Err("The file changes block disappeared before this command settled.".to_owned())
        );
        assert_eq!(
            merge_file_changes_settlement(
                pending_turn.as_object().unwrap(),
                "c-other",
                "undone",
                None,
                None
            ),
            Err("A newer file changes command replaced this command.".to_owned())
        );

        let settled_proj = merge_file_changes_settlement(
            pending_turn.as_object().unwrap(),
            "c-undo",
            "undone",
            Some(&json!({"undone": 1})),
            None,
        )
        .unwrap();
        assert_eq!(settled_proj["fileChanges"]["state"], "undone");
        assert!(settled_proj["fileChanges"].get("error").is_none());

        let settled_turn = json!({"projection": Value::Object(settled_proj)});
        // Replaying same commandId after target state reached returns idempotent_replay.
        let idemp =
            plan_file_changes_transition("undo", "c-undo", settled_turn.as_object().unwrap(), true)
                .unwrap();
        assert_eq!(idemp["action"], "idempotent_replay");
        assert_eq!(idemp["effect"], json!({"undone": 1}));

        // Redo from undone transitions to redoing.
        let redo =
            plan_file_changes_transition("redo", "c-redo", settled_turn.as_object().unwrap(), true)
                .unwrap();
        assert_eq!(redo["pendingProjection"]["fileChanges"]["state"], "redoing");
        assert_eq!(redo["targetState"], "applied");

        // classify_file_mutation_outcome covers fault, bad_request, and ok across undo/redo.
        assert_eq!(
            classify_file_mutation_outcome("undo", &Value::Null)["kind"],
            "fault"
        );
        assert_eq!(
            classify_file_mutation_outcome("undo", &json!({"ok": false, "refused": false}))["kind"],
            "fault"
        );
        assert_eq!(
            classify_file_mutation_outcome(
                "undo",
                &json!({"ok": false, "refused": true, "error": "conflict"})
            ),
            json!({"kind": "bad_request", "message": "conflict"})
        );
        assert_eq!(
            classify_file_mutation_outcome(
                "undo",
                &json!({"ok": true, "details": {"failed": [{"path": "a.rs", "reason": "dirty", "refused": false}]}})
            )["kind"],
            "fault"
        );
        assert_eq!(
            classify_file_mutation_outcome(
                "undo",
                &json!({"ok": true, "details": {"failed": [{"path": "a.rs", "reason": "dirty", "refused": true}]}})
            ),
            json!({"kind": "bad_request", "message": "Could not undo a.rs: dirty"})
        );
        assert_eq!(
            classify_file_mutation_outcome("undo", &json!({"ok": true, "undone": 0})),
            json!({"kind": "bad_request", "message": "No recorded file changes remain to undo for this turn"})
        );
        assert_eq!(
            classify_file_mutation_outcome("undo", &json!({"ok": true, "undone": 2}))["kind"],
            "ok"
        );
        assert_eq!(
            classify_file_mutation_outcome("redo", &json!({"ok": true}))["kind"],
            "ok"
        );
    }

    #[test]
    fn guidance_checkpoint_carry_delivery_guards_and_recovery_edge_paths() {
        // Guidance anchor, answer validation, replay conflict, gap round, and built round.
        let turn_with_anchor = json!({
            "settlement": {
                "resumeOptions": [
                    {"operation": "continue"},
                    {"operation": "answer_guidance", "anchor": {"guidanceId": "g-1", "toolCallId": "tc-1"}}
                ]
            }
        });
        assert_eq!(
            answer_guidance_anchor(turn_with_anchor.as_object().unwrap()),
            Some(json!({"guidanceId": "g-1", "toolCallId": "tc-1"}))
        );
        let fresh_ans =
            validate_answer_guidance_turn(turn_with_anchor.as_object().unwrap(), None, "proceed")
                .unwrap();
        assert_eq!(fresh_ans["needsChoiceCheck"], true);
        assert_eq!(fresh_ans["answer"]["guidanceId"], "g-1");

        // Accepted replay matches verbatim response and rejects conflicting response.
        let acc = json!({"guidanceId": "g-1", "toolCallId": "tc-1", "response": "proceed"});
        let replay_ok = validate_answer_guidance_turn(
            turn_with_anchor.as_object().unwrap(),
            Some(&acc),
            "proceed",
        )
        .unwrap();
        assert_eq!(replay_ok["needsChoiceCheck"], false);
        assert_eq!(
            validate_answer_guidance_turn(
                turn_with_anchor.as_object().unwrap(),
                Some(&acc),
                "abort"
            ),
            Err((
                "humanResponse".to_owned(),
                "answer_guidance command already accepted a different response".to_owned()
            ))
        );
        assert_eq!(
            validate_answer_guidance_turn(json!({}).as_object().unwrap(), None, "proceed"),
            Err((
                "operation".to_owned(),
                "answer_guidance is not available for the current settlement".to_owned()
            ))
        );

        // build_answered_guidance_round and validate_answer_guidance_gap_round.
        let gap = json!({
            "toolName": "ask_human",
            "status": "awaiting_human",
            "guidanceId": "g-1",
            "guidanceQuestion": "Ship?"
        });
        assert_eq!(
            validate_answer_guidance_gap_round(
                &json!({"guidanceId": "g-1", "response": "yes"}),
                Some(&gap),
                Some(0),
                Some("missing_tool_result")
            ),
            Ok(json!({"guidanceId": "g-1", "response": "yes"}))
        );
        assert_eq!(
            validate_answer_guidance_gap_round(
                &Value::Null,
                Some(&gap),
                Some(0),
                Some("missing_tool_result")
            ),
            Err("answer_guidance requires a human answer".to_owned())
        );
        assert_eq!(
            validate_answer_guidance_gap_round(
                &json!({"guidanceId": "g-1", "response": "yes"}),
                Some(&gap),
                None,
                Some("missing_tool_result")
            ),
            Err("the interrupted question no longer matches this answer".to_owned())
        );
        let built = build_answered_guidance_round(gap.as_object().unwrap(), "g-1", "yes");
        assert_eq!(built["status"], "done");
        assert_eq!(built["toolContent"], "Human response: yes");
        assert_eq!(built["results"][0]["badge"], "answered");
        assert_eq!(built["results"][0]["title"], "Ship?");

        // Resume checkpoint carry fields (files + progress + notes filtered by surviving attemptIds).
        let proj = json!({
            "modifiedFileList": ["a.rs", "", {"path": "b.rs"}, {}],
            "modifiedFiles": 5,
            "modifiedFilesTruncated": true,
            "todoState": [{"id": "1"}],
            "usage": {"total": 100},
            "usageComplete": false,
            "apiRounds": 3,
            "segments": [
                {"type": "system_note", "text": "kept", "attemptId": "a1", "reason": "r1"},
                {"type": "system_note", "text": "dropped", "attemptId": "a-gone"},
                {"type": "system_note", "text": "global", "noteKind": "warn", "action": "stop"}
            ]
        });
        let rounds = vec![json!({"attemptId": "a1"})];
        let carried = resume_checkpoint_carry_fields(proj.as_object().unwrap(), &rounds);
        assert_eq!(
            carried["checkpointModifiedFileList"],
            json!(["a.rs", {"path": "b.rs"}])
        );
        assert_eq!(carried["checkpointModifiedFiles"], 5);
        assert_eq!(carried["checkpointModifiedFilesTruncated"], true);
        assert_eq!(carried["checkpointApiRounds"], 3);
        let notes = carried["checkpointInjectedNotes"].as_array().unwrap();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0]["text"], "kept");
        assert_eq!(notes[1]["kind"], "warn");
        assert_eq!(notes[1]["action"], "stop");

        // Model switch detection & journal resume floor ms-vs-sec normalization.
        let parent = json!({"projection": {"contextSnapshot": {"snapshot": {"model": "m-old"}}}});
        assert_eq!(
            extract_resume_model_switch_from(Some(&parent), "m-new"),
            "m-old"
        );
        assert_eq!(extract_resume_model_switch_from(Some(&parent), "m-old"), "");
        assert_eq!(extract_resume_model_switch_from(Some(&parent), ""), "");

        let floor_ms = normalize_journal_resume_floor(
            json!({"createdAt": 1_700_000_000_000_i64, "conversationId": "c1"})
                .as_object()
                .unwrap(),
            json!({"projectPath": "/repo", "projectPaths": ["/repo", ""]})
                .as_object()
                .unwrap(),
        );
        assert_eq!(floor_ms["active"], true);
        assert_eq!(floor_ms["floor"], 1_700_000_000.0);
        assert_eq!(floor_ms["projectPaths"], json!(["/repo"]));
        assert_eq!(
            normalize_journal_resume_floor(
                json!({"createdAt": 0}).as_object().unwrap(),
                json!({"projectPath": "/repo"}).as_object().unwrap()
            ),
            json!({"active": false})
        );

        // parse_dispatchable_attempt_row handles string ms, fallback createdAt, and invalid shape.
        assert_eq!(
            parse_dispatchable_attempt_row(&Value::Null),
            Err("Dispatchable attempt has an invalid shape".to_owned())
        );
        let parsed_row = parse_dispatchable_attempt_row(&json!({
            "userId": 7,
            "turn": {"turnId": "t1"},
            "attempt": {"attemptId": "a1", "createdAt": 5000.0},
            "config": {"model": "m1", "_dispatchRequestStartedAtMs": "12000"}
        }))
        .unwrap();
        assert_eq!(parsed_row["abortAfterTs"], 12.0);
        assert!(parsed_row["runtimeConfig"]
            .get(ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY)
            .is_none());

        // Deliver-while-running preFallbackReason branches and alreadyCommitted.
        assert_eq!(
            prepare_deliver_while_running(
                json!({"injectMode": "other"}).as_object().unwrap(),
                &Value::Null,
                &Value::Null,
                None,
                "p:"
            ),
            json!({"active": false})
        );
        let no_text = prepare_deliver_while_running(
            json!({"injectMode": "steer", "commandId": "c1"})
                .as_object()
                .unwrap(),
            &json!({"content": "   "}),
            &Value::Null,
            Some(&json!({"currentAttemptId": "a1"})),
            "p:",
        );
        assert_eq!(no_text["preFallbackReason"], "no_steer_text");
        let no_attempt = prepare_deliver_while_running(
            json!({"injectMode": "steer", "commandId": "c1"})
                .as_object()
                .unwrap(),
            &json!({"content": "hi"}),
            &Value::Null,
            Some(&json!({"projection": {"_userSteerInjects": [{"blockId": "p:c1"}]}})),
            "p:",
        );
        assert_eq!(no_attempt["preFallbackReason"], "no_live_attempt");
        assert_eq!(no_attempt["alreadyCommitted"], true);

        // validate_create_turn_guards refuses untrusted recovery and review without recovery source.
        assert_eq!(
            validate_create_turn_guards(
                false,
                true,
                100.0,
                Some("obj"),
                Some("run-1"),
                None,
                false,
                None,
                false
            ),
            Err("Goal recovery requires a trusted Goal continuation".to_owned())
        );
        assert_eq!(
            validate_create_turn_guards(true, false, 100.0, None, None, None, true, None, false),
            Err("Review continuity requires an accepted recovery source".to_owned())
        );
        let guarded = validate_create_turn_guards(
            true,
            true,
            100.0,
            Some("obj"),
            Some("run-1"),
            Some(90.0),
            true,
            Some(70.0),
            false,
        )
        .unwrap();
        assert_eq!(guarded["cancellationStartedAt"], 70.0);
        assert_eq!(guarded["strictLane"], true);

        // plan_restore_accepted_attempt binding mismatch & plan_attempt_start missing identity.
        assert_eq!(
            plan_restore_accepted_attempt(
                &Map::new(),
                json!({}).as_object().unwrap(),
                json!({"conversationId": "c1", "turnId": "t1", "attemptId": "a1"})
                    .as_object()
                    .unwrap(),
                &json!(1),
                Some(&[json!("c1"), json!("t1"), json!("a-wrong")]),
                &[],
                false
            ),
            Err("Detect command references a different accepted attempt".to_owned())
        );
        assert_eq!(
            plan_attempt_start(
                json!({"_needsStart": false}).as_object().unwrap(),
                &Map::new(),
                None,
                10.0
            ),
            Ok(json!({"active": false}))
        );
        assert_eq!(
            plan_attempt_start(
                json!({"_needsStart": true}).as_object().unwrap(),
                &Map::new(),
                None,
                10.0
            ),
            Err("Accepted attempt is missing its identity".to_owned())
        );

        // validate_update_turn_request & phase2 missing data/config.
        assert_eq!(
            validate_update_turn_request(json!({}).as_object().unwrap(), None),
            Err((
                "expectedProjectionRevision".to_owned(),
                "expectedProjectionRevision required".to_owned()
            ))
        );
        assert_eq!(
            validate_update_turn_request(
                json!({"expectedProjectionRevision": 1, "projection": "bad"})
                    .as_object()
                    .unwrap(),
                None
            ),
            Err((
                "projection".to_owned(),
                "projection object required".to_owned()
            ))
        );
        assert_eq!(
            plan_create_turn_phase2(json!({}).as_object().unwrap()),
            Err("missing data".to_owned())
        );
        assert_eq!(
            plan_create_turn_phase2(json!({"data": {}}).as_object().unwrap()),
            Err("missing config".to_owned())
        );
        assert_eq!(
            plan_queued_delivery(json!({}).as_object().unwrap()),
            Err("missing data".to_owned())
        );
    }
}
