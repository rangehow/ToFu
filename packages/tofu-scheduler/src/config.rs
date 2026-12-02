//! Pure-Rust continuation policy capture/replay, scheduled task config assembly,
//! and turn-dispatch preparation & outcome classification.

use serde_json::{json, Map, Value};

use crate::authority::json_truthy;
use crate::contract::{
    RpcError, CONTINUATION_POLICY_KEYS, CONTINUATION_TOOL_CHOICES, PREFERENCE_BLOCKS,
};

pub fn capture_continuation_policy(config: &Value) -> Value {
    let Some(map) = config.as_object() else {
        return json!({});
    };
    let mut out = Map::new();
    for key in CONTINUATION_POLICY_KEYS {
        if let Some(val) = map.get(key) {
            if !PREFERENCE_BLOCKS.contains(&key) || val.is_object() {
                out.insert(key.to_owned(), val.clone());
            }
        }
    }
    Value::Object(out)
}

pub fn continuation_policy(tools_config: &Value) -> Value {
    let Some(map) = tools_config.as_object() else {
        return json!({});
    };
    let has_model =
        map.get("model").is_some_and(json_truthy) || map.get("modelRef").is_some_and(json_truthy);
    if !has_model {
        return json!({});
    }
    let mut policy = Map::new();
    policy.insert("modelRef".into(), Value::Null);
    policy.insert("preferredProviderId".into(), json!(""));
    policy.insert("routing".into(), json!({}));
    policy.insert("thinkingDepth".into(), Value::Null);
    for key in CONTINUATION_POLICY_KEYS {
        if let Some(val) = map.get(key) {
            policy.insert(key.to_owned(), val.clone());
        }
    }
    if !policy.contains_key("preset") {
        let preset = policy
            .get("model")
            .filter(|v| json_truthy(v))
            .cloned()
            .unwrap_or_else(|| json!(""));
        policy.insert("preset".into(), preset);
    }
    Value::Object(policy)
}

pub fn extract_continuation_tools_config(parent_config: &Value) -> Value {
    let mut out = Map::new();
    if let Some(parent_map) = parent_config.as_object() {
        for key in CONTINUATION_TOOL_CHOICES {
            if let Some(val) = parent_map.get(key) {
                out.insert(key.to_owned(), val.clone());
            }
        }
    }
    if let Value::Object(policy) = capture_continuation_policy(parent_config) {
        for (k, v) in policy {
            out.insert(k, v);
        }
    }
    Value::Object(out)
}

fn tool_or_conv(tools_config: &Value, conv_settings: &Value, key: &str, default: Value) -> Value {
    if let Some(val) = tools_config.as_object().and_then(|m| m.get(key)) {
        return val.clone();
    }
    if let Some(val) = conv_settings.as_object().and_then(|m| m.get(key)) {
        return val.clone();
    }
    default
}

/// Pure merge of `tools_config`, `conv_settings`, and already-resolved
/// `conversation` config (from `resolve_conv_config`).
pub fn assemble_task_config(
    tools_config: &Value,
    conv_settings: &Value,
    conversation: &Value,
) -> Value {
    let model = conversation
        .get("modelRef")
        .and_then(Value::as_object)
        .and_then(|m| m.get("model_id"))
        .filter(|v| json_truthy(v))
        .cloned()
        .unwrap_or_else(|| {
            conversation
                .get("model")
                .cloned()
                .unwrap_or_else(|| json!(""))
        });

    let thinking_enabled = match conversation.get("thinkingEnabled") {
        None | Some(Value::Null) => Value::Bool(true),
        Some(v) => v.clone(),
    };

    json!({
        "model": model,
        "preset": model,
        "modelRef": conversation.get("modelRef").cloned().unwrap_or(Value::Null),
        "preferredProviderId": conversation.get("preferredProviderId").cloned().unwrap_or_else(|| json!("")),
        "routing": conversation.get("routing").cloned().unwrap_or_else(|| json!({})),
        "thinkingDepth": conversation.get("thinkingDepth").cloned().unwrap_or(Value::Null),
        "thinkingEnabled": thinking_enabled,
        "projectPaths": conversation.get("projectPaths").cloned().unwrap_or_else(|| json!([])),
        "readOnlyPaths": conversation.get("readOnlyPaths").cloned().unwrap_or_else(|| json!([])),
        "disabledTools": conversation.get("disabledTools").cloned().unwrap_or_else(|| json!([])),
        "autoApply": conversation.get("autoApply").cloned().unwrap_or(Value::Bool(false)),
        "autopilot": false,
        "autopilotEnabled": false,
        "desktopEnabled": false,
        "humanGuidanceEnabled": false,
        "convDesktopEnabled": conversation.get("convDesktopEnabled").cloned().unwrap_or(Value::Bool(false)),
        "searchMode": tool_or_conv(tools_config, conv_settings, "searchMode", json!("multi")),
        "fetchEnabled": tool_or_conv(tools_config, conv_settings, "fetchEnabled", json!(true)),
        "projectPath": tool_or_conv(tools_config, conv_settings, "projectPath", json!("")),
        "codeExecEnabled": tool_or_conv(tools_config, conv_settings, "codeExecEnabled", json!(false)),
        "browserEnabled": tool_or_conv(tools_config, conv_settings, "browserEnabled", json!(false)),
        "browserClientId": tool_or_conv(tools_config, conv_settings, "browserClientId", json!("")),
        "memoryEnabled": tool_or_conv(tools_config, conv_settings, "memoryEnabled", json!(true)),
        "imageGenEnabled": tool_or_conv(tools_config, conv_settings, "imageGenEnabled", json!(false)),
        "schedulerEnabled": true,
        "autoTranslate": tool_or_conv(tools_config, conv_settings, "autoTranslate", json!(false)),
        "uiLang": tool_or_conv(tools_config, conv_settings, "uiLang", json!("")),
    })
}

pub fn validate_swarm_continuation_overrides(
    tools_config: &Value,
    overrides: &Value,
) -> Result<(), String> {
    if json_truthy(tools_config) {
        return Err("Swarm continuation accepts only its fixed control overrides".to_owned());
    }
    if let Some(map) = overrides.as_object() {
        for (k, v) in map {
            let valid = match k.as_str() {
                "_swarmAutoContinue" => matches!(v, Value::Bool(true)),
                "schedulerEnabled" => matches!(v, Value::Bool(false)),
                _ => false,
            };
            if !valid {
                return Err(
                    "Swarm continuation accepts only its fixed control overrides".to_owned(),
                );
            }
        }
    }
    Ok(())
}

/// Validate inputs and normalize `tools_config` + `projection` + `kind` +
/// `initiator` for `dispatch_scheduled_turn`.
pub fn prepare_turn_dispatch(
    user_id: i64,
    command_id: &str,
    user_message: &Value,
    tools_config: &Value,
    turn_kind: &str,
) -> Result<Value, RpcError> {
    if user_id < 1 {
        return Err(RpcError::value("A positive scheduler owner is required"));
    }
    if command_id.is_empty() {
        return Err(RpcError::value("A stable scheduler command id is required"));
    }
    let (parsed_tools, invalid_tools_config) = match tools_config {
        Value::String(s) => {
            let source = if s.is_empty() { "{}" } else { s.as_str() };
            match serde_json::from_str::<Value>(source) {
                Ok(Value::Object(m)) => (Value::Object(m), false),
                Ok(_) | Err(_) => (json!({}), true),
            }
        }
        Value::Object(m) => (Value::Object(m.clone()), false),
        Value::Null => (json!({}), false),
        _ => (json!({}), false),
    };
    let mut projection = user_message.as_object().cloned().unwrap_or_default();
    projection.remove("role");
    let (initiator, default_kind) = if projection.get("_timer").is_some_and(json_truthy) {
        (Some("timer"), "timer_reply")
    } else if projection.get("_proactive").is_some_and(json_truthy) {
        (Some("proactive"), "proactive_reply")
    } else {
        (None, "scheduled_reply")
    };
    let kind = if !turn_kind.is_empty() {
        turn_kind
    } else {
        default_kind
    };
    Ok(json!({
        "parsed_tools": parsed_tools,
        "invalid_tools_config": invalid_tools_config,
        "projection": Value::Object(projection),
        "initiator": initiator,
        "kind": kind,
    }))
}

pub fn classify_turn_outcome(outcome: &Value) -> Value {
    let replayed = outcome.get("idempotentReplay").is_some_and(json_truthy);
    if outcome.get("steered").is_some_and(json_truthy) {
        let block_id = outcome.get("blockId").and_then(Value::as_str).unwrap_or("");
        return json!({
            "disposition": "steered",
            "task_id": "",
            "queue_id": "",
            "input_turn_id": "",
            "replayed": replayed,
            "block_id": block_id,
            "position": Value::Null,
        });
    }
    let queue_id = outcome.get("queueId").and_then(Value::as_str).unwrap_or("");
    let input_turn_id = outcome
        .get("submittedTurn")
        .and_then(|t| t.get("turnId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if outcome.get("queued").is_some_and(json_truthy) && !queue_id.is_empty() {
        return json!({
            "disposition": "queued",
            "task_id": "",
            "queue_id": queue_id,
            "input_turn_id": input_turn_id,
            "replayed": replayed,
            "block_id": "",
            "position": outcome.get("position").cloned().unwrap_or(Value::Null),
        });
    }
    let task_id = outcome
        .get("attempt")
        .and_then(|a| a.get("taskId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if task_id.is_empty() {
        return json!({
            "disposition": "start_failed",
            "task_id": "",
            "queue_id": "",
            "input_turn_id": "",
            "replayed": replayed,
            "block_id": "",
            "position": Value::Null,
        });
    }
    json!({
        "disposition": "started",
        "task_id": task_id,
        "queue_id": "",
        "input_turn_id": input_turn_id,
        "replayed": replayed,
        "block_id": "",
        "position": Value::Null,
    })
}

/// Validate swarm overrides and produce sanitized conversation settings for `resolve_conv_config`.
pub fn prepare_swarm_settings(
    settings: &Value,
    tools_config: &Value,
    overrides: &Value,
) -> Result<Value, String> {
    validate_swarm_continuation_overrides(tools_config, overrides)?;
    let desktop_enabled = settings.get("desktopEnabled").is_some_and(json_truthy);
    let mut sanitized = settings.as_object().cloned().unwrap_or_default();
    sanitized.insert("activeFlow".into(), json!(""));
    sanitized.insert("autopilotEnabled".into(), Value::Bool(false));
    sanitized.insert("desktopEnabled".into(), Value::Bool(false));
    sanitized.insert("humanGuidanceEnabled".into(), Value::Bool(false));
    sanitized.insert("schedulerEnabled".into(), Value::Bool(false));
    Ok(json!({
        "conv_settings": Value::Object(sanitized),
        "conv_desktop_enabled": desktop_enabled,
    }))
}

/// Build the `conversation_turn_commands.create_turn` request body.
#[allow(clippy::too_many_arguments)]
pub fn build_create_turn_request(
    command_id: &str,
    projection: &Value,
    task_config: &Value,
    kind: &str,
    input_actor: &str,
    input_kind: &str,
    parent_turn_id: Option<&Value>,
    require_parent_is_lane_tail: bool,
    require_parent_not_stopped: bool,
    inject_mode: &str,
) -> Value {
    let mut req = Map::new();
    req.insert("commandId".into(), json!(command_id));
    req.insert("inputTurn".into(), projection.clone());
    req.insert("config".into(), task_config.clone());
    req.insert("kind".into(), json!(kind));
    req.insert("actor".into(), json!("assistant"));
    req.insert("inputActor".into(), json!(input_actor));
    req.insert("inputKind".into(), json!(input_kind));
    req.insert(
        "parentTurnId".into(),
        parent_turn_id.cloned().unwrap_or(Value::Null),
    );
    req.insert(
        "requireParentIsLaneTail".into(),
        Value::Bool(require_parent_is_lane_tail),
    );
    req.insert(
        "requireParentNotStopped".into(),
        Value::Bool(require_parent_not_stopped),
    );
    if !inject_mode.is_empty() {
        req.insert("injectMode".into(), json!(inject_mode));
    }
    Value::Object(req)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuation_policy_captures_only_mapping_preference_blocks() {
        let captured = capture_continuation_policy(&json!({
            "model": "gpt-x",
            "tools": ["not-a-map"],
            "cache": {"ttl": 60},
            "ignored": 123,
        }));
        assert_eq!(captured, json!({"model": "gpt-x", "cache": {"ttl": 60}}));
        let replayed = continuation_policy(&captured);
        assert_eq!(replayed["model"], "gpt-x");
        assert_eq!(replayed["preset"], "gpt-x");
        assert_eq!(replayed["modelRef"], Value::Null);
    }

    #[test]
    fn turn_dispatch_classification_covers_all_outcomes() {
        assert_eq!(
            classify_turn_outcome(
                &json!({"steered": true, "blockId": "b1", "idempotentReplay": true})
            )["disposition"],
            "steered"
        );
        assert_eq!(
            classify_turn_outcome(
                &json!({"queued": true, "queueId": "q1", "submittedTurn": {"turnId": "t1"}})
            )["disposition"],
            "queued"
        );
        assert_eq!(
            classify_turn_outcome(&json!({"attempt": {"taskId": "task-1"}}))["disposition"],
            "started"
        );
        assert_eq!(
            classify_turn_outcome(&json!({}))["disposition"],
            "start_failed"
        );
    }
}
