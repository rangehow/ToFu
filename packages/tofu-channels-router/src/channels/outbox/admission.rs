use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::channels::attachments::{degraded_note, identities};
use crate::channels::model::{
    channel_trait_bool, channel_trait_str, disclosure_label, outbox_authorities, parse_event_id,
    ThreadKey,
};
use crate::channels::policy::{effective_reply_policy_for, is_command_chat};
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
    let policy = effective_reply_policy_for(key, thread_record, account);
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

/// Typed parameters for [`build_enqueue_record`].
#[derive(Debug, Clone)]
pub struct EnqueueRecordParams<'a> {
    pub item_id: &'a str,
    pub thread: &'a str,
    pub text: &'a str,
    pub idempotency_key: &'a str,
    pub state: &'a str,
    pub decided_by: &'a str,
    pub command: bool,
    pub origin: Value,
    pub created_at_ms: i64,
    pub queue_seq: i64,
    pub reply_to: Option<&'a str>,
    pub reply_external: Value,
    pub authority: &'a str,
    pub attachments: Vec<Value>,
    pub account: Option<&'a Value>,
    pub required_binding: Option<&'a Value>,
}

/// Typed result of [`prepare_enqueue`].
#[derive(Debug, Clone)]
pub struct EnqueuePlan {
    pub thread: ThreadKey,
    pub command: bool,
    pub state: String,
    pub decided_by: String,
    pub reply_external: Option<String>,
}

/// Strongly-typed enqueue preparation & admission check.
#[allow(clippy::too_many_arguments)]
pub fn prepare_enqueue(
    authority: &str,
    thread: &str,
    text: &str,
    idempotency_key: &str,
    account: Option<&Value>,
    thread_record: Option<&Value>,
    attachments: &[Value],
    reply_to: Option<&str>,
    require_command_chat: bool,
    review: &[String],
    needs_approval: bool,
) -> Result<EnqueuePlan, RpcError> {
    if !outbox_authorities().contains(authority) {
        return Err(RpcError::value(format!(
            "unknown outbox authority '{authority}'"
        )));
    }
    let key = ThreadKey::parse(thread)?;
    if text.trim().is_empty() {
        return Err(RpcError::channel("invalid_text", "Text must be non-empty"));
    }
    let idem_len = idempotency_key.chars().count();
    if !(1..=200).contains(&idem_len) {
        return Err(RpcError::channel(
            "invalid_idempotency_key",
            "An idempotency key of 1..200 characters is required",
        ));
    }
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
    if !attachments.is_empty() && key.channel == "wechat" && key.kind != "uid" {
        return Err(RpcError::channel(
            "unsupported_target",
            "Personal 微信 supports file sends only in private chats",
        ));
    }
    let reply_to = reply_to.filter(|s| !s.is_empty());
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
    if require_command_chat && !command {
        return Err(RpcError::channel(
            "command_chat_changed",
            "The account no longer uses this thread as its command chat; nothing was recorded",
        ));
    }
    let (state, decided_by) = admission_decide(
        &key,
        thread_record,
        account,
        authority,
        review,
        reply_to,
        needs_approval,
    )?;
    Ok(EnqueuePlan {
        thread: key,
        command,
        state,
        decided_by,
        reply_external,
    })
}

/// Strongly-typed builder for canonical outbox records.
pub fn build_enqueue_record(
    params: EnqueueRecordParams<'_>,
) -> Result<Map<String, Value>, RpcError> {
    let key = ThreadKey::parse(params.thread)?;
    let mut display_text = if params.command {
        params.text.to_string()
    } else {
        format!("{} {}", disclosure_label(), params.text)
    };

    let mut rec = Map::new();
    rec.insert("id".into(), json!(params.item_id));
    rec.insert("thread".into(), json!(key.as_str_repr()));
    rec.insert("idempotencyKey".into(), json!(params.idempotency_key));
    rec.insert("state".into(), json!(params.state));
    rec.insert("origin".into(), params.origin.clone());
    rec.insert("createdAtMs".into(), json!(params.created_at_ms));
    rec.insert("updatedAtMs".into(), json!(params.created_at_ms));
    rec.insert(
        "queuedAtMs".into(),
        json!(if params.state == "queued" {
            params.created_at_ms
        } else {
            0
        }),
    );
    rec.insert("queueSeq".into(), json!(params.queue_seq));
    rec.insert(
        "replyTo".into(),
        params
            .reply_to
            .filter(|s| !s.is_empty())
            .map(|s| json!(s))
            .unwrap_or(Value::Null),
    );
    rec.insert("externalId".into(), Value::Null);
    rec.insert("clientId".into(), Value::Null);
    rec.insert("error".into(), Value::Null);
    rec.insert("attemptAtMs".into(), json!(0));
    rec.insert("authoredText".into(), json!(params.text));
    rec.insert("replyToExternalId".into(), params.reply_external);
    rec.insert("authority".into(), json!(params.authority));

    if !params.decided_by.is_empty() {
        let turn_id = py_str_or_empty(params.origin.get("turnId"));
        rec.insert(
            "decision".into(),
            json!({
                "kind": "queued",
                "by": params.decided_by,
                "atMs": params.created_at_ms,
                "turnId": turn_id,
            }),
        );
    }

    if !params.attachments.is_empty() {
        if channel_trait_bool(&key.channel, "attachments") {
            rec.insert(
                "attachments".into(),
                Value::Array(params.attachments.clone()),
            );
        } else {
            let platform = channel_trait_str(&key.channel, "label");
            let notes: Vec<String> = params
                .attachments
                .iter()
                .map(|r| degraded_note(r, &platform))
                .collect();
            display_text = format!("{}\n\n{}", display_text.trim_end(), notes.join("\n"));
            rec.insert(
                "degradedAttachments".into(),
                Value::Array(params.attachments.clone()),
            );
        }
    }
    rec.insert("text".into(), json!(display_text));

    let required_binding = params.required_binding.filter(|v| !v.is_null());
    if key.channel == "wechat" && (!params.attachments.is_empty() || required_binding.is_some()) {
        let binding = match required_binding {
            Some(b) => b.clone(),
            None => attachment_binding(params.account),
        };
        rec.insert("attachmentBinding".into(), binding);
        rec.insert("trackPartSubmission".into(), json!(true));
        rec.entry("attachments".to_string())
            .or_insert_with(|| json!([]));
    }

    Ok(rec)
}

/// Strongly-typed idempotency conflict check for an already-stored outbox record.
pub fn check_idempotency(
    stored: &Value,
    text: &str,
    reply_to: Option<&str>,
    attachments: &[Value],
) -> Result<(), RpcError> {
    let stored = stored
        .as_object()
        .ok_or_else(|| RpcError::value("stored required"))?;
    let reply_to = reply_to.filter(|s| !s.is_empty());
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
    Ok(())
}

pub(super) fn op_prepare_enqueue(payload: &Value) -> Result<Value, RpcError> {
    let authority = payload
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(thread_str) = payload.get("thread").and_then(Value::as_str) else {
        return Err(RpcError::channel(
            "invalid_thread",
            "Thread key must look like dx:gid:<digits> or github:<owner>/<repo>#<number>",
        ));
    };
    let Some(text) = payload.get("text").and_then(Value::as_str) else {
        return Err(RpcError::channel("invalid_text", "Text must be non-empty"));
    };
    let Some(idem) = payload.get("idempotency_key").and_then(Value::as_str) else {
        return Err(RpcError::channel(
            "invalid_idempotency_key",
            "An idempotency key of 1..200 characters is required",
        ));
    };
    let attachments = payload
        .get("attachments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let reply_to = payload.get("reply_to").and_then(Value::as_str);
    let require_command_chat = payload
        .get("require_command_chat")
        .and_then(Value::as_bool)
        .unwrap_or(false);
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
    let plan = prepare_enqueue(
        authority,
        thread_str,
        text,
        idem,
        payload.get("account"),
        payload.get("thread_record"),
        attachments,
        reply_to,
        require_command_chat,
        &review,
        needs_approval,
    )?;
    Ok(json!({
        "thread": plan.thread.to_json(),
        "command": plan.command,
        "state": plan.state,
        "decided_by": plan.decided_by,
        "reply_external": plan.reply_external,
    }))
}

pub(super) fn op_build_enqueue_record(payload: &Value) -> Result<Value, RpcError> {
    let rec = build_enqueue_record(EnqueueRecordParams {
        item_id: payload.get("item_id").and_then(Value::as_str).unwrap_or(""),
        thread: payload.get("thread").and_then(Value::as_str).unwrap_or(""),
        text: payload.get("text").and_then(Value::as_str).unwrap_or(""),
        idempotency_key: payload
            .get("idempotency_key")
            .and_then(Value::as_str)
            .unwrap_or(""),
        state: payload.get("state").and_then(Value::as_str).unwrap_or(""),
        decided_by: payload
            .get("decided_by")
            .and_then(Value::as_str)
            .unwrap_or(""),
        command: payload
            .get("command")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        origin: payload.get("origin").cloned().unwrap_or_else(|| json!({})),
        created_at_ms: py_int_or_zero(payload.get("created_at_ms")),
        queue_seq: py_int_or_zero(payload.get("queue_seq")),
        reply_to: payload.get("reply_to").and_then(Value::as_str),
        reply_external: payload
            .get("reply_external")
            .cloned()
            .unwrap_or(Value::Null),
        authority: payload
            .get("authority")
            .and_then(Value::as_str)
            .unwrap_or("owner"),
        attachments: payload
            .get("attachments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        account: payload.get("account"),
        required_binding: payload.get("required_binding"),
    })?;
    Ok(json!({ "record": Value::Object(rec) }))
}

pub(super) fn op_check_idempotency(payload: &Value) -> Result<Value, RpcError> {
    let stored = payload
        .get("stored")
        .ok_or_else(|| RpcError::value("stored required"))?;
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let reply_to = payload.get("reply_to").and_then(Value::as_str);
    let attachments = payload
        .get("attachments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    check_idempotency(stored, text, reply_to, attachments)?;
    Ok(json!({ "ok": true }))
}
