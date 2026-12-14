use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::channels::attachments::{degraded_note, identities};
use crate::channels::model::{
    channel_trait_bool, channel_trait_str, disclosure_label, outbox_authorities, parse_event_id,
    ThreadKey,
};
use crate::channels::policy::{effective_reply_policy, is_command_chat};
use crate::error::RpcError;
use crate::util::{py_int_or_zero, py_str_or_empty};

use super::parts_and_chunks::*;

pub fn require_bridge_check(state: &str, channel: &str) -> Result<String, RpcError> {
    if state == "running" {
        return Ok("running".to_string());
    }
    let label = channel_trait_str(channel, "label");
    if state == "not_hosted" {
        return Err(RpcError::channel(
            "channel_bridge_not_hosted",
            format!(
                "{label} has no running message bridge, so this message was not queued and nothing was sent. Ask the owner to reconnect {label} in 设置 → 消息平台 → {label}, then send again."
            ),
        ));
    }
    Err(RpcError::channel(
        "channel_bridge_unverified",
        format!(
            "This process cannot verify a live {label} bridge, so this message was not queued. Read the channel status, or ask the owner to reconnect {label} in 设置 → 消息平台 → {label}."
        ),
    ))
}

pub fn admission_decide(
    key: &ThreadKey,
    thread_record: Option<&Value>,
    account: Option<&Value>,
    authority: &str,
    review: &[String],
    reply_to: Option<&str>,
    needs_approval: bool,
) -> Result<(String, String), RpcError> {
    let key_str = key.as_str_repr();
    if is_command_chat(&key_str, account) {
        return Ok(("queued".to_string(), "command_chat".to_string()));
    }
    let policy = effective_reply_policy(thread_record);
    if policy == "never" {
        return Err(RpcError::channel(
            "reply_policy_never",
            format!("Thread {key_str} has reply policy never; nothing was recorded"),
        ));
    }
    if authority == "third_party" {
        let mut review_threads: HashSet<String> = HashSet::new();
        for ev_id in review {
            let (tk, _) = parse_event_id(ev_id)?;
            review_threads.insert(tk.as_str_repr());
        }
        if !review_threads.contains(&key_str) {
            return Err(RpcError::channel(
                "outside_review",
                format!(
                    "Thread {key_str} is not under review; while reviewing other people's messages you may write only to the threads under review and the command chat. Nothing was recorded"
                ),
            ));
        }
        if policy == "notify" {
            return Err(RpcError::channel(
                "reply_policy_notify",
                format!(
                    "Thread {key_str} is notify-only: tell the owner in the command chat instead; nothing was recorded"
                ),
            ));
        }
        let reply_in_review = reply_to
            .map(|r| review.iter().any(|ev| ev == r))
            .unwrap_or(false);
        if policy == "auto" && !needs_approval && reply_in_review {
            return Ok(("queued".to_string(), "auto_reply".to_string()));
        }
        return Ok(("draft".to_string(), String::new()));
    }
    if authority == "owner" && policy == "auto" && !needs_approval {
        return Ok(("queued".to_string(), "owner_request".to_string()));
    }
    Ok(("draft".to_string(), String::new()))
}

pub(super) fn op_prepare_enqueue(payload: &Value) -> Result<Value, RpcError> {
    let authority = payload
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !outbox_authorities().contains(authority) {
        return Err(RpcError::value(format!(
            "unknown outbox authority '{authority}'"
        )));
    }
    let Some(thread_str) = payload.get("thread").and_then(Value::as_str) else {
        return Err(RpcError::channel(
            "invalid_thread",
            "Thread key must look like dx:gid:<digits> or github:<owner>/<repo>#<number>",
        ));
    };
    let key = ThreadKey::parse(thread_str)?;
    let Some(text) = payload.get("text").and_then(Value::as_str) else {
        return Err(RpcError::channel("invalid_text", "Text must be non-empty"));
    };
    if text.trim().is_empty() {
        return Err(RpcError::channel("invalid_text", "Text must be non-empty"));
    }
    let Some(idem) = payload.get("idempotency_key").and_then(Value::as_str) else {
        return Err(RpcError::channel(
            "invalid_idempotency_key",
            "An idempotency key of 1..200 characters is required",
        ));
    };
    let idem_len = idem.chars().count();
    if !(1..=200).contains(&idem_len) {
        return Err(RpcError::channel(
            "invalid_idempotency_key",
            "An idempotency key of 1..200 characters is required",
        ));
    }
    let account = payload.get("account");
    let acc_ok = account
        .and_then(Value::as_object)
        .map(|a| {
            a.get("enabled").map(is_py_truthy).unwrap_or(false)
                && a.get("identity").map(is_py_truthy).unwrap_or(false)
        })
        .unwrap_or(false);
    if !acc_ok {
        return Err(RpcError::channel(
            "account_unavailable",
            "The channel account is not enabled",
        ));
    }
    let has_attachments = payload
        .get("attachments")
        .and_then(Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    if has_attachments && key.channel == "wechat" && key.kind != "uid" {
        return Err(RpcError::channel(
            "unsupported_target",
            "Personal 微信 supports file sends only in private chats",
        ));
    }
    let reply_to = payload
        .get("reply_to")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let mut reply_external: Option<String> = None;
    if let Some(rt) = reply_to {
        if !channel_trait_bool(&key.channel, "quoteReply") {
            let label = channel_trait_str(&key.channel, "label");
            return Err(RpcError::channel(
                "reply_to_unsupported",
                format!("{label} threads have no quote replies; omit reply_to"),
            ));
        }
        let (reply_thread, reply_ext) = parse_event_id(rt)?;
        if reply_thread != key {
            return Err(RpcError::channel(
                "invalid_reply_to",
                "reply_to must be an event of the same thread",
            ));
        }
        reply_external = Some(reply_ext);
    }
    let command = is_command_chat(&key.as_str_repr(), account);
    let require_command_chat = payload
        .get("require_command_chat")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if require_command_chat && !command {
        return Err(RpcError::channel(
            "command_chat_changed",
            "The account no longer uses this thread as its command chat; nothing was recorded",
        ));
    }
    let review: Vec<String> = payload
        .get("review")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let needs_approval = payload
        .get("needs_approval")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (state, decided_by) = admission_decide(
        &key,
        payload.get("thread_record"),
        account,
        authority,
        &review,
        reply_to,
        needs_approval,
    )?;
    Ok(json!({
        "thread": key.to_json(),
        "command": command,
        "state": state,
        "decided_by": decided_by,
        "reply_external": reply_external,
    }))
}

pub(super) fn op_build_enqueue_record(payload: &Value) -> Result<Value, RpcError> {
    let item_id = payload.get("item_id").and_then(Value::as_str).unwrap_or("");
    let thread_str = payload.get("thread").and_then(Value::as_str).unwrap_or("");
    let key = ThreadKey::parse(thread_str)?;
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let idempotency_key = payload
        .get("idempotency_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
    let decided_by = payload
        .get("decided_by")
        .and_then(Value::as_str)
        .unwrap_or("");
    let command = payload
        .get("command")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let origin = payload.get("origin").cloned().unwrap_or_else(|| json!({}));
    let created = py_int_or_zero(payload.get("created_at_ms"));
    let queue_seq = py_int_or_zero(payload.get("queue_seq"));
    let reply_to = payload
        .get("reply_to")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let reply_external = payload
        .get("reply_external")
        .cloned()
        .unwrap_or(Value::Null);
    let authority = payload
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or("owner");
    let attachments: Vec<Value> = payload
        .get("attachments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut display_text = if command {
        text.to_string()
    } else {
        format!("{} {text}", disclosure_label())
    };

    let mut rec = Map::new();
    rec.insert("id".into(), json!(item_id));
    rec.insert("thread".into(), json!(key.as_str_repr()));
    rec.insert("idempotencyKey".into(), json!(idempotency_key));
    rec.insert("state".into(), json!(state));
    rec.insert("origin".into(), origin.clone());
    rec.insert("createdAtMs".into(), json!(created));
    rec.insert("updatedAtMs".into(), json!(created));
    rec.insert(
        "queuedAtMs".into(),
        json!(if state == "queued" { created } else { 0 }),
    );
    rec.insert("queueSeq".into(), json!(queue_seq));
    rec.insert(
        "replyTo".into(),
        reply_to.map(|s| json!(s)).unwrap_or(Value::Null),
    );
    rec.insert("externalId".into(), Value::Null);
    rec.insert("clientId".into(), Value::Null);
    rec.insert("error".into(), Value::Null);
    rec.insert("attemptAtMs".into(), json!(0));
    rec.insert("authoredText".into(), json!(text));
    rec.insert("replyToExternalId".into(), reply_external);
    rec.insert("authority".into(), json!(authority));

    if !decided_by.is_empty() {
        let turn_id = py_str_or_empty(origin.get("turnId"));
        rec.insert(
            "decision".into(),
            json!({
                "kind": "queued",
                "by": decided_by,
                "atMs": created,
                "turnId": turn_id,
            }),
        );
    }

    if !attachments.is_empty() {
        if channel_trait_bool(&key.channel, "attachments") {
            rec.insert("attachments".into(), Value::Array(attachments.clone()));
        } else {
            let platform = channel_trait_str(&key.channel, "label");
            let notes: Vec<String> = attachments
                .iter()
                .map(|r| degraded_note(r, &platform))
                .collect();
            display_text = format!("{}\n\n{}", display_text.trim_end(), notes.join("\n"));
            rec.insert(
                "degradedAttachments".into(),
                Value::Array(attachments.clone()),
            );
        }
    }
    rec.insert("text".into(), json!(display_text));

    let required_binding = payload.get("required_binding").filter(|v| !v.is_null());
    if key.channel == "wechat" && (!attachments.is_empty() || required_binding.is_some()) {
        let binding = match required_binding {
            Some(b) => b.clone(),
            None => attachment_binding(payload.get("account")),
        };
        rec.insert("attachmentBinding".into(), binding);
        rec.insert("trackPartSubmission".into(), json!(true));
        rec.entry("attachments".to_string())
            .or_insert_with(|| json!([]));
    }

    Ok(json!({ "record": Value::Object(rec) }))
}

pub(super) fn op_check_idempotency(payload: &Value) -> Result<Value, RpcError> {
    let stored = payload
        .get("stored")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("stored required"))?;
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let reply_to = payload
        .get("reply_to")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let attachments = payload
        .get("attachments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let stored_authored = stored.get("authoredText").and_then(Value::as_str);
    let stored_reply = stored
        .get("replyTo")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let requested = stored
        .get("attachments")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .or_else(|| {
            stored
                .get("degradedAttachments")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
        })
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    if stored_authored != Some(text)
        || stored_reply != reply_to
        || identities(requested) != identities(attachments)
    {
        return Err(RpcError::channel(
            "idempotency_conflict",
            "This idempotency_key was already used with different content",
        ));
    }
    Ok(json!({ "ok": true }))
}
