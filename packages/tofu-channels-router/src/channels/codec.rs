//! Channel protocol codec: protocol envelopes <-> core ChannelEvent/ChannelChange/QuotedMessage/Receipt/Health.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::channels::contracts::{protocol_contract, protocol_table};
use crate::channels::model::{
    bot_decode, bot_encode, bot_external_id, ThreadKey, CHANGE_KINDS, MEDIA_KINDS,
};
use crate::error::RpcError;
use crate::util::{py_int_or_zero, py_str, py_str_or_empty};

pub const DEFINITE_SEND_FAILURES: &[&str] = &[
    "invalid_input",
    "context_expired",
    "unsupported_target",
    "reply_target_not_found",
    "reply_target_lookup_failed",
    "sdk_not_found",
    "auth_failed",
    "forbidden",
    "attachment_rejected",
];

fn codec_for(channel: &str) -> String {
    let table = protocol_table("x-threadKeyCodecs");
    table
        .get(channel)
        .or_else(|| table.get("default"))
        .and_then(Value::as_str)
        .unwrap_or("base32")
        .to_string()
}

fn seconds_digits() -> usize {
    protocol_contract()["x-externalIds"]["secondsDigits"]
        .as_u64()
        .unwrap_or(10) as usize
}

fn deferred_send_codes() -> HashSet<String> {
    protocol_contract()["x-legacy"]["deferredSendCodes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn thread_key_from_ref(channel: &str, ref_obj: &Value) -> Result<ThreadKey, RpcError> {
    let obj = ref_obj
        .as_object()
        .ok_or_else(|| RpcError::value("ref must be an object"))?;
    let kind = obj
        .get("kind")
        .map(py_str)
        .ok_or_else(|| RpcError::key("'kind'"))?;
    let ident = obj
        .get("id")
        .map(py_str)
        .ok_or_else(|| RpcError::key("'id'"))?;
    let codec = codec_for(channel);
    if codec == "github_issue" {
        if kind != "issue" {
            return Err(RpcError::channel(
                "invalid_thread",
                "GitHub threads are issues or pull requests",
            ));
        }
        return ThreadKey::parse(&format!("github:{ident}"));
    }
    if codec == "digits" {
        return ThreadKey::new(channel, &kind, &ident);
    }
    let encoded = bot_encode(&ident)?;
    ThreadKey::new(channel, &kind, &encoded)
}

pub fn thread_ref_from_key(key: &ThreadKey, title: &str) -> Result<Value, RpcError> {
    let codec = codec_for(&key.channel);
    let ident = if codec == "digits" || codec == "github_issue" {
        key.external_id.clone()
    } else {
        bot_decode(&key.external_id)?
    };
    let mut out = Map::new();
    out.insert("kind".into(), json!(key.kind));
    out.insert("id".into(), json!(ident));
    if !title.is_empty() {
        out.insert("title".into(), json!(title));
    }
    Ok(Value::Object(out))
}

pub fn quoted_from_protocol(message: &Value) -> Result<Value, RpcError> {
    let obj = message
        .as_object()
        .ok_or_else(|| RpcError::value("quoted message must be an object"))?;
    let sender = obj.get("sender").and_then(Value::as_object);
    let mut texts: Vec<String> = Vec::new();
    let mut attachments: Vec<Value> = Vec::new();
    if let Some(parts) = obj.get("parts").and_then(Value::as_array) {
        for part in parts {
            let pobj = part
                .as_object()
                .ok_or_else(|| RpcError::value("part must be an object"))?;
            let ptype = pobj
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::key("'type'"))?;
            if ptype == "text" {
                let t = pobj
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::key("'text'"))?;
                texts.push(t.to_string());
            } else if ptype == "card" {
                let t = pobj
                    .get("fallbackText")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::key("'fallbackText'"))?;
                texts.push(t.to_string());
            } else {
                let kind = pobj
                    .get("kind")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::key("'kind'"))?;
                let name = pobj
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::key("'name'"))?;
                attachments.push(json!({
                    "kind": kind,
                    "name": name,
                    "mime_type": pobj.get("mimeType").and_then(Value::as_str).unwrap_or(""),
                    "size_bytes": py_int_or_zero(pobj.get("sizeBytes")),
                    "duration_s": py_int_or_zero(pobj.get("durationS")),
                }));
            }
        }
    }
    let echo = obj.get("echo").and_then(Value::as_object);
    let joined_text = texts
        .into_iter()
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    Ok(json!({
        "sender_id": py_str_or_empty(sender.and_then(|s| s.get("id"))),
        "sender_name": py_str_or_empty(sender.and_then(|s| s.get("name"))),
        "sender_kind": py_str_or_empty(sender.and_then(|s| s.get("kind"))),
        "sent_at_ms": obj.get("timeMs").cloned().unwrap_or(Value::Null),
        "text": joined_text,
        "attachments": attachments,
        "marker": py_str_or_empty(echo.and_then(|e| e.get("marker"))),
        "host_sent": echo.and_then(|e| e.get("hostSent")).and_then(Value::as_bool).unwrap_or(false),
        "recalled": obj.get("recalled").and_then(Value::as_bool).unwrap_or(false),
    }))
}

pub fn quoted_to_protocol(quoted: &Value) -> Result<Value, RpcError> {
    let obj = quoted
        .as_object()
        .ok_or_else(|| RpcError::value("quoted must be an object"))?;
    let text = obj.get("text").and_then(Value::as_str).unwrap_or("");
    let mut parts: Vec<Value> = Vec::new();
    if !text.is_empty() {
        parts.push(json!({ "type": "text", "text": text }));
    }
    if let Some(atts) = obj.get("attachments").and_then(Value::as_array) {
        for att in atts {
            if let Some(aobj) = att.as_object() {
                let mut part = Map::new();
                part.insert("type".into(), json!("attachment"));
                part.insert(
                    "kind".into(),
                    aobj.get("kind").cloned().unwrap_or(json!("")),
                );
                part.insert(
                    "name".into(),
                    aobj.get("name").cloned().unwrap_or(json!("")),
                );
                if let Some(mime) = aobj.get("mime_type").and_then(Value::as_str) {
                    if !mime.is_empty() {
                        part.insert("mimeType".into(), json!(mime));
                    }
                }
                let size_bytes = py_int_or_zero(aobj.get("size_bytes"));
                if size_bytes != 0 {
                    part.insert("sizeBytes".into(), json!(size_bytes));
                }
                let duration_s = py_int_or_zero(aobj.get("duration_s"));
                if duration_s != 0 {
                    part.insert("durationS".into(), json!(duration_s));
                }
                parts.push(Value::Object(part));
            }
        }
    }
    let mut message = Map::new();
    message.insert("parts".into(), Value::Array(parts));

    let sender_id = obj.get("sender_id").and_then(Value::as_str).unwrap_or("");
    let sender_kind = obj.get("sender_kind").and_then(Value::as_str).unwrap_or("");
    let sender_name = obj.get("sender_name").and_then(Value::as_str).unwrap_or("");
    if !sender_id.is_empty() || !sender_kind.is_empty() {
        let mut sender = Map::new();
        sender.insert("id".into(), json!(sender_id));
        sender.insert(
            "kind".into(),
            json!(if sender_kind.is_empty() {
                "user"
            } else {
                sender_kind
            }),
        );
        if !sender_name.is_empty() {
            sender.insert("name".into(), json!(sender_name));
        }
        message.insert("sender".into(), Value::Object(sender));
    }
    if let Some(sent_at) = obj.get("sent_at_ms").and_then(Value::as_i64) {
        message.insert("timeMs".into(), json!(sent_at));
    }
    let mut echo = Map::new();
    let marker = obj.get("marker").and_then(Value::as_str).unwrap_or("");
    if !marker.is_empty() {
        echo.insert("marker".into(), json!(marker));
    }
    if obj
        .get("host_sent")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        echo.insert("hostSent".into(), json!(true));
    }
    if !echo.is_empty() {
        message.insert("echo".into(), Value::Object(echo));
    }
    if obj
        .get("recalled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        message.insert("recalled".into(), json!(true));
    }
    Ok(Value::Object(message))
}

pub fn event_from_envelope(
    channel: &str,
    envelope: &Value,
    external_id_resolved: &str,
) -> Result<Value, RpcError> {
    let env = envelope
        .as_object()
        .ok_or_else(|| RpcError::value("envelope must be an object"))?;
    let ev_type = env.get("type").and_then(Value::as_str);
    if ev_type != Some("message") {
        let label = env
            .get("type")
            .map(py_str)
            .unwrap_or_else(|| "None".to_string());
        return Err(RpcError::channel(
            "unsupported_event",
            format!("{label} events have no ChannelEvent form"),
        ));
    }
    let message = env
        .get("message")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::key("'message'"))?;
    let thread_val = env.get("thread").ok_or_else(|| RpcError::key("'thread'"))?;
    let tk = thread_key_from_ref(channel, thread_val)?;

    let mut texts: Vec<String> = Vec::new();
    let mut mentioned: Vec<String> = Vec::new();
    let mut seen_mentioned: HashSet<String> = HashSet::new();
    let mut everyone = false;
    let mut quote: Option<&Map<String, Value>> = None;
    let mut media: Vec<Value> = Vec::new();

    if let Some(parts) = env.get("parts").and_then(Value::as_array) {
        for part in parts {
            let pobj = part
                .as_object()
                .ok_or_else(|| RpcError::value("part must be an object"))?;
            let kind = pobj
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::key("'type'"))?;
            match kind {
                "text" => {
                    let t = pobj
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| RpcError::key("'text'"))?;
                    texts.push(t.to_string());
                }
                "card" => {
                    let t = pobj
                        .get("fallbackText")
                        .and_then(Value::as_str)
                        .ok_or_else(|| RpcError::key("'fallbackText'"))?;
                    texts.push(t.to_string());
                }
                "mention" => {
                    let uid = py_str_or_empty(pobj.get("userId"));
                    if !uid.is_empty() && seen_mentioned.insert(uid.clone()) {
                        mentioned.push(uid);
                    }
                    if pobj.get("all").and_then(Value::as_bool).unwrap_or(false) {
                        everyone = true;
                    }
                }
                "quote" => {
                    if quote.is_none() {
                        quote = Some(pobj);
                    }
                }
                "attachment" => {
                    let akind = pobj.get("kind").and_then(Value::as_str).unwrap_or("");
                    if MEDIA_KINDS.contains(&akind) {
                        media.push(json!({
                            "kind": akind,
                            "name": pobj.get("name").and_then(Value::as_str).unwrap_or(""),
                            "mime_type": pobj.get("mimeType").and_then(Value::as_str).unwrap_or(""),
                            "size_bytes": py_int_or_zero(pobj.get("sizeBytes")),
                            "duration_s": py_int_or_zero(pobj.get("durationS")),
                            "source": pobj.get("locator").and_then(Value::as_str).unwrap_or(""),
                        }));
                    }
                }
                _ => {}
            }
        }
    }

    let text = if texts.len() == 1 {
        texts.remove(0)
    } else {
        texts
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };

    let sent_at_ms = if let Some(tms) = message.get("timeMs").and_then(Value::as_i64) {
        tms
    } else if !py_str_or_empty(message.get("seq")).is_empty() {
        0
    } else {
        let prefix: String = external_id_resolved
            .chars()
            .take(seconds_digits())
            .collect();
        prefix.parse::<i64>().unwrap_or(0) * 1000
    };

    let echo = env.get("echo").and_then(Value::as_object);
    let sender = env
        .get("sender")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::key("'sender'"))?;

    let quote_seq = py_str_or_empty(quote.and_then(|q| q.get("seq")));
    let quote_msg_id_raw = py_str_or_empty(quote.and_then(|q| q.get("messageId")));
    let reply_to_message_id = if quote_msg_id_raw == quote_seq {
        String::new()
    } else {
        quote_msg_id_raw
    };
    let quoted_val = match quote.and_then(|q| q.get("message")) {
        Some(m) if !m.is_null() => quoted_from_protocol(m)?,
        _ => Value::Null,
    };

    Ok(json!({
        "thread": tk.to_json(),
        "external_id": external_id_resolved,
        "sender_id": sender.get("id").map(py_str).unwrap_or_default(),
        "sender_name": py_str_or_empty(sender.get("name")),
        "sender_kind": sender.get("kind").map(py_str).unwrap_or_default(),
        "text": text,
        "sent_at_ms": sent_at_ms,
        "thread_title": py_str_or_empty(thread_val.get("title")),
        "mentioned_ids": mentioned,
        "mentions_all": everyone,
        "reply_to_external_id": quote_seq,
        "reply_to_sender_id": py_str_or_empty(quote.and_then(|q| q.get("senderId"))),
        "reply_to_message_id": reply_to_message_id,
        "quoted": quoted_val,
        "client_id": py_str_or_empty(message.get("clientId")),
        "outbox_marker": py_str_or_empty(echo.and_then(|e| e.get("marker"))),
        "own_connection": echo.and_then(|e| e.get("ownConnection")).and_then(Value::as_bool).unwrap_or(false),
        "host_sent": echo.and_then(|e| e.get("hostSent")).and_then(Value::as_bool).unwrap_or(false),
        "url": py_str_or_empty(env.get("url")),
        "media": media,
    }))
}

pub fn change_from_envelope(
    channel: &str,
    envelope: &Value,
    resolved_target: &str,
) -> Result<Value, RpcError> {
    let env = envelope
        .as_object()
        .ok_or_else(|| RpcError::value("envelope must be an object"))?;
    let kind = env.get("type").and_then(Value::as_str).unwrap_or("");
    if !CHANGE_KINDS.contains(&kind) {
        let label = env
            .get("type")
            .map(py_str)
            .unwrap_or_else(|| "None".to_string());
        return Err(RpcError::channel(
            "unsupported_event",
            format!("{label} events are not changes"),
        ));
    }
    let mut texts: Vec<String> = Vec::new();
    if let Some(parts) = env.get("parts").and_then(Value::as_array) {
        for part in parts {
            if let Some(pobj) = part.as_object() {
                match pobj.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = pobj.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                texts.push(t.to_string());
                            }
                        }
                    }
                    Some("card") => {
                        if let Some(t) = pobj.get("fallbackText").and_then(Value::as_str) {
                            if !t.is_empty() {
                                texts.push(t.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let tk = thread_key_from_ref(
        channel,
        env.get("thread").ok_or_else(|| RpcError::key("'thread'"))?,
    )?;
    let event_id = env
        .get("eventId")
        .map(py_str)
        .ok_or_else(|| RpcError::key("'eventId'"))?;
    let sender_id = env
        .get("sender")
        .and_then(|s| s.get("id"))
        .map(py_str)
        .ok_or_else(|| RpcError::key("'sender'"))?;
    let sent_at_ms = env
        .get("message")
        .and_then(|m| m.get("timeMs"))
        .map(|v| py_int_or_zero(Some(v)))
        .unwrap_or(0);

    Ok(json!({
        "kind": kind,
        "thread": tk.to_json(),
        "target": resolved_target,
        "change_id": event_id,
        "sender_id": sender_id,
        "text": texts.join("\n"),
        "sent_at_ms": sent_at_ms,
    }))
}

pub fn envelope_from_event(event: &Value, source: &str) -> Result<Value, RpcError> {
    let obj = event
        .as_object()
        .ok_or_else(|| RpcError::value("event must be an object"))?;
    let thread_str = obj.get("thread").and_then(Value::as_str).unwrap_or("");
    let tk = ThreadKey::parse(thread_str)?;
    let ext = obj.get("external_id").and_then(Value::as_str).unwrap_or("");
    let event_id = format!("{}/{ext}", tk.as_str_repr());

    let mut message = Map::new();
    message.insert("id".into(), json!(ext));
    message.insert("seq".into(), json!(ext));
    let sent_at_ms = py_int_or_zero(obj.get("sent_at_ms"));
    if sent_at_ms != 0 {
        message.insert("timeMs".into(), json!(sent_at_ms));
    }
    let client_id = obj.get("client_id").and_then(Value::as_str).unwrap_or("");
    if !client_id.is_empty() {
        message.insert("clientId".into(), json!(client_id));
    }

    let mut parts: Vec<Value> = vec![json!({
        "type": "text",
        "text": obj.get("text").and_then(Value::as_str).unwrap_or(""),
    })];
    if let Some(mids) = obj.get("mentioned_ids").and_then(Value::as_array) {
        for uid in mids {
            if let Some(u) = uid.as_str() {
                parts.push(json!({ "type": "mention", "userId": u }));
            }
        }
    }
    if obj
        .get("mentions_all")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        parts.push(json!({ "type": "mention", "all": true }));
    }

    let reply_ext = obj
        .get("reply_to_external_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let reply_mid = obj
        .get("reply_to_message_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let reply_sender = obj
        .get("reply_to_sender_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let quoted = obj.get("quoted").filter(|v| !v.is_null());
    if !reply_ext.is_empty() || !reply_mid.is_empty() || quoted.is_some() {
        let mut q = Map::new();
        q.insert("type".into(), json!("quote"));
        if !reply_mid.is_empty() || !reply_ext.is_empty() {
            q.insert(
                "messageId".into(),
                json!(if !reply_mid.is_empty() {
                    reply_mid
                } else {
                    reply_ext
                }),
            );
        }
        if !reply_ext.is_empty() {
            q.insert("seq".into(), json!(reply_ext));
        }
        if !reply_sender.is_empty() {
            q.insert("senderId".into(), json!(reply_sender));
        }
        if let Some(qval) = quoted {
            q.insert("message".into(), quoted_to_protocol(qval)?);
        }
        parts.push(Value::Object(q));
    }

    if let Some(media) = obj.get("media").and_then(Value::as_array) {
        for item in media {
            if let Some(mobj) = item.as_object() {
                let name = mobj
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("attachment");
                parts.push(json!({
                    "type": "attachment",
                    "kind": mobj.get("kind").and_then(Value::as_str).unwrap_or(""),
                    "name": name,
                    "mimeType": mobj.get("mime_type").and_then(Value::as_str).unwrap_or(""),
                    "sizeBytes": py_int_or_zero(mobj.get("size_bytes")),
                    "durationS": py_int_or_zero(mobj.get("duration_s")),
                    "locator": mobj.get("locator").and_then(Value::as_str).unwrap_or(""),
                }));
            }
        }
    }

    let thread_title = obj
        .get("thread_title")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut envelope = Map::new();
    envelope.insert("type".into(), json!("message"));
    envelope.insert("eventId".into(), json!(event_id));
    envelope.insert("thread".into(), thread_ref_from_key(&tk, thread_title)?);
    envelope.insert("message".into(), Value::Object(message));
    envelope.insert(
        "sender".into(),
        json!({
            "id": obj.get("sender_id").and_then(Value::as_str).unwrap_or(""),
            "name": obj.get("sender_name").and_then(Value::as_str).unwrap_or(""),
            "kind": obj.get("sender_kind").and_then(Value::as_str).unwrap_or("user"),
        }),
    );
    envelope.insert("parts".into(), Value::Array(parts));
    envelope.insert("source".into(), json!(source));

    let mut echo = Map::new();
    let marker = obj
        .get("outbox_marker")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !marker.is_empty() {
        echo.insert("marker".into(), json!(marker));
    }
    if obj
        .get("own_connection")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        echo.insert("ownConnection".into(), json!(true));
    }
    if obj
        .get("host_sent")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        echo.insert("hostSent".into(), json!(true));
    }
    if !echo.is_empty() {
        envelope.insert("echo".into(), Value::Object(echo));
    }
    let url = obj.get("url").and_then(Value::as_str).unwrap_or("");
    if !url.is_empty() {
        envelope.insert("url".into(), json!(url));
    }
    Ok(Value::Object(envelope))
}

pub fn receipt_from_legacy(intent: &Value, result: &Value) -> Result<Value, RpcError> {
    let iobj = intent
        .as_object()
        .ok_or_else(|| RpcError::value("intent must be an object"))?;
    let robj = result
        .as_object()
        .ok_or_else(|| RpcError::value("result must be an object"))?;

    let mut receipt = Map::new();
    receipt.insert(
        "intentId".into(),
        iobj.get("intentId")
            .cloned()
            .ok_or_else(|| RpcError::key("'intentId'"))?,
    );
    receipt.insert(
        "identity".into(),
        iobj.get("identity")
            .cloned()
            .ok_or_else(|| RpcError::key("'identity'"))?,
    );
    let client_id = py_str_or_empty(robj.get("clientId"));
    if !client_id.is_empty() {
        receipt.insert("clientId".into(), json!(client_id));
    }
    if robj.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let ptype = iobj
            .get("part")
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        receipt.insert(
            "status".into(),
            json!(if ptype == "attachment" {
                "accepted"
            } else {
                "sent"
            }),
        );
        let ext = py_str_or_empty(robj.get("externalId"));
        receipt.insert(
            "platformMessageId".into(),
            if ext.is_empty() {
                Value::Null
            } else {
                json!(ext)
            },
        );
        return Ok(Value::Object(receipt));
    }

    let err = robj.get("error").and_then(Value::as_object);
    let code = py_str_or_empty(err.and_then(|e| e.get("code")));
    let deferred = deferred_send_codes();
    let (status, rcode) = if DEFINITE_SEND_FAILURES.contains(&code.as_str()) {
        ("failed", code.as_str())
    } else if deferred.contains(&code) {
        ("deferred", code.as_str())
    } else {
        ("unknown", "answer_lost")
    };
    receipt.insert("status".into(), json!(status));
    receipt.insert("code".into(), json!(rcode));

    let msg = py_str_or_empty(err.and_then(|e| e.get("message")));
    let mut pieces: Vec<&str> = Vec::new();
    if code != rcode && !code.is_empty() {
        pieces.push(&code);
    }
    if !msg.is_empty() {
        pieces.push(&msg);
    }
    let detail = pieces.join(" ");
    if !detail.is_empty() {
        receipt.insert("detail".into(), json!(detail));
    }
    Ok(Value::Object(receipt))
}

pub fn legacy_from_receipt(receipt: &Value) -> Result<Value, RpcError> {
    let robj = receipt
        .as_object()
        .ok_or_else(|| RpcError::value("receipt must be an object"))?;
    let status = robj
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key("'status'"))?;
    if status == "sent" || status == "accepted" {
        return Ok(json!({
            "ok": true,
            "externalId": py_str_or_empty(robj.get("platformMessageId")),
            "clientId": py_str_or_empty(robj.get("clientId")),
        }));
    }
    let code = py_str_or_empty(robj.get("code"));
    let mut out = Map::new();
    out.insert("ok".into(), json!(false));
    out.insert(
        "clientId".into(),
        json!(py_str_or_empty(robj.get("clientId"))),
    );
    out.insert(
        "error".into(),
        json!({
            "code": if code.is_empty() { "unknown" } else { &code },
            "message": py_str_or_empty(robj.get("detail")),
        }),
    );
    if status == "deferred" {
        if let Some(retry) = robj.get("retryAfterMs").and_then(Value::as_i64) {
            out.insert("retryAfterMs".into(), json!(retry));
        }
    }
    Ok(Value::Object(out))
}

pub fn health_from_legacy(state: &str, detail: &str, at_ms: i64) -> Value {
    let entry = protocol_contract()["x-legacy"]["accountStateHealth"].get(state);
    let Some(code) = entry.and_then(|e| e.get("code")).and_then(Value::as_str) else {
        return Value::Null;
    };
    let health_state = protocol_contract()["x-healthCodes"]
        .get(code)
        .and_then(|h| h.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut out = Map::new();
    out.insert("state".into(), json!(health_state));
    out.insert("code".into(), json!(code));
    out.insert("atMs".into(), json!(at_ms));
    if !detail.is_empty() {
        out.insert("detail".into(), json!(detail));
    }
    Value::Object(out)
}

pub fn legacy_from_health(health: &Value) -> Result<(String, String), RpcError> {
    let hobj = health
        .as_object()
        .ok_or_else(|| RpcError::value("health must be an object"))?;
    let code = hobj
        .get("code")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key("'code'"))?;
    let entry = protocol_contract()["x-healthCodes"]
        .get(code)
        .ok_or_else(|| RpcError::key(format!("'{code}'")))?;
    let legacy_state = entry
        .get("legacyState")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let detail = py_str_or_empty(hobj.get("detail"));
    let text = if detail.is_empty() {
        code.to_string()
    } else {
        format!("{code}: {detail}")
    };
    Ok((legacy_state, text))
}

pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "channels.codec.thread_key" => {
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            let r = payload
                .get("ref")
                .ok_or_else(|| RpcError::value("ref required"))?;
            let tk = thread_key_from_ref(channel, r)?;
            Ok(tk.to_json())
        }
        "channels.codec.thread_ref" => {
            let tk = ThreadKey::parse(payload.get("thread").and_then(Value::as_str).unwrap_or(""))?;
            let title = payload.get("title").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "ref": thread_ref_from_key(&tk, title)? }))
        }
        "channels.codec.external_id_pure" => {
            let msg = payload
                .get("message")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("message must be an object"))?;
            let seq = py_str_or_empty(msg.get("seq"));
            if !seq.is_empty() {
                return Ok(json!({ "kind": "seq", "external_id": seq }));
            }
            let ident = msg
                .get("id")
                .map(py_str)
                .ok_or_else(|| RpcError::key("'id'"))?;
            if let Some(time_ms) = msg.get("timeMs").and_then(Value::as_i64) {
                let secs = time_ms.div_euclid(1000);
                let timed = bot_external_id(secs, &ident);
                return Ok(json!({ "kind": "timed", "external_id": timed, "ident": ident }));
            }
            if let Some(now_secs) = payload.get("clock_seconds").and_then(Value::as_i64) {
                let minted = bot_external_id(now_secs, &ident);
                return Ok(json!({ "kind": "minted", "external_id": minted, "ident": ident }));
            }
            Err(RpcError::channel(
                "invalid_event",
                "A message without seq or time is minted through the store",
            ))
        }
        "channels.codec.quoted_from_protocol" => {
            let msg = payload
                .get("message")
                .ok_or_else(|| RpcError::value("message required"))?;
            Ok(json!({ "quoted": quoted_from_protocol(msg)? }))
        }
        "channels.codec.quoted_to_protocol" => {
            let q = payload
                .get("quoted")
                .ok_or_else(|| RpcError::value("quoted required"))?;
            Ok(json!({ "message": quoted_to_protocol(q)? }))
        }
        "channels.codec.event_from_envelope" => {
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            let env = payload
                .get("envelope")
                .ok_or_else(|| RpcError::value("envelope required"))?;
            let ext = payload
                .get("external_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({ "event": event_from_envelope(channel, env, ext)? }))
        }
        "channels.codec.change_from_envelope" => {
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            let env = payload
                .get("envelope")
                .ok_or_else(|| RpcError::value("envelope required"))?;
            let target = payload
                .get("resolved_target")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({ "change": change_from_envelope(channel, env, target)? }))
        }
        "channels.codec.envelope_from_event" => {
            let ev = payload
                .get("event")
                .ok_or_else(|| RpcError::value("event required"))?;
            let source = payload
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("live");
            Ok(json!({ "envelope": envelope_from_event(ev, source)? }))
        }
        "channels.codec.receipt_from_legacy" => {
            let intent = payload
                .get("intent")
                .ok_or_else(|| RpcError::value("intent required"))?;
            let result = payload
                .get("result")
                .ok_or_else(|| RpcError::value("result required"))?;
            Ok(json!({ "receipt": receipt_from_legacy(intent, result)? }))
        }
        "channels.codec.legacy_from_receipt" => {
            let receipt = payload
                .get("receipt")
                .ok_or_else(|| RpcError::value("receipt required"))?;
            Ok(json!({ "result": legacy_from_receipt(receipt)? }))
        }
        "channels.codec.health_from_legacy" => {
            let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
            let detail = payload.get("detail").and_then(Value::as_str).unwrap_or("");
            let at_ms = py_int_or_zero(payload.get("at_ms"));
            Ok(json!({ "health": health_from_legacy(state, detail, at_ms) }))
        }
        "channels.codec.legacy_from_health" => {
            let health = payload
                .get("health")
                .ok_or_else(|| RpcError::value("health required"))?;
            let (st, txt) = legacy_from_health(health)?;
            Ok(json!({ "state": st, "detail": txt }))
        }
        _ => Err(RpcError::unknown_op(op)),
    }
}
