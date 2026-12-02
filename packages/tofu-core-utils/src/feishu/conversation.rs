//! Pure-Rust canonical turn/exchange payload formatting for `lib/feishu/conversation.py`.

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::feishu::{char_slice_prefix, opt_bool, opt_str};

fn value_to_string_or_empty(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn parse_owner_id(val: Option<&Value>) -> CoreUtilsResult<i64> {
    let parsed = match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        _ => None,
    };
    match parsed {
        Some(id) if id >= 1 => Ok(id),
        _ => Err(CoreUtilsError::value_error(
            "Feishu persistence requires a positive owner id",
        )),
    }
}

/// Validate and format canonical turn-pair creation arguments for one completed Feishu exchange.
pub(crate) fn op_prepare_exchange(payload: &Value) -> CoreUtilsResult<Value> {
    let owner_id = parse_owner_id(payload.get("owner_user_id"))?;
    let open_id = opt_str(payload, "open_id").unwrap_or_default();
    let is_owner = opt_bool(payload, "is_owner").unwrap_or(false);
    let conversation_id = opt_str(payload, "conversation_id").unwrap_or_default();
    let fallback_model = opt_str(payload, "fallback_model").unwrap_or_default();

    let mut submitted = payload
        .get("user_message")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    submitted.remove("role");
    submitted.insert("_channel".into(), Value::String("feishu".into()));

    let mut answer = payload
        .get("assistant_message")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    answer.remove("role");
    answer.insert("_channel".into(), Value::String("feishu".into()));

    let source_message_id = {
        let from_id = value_to_string_or_empty(submitted.get("id"));
        if !from_id.is_empty() {
            from_id
        } else {
            value_to_string_or_empty(submitted.get("_msgId"))
        }
    };
    if source_message_id.is_empty() {
        return Err(CoreUtilsError::value_error(
            "Feishu persistence requires a stable source message id",
        ));
    }

    let model = {
        let answer_model = value_to_string_or_empty(answer.get("model"));
        if !answer_model.is_empty() {
            answer_model
        } else {
            fallback_model.to_owned()
        }
    };

    let external_sender = match payload.get("sender_identity") {
        Some(Value::Object(obj)) => Value::Object(obj.clone()),
        _ => json!({
            "channel": "feishu",
            "openId": open_id,
            "owner": is_owner,
        }),
    };

    let config = json!({
        "model": model,
        "preset": model,
        "userId": owner_id,
        "_turnOwnerUserId": owner_id,
        "_externalChannel": "feishu",
        "_externalSender": external_sender,
    });

    let raw_title = {
        let content_str = value_to_string_or_empty(submitted.get("content"));
        if content_str.is_empty() {
            "Feishu".to_owned()
        } else {
            content_str
        }
    };
    let title = char_slice_prefix(&raw_title, 80).to_owned();
    let input_actor = if is_owner { "human" } else { "virtual_user" };

    Ok(json!({
        "owner_id": owner_id,
        "conversation_id": conversation_id,
        "command_id": format!("feishu:{source_message_id}"),
        "input_projection": Value::Object(submitted),
        "answer": Value::Object(answer),
        "model": model,
        "config": config,
        "kind": "feishu_reply",
        "input_actor": input_actor,
        "input_kind": "feishu_input",
        "conversation_defaults": {
            "allowCreate": true,
            "title": title,
            "settings": { "model": model, "source": "feishu" },
        },
    }))
}

/// Build the synthetic terminal task and done event recorded for a persisted Feishu exchange.
pub(crate) fn op_build_exchange_task(payload: &Value) -> CoreUtilsResult<Value> {
    let attempt_id = opt_str(payload, "attempt_id").unwrap_or_default();
    let turn_id = payload.get("turn_id").cloned().unwrap_or(Value::Null);
    let conversation_id = opt_str(payload, "conversation_id").unwrap_or_default();
    let owner_id = parse_owner_id(payload.get("owner_id"))?;
    let model = opt_str(payload, "model").unwrap_or_default();
    let config = payload
        .get("config")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let answer = payload.get("answer").and_then(Value::as_object);

    let synthetic_task_id = format!("feishu:{attempt_id}");
    let content = value_to_string_or_empty(answer.and_then(|a| a.get("content")));
    let thinking = value_to_string_or_empty(answer.and_then(|a| a.get("thinking")));
    let segments = answer
        .and_then(|a| a.get("segments"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tool_rounds = answer
        .and_then(|a| a.get("toolRounds"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let task = json!({
        "id": synthetic_task_id,
        "convId": conversation_id,
        "_turnId": turn_id,
        "_attemptId": attempt_id,
        "_userId": owner_id,
        "config": config,
        "content": content,
        "thinking": thinking,
        "segments": segments,
        "toolRounds": tool_rounds,
        "model": model,
        "status": "done",
        "finishReason": "stop",
    });

    Ok(json!({
        "synthetic_task_id": synthetic_task_id,
        "task": task,
        "event": { "type": "done", "finishReason": "stop" },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_exchange_strips_role_sets_channel_and_actor() {
        let prepared = op_prepare_exchange(&json!({
            "owner_user_id": 17,
            "open_id": "ou_guest",
            "is_owner": false,
            "conversation_id": "conv-1",
            "user_message": {"id": "m-1", "role": "user", "content": "hello"},
            "assistant_message": {"role": "assistant", "content": "world", "model": "gpt-4o"},
            "fallback_model": "default-m"
        }))
        .unwrap();
        assert_eq!(prepared["command_id"], json!("feishu:m-1"));
        assert_eq!(prepared["input_actor"], json!("virtual_user"));
        assert!(prepared["input_projection"].get("role").is_none());
        assert_eq!(prepared["input_projection"]["_channel"], json!("feishu"));
        assert_eq!(
            prepared["config"]["_externalSender"],
            json!({"channel": "feishu", "openId": "ou_guest", "owner": false})
        );
    }

    #[test]
    fn prepare_exchange_rejects_missing_source_id_or_invalid_owner() {
        let no_id = op_prepare_exchange(&json!({
            "owner_user_id": 7,
            "open_id": "ou_a",
            "is_owner": true,
            "conversation_id": "c",
            "user_message": {"content": "hi"},
            "assistant_message": {"content": "ok"}
        }));
        assert!(no_id.is_err());

        let bad_owner = op_prepare_exchange(&json!({
            "owner_user_id": 0,
            "open_id": "ou_a",
            "is_owner": true,
            "conversation_id": "c",
            "user_message": {"id": "m1", "content": "hi"},
            "assistant_message": {"content": "ok"}
        }));
        assert!(bad_owner.is_err());
    }

    #[test]
    fn build_exchange_task_sets_terminal_fields() {
        let built = op_build_exchange_task(&json!({
            "attempt_id": "att-1",
            "turn_id": "turn-1",
            "conversation_id": "conv-1",
            "owner_id": 17,
            "model": "m1",
            "config": {"model": "m1"},
            "answer": {"content": "reply", "thinking": "thought", "segments": [{"type": "text"}]}
        }))
        .unwrap();
        assert_eq!(built["synthetic_task_id"], json!("feishu:att-1"));
        assert_eq!(built["task"]["status"], json!("done"));
        assert_eq!(built["task"]["finishReason"], json!("stop"));
        assert_eq!(
            built["event"],
            json!({"type": "done", "finishReason": "stop"})
        );
    }
}
