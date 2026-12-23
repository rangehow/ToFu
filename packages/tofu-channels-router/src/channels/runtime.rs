//! Pure-Rust channel runtime logic for autoreply, tools, ingress, store, service, media, and renditions.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::channels::contracts::channels_contract;
use crate::channels::model::{contract_channels, external_id_after, parse_event_id, ThreadKey};
use crate::channels::policy::{effective_mode, effective_reply_policy_for, is_command_chat};
use crate::error::RpcError;
use crate::util::{py_int_or_zero, py_str, py_str_or_empty, sha256_hex};

const NAME_LIMIT: usize = 240;

pub fn safe_media_name(name: Option<&Value>, fallback: &str) -> String {
    let raw = py_str_or_empty(name).replace('\\', "/");
    let base = raw.rsplit('/').next().unwrap_or("");
    let cleaned: String = base.chars().filter(|&c| c >= ' ' && c != '\x7f').collect();
    let trimmed = cleaned.trim().trim_start_matches('.');
    let truncated: String = trimmed.chars().take(NAME_LIMIT).collect();
    let final_str = truncated.trim();
    if final_str.is_empty() {
        fallback.to_string()
    } else {
        final_str.to_string()
    }
}

pub fn digest32(value: &str) -> String {
    sha256_hex(value)[..32].to_string()
}

pub fn outbox_item_id(owner: i64, thread: &str, idempotency_key: &str) -> String {
    format!(
        "ob{}",
        digest32(&format!("{owner}\n{thread}\n{idempotency_key}"))
    )
}

/// Strongly-typed default account record for `channels.v1`.
pub fn default_account_record(channel: &str, now_ms: i64) -> Value {
    json!({
        "channel": channel,
        "enabled": false,
        "identity": Value::Null,
        "commandChat": Value::Null,
        "frontierAtMs": Value::Null,
        "status": {
            "state": "disabled",
            "detail": "",
            "updatedAtMs": now_ms,
            "connectedAtMs": Value::Null,
        },
    })
}

/// Strongly-typed default thread record for `channels.v1`.
pub fn default_thread_record(key: &str, kind: &str) -> Value {
    json!({
        "key": key,
        "kind": kind,
        "title": "",
        "mode": Value::Null,
        "replyPolicy": Value::Null,
        "subscribers": [],
        "watermark": Value::Null,
        "sinceMs": Value::Null,
        "lastEventAtMs": Value::Null,
    })
}

pub fn record_change_apply(
    current: Option<&Value>,
    change: &Value,
    now_ms: i64,
) -> (String, Option<Value>) {
    let Some(cur_obj) = current.and_then(Value::as_object) else {
        return ("dropped".to_string(), None);
    };
    let mut rec = cur_obj.clone();
    let kind = change.get("kind").and_then(Value::as_str).unwrap_or("");
    let change_id = py_str_or_empty(change.get("change_id"));
    let sender_id = py_str_or_empty(change.get("sender_id"));
    let text = change.get("text").and_then(Value::as_str).unwrap_or("");
    let sent_at_ms = py_int_or_zero(change.get("sent_at_ms"));

    let mut revisions: Vec<Value> = rec
        .get("revisions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let is_recalled = rec
        .get("recalled")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if kind == "recall" {
        if is_recalled {
            return ("duplicate".to_string(), None);
        }
        rec.insert("recalled".into(), json!(true));
        rec.insert(
            "recalledAtMs".into(),
            json!(if sent_at_ms != 0 { sent_at_ms } else { now_ms }),
        );
        rec.insert("recallId".into(), json!(change_id));
        rec.insert("text".into(), json!(""));
        rec.insert("revisions".into(), json!([]));
        let cleared_media: Vec<Value> = rec
            .get("media")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|m| {
                        let mut mobj = m.as_object().cloned().unwrap_or_default();
                        mobj.insert("transcript".into(), json!(""));
                        Value::Object(mobj)
                    })
                    .collect()
            })
            .unwrap_or_default();
        rec.insert("media".into(), Value::Array(cleared_media));
        return ("recorded".to_string(), Some(Value::Object(rec)));
    }

    if is_recalled {
        return ("dropped".to_string(), None);
    }
    if revisions
        .iter()
        .any(|r| r.get("id").and_then(Value::as_str) == Some(change_id.as_str()))
    {
        return ("duplicate".to_string(), None);
    }
    revisions.push(json!({
        "id": change_id,
        "text": text,
        "senderId": sender_id,
        "atMs": if sent_at_ms != 0 { json!(sent_at_ms) } else { Value::Null },
        "recordedAtMs": now_ms,
    }));
    rec.insert("revisions".into(), Value::Array(revisions));
    ("recorded".to_string(), Some(Value::Object(rec)))
}

pub fn set_status_apply(
    account: &Value,
    state: &str,
    detail: &str,
    connected_at_ms: Option<i64>,
    now_ms: i64,
) -> (bool, Value) {
    let mut acc = account.as_object().cloned().unwrap_or_default();
    let mut status = acc
        .get("status")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if status.get("state").and_then(Value::as_str) == Some(state)
        && status.get("detail").and_then(Value::as_str) == Some(detail)
        && connected_at_ms.is_none()
    {
        return (false, Value::Object(acc));
    }
    status.insert("state".into(), json!(state));
    status.insert("detail".into(), json!(detail));
    status.insert("updatedAtMs".into(), json!(now_ms));
    if let Some(conn) = connected_at_ms {
        status.insert("connectedAtMs".into(), json!(conn));
    } else if !status.contains_key("connectedAtMs") {
        status.insert("connectedAtMs".into(), Value::Null);
    }
    acc.insert("status".into(), Value::Object(status));
    (true, Value::Object(acc))
}

pub fn owner_note(value: Option<&Value>) -> Result<String, RpcError> {
    let max_chars = channels_contract()["$defs"]["OwnerNote"]["maxLength"]
        .as_u64()
        .unwrap_or(500) as usize;
    match value {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) if s.chars().count() <= max_chars => Ok(s.trim().to_string()),
        _ => Err(RpcError::channel(
            "invalid_note",
            format!("A note is text of at most {max_chars} characters"),
        )),
    }
}

pub fn thread_view(record: &Value, account: Option<&Value>) -> Result<Value, RpcError> {
    let obj = record
        .as_object()
        .ok_or_else(|| RpcError::value("record must be an object"))?;
    let key_str = obj.get("key").and_then(Value::as_str).unwrap_or("");
    let tk = ThreadKey::parse(key_str)?;
    let mode_override = obj
        .get("mode")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| json!(s))
        .unwrap_or(Value::Null);
    let rp_override = obj
        .get("replyPolicy")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| json!(s))
        .unwrap_or(Value::Null);
    let title = obj.get("title").and_then(Value::as_str).unwrap_or("");
    let subscribers = obj
        .get("subscribers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(json!({
        "key": tk.as_str_repr(),
        "kind": tk.kind,
        "title": title,
        "mode": effective_mode(&tk, Some(record), account),
        "modeOverride": mode_override,
        "replyPolicy": effective_reply_policy_for(&tk, Some(record), account),
        "replyPolicyOverride": rp_override,
        "isCommandChat": is_command_chat(&tk.as_str_repr(), account),
        "subscribers": subscribers,
        "lastEventAtMs": obj.get("lastEventAtMs").cloned().unwrap_or(Value::Null),
        "watermark": obj.get("watermark").cloned().unwrap_or(Value::Null),
        "note": py_str_or_empty(obj.get("note")),
    }))
}

pub fn validate_configure_thread(
    thread: &str,
    has_mode: bool,
    mode: Option<&Value>,
    has_rp: bool,
    reply_policy: Option<&Value>,
    has_note: bool,
    note: Option<&Value>,
) -> Result<(ThreadKey, Option<String>), RpcError> {
    let key = ThreadKey::parse(thread)?;
    let configurable: Vec<String> = channels_contract()["$defs"]["ConfigurableThreadMode"]["enum"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let policies: Vec<String> = channels_contract()["$defs"]["ReplyPolicy"]["enum"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    if has_mode {
        if let Some(m) = mode.filter(|v| !v.is_null()) {
            let valid = m
                .as_str()
                .map(|s| configurable.iter().any(|c| c == s))
                .unwrap_or(false);
            if !valid {
                let list_repr = format!(
                    "[{}]",
                    configurable
                        .iter()
                        .map(|s| format!("'{s}'"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                return Err(RpcError::channel(
                    "invalid_mode",
                    format!("mode must be one of {list_repr}"),
                ));
            }
        }
    }
    if has_rp {
        if let Some(rp) = reply_policy.filter(|v| !v.is_null()) {
            let valid = rp
                .as_str()
                .map(|s| policies.iter().any(|p| p == s))
                .unwrap_or(false);
            if !valid {
                let list_repr = format!(
                    "[{}]",
                    policies
                        .iter()
                        .map(|s| format!("'{s}'"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                return Err(RpcError::channel(
                    "invalid_reply_policy",
                    format!("reply_policy must be one of {list_repr}"),
                ));
            }
        }
    }
    let clean_note = if has_note {
        Some(owner_note(note)?)
    } else {
        None
    };
    Ok((key, clean_note))
}

pub fn apply_configure_thread(
    key: &ThreadKey,
    current: &Value,
    account: Option<&Value>,
    has_mode: bool,
    mode: Option<&Value>,
    has_rp: bool,
    reply_policy: Option<&Value>,
    has_note: bool,
    clean_note: Option<&str>,
    now_ms: i64,
) -> Value {
    let mut rec = current.as_object().cloned().unwrap_or_default();
    let before = effective_mode(key, Some(current), account);
    if has_mode {
        rec.insert("mode".into(), mode.cloned().unwrap_or(Value::Null));
    }
    if has_rp {
        rec.insert(
            "replyPolicy".into(),
            reply_policy.cloned().unwrap_or(Value::Null),
        );
    }
    if has_note {
        rec.insert("note".into(), json!(clean_note.unwrap_or("")));
    }
    let updated_val = Value::Object(rec.clone());
    let after = effective_mode(key, Some(&updated_val), account);
    if before == "ignore" && after != "ignore" {
        rec.insert("watermark".into(), Value::Null);
        rec.insert("sinceMs".into(), json!(now_ms));
    }
    if after != before {
        rec.insert("modeChangedAtMs".into(), json!(now_ms));
    }
    Value::Object(rec)
}

pub fn event_view(record: &Value) -> Value {
    let obj = record.as_object();
    let keys = [
        "eventId",
        "thread",
        "senderId",
        "senderName",
        "text",
        "sentAtMs",
        "messageType",
        "disposition",
        "replyToExternalId",
        "mentionsAll",
        "mentionedIds",
        "url",
    ];
    let mut out = Map::new();
    for k in keys {
        out.insert(
            k.into(),
            obj.and_then(|o| o.get(k)).cloned().unwrap_or(Value::Null),
        );
    }
    let sk = obj
        .and_then(|o| o.get("senderKind"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("user");
    out.insert("senderKind".into(), json!(sk));
    out.insert(
        "media".into(),
        obj.and_then(|o| o.get("media"))
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    out.insert(
        "deliveries".into(),
        obj.and_then(|o| o.get("deliveries"))
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    if let Some(rev) = obj.and_then(|o| o.get("revisions")) {
        if rev.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
            out.insert("revisions".into(), rev.clone());
        }
    }
    if obj
        .and_then(|o| o.get("recalled"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        out.insert("recalled".into(), json!(true));
    }
    Value::Object(out)
}

pub fn read_target(args: &Value) -> Result<(Option<ThreadKey>, Option<String>), RpcError> {
    let thread_arg = args
        .get("thread")
        .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true));
    let thread = match thread_arg {
        Some(v) => Some(ThreadKey::parse(&py_str(v))?),
        None => None,
    };
    let eid_arg = args
        .get("event_id")
        .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true));
    let Some(eid_val) = eid_arg else {
        return Ok((thread, None));
    };
    let Some(eid_str) = eid_val.as_str() else {
        return Err(RpcError::channel(
            "invalid_event_id",
            "Event ID must look like dx:gid:<digits>/<digits> or github:<owner>/<repo>#<number>/<digits>",
        ));
    };
    let (ev_thread, ext) = parse_event_id(eid_str)?;
    if let Some(ref tk) = thread {
        if tk != &ev_thread {
            return Err(RpcError::channel(
                "invalid_arguments",
                "thread and event_id name different threads; give the event_id alone",
            ));
        }
    }
    Ok((Some(ev_thread), Some(ext)))
}

pub fn wechat_status_note(item: &Value) -> String {
    let item_id = py_str_or_empty(item.get("id"));
    let lookup = format!(
        "{{\"item_id\": {}}}",
        serde_json::to_string(&item_id).unwrap_or_else(|_| "\"\"".into())
    );
    let detail = py_str_or_empty(item.get("errorDetail"));
    let detail_trimmed = detail.trim();
    let code = py_str_or_empty(item.get("error"));
    let provider = if detail_trimmed.is_empty() {
        String::new()
    } else {
        format!(" Provider reason: {detail_trimmed}.")
    };
    let recovery = if code == "context_expired"
        || (code == "invalid_input"
            && detail_trimmed.contains("sendmessage returned -2")
            && detail_trimmed.to_lowercase().contains("prepare failed"))
    {
        " The chat's 微信 reply context expired: the owner must send ClawBot a new message in this chat (a QR re-login is not needed), then send again."
    } else if code == "auth_failed" {
        " The 微信 login session is not usable; check the account status and scan a new login code only when it says needs_login."
    } else {
        ""
    };
    format!(
        "Read channel_outbox({lookup}) for this record in any state, including after it leaves the active queue. The default channel_outbox list contains active items only; an empty list is not delivery evidence. queued/draft is not proof of acceptance; failed means the recorded send failed; unknown/delivery_unconfirmed means the outcome is unconfirmed. sent/acceptance_unverified is recorded sent, not complete-message acceptance proof; text/caption acceptance is unverified. An attachment confirmation=provider_ack means iLink accepted that file message only, not its caption and not handset delivery. Handset delivery is unknown; check the chat before requesting a new send.{provider}{recovery}"
    )
}

fn outside_review(what: &str) -> RpcError {
    RpcError::channel(
        "outside_review",
        format!(
            "While reviewing other people's messages you may {what}; anything else needs the owner (ask in the command chat)"
        ),
    )
}

pub fn confine_review(
    name: &str,
    args: &Value,
    authority_threads: &[String],
    command_chat_threads: &[String],
    outbox_item_thread: Option<&str>,
) -> Result<(), RpcError> {
    let review_tools: HashSet<String> = channels_contract()["x-assistant"]["reviewTools"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    if !review_tools.contains(name) {
        return Err(outside_review(
            "read and draft for the threads under review and tell the owner",
        ));
    }
    let auth_set: HashSet<&str> = authority_threads.iter().map(String::as_str).collect();
    if name == "channel_read" {
        let (tk, _) = read_target(args)?;
        let req = tk.as_ref().map(ThreadKey::as_str_repr);
        if !req
            .as_deref()
            .map(|t| auth_set.contains(t))
            .unwrap_or(false)
        {
            return Err(outside_review("read only the threads under review"));
        }
        return Ok(());
    }
    let mut allowed: HashSet<&str> = auth_set;
    for t in command_chat_threads {
        allowed.insert(t.as_str());
    }
    if name == "channel_outbox" {
        let (tk, _) = read_target(args)?;
        let mut thread = tk.as_ref().map(ThreadKey::as_str_repr);
        if let Some(ot) = outbox_item_thread {
            thread = Some(ot.to_string());
        }
        if let Some(ref t) = thread {
            if !allowed.contains(t.as_str()) {
                return Err(outside_review(
                    "read the outbox of the threads under review and the command chat",
                ));
            }
        }
        return Ok(());
    }
    if name == "channel_send" {
        if args
            .get("attachments")
            .map(|v| !v.is_null())
            .unwrap_or(false)
        {
            return Err(RpcError::channel(
                "attachments_not_allowed",
                "A reply drafted while reviewing other people's messages carries no files; the owner attaches files in their own request",
            ));
        }
        let (tk, _) = read_target(args)?;
        let req = tk.as_ref().map(ThreadKey::as_str_repr);
        if !req.as_deref().map(|t| allowed.contains(t)).unwrap_or(false) {
            return Err(outside_review(
                "write only to the threads under review and the command chat",
            ));
        }
    }
    Ok(())
}

pub fn notice_failure_reason(task: &Value, outcome: &str) -> String {
    if let Some(lim) = task.get("_executionLimitReason") {
        let s = py_str_or_empty(Some(lim));
        if !s.is_empty() {
            return format!("执行已达到限制（{s}）。");
        }
    }
    if let Some(stop) = task.get("_invocationStopReason").and_then(Value::as_str) {
        if stop == "stalled" || stop == "deadline" {
            return "处理已超时或停止响应。".to_string();
        }
    }
    if let Some(err) = task.get("error").and_then(Value::as_object) {
        let msg = py_str_or_empty(err.get("message"));
        let detail = py_str_or_empty(err.get("detail"));
        let raw = if !msg.trim().is_empty() { msg } else { detail };
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let first = trimmed.lines().next().unwrap_or("");
            return format!("原因：{first}");
        }
    }
    if outcome == "interrupted" {
        "尚未完成审阅：通知审阅已中断，未收到完整回复。".to_string()
    } else {
        "尚未完成审阅。".to_string()
    }
}

pub fn plan_routing_units(
    routable: &[Value],
    threads: &Value,
    delivered: &Value,
    router_id: &str,
) -> Vec<Value> {
    let has_delivery = |event_id: &str, conv_id: &str, kind: &str| -> bool {
        delivered
            .get(event_id)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter().any(|item| {
                    item.get("conversationId").and_then(Value::as_str) == Some(conv_id)
                        && item.get("kind").and_then(Value::as_str) == Some(kind)
                })
            })
            .unwrap_or(false)
    };

    // Each unit: {conversation_id, human, indices: [idx in routable], observe_thread, observe_subscribers}
    let mut units: Vec<Map<String, Value>> = Vec::new();
    let mut by_target: HashMap<String, usize> = HashMap::new();

    for (idx, item) in routable.iter().enumerate() {
        let event_id = item.get("event_id").and_then(Value::as_str).unwrap_or("");
        let thread = item.get("thread").and_then(Value::as_str).unwrap_or("");
        let disposition = item
            .get("disposition")
            .and_then(Value::as_str)
            .unwrap_or("");
        if disposition == "command" {
            if !has_delivery(event_id, router_id, "human") {
                let mut u = Map::new();
                u.insert("conversation_id".into(), json!(router_id));
                u.insert("human".into(), json!(true));
                u.insert("indices".into(), json!([idx]));
                u.insert("observe".into(), Value::Null);
                units.push(u);
            }
            continue;
        }
        let subscribers: Vec<String> = threads
            .get(thread)
            .and_then(|t| t.get("subscribers"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter(|&c| c != router_id)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if !subscribers.is_empty() {
            for conv_id in &subscribers {
                if !has_delivery(event_id, conv_id, "turn") {
                    let u_idx = *by_target.entry(conv_id.clone()).or_insert_with(|| {
                        let pos = units.len();
                        let mut u = Map::new();
                        u.insert("conversation_id".into(), json!(conv_id));
                        u.insert("human".into(), json!(false));
                        u.insert("indices".into(), json!([]));
                        u.insert("observe".into(), Value::Null);
                        units.push(u);
                        pos
                    });
                    if let Some(arr) = units[u_idx]
                        .get_mut("indices")
                        .and_then(Value::as_array_mut)
                    {
                        arr.push(json!(idx));
                    }
                }
            }
            if !has_delivery(event_id, router_id, "observation") {
                let obs_key = format!("\0observe:{thread}");
                let u_idx = *by_target.entry(obs_key).or_insert_with(|| {
                    let pos = units.len();
                    let mut u = Map::new();
                    u.insert("conversation_id".into(), json!(router_id));
                    u.insert("human".into(), json!(false));
                    u.insert("indices".into(), json!([]));
                    u.insert(
                        "observe".into(),
                        json!({ "thread": thread, "subscribers": subscribers }),
                    );
                    units.push(u);
                    pos
                });
                if let Some(arr) = units[u_idx]
                    .get_mut("indices")
                    .and_then(Value::as_array_mut)
                {
                    arr.push(json!(idx));
                }
            }
        } else if disposition == "candidate" && !has_delivery(event_id, router_id, "turn") {
            let u_idx = *by_target.entry(router_id.to_string()).or_insert_with(|| {
                let pos = units.len();
                let mut u = Map::new();
                u.insert("conversation_id".into(), json!(router_id));
                u.insert("human".into(), json!(false));
                u.insert("indices".into(), json!([]));
                u.insert("observe".into(), Value::Null);
                units.push(u);
                pos
            });
            if let Some(arr) = units[u_idx]
                .get_mut("indices")
                .and_then(Value::as_array_mut)
            {
                arr.push(json!(idx));
            }
        }
    }

    units.into_iter().map(Value::Object).collect()
}

pub fn preview_plan_from_converters(records: &[Value], converters: &[Value]) -> Vec<Value> {
    let rendition_sources: HashSet<String> = channels_contract()["x-dxAttachments"]
        ["renditionSources"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let slide_sources: HashSet<String> = channels_contract()["x-dxAttachments"]
        ["slideImageSources"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let deck_changed = "它的 Tofu 幻灯片源文件在导出后改过，预览会与文件不符";

    let mut plan = Vec::new();
    for (rec, conv) in records.iter().zip(converters.iter()) {
        if !rec.get("renditionOf").map(Value::is_null).unwrap_or(true) {
            continue;
        }
        let name = rec.get("name").and_then(Value::as_str).unwrap_or("");
        let suffix = Path::new(name)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !rendition_sources.contains(&suffix) {
            continue;
        }
        let converter = conv.get("converter").and_then(Value::as_str).unwrap_or("");
        let reason = conv.get("reason").and_then(Value::as_str).unwrap_or("");
        if converter.is_empty() {
            let why = if reason == deck_changed {
                "its Tofu deck source changed after this pptx was exported"
            } else {
                "the only converter here renders pptx files exported from a Tofu deck"
            };
            plan.push(json!({
                "name": name,
                "preview": format!("none ({why}); the message will say that no preview copy was made"),
            }));
        } else {
            let copies = if slide_sources.contains(&suffix) {
                "a PDF copy and one image per slide"
            } else {
                "a PDF copy"
            };
            plan.push(json!({
                "name": name,
                "preview": format!("{copies}, rendered from its Tofu deck (deck.pptd) when it is sent"),
            }));
        }
    }
    plan
}

pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "channels.media.safe_name" => {
            let fallback = payload
                .get("fallback")
                .and_then(Value::as_str)
                .unwrap_or("attachment");
            Ok(json!({ "name": safe_media_name(payload.get("name"), fallback) }))
        }
        "channels.media.resolve_plan" => {
            let item = payload
                .get("item")
                .ok_or_else(|| RpcError::value("item required"))?;
            let has_port = payload
                .get("has_port")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending");
            let retryable = item
                .get("retryable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let source = item.get("source").and_then(Value::as_str).unwrap_or("");
            let action = if status == "attached"
                || (status == "failed" && (!retryable || source.is_empty()))
            {
                "keep"
            } else if !has_port {
                "no_port"
            } else {
                "download"
            };
            Ok(json!({ "action": action }))
        }
        "channels.store.digest" => {
            let value = payload.get("value").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "digest": digest32(value) }))
        }
        "channels.store.default_account" => {
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            let now = py_int_or_zero(payload.get("now_ms"));
            Ok(json!({ "account": default_account_record(channel, now) }))
        }
        "channels.store.default_thread" => {
            let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "thread": default_thread_record(key, kind) }))
        }
        "channels.store.mutate_event" => {
            let mut rec = payload
                .get("current")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| {
                    RpcError::channel("event_missing", "Recorded channel event disappeared")
                })?;
            match payload.get("kind").and_then(Value::as_str).unwrap_or("") {
                "media" => {
                    rec.insert(
                        "media".into(),
                        payload.get("media").cloned().unwrap_or_else(|| json!([])),
                    );
                }
                "delivery" => {
                    let mut del = rec
                        .get("deliveries")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if let Some(entry) = payload.get("delivery") {
                        del.push(entry.clone());
                    }
                    rec.insert("deliveries".into(), Value::Array(del));
                }
                "routed" => {
                    rec.insert("state".into(), json!("routed"));
                }
                other => {
                    return Err(RpcError::value(format!(
                        "unknown mutate_event kind: {other}"
                    )))
                }
            }
            Ok(json!({ "record": Value::Object(rec) }))
        }
        "channels.store.outbox_item_id" => {
            let owner = py_int_or_zero(payload.get("owner"));
            let thread = payload.get("thread").and_then(Value::as_str).unwrap_or("");
            let idem = payload
                .get("idempotency_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({ "item_id": outbox_item_id(owner, thread, idem) }))
        }
        "channels.store.record_change" => {
            let change = payload
                .get("change")
                .ok_or_else(|| RpcError::value("change required"))?;
            let now = py_int_or_zero(payload.get("now_ms"));
            let (outcome, updated) =
                record_change_apply(payload.get("current").filter(|v| !v.is_null()), change, now);
            Ok(json!({ "outcome": outcome, "record": updated }))
        }
        "channels.store.set_status" => {
            let account = payload
                .get("account")
                .ok_or_else(|| RpcError::value("account required"))?;
            let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
            let detail = payload.get("detail").and_then(Value::as_str).unwrap_or("");
            let connected = payload.get("connected_at_ms").and_then(Value::as_i64);
            let now = py_int_or_zero(payload.get("now_ms"));
            let (changed, updated) = set_status_apply(account, state, detail, connected, now);
            Ok(json!({ "changed": changed, "account": updated }))
        }
        "channels.service.owner_note" => Ok(json!({ "note": owner_note(payload.get("value"))? })),
        "channels.service.thread_view" => {
            let rec = payload
                .get("record")
                .ok_or_else(|| RpcError::value("record required"))?;
            Ok(
                json!({ "view": thread_view(rec, payload.get("account").filter(|v| !v.is_null()))? }),
            )
        }
        "channels.service.validate_channel" => {
            let ch = payload.get("channel").and_then(Value::as_str);
            let channels = contract_channels();
            let valid = ch.map(|c| channels.iter().any(|x| x == c)).unwrap_or(false);
            if !valid {
                let list_repr = format!(
                    "[{}]",
                    channels
                        .iter()
                        .map(|s| format!("'{s}'"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                return Err(RpcError::channel(
                    "invalid_channel",
                    format!("channel must be one of {list_repr}"),
                ));
            }
            Ok(json!({ "ok": true }))
        }
        "channels.service.validate_configure_thread" => {
            let thread = payload.get("thread").and_then(Value::as_str).unwrap_or("");
            let has_mode = payload
                .get("has_mode")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_rp = payload
                .get("has_reply_policy")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_note = payload
                .get("has_note")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (tk, clean_note) = validate_configure_thread(
                thread,
                has_mode,
                payload.get("mode"),
                has_rp,
                payload.get("reply_policy"),
                has_note,
                payload.get("note"),
            )?;
            Ok(json!({ "thread": tk.to_json(), "clean_note": clean_note }))
        }
        "channels.service.apply_configure_thread" => {
            let tk = ThreadKey::parse(payload.get("thread").and_then(Value::as_str).unwrap_or(""))?;
            let current = payload
                .get("current")
                .ok_or_else(|| RpcError::value("current required"))?;
            let has_mode = payload
                .get("has_mode")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_rp = payload
                .get("has_reply_policy")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_note = payload
                .get("has_note")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let clean_note = payload.get("clean_note").and_then(Value::as_str);
            let now = py_int_or_zero(payload.get("now_ms"));
            let updated = apply_configure_thread(
                &tk,
                current,
                payload.get("account").filter(|v| !v.is_null()),
                has_mode,
                payload.get("mode"),
                has_rp,
                payload.get("reply_policy"),
                has_note,
                clean_note,
                now,
            );
            Ok(json!({ "record": updated }))
        }
        "channels.tools.event_view" => {
            let rec = payload
                .get("record")
                .ok_or_else(|| RpcError::value("record required"))?;
            Ok(json!({ "view": event_view(rec) }))
        }
        "channels.tools.read_target" => {
            let args = payload
                .get("args")
                .ok_or_else(|| RpcError::value("args required"))?;
            let (tk, ext) = read_target(args)?;
            Ok(json!({
                "thread": tk.map(|t| t.to_json()).unwrap_or(Value::Null),
                "external_id": ext,
            }))
        }
        "channels.tools.wechat_status_note" => {
            let item = payload
                .get("item")
                .ok_or_else(|| RpcError::value("item required"))?;
            Ok(json!({ "note": wechat_status_note(item) }))
        }
        "channels.tools.confine_review" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let args = payload
                .get("args")
                .ok_or_else(|| RpcError::value("args required"))?;
            let auth_threads: Vec<String> = payload
                .get("authority_threads")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(py_str).collect())
                .unwrap_or_default();
            let cmd_threads: Vec<String> = payload
                .get("command_chat_threads")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(py_str).collect())
                .unwrap_or_default();
            let outbox_thread = payload.get("outbox_item_thread").and_then(Value::as_str);
            confine_review(name, args, &auth_threads, &cmd_threads, outbox_thread)?;
            Ok(json!({ "ok": true }))
        }
        "channels.autoreply.notice_failure_reason" => {
            let task = payload
                .get("task")
                .ok_or_else(|| RpcError::value("task required"))?;
            let outcome = payload
                .get("outcome")
                .and_then(Value::as_str)
                .unwrap_or("error");
            Ok(json!({ "reason": notice_failure_reason(task, outcome) }))
        }
        "channels.autoreply.notice_failure_text" => {
            let task = payload
                .get("task")
                .ok_or_else(|| RpcError::value("task required"))?;
            let outcome = payload
                .get("outcome")
                .and_then(Value::as_str)
                .unwrap_or("error");
            let recovering = payload
                .get("recovering")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reason = notice_failure_reason(task, outcome);
            let suffix = if recovering {
                " 已自动从断点继续处理这条通知，保留已完成的工具结果，无需重新发送。"
            } else {
                " 请重新发送该通知或在 Tofu 总负责人对话中处理。"
            };
            Ok(json!({ "text": format!("总负责人未能完成一条通知的审阅：{reason}{suffix}") }))
        }
        "channels.autoreply.segment_revision" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "revision": &sha256_hex(text)[..16] }))
        }
        "channels.ingress.plan_routing" => {
            let routable = payload
                .get("routable")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let threads = payload
                .get("threads")
                .ok_or_else(|| RpcError::value("threads required"))?;
            let delivered = payload
                .get("delivered")
                .ok_or_else(|| RpcError::value("delivered required"))?;
            let router_id = payload
                .get("router_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({ "units": plan_routing_units(routable, threads, delivered, router_id) }))
        }
        "channels.ingress.echo_classify" => {
            let owner_uid = payload
                .get("owner_uid")
                .and_then(Value::as_str)
                .unwrap_or("");
            let sender_id = payload
                .get("sender_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let marker = payload
                .get("outbox_marker")
                .and_then(Value::as_str)
                .unwrap_or("");
            let marker_exists = payload
                .get("marker_exists")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let stored_echo = payload
                .get("stored_echo")
                .and_then(Value::as_str)
                .unwrap_or("");
            let host_sent = payload
                .get("host_sent")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let own_connection = payload
                .get("own_connection")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let robot_echo = payload
                .get("robot_echo")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if owner_uid.is_empty() {
                return Ok(
                    json!({ "echo": Value::Null, "remember_host": false, "log": Value::Null }),
                );
            }
            if sender_id != owner_uid {
                return Ok(json!({
                    "echo": if robot_echo { json!("-") } else { Value::Null },
                    "remember_host": false,
                    "log": Value::Null,
                }));
            }
            if !marker.is_empty() && marker_exists {
                return Ok(json!({ "echo": marker, "remember_host": false, "log": Value::Null }));
            }
            if !stored_echo.is_empty() {
                return Ok(
                    json!({ "echo": stored_echo, "remember_host": false, "log": Value::Null }),
                );
            }
            if !marker.is_empty() {
                return Ok(json!({ "echo": "-", "remember_host": false, "log": "unknown_marker" }));
            }
            if host_sent {
                return Ok(json!({ "echo": "-", "remember_host": true, "log": "host_sent" }));
            }
            Ok(json!({
                "echo": if own_connection { json!("-") } else { Value::Null },
                "remember_host": false,
                "log": Value::Null,
            }))
        }
        "channels.ingress.touch_ignored" => {
            let mut rec = payload
                .get("current")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| RpcError::value("current required"))?;
            let title = payload.get("title").and_then(Value::as_str).unwrap_or("");
            let sent_at = py_int_or_zero(payload.get("sent_at_ms"));
            rec.insert("title".into(), json!(title));
            let prev = py_int_or_zero(rec.get("lastEventAtMs"));
            rec.insert("lastEventAtMs".into(), json!(prev.max(sent_at)));
            Ok(json!({ "record": Value::Object(rec) }))
        }
        "channels.ingress.missing_subscriber_candidates" => {
            let events = payload
                .get("events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let delivered = payload.get("delivered").unwrap_or(&Value::Null);
            let router_id = payload
                .get("router_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut indices = Vec::new();
            for (idx, item) in events.iter().enumerate() {
                if item.get("disposition").and_then(Value::as_str) != Some("candidate") {
                    continue;
                }
                let eid = item.get("event_id").and_then(Value::as_str).unwrap_or("");
                let already = delivered
                    .get(eid)
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|d| {
                            d.get("conversationId").and_then(Value::as_str) == Some(router_id)
                                && d.get("kind").and_then(Value::as_str) == Some("turn")
                        })
                    });
                if !already {
                    indices.push(idx);
                }
            }
            Ok(json!({ "indices": indices }))
        }
        "channels.ingress.advance_watermark" => {
            let mut rec = payload
                .get("current")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| RpcError::value("current required"))?;
            let newest_ext = payload
                .get("newest_external_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let max_sent = py_int_or_zero(payload.get("max_sent_at_ms"));
            let title = payload.get("title").and_then(Value::as_str).unwrap_or("");
            let mv = payload.get("move").and_then(Value::as_bool).unwrap_or(true);
            let cur_wm = rec.get("watermark").and_then(Value::as_str);
            if mv && external_id_after(newest_ext, cur_wm)? {
                rec.insert("watermark".into(), json!(newest_ext));
            }
            let prev_last = py_int_or_zero(rec.get("lastEventAtMs"));
            rec.insert("lastEventAtMs".into(), json!(prev_last.max(max_sent)));
            if !title.is_empty() {
                rec.insert("title".into(), json!(title));
            }
            Ok(json!({ "record": Value::Object(rec) }))
        }
        "channels.renditions.preview_plan" => {
            let records = payload
                .get("records")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let converters = payload
                .get("converters")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!({ "plan": preview_plan_from_converters(records, converters) }))
        }
        "channels.host.supports" => {
            let descriptor = payload.get("descriptor").unwrap_or(&Value::Null);
            let path = payload
                .get("capability_path")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            let supported = match path {
                None => true,
                Some(parts) => {
                    let mut cur = descriptor;
                    let mut ok = true;
                    for p in parts {
                        let key = p.as_str().unwrap_or("");
                        if let Some(next) = cur.as_object().and_then(|m| m.get(key)) {
                            cur = next;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    ok && match cur {
                        Value::Null => false,
                        Value::Bool(b) => *b,
                        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
                        Value::String(s) => !s.is_empty(),
                        Value::Array(a) => !a.is_empty(),
                        Value::Object(m) => !m.is_empty(),
                    }
                }
            };
            Ok(json!({ "supported": supported }))
        }
        "channels.host.identity_for" => {
            let descriptor = payload.get("descriptor").unwrap_or(&Value::Null);
            let is_robot_thread = payload
                .get("is_robot_thread")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let identities = descriptor.get("identities").and_then(Value::as_object);
            let has_self = identities.is_some_and(|m| m.contains_key("self"));
            let has_bot = identities.is_some_and(|m| m.contains_key("bot"));
            let identity = if !has_self || (has_bot && is_robot_thread) {
                "bot"
            } else {
                "self"
            };
            Ok(json!({ "identity": identity }))
        }
        "channels.host.rate_limit_remaining_ms" => {
            let health = payload.get("last_health").unwrap_or(&Value::Null);
            let now_ms = py_int_or_zero(payload.get("now_ms"));
            let state = health.get("state").and_then(Value::as_str).unwrap_or("");
            let resume = health
                .get("resumeAtMs")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let rem = if state == "rate_limited" && resume > now_ms {
                Some(resume - now_ms)
            } else {
                None
            };
            Ok(json!({ "remaining_ms": rem }))
        }
        "channels.host.documented_window_ms" => {
            let descriptor = payload.get("descriptor").unwrap_or(&Value::Null);
            let identity = payload
                .get("identity")
                .and_then(Value::as_str)
                .unwrap_or("");
            let limits = descriptor
                .pointer(&format!("/identities/{identity}/rateLimits"))
                .and_then(Value::as_array);
            let window = limits.and_then(|arr| {
                arr.iter()
                    .filter_map(|l| l.get("windowMs").and_then(Value::as_i64))
                    .min()
            });
            Ok(json!({ "window_ms": window }))
        }
        "channels.host.max_text_bytes" => {
            let descriptor = payload.get("descriptor").unwrap_or(&Value::Null);
            let identity = payload
                .get("identity")
                .and_then(Value::as_str)
                .unwrap_or("");
            let id_obj = descriptor
                .pointer(&format!("/identities/{identity}"))
                .and_then(Value::as_object);
            let markers = id_obj
                .and_then(|m| m.get("markers"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let hist_read = descriptor
                .pointer("/history/read")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let max_bytes = if !markers && hist_read {
                Value::Null
            } else {
                id_obj
                    .and_then(|m| m.get("maxTextBytes"))
                    .cloned()
                    .unwrap_or(Value::Null)
            };
            Ok(json!({ "max_text_bytes": max_bytes }))
        }
        "channels.catchup.history_query" => {
            let thread_ref = payload.get("thread_ref").cloned().unwrap_or(json!({}));
            let record = payload.get("record").unwrap_or(&Value::Null);
            let frontier = py_int_or_zero(payload.get("frontier"));
            let mut query = Map::new();
            query.insert("thread".to_string(), thread_ref);
            if let Some(wm) = record
                .get("watermark")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                query.insert("afterSeq".to_string(), json!(wm));
            } else {
                let since_ms = py_int_or_zero(record.get("sinceMs"));
                query.insert("sinceMs".to_string(), json!(frontier.max(since_ms)));
            }
            Ok(json!({ "query": Value::Object(query) }))
        }
        "channels.host.check_call" => {
            let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
            let descriptor = payload.get("descriptor").unwrap_or(&Value::Null);
            let proto = crate::channels::contracts::protocol_contract();
            let errors = &proto["x-errors"];
            let methods = &proto["x-methods"];
            let Some(spec) = methods.get(method).and_then(Value::as_object) else {
                return Err(RpcError::key(format!("'{method}'")));
            };
            if spec.get("direction").and_then(Value::as_str) != Some("core_to_adapter") {
                return Err(RpcError::protocol(
                    errors["methodNotFound"].as_i64().unwrap_or(-32601),
                    format!("{method} is not a core-to-adapter method"),
                    None,
                ));
            }
            if descriptor.is_null() && method != "initialize" {
                return Err(RpcError::protocol(
                    errors["notInitialized"].as_i64().unwrap_or(-32002),
                    "The adapter session is not initialized",
                    None,
                ));
            }
            if let Some(cap) = spec
                .get("capability")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let mut cur = descriptor;
                let mut ok = true;
                for part in cap.split('.') {
                    if let Some(next) = cur.as_object().and_then(|m| m.get(part)) {
                        cur = next;
                    } else {
                        ok = false;
                        break;
                    }
                }
                let truthy = ok
                    && match cur {
                        Value::Null => false,
                        Value::Bool(b) => *b,
                        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
                        Value::String(s) => !s.is_empty(),
                        Value::Array(a) => !a.is_empty(),
                        Value::Object(m) => !m.is_empty(),
                    };
                if !truthy {
                    return Err(RpcError::protocol(
                        errors["capabilityMissing"].as_i64().unwrap_or(-32004),
                        format!("The adapter declared no {cap}"),
                        None,
                    ));
                }
            }
            Ok(json!({
                "params_def": spec.get("params").and_then(Value::as_str).unwrap_or(""),
                "result_def": spec.get("result").and_then(Value::as_str).unwrap_or(""),
            }))
        }
        "channels.host.check_health" => {
            let health = payload.get("health").unwrap_or(&Value::Null);
            let code = health.get("code").and_then(Value::as_str).unwrap_or("");
            let state = health.get("state").and_then(Value::as_str).unwrap_or("");
            let proto = crate::channels::contracts::protocol_contract();
            let expected = proto["x-healthCodes"]
                .get(code)
                .and_then(|c| c.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if expected != state {
                return Err(RpcError::protocol(
                    proto["x-errors"]["invalidParams"]
                        .as_i64()
                        .unwrap_or(-32602),
                    format!("Health code {code} belongs to {expected}"),
                    None,
                ));
            }
            Ok(json!({ "connected": state == "connected" }))
        }
        "channels.host.finalize_receipt" => {
            let intent = payload.get("intent").unwrap_or(&Value::Null);
            let mut receipt = payload.get("receipt").cloned().unwrap_or(json!({}));
            let descriptor = payload.get("descriptor").unwrap_or(&Value::Null);
            let proto = crate::channels::contracts::protocol_contract();
            if receipt.get("intentId") != intent.get("intentId") {
                return Err(RpcError::protocol(
                    proto["x-errors"]["invalidParams"]
                        .as_i64()
                        .unwrap_or(-32602),
                    "The receipt names another intent",
                    None,
                ));
            }
            let status = receipt.get("status").and_then(Value::as_str).unwrap_or("");
            let code = receipt.get("code").and_then(Value::as_str).unwrap_or("");
            let retry_missing = receipt
                .get("retryAfterMs")
                .map(Value::is_null)
                .unwrap_or(true);
            if status == "deferred" && code == "rate_limited" && retry_missing {
                let identity = intent.get("identity").and_then(Value::as_str).unwrap_or("");
                let window = descriptor
                    .pointer(&format!("/identities/{identity}/rateLimits"))
                    .and_then(Value::as_array)
                    .and_then(|arr| {
                        arr.iter()
                            .filter_map(|l| l.get("windowMs").and_then(Value::as_i64))
                            .min()
                    });
                if let (Some(w), Some(obj)) = (window, receipt.as_object_mut()) {
                    obj.insert("retryAfterMs".into(), json!(w));
                }
            }
            Ok(json!({ "result": crate::channels::codec::legacy_from_receipt(&receipt)? }))
        }
        "channels.host.build_text_intent" => {
            let thread = payload.get("thread").and_then(Value::as_str).unwrap_or("");
            let marker = payload.get("marker").and_then(Value::as_str).unwrap_or("");
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let identity = payload
                .get("identity")
                .and_then(Value::as_str)
                .unwrap_or("self");
            let descriptor = payload.get("descriptor").unwrap_or(&Value::Null);
            let reply_to = payload
                .get("reply_to")
                .and_then(Value::as_str)
                .unwrap_or("");
            let fmt = descriptor
                .pointer(&format!("/identities/{identity}/formats/0"))
                .and_then(Value::as_str)
                .unwrap_or("markdown");
            let tk = ThreadKey::parse(thread)?;
            let mut intent = json!({
                "intentId": marker,
                "idempotencyKey": marker,
                "thread": crate::channels::codec::thread_ref_from_key(&tk, "")?,
                "identity": identity,
                "part": { "type": "text", "format": fmt, "text": text },
            });
            if !reply_to.is_empty() {
                if let Some(obj) = intent.as_object_mut() {
                    obj.insert(
                        "replyTo".into(),
                        json!({ "messageId": reply_to, "seq": reply_to }),
                    );
                }
            }
            Ok(json!({ "intent": intent }))
        }
        "channels.autoreply.labels" => Ok(json!({
            "receipt": {
                "started": "收到，总负责人已开始处理。",
                "steered": "收到，已并入总负责人正在处理的任务。",
                "queued": "收到，已排队，前一项处理完后开始。",
            },
            "terminal": {
                "done": "总负责人处理完成。",
                "aborted": "总负责人已中止处理。",
                "error": "总负责人处理失败，请重新发送或到 Tofu 查看详情。",
                "interrupted": "总负责人处理中断，请重新发送或到 Tofu 查看详情。",
            },
        })),
        "channels.autoreply.parse_progress" => {
            let tool_name = payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let has_status = payload
                .get("status")
                .map(|v| !v.is_null() && v.as_str() != Some(""))
                .unwrap_or(false);
            if tool_name != "update_task_progress" || has_status {
                return Ok(json!({ "revision": Value::Null }));
            }
            let raw = payload
                .get("tool_content")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
                return Ok(json!({ "revision": Value::Null }));
            };
            if parsed.get("changed").and_then(Value::as_bool) != Some(true) {
                return Ok(json!({ "revision": Value::Null }));
            }
            let rev = parsed.get("revision").and_then(Value::as_i64);
            Ok(json!({ "revision": rev }))
        }
        "channels.autoreply.classify_terminal" => {
            let cause = payload.get("cause").and_then(Value::as_str).unwrap_or("");
            let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
            let exec_limit = payload
                .get("exec_limit")
                .map(|v| !v.is_null() && v != &json!("") && v != &json!(false))
                .unwrap_or(false);
            let mut outcome = if matches!(cause, "invocation_stalled" | "invocation_deadline") {
                "interrupted"
            } else if status == "interrupted" {
                "aborted"
            } else if matches!(status, "completed" | "truncated") {
                "done"
            } else {
                "error"
            };
            if outcome == "aborted" && exec_limit {
                outcome = "error";
            }
            let empty_stop = payload
                .get("error")
                .and_then(Value::as_object)
                .is_some_and(|e| {
                    e.get("kind").and_then(Value::as_str) == Some("abnormal_stop")
                        && py_str_or_empty(e.get("raw")).contains("empty_stop")
                });
            let label = match outcome {
                "done" => "总负责人处理完成。",
                "aborted" => "总负责人已中止处理。",
                "interrupted" => "总负责人处理中断，请重新发送或到 Tofu 查看详情。",
                _ => "总负责人处理失败，请重新发送或到 Tofu 查看详情。",
            };
            Ok(json!({ "outcome": outcome, "label": label, "empty_stop": empty_stop }))
        }
        "channels.autoreply.notice_failure_plan" => {
            let source = payload.get("source").unwrap_or(&Value::Null);
            let origin = source.pointer("/projection/origin").unwrap_or(&Value::Null);
            let channel = origin.get("channel").unwrap_or(&Value::Null);
            let raw_name = channel.get("channel").and_then(Value::as_str).unwrap_or("");
            let name =
                if !raw_name.is_empty() && crate::channels::policy::has_command_chat(raw_name)? {
                    raw_name.to_string()
                } else {
                    "dx".to_string()
                };
            let command_chat = payload
                .get("command_chat")
                .and_then(Value::as_str)
                .unwrap_or("");
            if payload.get("stage").and_then(Value::as_str) == Some("channel_name") {
                return Ok(json!({ "channel": name }));
            }
            if command_chat.is_empty() {
                return Ok(json!({ "enqueue": false }));
            }
            let task = payload.get("task").unwrap_or(&Value::Null);
            let outcome = payload
                .get("outcome")
                .and_then(Value::as_str)
                .unwrap_or("error");
            let recovering = payload
                .get("recovering")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reason = notice_failure_reason(task, outcome);
            let suffix = if recovering {
                " 已自动从断点继续处理这条通知，保留已完成的工具结果，无需重新发送。"
            } else {
                " 请重新发送该通知或在 Tofu 总负责人对话中处理。"
            };
            let text = format!("总负责人未能完成一条通知的审阅：{reason}{suffix}");
            let reply_to = if channel.get("thread").and_then(Value::as_str) == Some(command_chat)
                && origin.get("initiator").and_then(Value::as_str) == Some("channel")
            {
                channel
                    .get("eventIds")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            Ok(json!({
                "enqueue": true,
                "channel": name,
                "command_chat": command_chat,
                "text": text,
                "reply_to": reply_to,
            }))
        }
        "channels.service.validate_outbox_attachment" => {
            let records = payload.get("records").and_then(Value::as_array);
            let idx = payload.get("index").and_then(Value::as_i64).unwrap_or(-1);
            let valid = records.is_some_and(|arr| {
                idx >= 0
                    && (idx as usize) < arr.len()
                    && arr[idx as usize].get("kind").and_then(Value::as_str) == Some("image")
                    && arr[idx as usize]
                        .get("renditionOf")
                        .map(Value::is_null)
                        .unwrap_or(true)
            });
            if !valid {
                return Err(RpcError::channel(
                    "not_found",
                    "No original image at that position of the outbox item",
                ));
            }
            Ok(json!({ "ok": true }))
        }
        "channels.tools.send_result" => {
            let item = payload
                .get("item")
                .ok_or_else(|| RpcError::value("item required"))?;
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            let note = if channel == "wechat" {
                wechat_status_note(item)
            } else {
                "queued/draft is not proof of delivery; read channel_outbox for the outcome"
                    .to_string()
            };
            Ok(json!({ "item": item, "note": note }))
        }
        _ => Err(RpcError::unknown_op(op)),
    }
}
