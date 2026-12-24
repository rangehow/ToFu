use std::collections::BTreeSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::settings_policy::public_conversation_defaults;

use super::*;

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

fn re_notranslate() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)</?(?:notranslate|nt)>").expect("valid static regex"))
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
            let cleaned = re_notranslate().replace_all(raw_text, "");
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

/// Validate `create_turn` goal-recovery / review-continuity guards and abort floor.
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

/// Assemble `create_turn_pair` kwargs for `create_turn` or `_deliver_while_running`.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_create_turn_defaults_strips_notranslate_tags_consistently() {
        let cfg = Map::new();
        let private_keys = BTreeSet::new();

        for _ in 0..3 {
            let defs = prepare_create_turn_defaults(
                Some(&json!({})),
                &cfg,
                Some(&json!({
                    "text": "<nt>Alpha</NT> <NoTranslate>Beta</NOTRANSLATE> <b>ok</b>"
                })),
                false,
                &private_keys,
            )
            .expect("defaults object");
            assert_eq!(defs["title"], "Alpha Beta <b>ok</b>");
        }

        let empty_after_strip = prepare_create_turn_defaults(
            Some(&json!({})),
            &cfg,
            Some(&json!({"text": "<nt></nt><NOTRANSLATE></NOTRANSLATE>"})),
            false,
            &private_keys,
        )
        .expect("defaults object");
        assert!(empty_after_strip.get("title").is_none());

        let exact_60 = format!("<nt>{}</nt>", "x".repeat(60));
        let defs_60 = prepare_create_turn_defaults(
            Some(&json!({})),
            &cfg,
            Some(&json!({"text": exact_60})),
            false,
            &private_keys,
        )
        .expect("defaults object");
        assert_eq!(defs_60["title"], "x".repeat(60));

        let over_60 = format!("<notranslate>{}</notranslate>", "x".repeat(61));
        let defs_61 = prepare_create_turn_defaults(
            Some(&json!({})),
            &cfg,
            Some(&json!({"text": over_60})),
            false,
            &private_keys,
        )
        .expect("defaults object");
        assert_eq!(defs_61["title"], format!("{}...", "x".repeat(60)));

        let kept = prepare_create_turn_defaults(
            Some(&json!({"title": "Existing"})),
            &cfg,
            Some(&json!({"text": "<nt>Ignored</nt>"})),
            false,
            &private_keys,
        )
        .expect("defaults object");
        assert_eq!(kept["title"], "Existing");
    }
}
