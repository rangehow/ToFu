use serde_json::{json, Value};

use crate::channels::model::ThreadKey;
use crate::channels::policy::is_command_chat;
use crate::error::RpcError;
use crate::util::{py_str, py_str_or_empty};

use super::parts_and_chunks::*;

pub(super) fn op_transition_robot_texts(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let values: Vec<Value> = payload
        .get("texts")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| json!(py_str(v))).collect())
        .unwrap_or_default();
    if values.is_empty() {
        rec.remove("robotTexts");
    } else {
        rec.insert("robotTexts".into(), Value::Array(values));
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_transition_robot_posted(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let values: Vec<Value> = payload
        .get("message_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| json!(py_str(v))).collect())
        .unwrap_or_default();
    rec.insert("robotPosted".into(), Value::Array(values));
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_robot_echo_match(payload: &Value) -> Result<Value, RpcError> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let matched = items.iter().any(|item| {
        item.get("robotTexts")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(text)))
    });
    Ok(json!({ "matched": matched }))
}

/// Strongly-typed result of [`delivery_text_check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryTextCheck {
    pub translate: bool,
    pub authored: String,
    pub conversation_id: String,
}

/// Strongly-typed check whether a router-originated outbox item still needs
/// delivery-time translation before being sent.
pub fn delivery_text_check(record: &Value) -> Result<DeliveryTextCheck, RpcError> {
    let rec = record
        .as_object()
        .ok_or_else(|| RpcError::value("record required"))?;
    let kind = rec
        .get("origin")
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let ready = rec
        .get("deliveryTextReady")
        .map(is_py_truthy)
        .unwrap_or(false);
    let translate = matches!(
        kind,
        "router_receipt" | "router_content" | "router_progress" | "router_reply" | "router_status"
    ) && !ready;
    let item_text = rec.get("text").and_then(Value::as_str).unwrap_or("");
    let authored = py_str_or_empty(rec.get("authoredText"));
    let authored = if authored.is_empty() {
        item_text.to_string()
    } else {
        authored
    };
    let conv_id = rec
        .get("origin")
        .and_then(|o| o.get("conversationId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(DeliveryTextCheck {
        translate,
        authored,
        conversation_id: conv_id,
    })
}

pub(super) fn op_delivery_text_check(payload: &Value) -> Result<Value, RpcError> {
    let record = payload
        .get("record")
        .ok_or_else(|| RpcError::value("record required"))?;
    let checked = delivery_text_check(record)?;
    Ok(json!({
        "translate": checked.translate,
        "authored": checked.authored,
        "conversation_id": checked.conversation_id,
    }))
}

pub(super) fn op_transition_apply_delivery_text(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let item_text = rec.get("text").and_then(Value::as_str).unwrap_or("");
    let authored = payload
        .get("authored")
        .and_then(Value::as_str)
        .unwrap_or(item_text);
    let translated = payload.get("translated").and_then(Value::as_str);
    let merged = merge_translated_text(item_text, authored, translated);
    rec.insert("text".into(), json!(merged));
    rec.insert("deliveryTextReady".into(), json!(true));
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_unbound_file_check(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let thread = rec.get("thread").and_then(Value::as_str).unwrap_or("");
    if !thread.starts_with("wechat:") {
        return Ok(json!({ "unbound": false, "draft_source_id": Value::Null }));
    }
    let kind = rec
        .get("origin")
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if rec
        .get("degradedAttachments")
        .map(is_py_truthy)
        .unwrap_or(false)
        || kind == "attachment_notice"
    {
        return Ok(json!({ "unbound": true, "draft_source_id": Value::Null }));
    }
    if kind == "draft_notice" {
        if payload.get("has_source").and_then(Value::as_bool) == Some(true) {
            let source = payload.get("source_record").filter(|v| !v.is_null());
            let unbound = match source {
                None => true,
                Some(s) => {
                    s.get("attachments").map(is_py_truthy).unwrap_or(false)
                        || s.get("degradedAttachments")
                            .map(is_py_truthy)
                            .unwrap_or(false)
                }
            };
            return Ok(json!({ "unbound": unbound, "draft_source_id": Value::Null }));
        }
        let ik = rec
            .get("idempotencyKey")
            .and_then(Value::as_str)
            .unwrap_or("");
        let src_id = ik.strip_prefix("draft-notice:").unwrap_or(ik);
        return Ok(json!({ "unbound": false, "draft_source_id": src_id }));
    }
    Ok(json!({ "unbound": false, "draft_source_id": Value::Null }))
}

pub(super) fn op_transition_refuse_unbound_wechat(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("queued") {
        return Ok(json!({ "changed": false }));
    }
    rec.insert("state".into(), json!("failed"));
    rec.insert("error".into(), json!("unsupported_target"));
    rec.insert(
        "errorDetail".into(),
        json!("微信 needs a new inbound message before this file can be sent"),
    );
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

pub(super) fn op_announce_draft_plan(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let command_chat = payload
        .get("command_chat")
        .and_then(Value::as_str)
        .unwrap_or("");
    let thread_title = payload
        .get("thread_title")
        .and_then(Value::as_str)
        .unwrap_or("");
    let thread = rec.get("thread").and_then(Value::as_str).unwrap_or("");
    let channel = ThreadKey::parse(thread)?.channel;
    let binding = rec.get("attachmentBinding").filter(|v| !v.is_null());
    let has_atts = rec.get("attachments").map(is_py_truthy).unwrap_or(false);
    if command_chat.is_empty()
        || (channel == "wechat" && has_atts && binding.is_none())
        || (binding.is_some() && ThreadKey::parse(command_chat)?.channel != channel)
    {
        return Ok(json!({ "enqueue": false }));
    }
    let id = rec.get("id").and_then(Value::as_str).unwrap_or("");
    let text =
        crate::channels::delivery::draft_notice_text(&Value::Object(rec.clone()), thread_title);
    let origin = rec.get("origin");
    Ok(json!({
        "enqueue": true,
        "target": command_chat,
        "text": text,
        "idempotency_key": format!("draft-notice:{id}"),
        "required_binding": binding.cloned().unwrap_or(Value::Null),
        "origin": {
            "kind": "draft_notice",
            "conversationId": py_str_or_empty(origin.and_then(|o| o.get("conversationId"))),
            "turnId": py_str_or_empty(origin.and_then(|o| o.get("turnId"))),
        },
    }))
}

pub(super) fn op_announce_failure_plan(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let has_failed = rec
        .get("attachments")
        .and_then(Value::as_array)
        .is_some_and(|atts| {
            atts.iter()
                .any(|r| r.get("state").and_then(Value::as_str) == Some("failed"))
        });
    if !has_failed {
        return Ok(json!({ "enqueue": false }));
    }
    let thread = rec.get("thread").and_then(Value::as_str).unwrap_or("");
    let tk = ThreadKey::parse(thread)?;
    let account = payload.get("account").filter(|v| !v.is_null());
    let binding = rec.get("attachmentBinding").filter(|v| !v.is_null());
    if tk.channel == "wechat" {
        let has_login = account
            .and_then(|a| a.get("login"))
            .map(is_py_truthy)
            .unwrap_or(false);
        if binding.is_none()
            || has_login
            || !attachment_binding_matches(account, &Value::Object(rec.clone()))
        {
            return Ok(json!({ "enqueue": false }));
        }
    }
    let fallback_chat = payload
        .get("notice_command_chat")
        .and_then(Value::as_str)
        .unwrap_or("");
    let target = if is_command_chat(thread, account) {
        thread.to_string()
    } else {
        fallback_chat.to_string()
    };
    if target.is_empty()
        || (tk.channel == "wechat" && ThreadKey::parse(&target)?.channel != "wechat")
    {
        return Ok(json!({ "enqueue": false }));
    }
    let title = payload
        .get("thread_title")
        .and_then(Value::as_str)
        .unwrap_or("");
    let id = rec.get("id").and_then(Value::as_str).unwrap_or("");
    let origin = rec.get("origin");
    Ok(json!({
        "enqueue": true,
        "target": target,
        "text": attachment_failure_text(rec, title),
        "idempotency_key": format!("attachment-notice:{id}"),
        "required_binding": if tk.channel == "wechat" {
            binding.cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        },
        "origin": {
            "kind": "attachment_notice",
            "conversationId": py_str_or_empty(origin.and_then(|o| o.get("conversationId"))),
            "turnId": py_str_or_empty(origin.and_then(|o| o.get("turnId"))),
        },
    }))
}

pub(super) fn op_settle_flags(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let moved = payload
        .get("changed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    let err = rec.get("error").and_then(Value::as_str).unwrap_or("");
    let unconfirmed = moved && state == "unknown" && UNCONFIRMED.contains(&err);
    let announce_failure = moved && state == "failed";
    let report_fault = state == "failed"
        || (state == "unknown" && item_blocks(rec))
        || unconfirmed
        || (moved && err == "delivery_unconfirmed");
    Ok(json!({
        "unconfirmed": unconfirmed,
        "announce_failure": announce_failure,
        "report_fault": report_fault,
    }))
}
