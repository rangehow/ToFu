//! Pure-Rust Feishu pipeline orchestration validation, task config assembly, and result finalization.

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::CoreUtilsResult;
use crate::feishu::user_state::MAX_FEISHU_HISTORY_MESSAGE_CHARS;
use crate::feishu::{char_len, char_slice_prefix, opt_i64, opt_str};

const EMPTY_MESSAGE_REPLY: &str = "❌ 消息内容为空";
const NO_PROJECT_REPLY: &str = "❌ 尚未选择已登记的项目，请先用 `/project` 选择";
const TOOL_ERROR_REPLY: &str = "❌ 工具执行失败，请稍后重试";
const EMPTY_TOOL_RESULT: &str = "(empty result)";
const EMPTY_MODEL_REPLY: &str = "(无回复)";

/// Validate incoming pipeline text against emptiness and the max history message bound.
pub(crate) fn op_pipeline_validate_input(payload: &Value) -> CoreUtilsResult<Value> {
    let max_chars = opt_i64(payload, "max_chars")
        .filter(|&v| v > 0)
        .map_or(MAX_FEISHU_HISTORY_MESSAGE_CHARS, |v| v as usize);
    let Some(text) = payload.get("text").and_then(Value::as_str) else {
        return Ok(json!({ "ok": false, "reply": EMPTY_MESSAGE_REPLY }));
    };
    if text.trim().is_empty() {
        return Ok(json!({ "ok": false, "reply": EMPTY_MESSAGE_REPLY }));
    }
    if char_len(text) > max_chars {
        return Ok(json!({
            "ok": false,
            "reply": format!("❌ 消息过长，请缩短到 {max_chars} 个字符以内。"),
        }));
    }
    Ok(json!({ "ok": true, "reply": Value::Null }))
}

/// Build the web-format user message and unified task config for `run_task_sync`.
pub(crate) fn op_pipeline_prepare_run(payload: &Value) -> CoreUtilsResult<Value> {
    let text = opt_str(payload, "text").unwrap_or_default();
    let model = opt_str(payload, "model").unwrap_or_default();
    let conv_id = opt_str(payload, "conv_id").unwrap_or_default();
    let source_message_id = opt_str(payload, "source_message_id").unwrap_or_default();
    let project_path = opt_str(payload, "project_path").filter(|s| !s.is_empty());
    let now_ms = opt_i64(payload, "now_ms").unwrap_or(0);

    let msg_id = if source_message_id.is_empty() {
        Uuid::new_v4().to_string()
    } else {
        source_message_id.to_owned()
    };

    let messages: Vec<Value> = payload
        .get("history")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_object)
                .map(|m| {
                    let role = m.get("role").cloned().unwrap_or(Value::Null);
                    let content = m.get("content").cloned().unwrap_or(Value::Null);
                    json!({ "role": role, "content": content })
                })
                .collect()
        })
        .unwrap_or_default();

    let mut config = Map::new();
    config.insert("model".into(), Value::String(model.to_owned()));
    config.insert("conversationId".into(), Value::String(conv_id.to_owned()));
    config.insert("stream".into(), Value::Bool(false));
    config.insert("messages".into(), Value::Array(messages));
    if let Some(path) = project_path {
        config.insert("projectPath".into(), Value::String(path.to_owned()));
    }

    let user_web_msg = json!({
        "id": msg_id,
        "role": "user",
        "content": text,
        "timestamp": now_ms,
    });

    Ok(json!({
        "user_web_msg": user_web_msg,
        "config": Value::Object(config),
    }))
}

/// Normalize a task pipeline result into final reply text and assistant persistence message.
pub(crate) fn op_pipeline_finalize_run(payload: &Value) -> CoreUtilsResult<Value> {
    let model = opt_str(payload, "model").unwrap_or_default();
    let open_id = opt_str(payload, "open_id").unwrap_or_default();
    let now_ms = opt_i64(payload, "now_ms").unwrap_or(0);

    let response_text = match payload.get("raw_result") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        None | Some(Value::Null | Value::String(_)) => EMPTY_MODEL_REPLY.to_owned(),
        Some(other) => {
            let rendered = other.to_string();
            if rendered.is_empty() {
                EMPTY_MODEL_REPLY.to_owned()
            } else {
                rendered
            }
        }
    };

    let assistant_web_msg = json!({
        "id": Uuid::new_v4().to_string(),
        "role": "assistant",
        "content": response_text,
        "model": model,
        "timestamp": now_ms,
    });

    Ok(json!({
        "response_text": response_text,
        "assistant_web_msg": assistant_web_msg,
        "open_id_short12": char_slice_prefix(open_id, 12),
    }))
}

/// Build the restricted tool execution scope key and standardized error/empty replies.
pub(crate) fn op_pipeline_tool_scope(payload: &Value) -> CoreUtilsResult<Value> {
    let open_id = opt_str(payload, "open_id").unwrap_or_default();
    let has_project = payload
        .get("base_path")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    Ok(json!({
        "ok": has_project,
        "scope_key": format!("feishu:{open_id}"),
        "no_project_reply": NO_PROJECT_REPLY,
        "error_reply": TOOL_ERROR_REPLY,
        "empty_result": EMPTY_TOOL_RESULT,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_input_rejects_empty_and_oversized() {
        let empty = op_pipeline_validate_input(&json!({ "text": "   " })).unwrap();
        assert_eq!(empty["ok"], json!(false));

        let big = "a".repeat(20);
        let too_long =
            op_pipeline_validate_input(&json!({ "text": big, "max_chars": 10 })).unwrap();
        assert_eq!(too_long["ok"], json!(false));
        assert!(too_long["reply"].as_str().unwrap().contains("10"));

        let ok = op_pipeline_validate_input(&json!({ "text": "hello", "max_chars": 10 })).unwrap();
        assert_eq!(ok["ok"], json!(true));
    }

    #[test]
    fn prepare_and_finalize_run_match_contract() {
        let prep = op_pipeline_prepare_run(&json!({
            "text": "hi",
            "history": [{"role": "user", "content": "hi", "extra": 1}],
            "model": "gpt-4o",
            "conv_id": "c1",
            "source_message_id": "m1",
            "project_path": "/proj",
            "now_ms": 1234
        }))
        .unwrap();
        assert_eq!(prep["config"]["projectPath"], json!("/proj"));
        assert_eq!(
            prep["config"]["messages"],
            json!([{"role": "user", "content": "hi"}])
        );
        assert_eq!(prep["user_web_msg"]["id"], json!("m1"));

        let fin = op_pipeline_finalize_run(&json!({
            "raw_result": "",
            "model": "gpt-4o",
            "open_id": "ou_1",
            "now_ms": 2000
        }))
        .unwrap();
        assert_eq!(fin["response_text"], json!("(无回复)"));
        assert_eq!(fin["assistant_web_msg"]["role"], json!("assistant"));
    }
}
