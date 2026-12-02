//! Pure-Rust Feishu webhook event parsing, mention stripping, signature verification, and dedup.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::CoreUtilsResult;
use crate::feishu::{char_slice_prefix, opt_i64, opt_str};

const UNAUTHORIZED_REPLY: &str = "⛔ 你没有权限使用此机器人";
const BUSY_REPLY: &str = "⏳ 上一条消息还在处理中，请稍候...";
const UNBOUND_REPLY: &str =
    "❌ 该飞书账号尚未绑定应用用户。请配置 FEISHU_USER_OWNER_MAP 或 FEISHU_DEFAULT_OWNER_USER_ID。";
const ERROR_REPLY: &str = "❌ 请求处理失败，请稍后重试";

fn str_field<'a>(obj: Option<&'a serde_json::Map<String, Value>>, key: &str) -> &'a str {
    obj.and_then(|m| m.get(key))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn parse_message_content(content_str: &str) -> (String, Option<String>) {
    if content_str.is_empty() {
        return (String::new(), None);
    }
    match serde_json::from_str::<Value>(content_str) {
        Ok(Value::Object(map)) => match map.get("text") {
            None => (String::new(), None),
            Some(Value::String(text)) => (text.trim().to_owned(), None),
            Some(_) => (
                content_str.trim().to_owned(),
                Some("content.text is not a string".to_owned()),
            ),
        },
        Ok(_) => (
            content_str.trim().to_owned(),
            Some("message content JSON is not an object".to_owned()),
        ),
        Err(err) => (content_str.trim().to_owned(), Some(err.to_string())),
    }
}

/// Parse an `im.message.receive_v1` event payload into normalized routing fields.
pub(crate) fn op_parse_message_event(payload: &Value) -> CoreUtilsResult<Value> {
    let raw = payload.get("raw").unwrap_or(&Value::Null);
    let root_obj = raw.as_object();
    let evt_obj = root_obj
        .and_then(|m| m.get("event"))
        .and_then(Value::as_object)
        .or(root_obj);

    let msg_obj = evt_obj
        .and_then(|m| m.get("message"))
        .and_then(Value::as_object);
    let message_id = str_field(msg_obj, "message_id");
    let message_type = {
        let mt = str_field(msg_obj, "message_type");
        if mt.is_empty() {
            "text"
        } else {
            mt
        }
    };
    let content_str = str_field(msg_obj, "content");
    let chat_id = str_field(msg_obj, "chat_id");

    let open_id = evt_obj
        .and_then(|m| m.get("sender"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("sender_id"))
        .and_then(Value::as_object)
        .and_then(|sid| sid.get("open_id"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    let (text, fallback_warning) = parse_message_content(content_str);
    let empty = text.is_empty();

    Ok(json!({
        "message_id": message_id,
        "message_type": message_type,
        "text": text,
        "open_id": open_id,
        "chat_id": chat_id,
        "empty": empty,
        "fallback_warning": fallback_warning,
        "open_id_short8": char_slice_prefix(open_id, 8),
        "open_id_short12": char_slice_prefix(open_id, 12),
        "message_id_short12": char_slice_prefix(message_id, 12),
        "text_preview": char_slice_prefix(&text, 80),
        "replies": {
            "unauthorized": UNAUTHORIZED_REPLY,
            "busy": BUSY_REPLY,
            "unbound": UNBOUND_REPLY,
            "error": ERROR_REPLY,
        },
    }))
}

/// Parse an `application.bot.menu_v6` event payload and resolve its command text.
pub(crate) fn op_parse_menu_event(payload: &Value) -> CoreUtilsResult<Value> {
    let raw = payload.get("raw").unwrap_or(&Value::Null);
    let root_obj = raw.as_object();
    let evt_obj = root_obj
        .and_then(|m| m.get("event"))
        .and_then(Value::as_object)
        .or(root_obj);

    let event_key = str_field(evt_obj, "event_key");
    let chat_id = str_field(evt_obj, "chat_id");
    let open_id = evt_obj
        .and_then(|m| m.get("operator"))
        .and_then(Value::as_object)
        .and_then(|op| op.get("operator_id"))
        .and_then(Value::as_object)
        .and_then(|oid| oid.get("open_id"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    let empty = event_key.is_empty();
    let cmd_text = if empty {
        String::new()
    } else if let Some(menu_map) = payload.get("menu_map").and_then(Value::as_object) {
        menu_map
            .get(event_key)
            .and_then(Value::as_str)
            .map_or_else(|| format!("/{event_key}"), ToOwned::to_owned)
    } else {
        crate::feishu::commands::canonical_menu_map()
            .into_iter()
            .find_map(|(k, v)| (k == event_key).then(|| v.to_owned()))
            .unwrap_or_else(|| format!("/{event_key}"))
    };

    Ok(json!({
        "event_key": event_key,
        "cmd_text": cmd_text,
        "open_id": open_id,
        "chat_id": chat_id,
        "empty": empty,
        "open_id_short8": char_slice_prefix(open_id, 8),
        "replies": {
            "unauthorized": UNAUTHORIZED_REPLY,
            "unbound": UNBOUND_REPLY,
        },
    }))
}

fn mention_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"@_user_\d+").expect("valid Feishu mention regex"))
}

/// Strip Feishu `@_user_N` mention placeholders from message text and collapse extra spaces.
pub(crate) fn op_strip_mentions(payload: &Value) -> CoreUtilsResult<Value> {
    let text = opt_str(payload, "text").unwrap_or_default();
    let stripped = mention_regex().replace_all(text, "");
    let normalized = stripped.trim().to_owned();
    Ok(json!({ "text": normalized }))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Verify Feishu event callback SHA-256 signature (`sha256(timestamp + nonce + encrypt_key + body)`).
pub(crate) fn op_verify_signature(payload: &Value) -> CoreUtilsResult<Value> {
    let timestamp = opt_str(payload, "timestamp").unwrap_or_default();
    let nonce = opt_str(payload, "nonce").unwrap_or_default();
    let encrypt_key = opt_str(payload, "encrypt_key").unwrap_or_default();
    let body = opt_str(payload, "body").unwrap_or_default();
    let signature = opt_str(payload, "signature").unwrap_or_default();

    let mut hasher = Sha256::new();
    hasher.update(timestamp.as_bytes());
    hasher.update(nonce.as_bytes());
    hasher.update(encrypt_key.as_bytes());
    hasher.update(body.as_bytes());
    let expected = hex::encode(hasher.finalize());
    let valid = !signature.is_empty()
        && constant_time_eq(
            expected.as_bytes(),
            signature.trim().to_ascii_lowercase().as_bytes(),
        );
    Ok(json!({
        "valid": valid,
        "expected": expected,
    }))
}

/// Evaluate TTL- and capacity-bounded message deduplication over a snapshot of entries.
pub(crate) fn op_dedup_check(payload: &Value) -> CoreUtilsResult<Value> {
    let msg_id = opt_str(payload, "msg_id").unwrap_or_default();
    let now_s = payload.get("now_s").and_then(Value::as_f64).unwrap_or(0.0);
    let ttl_s = payload
        .get("ttl_s")
        .and_then(Value::as_f64)
        .unwrap_or(300.0);
    let max_size = opt_i64(payload, "max_size").unwrap_or(10_000).max(1) as usize;

    let mut entries: Vec<(String, f64)> = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let pair = item.as_array()?;
                    let id = pair.first()?.as_str()?;
                    let ts = pair.get(1)?.as_f64()?;
                    Some((id.to_owned(), ts))
                })
                .filter(|(_, ts)| now_s - *ts < ttl_s)
                .collect()
        })
        .unwrap_or_default();

    let is_duplicate = entries.iter().any(|(id, _)| id == msg_id);
    if !is_duplicate && !msg_id.is_empty() {
        entries.push((msg_id.to_owned(), now_s));
        if entries.len() > max_size {
            let overflow = entries.len() - max_size;
            entries.drain(0..overflow);
        }
    }

    let serialized: Vec<Value> = entries
        .into_iter()
        .map(|(id, ts)| json!([id, ts]))
        .collect();
    Ok(json!({
        "duplicate": is_duplicate,
        "entries": serialized,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_message_event_handles_valid_malformed_and_empty() {
        let valid = op_parse_message_event(&json!({
            "raw": {
                "event": {
                    "message": {
                        "message_id": "m1",
                        "message_type": "text",
                        "content": "{\"text\": \"  hello  \"}",
                        "chat_id": "oc_1"
                    },
                    "sender": {"sender_id": {"open_id": "ou_user"}}
                }
            }
        }))
        .unwrap();
        assert_eq!(valid["text"], json!("hello"));
        assert_eq!(valid["empty"], json!(false));
        assert!(valid["fallback_warning"].is_null());

        let broken = op_parse_message_event(&json!({
            "raw": {
                "event": {
                    "message": {
                        "message_id": "m2",
                        "content": "{not valid json",
                        "chat_id": "oc_1"
                    },
                    "sender": {"sender_id": {"open_id": "ou_user"}}
                }
            }
        }))
        .unwrap();
        assert_eq!(broken["text"], json!("{not valid json"));
        assert!(broken["fallback_warning"].is_string());

        let empty = op_parse_message_event(&json!({ "raw": null })).unwrap();
        assert_eq!(empty["empty"], json!(true));
    }

    #[test]
    fn parse_menu_event_maps_known_and_unknown_keys() {
        let known = op_parse_menu_event(&json!({
            "raw": {
                "event": {
                    "event_key": "ls",
                    "operator": {"operator_id": {"open_id": "ou_1"}},
                    "chat_id": "oc_1"
                }
            }
        }))
        .unwrap();
        assert_eq!(known["cmd_text"], json!("/ls ."));

        let unknown = op_parse_menu_event(&json!({
            "raw": {
                "event": {
                    "event_key": "weird",
                    "operator": {"operator_id": {"open_id": "ou_1"}}
                }
            }
        }))
        .unwrap();
        assert_eq!(unknown["cmd_text"], json!("/weird"));
    }

    #[test]
    fn strip_mentions_and_verify_signature() {
        let stripped = op_strip_mentions(&json!({ "text": "@_user_1 hello @_user_2" })).unwrap();
        assert_eq!(stripped["text"], json!("hello"));

        let sig_probe = op_verify_signature(&json!({
            "timestamp": "1700000000",
            "nonce": "abc",
            "encrypt_key": "secret",
            "body": "{\"a\":1}",
            "signature": ""
        }))
        .unwrap();
        let expected = sig_probe["expected"].as_str().unwrap().to_owned();
        let verified = op_verify_signature(&json!({
            "timestamp": "1700000000",
            "nonce": "abc",
            "encrypt_key": "secret",
            "body": "{\"a\":1}",
            "signature": expected
        }))
        .unwrap();
        assert_eq!(verified["valid"], json!(true));
    }

    #[test]
    fn dedup_check_expires_old_and_detects_active_duplicates() {
        let first = op_dedup_check(&json!({
            "msg_id": "m1",
            "now_s": 100.0,
            "ttl_s": 300.0,
            "max_size": 10,
            "entries": []
        }))
        .unwrap();
        assert_eq!(first["duplicate"], json!(false));

        let dup = op_dedup_check(&json!({
            "msg_id": "m1",
            "now_s": 200.0,
            "ttl_s": 300.0,
            "max_size": 10,
            "entries": first["entries"]
        }))
        .unwrap();
        assert_eq!(dup["duplicate"], json!(true));

        let expired = op_dedup_check(&json!({
            "msg_id": "m1",
            "now_s": 500.0,
            "ttl_s": 300.0,
            "max_size": 10,
            "entries": first["entries"]
        }))
        .unwrap();
        assert_eq!(expired["duplicate"], json!(false));
    }
}
