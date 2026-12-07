//! Deterministic channel policy: modes, reply policies, and C2 event classification.

use serde_json::{json, Value};

use crate::channels::contracts::channels_contract;
use crate::channels::model::{channel_has_traits, channel_trait_bool, ThreadKey};
use crate::error::RpcError;

pub fn is_command_chat(thread_str: &str, account: Option<&Value>) -> bool {
    account
        .and_then(|a| a.get("commandChat"))
        .and_then(Value::as_str)
        .map(|chat| chat == thread_str)
        .unwrap_or(false)
}

pub fn effective_mode(
    thread: &ThreadKey,
    record: Option<&Value>,
    account: Option<&Value>,
) -> String {
    if is_command_chat(&thread.as_str_repr(), account) {
        return "command".to_string();
    }
    if let Some(override_mode) = record
        .and_then(|r| r.get("mode"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return override_mode.to_string();
    }
    channels_contract()["x-defaults"]["modeByKind"]
        .get(&thread.kind)
        .and_then(Value::as_str)
        .unwrap_or("mentions")
        .to_string()
}

pub fn effective_reply_policy(record: Option<&Value>) -> String {
    if let Some(p) = record
        .and_then(|r| r.get("replyPolicy"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return p.to_string();
    }
    channels_contract()["x-defaults"]["replyPolicy"]
        .as_str()
        .unwrap_or("draft")
        .to_string()
}

pub fn owner_uid(account: Option<&Value>) -> String {
    account
        .and_then(|a| a.get("identity"))
        .and_then(|i| i.get("uid"))
        .map(|v| crate::util::py_str_or_empty(Some(v)))
        .unwrap_or_default()
}

pub fn has_command_chat(channel: &str) -> Result<bool, RpcError> {
    if !channel_has_traits(channel) {
        return Err(RpcError::key(format!("'{channel}'")));
    }
    Ok(channel_trait_bool(channel, "commandChat"))
}

#[allow(clippy::too_many_arguments)]
pub fn classify_event(
    channel: &str,
    is_private: bool,
    sender_id: &str,
    sender_kind: &str,
    mentioned_ids: &[String],
    mentions_all: bool,
    reply_to_sender_id: &str,
    mode: &str,
    owner: &str,
    robot_chat: bool,
) -> Result<String, RpcError> {
    let disposition = classify_person(
        channel,
        is_private,
        sender_id,
        mentioned_ids,
        mentions_all,
        reply_to_sender_id,
        mode,
        owner,
        robot_chat,
    )?;
    if sender_kind != "user" && (disposition == "command" || disposition == "candidate") {
        return Ok("context".to_string());
    }
    Ok(disposition)
}

#[allow(clippy::too_many_arguments)]
fn classify_person(
    channel: &str,
    is_private: bool,
    sender_id: &str,
    mentioned_ids: &[String],
    mentions_all: bool,
    reply_to_sender_id: &str,
    mode: &str,
    owner: &str,
    robot_chat: bool,
) -> Result<String, RpcError> {
    let owner_authored = !owner.is_empty() && sender_id == owner;
    if owner_authored {
        if !has_command_chat(channel)? {
            return Ok(if mode == "watch" {
                "candidate".to_string()
            } else {
                "context".to_string()
            });
        }
        return Ok(if mode == "command" {
            "command".to_string()
        } else {
            "context".to_string()
        });
    }
    if robot_chat {
        return Ok("context".to_string());
    }
    if mode == "command" || mode == "watch" {
        return Ok("candidate".to_string());
    }
    if mode == "mentions" {
        let mentions =
            !owner.is_empty() && (mentioned_ids.iter().any(|m| m == owner) || mentions_all);
        let replies = !owner.is_empty() && reply_to_sender_id == owner;
        if is_private || mentions || replies {
            return Ok("candidate".to_string());
        }
        return Ok("drop".to_string());
    }
    Err(RpcError::value(format!(
        "unclassifiable thread mode '{mode}'"
    )))
}

pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "channels.policy.is_command_chat" => {
            let thread = payload.get("thread").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "result": is_command_chat(thread, payload.get("account")) }))
        }
        "channels.policy.effective_mode" => {
            let thread_str = payload.get("thread").and_then(Value::as_str).unwrap_or("");
            let tk = ThreadKey::parse(thread_str)?;
            let mode = effective_mode(&tk, payload.get("record"), payload.get("account"));
            Ok(json!({ "mode": mode }))
        }
        "channels.policy.effective_reply_policy" => {
            let policy = effective_reply_policy(payload.get("record"));
            Ok(json!({ "reply_policy": policy }))
        }
        "channels.policy.owner_uid" => Ok(json!({ "uid": owner_uid(payload.get("account")) })),
        "channels.policy.has_command_chat" => {
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "has_command_chat": has_command_chat(channel)? }))
        }
        "channels.policy.classify" => {
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            let is_private = payload
                .get("is_private")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let sender_id = payload
                .get("sender_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let sender_kind = payload
                .get("sender_kind")
                .and_then(Value::as_str)
                .unwrap_or("user");
            let mentioned_ids: Vec<String> = payload
                .get("mentioned_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mentions_all = payload
                .get("mentions_all")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reply_to_sender_id = payload
                .get("reply_to_sender_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mode = payload.get("mode").and_then(Value::as_str).unwrap_or("");
            let owner = payload.get("owner").and_then(Value::as_str).unwrap_or("");
            let robot_chat = payload
                .get("robot_chat")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let disp = classify_event(
                channel,
                is_private,
                sender_id,
                sender_kind,
                &mentioned_ids,
                mentions_all,
                reply_to_sender_id,
                mode,
                owner,
                robot_chat,
            )?;
            Ok(json!({ "disposition": disp }))
        }
        _ => Err(RpcError::unknown_op(op)),
    }
}
