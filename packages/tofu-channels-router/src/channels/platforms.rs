//! Pure-Rust bot platform protocol/normalization logic (WeChat iLink, QQ, WeCom, bot accounts).

use std::collections::HashSet;

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::channels::contracts::channels_contract;
use crate::channels::github::parse_time_ms;
use crate::channels::model::{bot_channels, session_owns_status};
use crate::channels::runtime::safe_media_name;
use crate::error::RpcError;
use crate::util::{py_int_or_zero, py_str, py_str_or_empty};

fn wechat_cfg() -> &'static Value {
    &channels_contract()["x-wechat"]
}

fn qq_cfg() -> &'static Value {
    &channels_contract()["x-qq"]
}

fn wecom_cfg() -> &'static Value {
    &channels_contract()["x-wecom"]
}

// ── WeChat protocol & files ────────────────────────────────────────────────

pub fn wechat_client_version() -> String {
    let ver = wechat_cfg()["channelVersion"].as_str().unwrap_or("0.0.0");
    let parts: Vec<u32> = ver
        .split('.')
        .filter_map(|p| p.parse::<u32>().ok())
        .collect();
    let major = parts.first().copied().unwrap_or(0);
    let minor = parts.get(1).copied().unwrap_or(0);
    let patch = parts.get(2).copied().unwrap_or(0);
    ((major << 16) | (minor << 8) | patch).to_string()
}

pub fn wechat_trusted_base(url_raw: &str, configured: &str) -> Option<String> {
    if url_raw.is_empty() {
        return None;
    }
    let normalized = if url_raw.contains("://") {
        url_raw.to_string()
    } else {
        format!("https://{url_raw}")
    };
    let parts = Url::parse(&normalized).ok()?;
    let home = Url::parse(configured).ok()?;
    if !parts.username().is_empty()
        || parts.password().is_some()
        || parts.query().is_some()
        || parts.fragment().is_some()
    {
        return None;
    }
    let netloc = |u: &Url| -> String {
        let h = u.host_str().unwrap_or("");
        match u.port() {
            Some(p) => format!("{h}:{p}"),
            None => h.to_string(),
        }
    };
    let parts_netloc = netloc(&parts);
    let same_origin = parts.scheme() == home.scheme() && parts_netloc == netloc(&home);
    let host = parts.host_str().unwrap_or("").to_ascii_lowercase();
    let suffix = wechat_cfg()["trustedHostSuffix"].as_str().unwrap_or("");
    let bare = suffix.trim_start_matches('.');
    if same_origin || (parts.scheme() == "https" && (host.ends_with(suffix) || host == bare)) {
        return Some(format!("{}://{parts_netloc}", parts.scheme()));
    }
    None
}

pub fn wechat_send_refusal(
    code: Option<&Value>,
    detail: Option<&Value>,
) -> Option<(String, String)> {
    let number: i64 = match code {
        None | Some(Value::Null) => 0,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    };
    if number == 0 {
        return None;
    }
    let text = py_str_or_empty(detail);
    let trimmed = text.trim();
    let raw = if trimmed.is_empty() {
        format!("iLink sendmessage returned {number}")
    } else {
        format!("iLink sendmessage returned {number}: {trimmed}")
    };
    let expired_code = wechat_cfg()["sessionExpiredCode"].as_i64().unwrap_or(-14);
    if number == expired_code {
        return Some(("auth_failed".to_string(), raw));
    }
    let expected = wechat_cfg()["contextExpiredReason"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let ctx_code = wechat_cfg()["contextExpiredCode"].as_i64().unwrap_or(0);
    if !expected.is_empty() && number == ctx_code && trimmed.to_lowercase().starts_with(&expected) {
        return Some(("context_expired".to_string(), raw));
    }
    Some(("invalid_input".to_string(), raw))
}

pub fn wechat_message_text(items: &[Value]) -> String {
    let mut pieces: Vec<String> = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(kind_val) = obj.get("type").filter(|v| !v.is_null()) else {
            continue;
        };
        let kind = kind_val.as_i64();
        match kind {
            Some(1) => {
                let t = py_str_or_empty(obj.get("text_item").and_then(|ti| ti.get("text")));
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    pieces.push(trimmed.to_string());
                }
            }
            Some(2) => pieces.push("[image]".to_string()),
            Some(3) => {
                let t = py_str_or_empty(obj.get("voice_item").and_then(|vi| vi.get("text")));
                let trimmed = t.trim();
                pieces.push(if trimmed.is_empty() {
                    "[voice]".to_string()
                } else {
                    trimmed.to_string()
                });
            }
            Some(4) => {
                let fname =
                    py_str_or_empty(obj.get("file_item").and_then(|fi| fi.get("file_name")));
                pieces.push(format!(
                    "[file: {}]",
                    if fname.is_empty() {
                        "attachment"
                    } else {
                        fname.as_str()
                    }
                ));
            }
            Some(5) => pieces.push("[video]".to_string()),
            _ => pieces.push(format!("[message type {}]", py_str(kind_val))),
        }
    }
    pieces
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn wechat_cdn_url(
    full: Option<&Value>,
    path: &str,
    params: &[(String, String)],
) -> Result<String, RpcError> {
    let cdn_base = wechat_cfg()["cdnBase"].as_str().unwrap_or("");
    let full_is_empty = match full {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Bool(false)) => true,
        _ => false,
    };
    if full_is_empty {
        let mut qs = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in params {
            qs.append_pair(k, v);
        }
        return Ok(format!("{cdn_base}/{path}?{}", qs.finish()));
    }
    let Some(s) = full.and_then(Value::as_str) else {
        return Err(RpcError::value("Unexpected 微信 CDN URL"));
    };
    if !s.starts_with("https://") || s.chars().any(char::is_whitespace) || s.contains('\\') {
        return Err(RpcError::value("Unexpected 微信 CDN URL"));
    }
    let parsed = Url::parse(s).map_err(|_| RpcError::value("Unexpected 微信 CDN URL"))?;
    let base_parsed =
        Url::parse(cdn_base).map_err(|_| RpcError::value("Unexpected 微信 CDN URL"))?;
    let netloc = |u: &Url| -> String {
        let h = u.host_str().unwrap_or("");
        match u.port() {
            Some(p) => format!("{h}:{p}"),
            None => h.to_string(),
        }
    };
    if netloc(&parsed) != netloc(&base_parsed) || parsed.fragment().is_some() {
        return Err(RpcError::value("Unexpected 微信 CDN URL"));
    }
    Ok(s.to_string())
}

pub fn wechat_decode_key_bytes(token: &str) -> Result<Vec<u8>, RpcError> {
    let raw = BASE64_STD
        .decode(token)
        .map_err(|_| RpcError::value("Invalid base64 key"))?;
    let key = if raw.len() == 32 {
        let ascii = std::str::from_utf8(&raw).map_err(|_| RpcError::value("non-ascii hex key"))?;
        hex::decode(ascii).map_err(|_| RpcError::value("invalid hex key"))?
    } else {
        raw
    };
    if key.len() != 16 {
        return Err(RpcError::value("key is not 16 bytes"));
    }
    Ok(key)
}

fn wechat_image_token(image: &Value, media: &Value) -> Result<String, RpcError> {
    if let Some(ak) = image.get("aeskey").filter(|v| !v.is_null()) {
        let Some(s) = ak.as_str() else {
            return Err(RpcError::value("aeskey is not a string"));
        };
        let text = s.trim();
        if !text.is_empty() {
            if text.len() != 32 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(RpcError::value("aeskey is not a 32-character hex key"));
            }
            let bytes = hex::decode(text)
                .map_err(|_| RpcError::value("aeskey is not a 32-character hex key"))?;
            return Ok(BASE64_STD.encode(bytes));
        }
    }
    if let Some(mk) = media.get("aes_key").filter(|v| !v.is_null()) {
        let Some(s) = mk.as_str() else {
            return Err(RpcError::value("media.aes_key is not a string"));
        };
        let text = s.trim();
        if !text.is_empty() {
            return Ok(text.to_string());
        }
    }
    Ok(String::new())
}

fn wechat_image_name(item: &Value) -> String {
    let mut identity = item
        .get("msg_id")
        .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true));
    if identity.is_none() {
        identity = item
            .get("create_time_ms")
            .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true));
    }
    let stem = match identity {
        Some(v) => format!("image-{}", py_str(v)),
        None => "image".to_string(),
    };
    safe_media_name(Some(&json!(format!("{stem}.jpg"))), "image.jpg")
}

pub fn wechat_normalize_image(item: &Value) -> Value {
    let Some(obj) = item.as_object() else {
        return Value::Null;
    };
    if obj.get("type").and_then(Value::as_i64) != Some(2) {
        return Value::Null;
    }
    let name = wechat_image_name(item);
    let failed = |detail: String| -> Value {
        json!({
            "kind": "image",
            "name": name,
            "mime_type": "",
            "size_bytes": 0,
            "cipher_bytes": 0,
            "source": "",
            "token": "",
            "status": "failed",
            "detail": detail,
            "retryable": true,
        })
    };
    let image = obj.get("image_item").and_then(Value::as_object);
    let Some(img_obj) = image.filter(|m| !m.is_empty()) else {
        return failed("微信 image item carries no image_item payload".to_string());
    };
    let media_val = img_obj
        .get("media")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let encrypt_type = media_val.get("encrypt_type");
    if let Some(et) = encrypt_type.filter(|v| !v.is_null()) {
        if et.as_i64() != Some(1) || et.is_boolean() {
            let repr = match et {
                Value::String(s) => format!("'{s}'"),
                other => py_str(other),
            };
            return failed(format!(
                "微信 image uses an unsupported encryption type {repr}"
            ));
        }
    }
    let token = match wechat_image_token(&Value::Object(img_obj.clone()), &media_val) {
        Ok(tok) => {
            if !tok.is_empty() {
                if let Err(err) = wechat_decode_key_bytes(&tok) {
                    return failed(format!(
                        "微信 image AES key could not be decoded: {}",
                        err.message
                    ));
                }
            }
            tok
        }
        Err(err) => {
            return failed(format!(
                "微信 image AES key could not be decoded: {}",
                err.message
            ));
        }
    };
    let full = media_val.get("full_url");
    let param = media_val.get("encrypt_query_param");
    let has_full = full
        .map(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
        .unwrap_or(false);
    let has_param = param
        .map(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
        .unwrap_or(false);
    if !has_full && !has_param {
        return failed("微信 image has no downloadable CDN reference".to_string());
    }
    let param_str = py_str_or_empty(param);
    let source = match wechat_cdn_url(
        full,
        "download",
        &[("encrypted_query_param".to_string(), param_str)],
    ) {
        Ok(u) => u,
        Err(_) => {
            return failed("微信 image CDN reference is not a trusted download URL".to_string());
        }
    };
    let cipher_bytes = img_obj
        .get("mid_size")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        .filter(|&n| n > 0)
        .unwrap_or(0);
    json!({
        "kind": "image",
        "name": name,
        "mime_type": "",
        "size_bytes": 0,
        "cipher_bytes": cipher_bytes,
        "source": source,
        "token": token,
        "status": "pending",
        "detail": "",
        "retryable": false,
    })
}

pub fn wechat_normalize_file(item: &Value, guessed_mime: Option<&str>) -> Value {
    let Some(obj) = item.as_object() else {
        return Value::Null;
    };
    if obj.get("type").and_then(Value::as_i64) != Some(4) {
        return Value::Null;
    }
    let file = obj.get("file_item").and_then(Value::as_object);
    let name = safe_media_name(file.and_then(|f| f.get("file_name")), "attachment");
    let media = file.and_then(|f| f.get("media")).and_then(Value::as_object);
    let mime = guessed_mime
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream");

    let mut parsed_size: i64 = 0;
    let mut try_build = || -> Result<Value, ()> {
        let fobj = file.ok_or(())?;
        let len_str = fobj.get("len").map(py_str).ok_or(())?;
        let sz = len_str.trim().parse::<i64>().map_err(|_| ())?;
        parsed_size = sz;
        if sz < 0 {
            return Err(());
        }
        let mobj = media.ok_or(())?;
        let aes_key = py_str_or_empty(mobj.get("aes_key"));
        if aes_key.is_empty() {
            return Err(());
        }
        let enc_type = mobj
            .get("encrypt_type")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        if enc_type != 1 {
            return Err(());
        }
        let full = mobj.get("full_url");
        let param = mobj.get("encrypt_query_param");
        let has_full = full
            .map(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
            .unwrap_or(false);
        let has_param = param
            .map(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
            .unwrap_or(false);
        if !has_full && !has_param {
            return Err(());
        }
        let source = wechat_cdn_url(
            full,
            "download",
            &[("encrypted_query_param".to_string(), py_str_or_empty(param))],
        )
        .map_err(|_| ())?;
        Ok(json!({
            "kind": "file",
            "name": name,
            "mime_type": mime,
            "size_bytes": sz,
            "cipher_bytes": 0,
            "source": source,
            "token": aes_key,
            "status": "pending",
            "detail": "",
            "retryable": false,
        }))
    };

    match try_build() {
        Ok(v) => v,
        Err(()) => json!({
            "kind": "file",
            "name": name,
            "mime_type": mime,
            "size_bytes": parsed_size.max(0),
            "cipher_bytes": 0,
            "source": "",
            "token": "",
            "status": "failed",
            "detail": "微信 file is missing a supported encrypted download reference or length",
            "retryable": false,
        }),
    }
}

pub fn wechat_normalize_inbound(message: &Value, file_mimes: &Value) -> Value {
    let Some(obj) = message.as_object() else {
        return Value::Null;
    };
    if obj.get("message_type").and_then(Value::as_i64) != Some(1) {
        return Value::Null;
    }
    let sender = py_str_or_empty(obj.get("from_user_id"));
    let msg_id_val = obj
        .get("message_id")
        .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
        .or_else(|| {
            obj.get("seq")
                .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
        });
    let Some(mid) = msg_id_val else {
        return Value::Null;
    };
    if sender.is_empty() {
        return Value::Null;
    }
    let group = py_str_or_empty(obj.get("group_id"));
    let created =
        obj.get("create_time_ms")
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
    let context = py_str_or_empty(obj.get("context_token"));
    let items = obj
        .get("item_list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    // Quote extraction from item_list
    let mut quote_ref = String::new();
    let mut quoted_val = Value::Null;
    for item in &items {
        let Some(ref_msg) = item.get("ref_msg").and_then(Value::as_object) else {
            continue;
        };
        let quoted_item = ref_msg.get("message_item").filter(|v| v.is_object());
        let mut qtext = match quoted_item {
            Some(qi) => wechat_message_text(std::slice::from_ref(qi)),
            None => String::new(),
        };
        if qtext.is_empty() {
            qtext = py_str_or_empty(ref_msg.get("title")).trim().to_string();
        }
        let qcreated = quoted_item
            .and_then(|qi| qi.get("create_time_ms"))
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
        let qmedia = quoted_item
            .map(|qi| {
                let fname = safe_media_name(
                    qi.get("file_item").and_then(|f| f.get("file_name")),
                    "attachment",
                );
                let gm = file_mimes.get(&fname).and_then(Value::as_str);
                wechat_normalize_file(qi, gm)
            })
            .filter(|v| !v.is_null());
        let qatts = match &qmedia {
            Some(m) => vec![json!({
                "kind": "file",
                "name": py_str_or_empty(m.get("name")),
                "mime_type": py_str_or_empty(m.get("mime_type")),
                "size_bytes": py_int_or_zero(m.get("size_bytes")),
                "duration_s": 0,
            })],
            None => vec![],
        };
        if !qtext.is_empty() || !qatts.is_empty() {
            quoted_val = json!({
                "sender_id": "",
                "sender_name": "",
                "sender_kind": "",
                "sent_at_ms": qcreated,
                "text": if qmedia.is_some() { "" } else { qtext.as_str() },
                "attachments": qatts,
                "marker": "",
                "host_sent": false,
                "recalled": false,
            });
        }
        let svr_id = py_str_or_empty(ref_msg.get("svr_id"));
        quote_ref = if !svr_id.is_empty() {
            svr_id
        } else {
            py_str_or_empty(quoted_item.and_then(|qi| qi.get("msg_id")))
        };
        break;
    }

    let mut media_list: Vec<Value> = Vec::new();
    let mut text_items: Vec<Value> = Vec::new();
    for item in &items {
        let fname = safe_media_name(
            item.get("file_item").and_then(|f| f.get("file_name")),
            "attachment",
        );
        let gm = file_mimes.get(&fname).and_then(Value::as_str);
        let nf = wechat_normalize_file(item, gm);
        if !nf.is_null() {
            media_list.push(nf);
        } else {
            let ni = wechat_normalize_image(item);
            if !ni.is_null() {
                media_list.push(ni);
            }
        }
        let itype = item.get("type").and_then(Value::as_i64);
        if !matches!(itype, Some(2) | Some(4)) {
            text_items.push(item.clone());
        }
    }

    let (kind, peer) = if !group.is_empty() {
        ("gid", group)
    } else {
        ("uid", sender.clone())
    };
    json!({
        "kind": kind,
        "peer": peer,
        "sender": sender,
        "sender_name": sender,
        "message_id": py_str(mid),
        "text": wechat_message_text(&text_items),
        "media": media_list,
        "sent_at_s": created.map(|ms| ms.div_euclid(1000)),
        "reply": if context.is_empty() { json!({}) } else { json!({ "contextToken": context }) },
        "quote_message_id": quote_ref,
        "quoted": quoted_val,
    })
}

// ── QQ normalization & send helpers ────────────────────────────────────────

pub fn qq_msg_seq(item_id: &str) -> i64 {
    let mut hasher = Sha256::new();
    hasher.update(item_id.as_bytes());
    let digest = hasher.finalize();
    let modulus: u128 = (1_u128 << 31) - 1;
    let mut rem: u128 = 0;
    for &b in digest.as_slice() {
        rem = (rem * 256 + u128::from(b)) % modulus;
    }
    1 + (rem as i64)
}

pub fn qq_normalize(event: &str, data: &Value) -> Value {
    let Some(obj) = data.as_object() else {
        return Value::Null;
    };
    let author = obj.get("author").and_then(Value::as_object);
    let message_id = py_str_or_empty(obj.get("id"));
    if message_id.is_empty()
        || author
            .and_then(|a| a.get("bot"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return Value::Null;
    }
    let sent = obj
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_time_ms)
        .map(|ms| ms.div_euclid(1000));

    let mut pieces: Vec<String> = Vec::new();
    let content = py_str_or_empty(obj.get("content"));
    if !content.trim().is_empty() {
        pieces.push(content.trim().to_string());
    }
    if let Some(atts) = obj.get("attachments").and_then(Value::as_array) {
        for att in atts {
            let ct = py_str_or_empty(att.get("content_type"));
            if ct.starts_with("image/") {
                pieces.push("[image]".to_string());
            } else if ct == "voice" {
                let asr = py_str_or_empty(att.get("asr_refer_text"));
                pieces.push(if asr.trim().is_empty() {
                    "[voice]".to_string()
                } else {
                    asr.trim().to_string()
                });
            } else if ct.starts_with("video/") {
                pieces.push("[video]".to_string());
            } else {
                let fname = py_str_or_empty(att.get("filename"));
                pieces.push(format!(
                    "[file: {}]",
                    if fname.is_empty() {
                        "attachment"
                    } else {
                        fname.as_str()
                    }
                ));
            }
        }
    }
    let text = pieces.join(" ");
    let reply = match sent {
        Some(s) => json!({ "msgId": message_id, "atS": s }),
        None => json!({}),
    };

    // Quote extraction (message_type == 103)
    let mut quote_ref = String::new();
    let mut quoted_val = Value::Null;
    if obj.get("message_type").and_then(Value::as_i64) == Some(103) {
        if let Some(ext_arr) = obj
            .get("message_scene")
            .and_then(|ms| ms.get("ext"))
            .and_then(Value::as_array)
        {
            for item in ext_arr {
                if let Some(s) = item.as_str() {
                    if let Some(rest) = s.strip_prefix("ref_msg_idx=") {
                        quote_ref = rest.to_string();
                        break;
                    }
                }
            }
        }
        if let Some(elem) = obj
            .get("msg_elements")
            .and_then(Value::as_array)
            .and_then(|arr| arr.iter().find(|e| e.is_object()))
            .and_then(Value::as_object)
        {
            let eauth = elem.get("author").and_then(Value::as_object);
            let sender = [
                py_str_or_empty(eauth.and_then(|a| a.get("member_openid"))),
                py_str_or_empty(eauth.and_then(|a| a.get("user_openid"))),
                py_str_or_empty(eauth.and_then(|a| a.get("id"))),
            ]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default();
            let mut qatts: Vec<Value> = Vec::new();
            if let Some(eatts) = elem.get("attachments").and_then(Value::as_array) {
                for att in eatts {
                    let ct = py_str_or_empty(att.get("content_type"));
                    let akind = if ct.starts_with("image/") {
                        "image"
                    } else if ct.starts_with("voice") {
                        "voice"
                    } else if ct.starts_with("video/") {
                        "video"
                    } else {
                        "file"
                    };
                    let fname = py_str_or_empty(att.get("filename"));
                    qatts.push(json!({
                        "kind": akind,
                        "name": if fname.is_empty() { "attachment" } else { fname.as_str() },
                        "mime_type": if ct.contains('/') { ct.as_str() } else { "" },
                        "size_bytes": py_int_or_zero(att.get("size")),
                        "duration_s": 0,
                    }));
                }
            }
            let sk = if sender.is_empty() {
                ""
            } else if eauth
                .and_then(|a| a.get("bot"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "bot"
            } else {
                "user"
            };
            quoted_val = json!({
                "sender_id": sender,
                "sender_name": py_str_or_empty(eauth.and_then(|a| a.get("username"))),
                "sender_kind": sk,
                "sent_at_ms": Value::Null,
                "text": py_str_or_empty(elem.get("content")).trim(),
                "attachments": qatts,
                "marker": "",
                "host_sent": false,
                "recalled": false,
            });
        }
    }

    if event == "C2C_MESSAGE_CREATE" {
        let user = {
            let u = py_str_or_empty(author.and_then(|a| a.get("user_openid")));
            if !u.is_empty() {
                u
            } else {
                py_str_or_empty(author.and_then(|a| a.get("id")))
            }
        };
        if user.is_empty() {
            return Value::Null;
        }
        let uname = py_str_or_empty(author.and_then(|a| a.get("username")));
        return json!({
            "kind": "uid",
            "peer": user,
            "sender": user,
            "sender_name": if uname.is_empty() { user.as_str() } else { uname.as_str() },
            "message_id": message_id,
            "text": text,
            "sent_at_s": sent,
            "title": "",
            "reply": reply,
            "quote_message_id": quote_ref,
            "quoted": quoted_val,
        });
    }
    if event == "GROUP_AT_MESSAGE_CREATE" {
        let group = py_str_or_empty(obj.get("group_openid"));
        let member = {
            let m = py_str_or_empty(author.and_then(|a| a.get("member_openid")));
            if !m.is_empty() {
                m
            } else {
                py_str_or_empty(author.and_then(|a| a.get("id")))
            }
        };
        if group.is_empty() || member.is_empty() {
            return Value::Null;
        }
        let uname = py_str_or_empty(author.and_then(|a| a.get("username")));
        return json!({
            "kind": "gid",
            "peer": group,
            "sender": member,
            "sender_name": if uname.is_empty() { member.as_str() } else { uname.as_str() },
            "message_id": message_id,
            "text": text,
            "sent_at_s": sent,
            "title": group,
            "reply": reply,
            "quote_message_id": quote_ref,
            "quoted": quoted_val,
        });
    }
    Value::Null
}

pub fn qq_passive_allowed(kind: &str, reply: &Value, now_s: f64) -> bool {
    let Some(rule) = qq_cfg()["passiveReply"].get(kind) else {
        return false;
    };
    let window_s = rule["windowS"].as_f64().unwrap_or(0.0);
    let max_replies = rule["replies"].as_i64().unwrap_or(0);
    let has_msg_id = !py_str_or_empty(reply.get("msgId")).is_empty();
    let at = reply
        .get("atS")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
    let used = py_int_or_zero(reply.get("used"));
    has_msg_id && at.map(|a| now_s - (a as f64) < window_s).unwrap_or(false) && used < max_replies
}

// ── WeCom normalization ────────────────────────────────────────────────────

fn wecom_text(body: &Value) -> String {
    let kind = body.get("msgtype").and_then(Value::as_str).unwrap_or("");
    match kind {
        "text" => py_str_or_empty(body.get("text").and_then(|t| t.get("content")))
            .trim()
            .to_string(),
        "voice" => {
            let v = py_str_or_empty(body.get("voice").and_then(|t| t.get("content")));
            let trimmed = v.trim();
            if trimmed.is_empty() {
                "[voice]".to_string()
            } else {
                trimmed.to_string()
            }
        }
        "mixed" => {
            let mut pieces = Vec::new();
            if let Some(items) = body
                .get("mixed")
                .and_then(|m| m.get("msg_item"))
                .and_then(Value::as_array)
            {
                for item in items {
                    let mt = item.get("msgtype").and_then(Value::as_str).unwrap_or("");
                    if mt == "text" {
                        let t = py_str_or_empty(item.get("text").and_then(|x| x.get("content")));
                        let trimmed = t.trim();
                        if !trimmed.is_empty() {
                            pieces.push(trimmed.to_string());
                        }
                    } else {
                        pieces.push(format!("[{}]", if mt.is_empty() { "item" } else { mt }));
                    }
                }
            }
            pieces.join(" ")
        }
        _ => format!("[{}]", if kind.is_empty() { "message" } else { kind }),
    }
}

pub fn wecom_normalize(body: &Value) -> Value {
    let Some(obj) = body.as_object() else {
        return Value::Null;
    };
    if obj
        .get("compat_info")
        .map(|v| match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
            Value::Number(n) => n.as_i64() != Some(0),
        })
        .unwrap_or(false)
    {
        return Value::Null;
    }
    let sender = py_str_or_empty(obj.get("from").and_then(|f| f.get("userid")));
    let message_id = py_str_or_empty(obj.get("msgid"));
    if sender.is_empty() || message_id.is_empty() {
        return Value::Null;
    }
    let group = obj.get("chattype").and_then(Value::as_str) == Some("group");
    let peer = if group {
        py_str_or_empty(obj.get("chatid"))
    } else {
        sender.clone()
    };
    if peer.is_empty() {
        return Value::Null;
    }
    let quoted = obj
        .get("quote")
        .filter(|q| {
            q.is_object()
                && q.get("msgtype")
                    .and_then(Value::as_str)
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
        })
        .map(|q| {
            json!({
                "sender_id": "",
                "sender_name": "",
                "sender_kind": "",
                "sent_at_ms": Value::Null,
                "text": wecom_text(q),
                "attachments": [],
                "marker": "",
                "host_sent": false,
                "recalled": false,
            })
        })
        .unwrap_or(Value::Null);

    json!({
        "kind": if group { "gid" } else { "uid" },
        "peer": peer,
        "sender": sender,
        "sender_name": sender,
        "message_id": message_id,
        "text": wecom_text(body),
        "title": peer,
        "quoted": quoted,
    })
}

pub fn wecom_is_auth_errcode(errcode: i64) -> bool {
    matches!(errcode, 40001 | 40014 | 42001 | 93000)
}

pub fn wecom_classify_send_frame(frame: Option<&Value>) -> Value {
    let Some(fobj) = frame.and_then(Value::as_object) else {
        return json!({
            "ok": false,
            "error": { "code": "unknown", "message": "The connection ended before 企业微信 answered" },
        });
    };
    let code = fobj.get("errcode").and_then(Value::as_i64);
    if code == Some(0) {
        return json!({ "ok": true, "externalId": "" });
    }
    let rate_codes: HashSet<i64> = wecom_cfg()["rateLimitedErrcodes"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let err_kind = if code.map(|c| rate_codes.contains(&c)).unwrap_or(false) {
        "rate_limited"
    } else if code.map(wecom_is_auth_errcode).unwrap_or(false) {
        "auth_failed"
    } else {
        "invalid_input"
    };
    let code_str = fobj
        .get("errcode")
        .map(py_str)
        .unwrap_or_else(|| "None".into());
    let errmsg = py_str_or_empty(fobj.get("errmsg"));
    let msg = format!("{code_str} {errmsg}").trim().to_string();
    json!({
        "ok": false,
        "error": { "code": err_kind, "message": msg },
    })
}

// ── Feishu / Lark normalization & error classification ─────────────────────

pub fn feishu_is_token_expired_code(code: i64) -> bool {
    let configured = channels_contract()["x-feishu"]["tokenExpiredCodes"]
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_i64).any(|c| c == code))
        .unwrap_or(false);
    configured || matches!(code, 99991663 | 99991661 | 99991668)
}

pub fn feishu_classify_api_error(status: u16, code: i64, msg: &str) -> (&'static str, String) {
    let detail = if msg.trim().is_empty() {
        format!("Feishu API error (HTTP {status}, code {code})")
    } else {
        format!("{code} {}", msg.trim())
    };
    if matches!(status, 401 | 403) || feishu_is_token_expired_code(code) {
        return ("auth_failed", detail);
    }
    if status == 429 || matches!(code, 99991400 | 11232) {
        return ("rate_limited", detail);
    }
    if matches!(status, 400 | 404 | 422) || matches!(code, 230001 | 230002 | 230006 | 230027) {
        return ("invalid_input", detail);
    }
    ("unknown", detail)
}

/// Normalize a Feishu `im.message.receive_v1` webhook or WS event payload.
pub fn feishu_normalize_event(payload: &Value) -> Value {
    let event = payload.get("event").unwrap_or(payload);
    let Some(msg) = event.get("message").and_then(Value::as_object) else {
        return Value::Null;
    };
    let sender_obj = event.get("sender").and_then(Value::as_object);
    let sender_type = sender_obj
        .and_then(|s| s.get("sender_type"))
        .and_then(Value::as_str)
        .unwrap_or("user");
    if sender_type == "app" || sender_type == "bot" {
        return Value::Null;
    }
    let sender_id_obj = sender_obj
        .and_then(|s| s.get("sender_id"))
        .and_then(Value::as_object);
    let sender = [
        py_str_or_empty(sender_id_obj.and_then(|i| i.get("open_id"))),
        py_str_or_empty(sender_id_obj.and_then(|i| i.get("user_id"))),
        py_str_or_empty(sender_id_obj.and_then(|i| i.get("union_id"))),
    ]
    .into_iter()
    .find(|s| !s.is_empty())
    .unwrap_or_default();
    let message_id = py_str_or_empty(msg.get("message_id"));
    if sender.is_empty() || message_id.is_empty() {
        return Value::Null;
    }
    let chat_type = msg
        .get("chat_type")
        .and_then(Value::as_str)
        .unwrap_or("p2p");
    let is_group = chat_type != "p2p";
    let chat_id = py_str_or_empty(msg.get("chat_id"));
    let peer = if is_group {
        if chat_id.is_empty() {
            return Value::Null;
        }
        chat_id.clone()
    } else {
        sender.clone()
    };
    let msg_type = msg
        .get("message_type")
        .and_then(Value::as_str)
        .unwrap_or("text");
    let raw_content = msg.get("content").and_then(Value::as_str).unwrap_or("");
    let parsed_content: Value = serde_json::from_str(raw_content).unwrap_or(Value::Null);
    let text = match msg_type {
        "text" => parsed_content
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or(raw_content)
            .trim()
            .to_string(),
        "post" => {
            let mut parts = Vec::new();
            if let Some(title) = parsed_content
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                parts.push(title.trim().to_string());
            }
            if let Some(rows) = parsed_content.get("content").and_then(Value::as_array) {
                for row in rows {
                    let line: String = row
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|elem| elem.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("");
                    if !line.trim().is_empty() {
                        parts.push(line.trim().to_string());
                    }
                }
            }
            parts.join("\n")
        }
        other => format!("[{other}]"),
    };
    let created_ms = msg.get("create_time").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    });
    let sent_at_s = created_ms.map(|ms| {
        if ms > 10_000_000_000 {
            ms.div_euclid(1000)
        } else {
            ms
        }
    });
    let parent_id = py_str_or_empty(msg.get("parent_id"));
    let mut mentioned_ids: Vec<String> = Vec::new();
    let mut mentions_all = false;
    if let Some(mentions) = msg.get("mentions").and_then(Value::as_array) {
        for m in mentions {
            let key = py_str_or_empty(m.get("key"));
            if key == "@_all" {
                mentions_all = true;
            }
            if let Some(id_obj) = m.get("id").and_then(Value::as_object) {
                let mid = py_str_or_empty(id_obj.get("open_id"));
                if !mid.is_empty() {
                    mentioned_ids.push(mid);
                }
            }
        }
    }
    json!({
        "kind": if is_group { "gid" } else { "uid" },
        "peer": peer,
        "sender": sender,
        "sender_name": sender,
        "message_id": message_id,
        "text": text,
        "title": if !chat_id.is_empty() && is_group { chat_id.as_str() } else { "飞书" },
        "sent_at_s": sent_at_s,
        "mentioned_ids": mentioned_ids,
        "mentions_all": mentions_all,
        "quote_message_id": parent_id,
        "reply": {
            "receiveIdType": if is_group { "chat_id" } else { "open_id" },
            "chatId": chat_id,
            "messageId": message_id,
        },
    })
}

// ── Telegram Bot API normalization & error classification ──────────────────

pub fn telegram_classify_api_error(status: u16, description: &str) -> (&'static str, String) {
    let desc = description.trim();
    let detail = if desc.is_empty() {
        format!("Telegram API HTTP {status}")
    } else {
        format!("HTTP {status}: {desc}")
    };
    if status == 401 {
        return ("auth_failed", detail);
    }
    if status == 429 {
        return ("rate_limited", detail);
    }
    if status == 403 {
        return ("forbidden", detail);
    }
    if status == 400 {
        return ("invalid_input", detail);
    }
    ("unknown", detail)
}

/// Normalize one Telegram `Update` object from `getUpdates`.
pub fn telegram_normalize_update(update: &Value) -> Value {
    let Some(msg) = update
        .get("message")
        .or_else(|| update.get("edited_message"))
        .and_then(Value::as_object)
    else {
        return Value::Null;
    };
    let from = msg.get("from").and_then(Value::as_object);
    if from
        .and_then(|f| f.get("is_bot"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Value::Null;
    }
    let sender = py_str_or_empty(from.and_then(|f| f.get("id")));
    let chat = msg.get("chat").and_then(Value::as_object);
    let chat_id = py_str_or_empty(chat.and_then(|c| c.get("id")));
    let message_id = py_str_or_empty(msg.get("message_id"));
    if sender.is_empty() || chat_id.is_empty() || message_id.is_empty() {
        return Value::Null;
    }
    let chat_type = chat
        .and_then(|c| c.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("private");
    let is_group = chat_type != "private";
    let text = msg
        .get("text")
        .or_else(|| msg.get("caption"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let sender_name = {
        let first = py_str_or_empty(from.and_then(|f| f.get("first_name")));
        let last = py_str_or_empty(from.and_then(|f| f.get("last_name")));
        let uname = py_str_or_empty(from.and_then(|f| f.get("username")));
        let full = format!("{first} {last}").trim().to_string();
        if !full.is_empty() {
            full
        } else if !uname.is_empty() {
            format!("@{uname}")
        } else {
            sender.clone()
        }
    };
    let title = py_str_or_empty(chat.and_then(|c| c.get("title")));
    let sent_at_s = msg.get("date").and_then(Value::as_i64);
    let quote_id = py_str_or_empty(
        msg.get("reply_to_message")
            .and_then(|r| r.get("message_id")),
    );
    json!({
        "kind": if is_group { "gid" } else { "uid" },
        "peer": chat_id,
        "sender": sender,
        "sender_name": sender_name,
        "message_id": message_id,
        "text": text,
        "title": if !title.is_empty() { title } else { sender_name.clone() },
        "sent_at_s": sent_at_s,
        "quote_message_id": quote_id,
        "reply": { "chatId": chat_id, "messageId": message_id },
    })
}

// ── Generic Webhook normalization & URL validation ─────────────────────────

fn ip_is_public(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            !v4.is_loopback()
                && !v4.is_private()
                && !v4.is_link_local()
                && !v4.is_broadcast()
                && !v4.is_multicast()
                && !v4.is_unspecified()
                && !v4.is_documentation()
                && !(o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT 100.64.0.0/10
                && o[0] != 0
                && o[0] < 240
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return ip_is_public(std::net::IpAddr::V4(mapped));
            }
            let seg = v6.segments();
            if seg[0] == 0
                && seg[1] == 0
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0
                && (seg[6] != 0 || seg[7] > 1)
            {
                let v4 = std::net::Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    (seg[6] & 0xff) as u8,
                    (seg[7] >> 8) as u8,
                    (seg[7] & 0xff) as u8,
                );
                return ip_is_public(std::net::IpAddr::V4(v4));
            }
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && (seg[0] & 0xfe00) != 0xfc00 // ULA fc00::/7
                && (seg[0] & 0xffc0) != 0xfe80 // link-local fe80::/10
                && !(seg[0] == 0x2001 && seg[1] == 0x0db8) // documentation 2001:db8::/32
        }
    }
}

fn ip_is_loopback(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

pub fn webhook_validate_target_url(raw: &str, allow_loopback: bool) -> Result<String, RpcError> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|_| {
        RpcError::channel(
            "invalid_update",
            "Webhook target URL must be a valid https:// URL",
        )
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(RpcError::channel(
            "invalid_update",
            "Webhook target URL must not contain credentials",
        ));
    }
    let host_raw = parsed.host_str().unwrap_or("");
    let host = host_raw
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err(RpcError::channel(
            "invalid_update",
            "Webhook target URL must include a host",
        ));
    }
    let parsed_ip = host.parse::<std::net::IpAddr>().ok();
    let is_loopback = host == "localhost"
        || host.ends_with(".localhost")
        || parsed_ip.is_some_and(ip_is_loopback);
    let scheme_ok =
        parsed.scheme() == "https" || (allow_loopback && parsed.scheme() == "http" && is_loopback);
    if !scheme_ok {
        return Err(RpcError::channel(
            "invalid_update",
            "Webhook target URL must use https://",
        ));
    }
    if host.ends_with(".local") || host.ends_with(".internal") || host.ends_with(".home.arpa") {
        return Err(RpcError::channel(
            "invalid_update",
            format!("Webhook target host {host} is blocked by SSRF policy"),
        ));
    }
    if is_loopback {
        if !allow_loopback {
            return Err(RpcError::channel(
                "invalid_update",
                format!("Webhook target loopback host {host} is blocked by SSRF policy"),
            ));
        }
        return Ok(trimmed.to_string());
    }
    if let Some(ip) = parsed_ip {
        if !ip_is_public(ip) {
            return Err(RpcError::channel(
                "invalid_update",
                format!("Webhook target IP {ip} is blocked by SSRF policy"),
            ));
        }
    }
    Ok(trimmed.to_string())
}

/// Normalize an inbound JSON payload posted to `/api/v4/channels/webhook/inbound`.
pub fn webhook_normalize_inbound(payload: &Value) -> Value {
    let Some(obj) = payload.as_object() else {
        return Value::Null;
    };
    let sender = [
        py_str_or_empty(obj.get("senderId")),
        py_str_or_empty(obj.get("sender_id")),
        py_str_or_empty(obj.get("sender")),
    ]
    .into_iter()
    .find(|s| !s.is_empty())
    .unwrap_or_default();
    let peer = [
        py_str_or_empty(obj.get("peer")),
        py_str_or_empty(obj.get("threadId")),
        py_str_or_empty(obj.get("chatId")),
        sender.clone(),
    ]
    .into_iter()
    .find(|s| !s.is_empty())
    .unwrap_or_default();
    let message_id = [
        py_str_or_empty(obj.get("messageId")),
        py_str_or_empty(obj.get("message_id")),
        py_str_or_empty(obj.get("id")),
    ]
    .into_iter()
    .find(|s| !s.is_empty())
    .unwrap_or_default();
    let text = py_str_or_empty(obj.get("text")).trim().to_string();
    if sender.is_empty() || peer.is_empty() || message_id.is_empty() {
        return Value::Null;
    }
    let kind = match obj.get("kind").and_then(Value::as_str) {
        Some("gid" | "group") => "gid",
        _ => "uid",
    };
    let sender_name = [
        py_str_or_empty(obj.get("senderName")),
        py_str_or_empty(obj.get("sender_name")),
        sender.clone(),
    ]
    .into_iter()
    .find(|s| !s.is_empty())
    .unwrap_or_default();
    let title = [py_str_or_empty(obj.get("title")), sender_name.clone()]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let sent_at_s = obj
        .get("sentAtS")
        .or_else(|| obj.get("sent_at_s"))
        .and_then(Value::as_i64)
        .or_else(|| {
            obj.get("sentAtMs")
                .or_else(|| obj.get("sent_at_ms"))
                .and_then(Value::as_i64)
                .map(|ms| ms.div_euclid(1000))
        });
    json!({
        "kind": kind,
        "peer": peer,
        "sender": sender,
        "sender_name": sender_name,
        "message_id": message_id,
        "text": text,
        "title": title,
        "sent_at_s": sent_at_s,
        "reply": obj.get("reply").cloned().unwrap_or_else(|| json!({})),
    })
}

/// Strongly-typed bot session binding tuple (replaces `channels.bots.session_binding`).
pub fn bots_session_binding(account: &Value) -> Value {
    json!([
        account.get("appId").cloned().unwrap_or(Value::Null),
        account
            .pointer("/credential/name")
            .cloned()
            .unwrap_or(Value::Null),
        account.get("apiBaseUrl").cloned().unwrap_or(Value::Null),
        account
            .pointer("/login/qrcode")
            .cloned()
            .unwrap_or(Value::Null),
    ])
}

/// Strongly-typed case/whitespace-insensitive pairing code comparison
/// (replaces `channels.bots.code_matches`).
pub fn bots_code_matches(text: &str, code: &str) -> bool {
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_uppercase()
    };
    let clean_code = norm(code);
    !clean_code.is_empty() && norm(text) == clean_code
}

// ── Bot account update validation & transition ──────────────────────────────

pub fn bots_validate_update(
    channel: &str,
    update: &Value,
    account: &Value,
) -> Result<Value, RpcError> {
    let bots = bot_channels();
    if !bots.iter().any(|b| b == channel) {
        let list_repr = format!(
            "[{}]",
            bots.iter()
                .map(|s| format!("'{s}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        return Err(RpcError::channel(
            "invalid_channel",
            format!("channel must be one of {list_repr}"),
        ));
    }
    let uobj = update
        .as_object()
        .ok_or_else(|| RpcError::channel("invalid_update", "update must be an object"))?;
    let allowed: HashSet<&str> = [
        "enabled",
        "appId",
        "secret",
        "credentialName",
        "pair",
        "login",
    ]
    .into_iter()
    .collect();
    let mut unknown: Vec<String> = uobj
        .keys()
        .filter(|k| !allowed.contains(k.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        let list_repr = format!(
            "[{}]",
            unknown
                .iter()
                .map(|s| format!("'{s}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        return Err(RpcError::channel(
            "invalid_update",
            format!("Unknown fields: {list_repr}"),
        ));
    }
    for flag in ["enabled", "pair", "login"] {
        if let Some(val) = uobj.get(flag) {
            if !val.is_boolean() {
                return Err(RpcError::channel(
                    "invalid_update",
                    format!("{flag} must be a boolean"),
                ));
            }
        }
    }
    let label = crate::channels::registry::lookup(channel)
        .map(|spec| spec.label)
        .unwrap_or_else(|| channel.to_string());
    if channel == "wechat"
        && (uobj.contains_key("appId") || uobj.contains_key("secret") || uobj.contains_key("pair"))
    {
        return Err(RpcError::channel(
            "invalid_update",
            "微信 binds its bot and owner by the ClawBot QR login; use login",
        ));
    }
    if channel != "wechat" && uobj.contains_key("login") {
        return Err(RpcError::channel(
            "invalid_update",
            format!("{label} binds its owner by pairing; use pair"),
        ));
    }
    if channel == "wechat"
        && uobj
            .get("credentialName")
            .map(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
            .unwrap_or(false)
    {
        return Err(RpcError::channel(
            "invalid_update",
            "微信 bot tokens come only from the ClawBot QR login",
        ));
    }

    let enabled = uobj.get("enabled").and_then(Value::as_bool);
    let mut app_id = account
        .get("appId")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    if let Some(raw_app) = uobj.get("appId") {
        let acc_enabled = account
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if acc_enabled && enabled != Some(false) {
            return Err(RpcError::channel(
                "invalid_update",
                format!("Disable the {label} account before changing its app ID"),
            ));
        }
        let max_len = if channel == "webhook" { 512 } else { 128 };
        let cleaned = validate_text_field(raw_app, "appId", max_len)?;
        app_id = Some(cleaned);
    }
    let mut secret: Option<String> = None;
    if let Some(raw_sec) = uobj.get("secret") {
        secret = Some(validate_text_field(raw_sec, "secret", 255)?);
    }
    Ok(json!({
        "label": label,
        "app_id": app_id,
        "secret": secret,
    }))
}

fn validate_text_field(val: &Value, name: &str, limit: usize) -> Result<String, RpcError> {
    let Some(s) = val.as_str() else {
        return Err(RpcError::channel(
            "invalid_update",
            format!("{name} must be a non-empty value without spaces"),
        ));
    };
    let trimmed = s.trim();
    if trimmed.is_empty() || s.chars().count() > limit || trimmed.chars().any(char::is_whitespace) {
        return Err(RpcError::channel(
            "invalid_update",
            format!("{name} must be a non-empty value without spaces"),
        ));
    }
    Ok(trimmed.to_string())
}

pub fn bots_apply_update(payload: &Value) -> Result<Value, RpcError> {
    let mut value = payload
        .get("current")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
    let update = payload
        .get("update")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("update required"))?;
    let app_id = payload.get("app_id").cloned().unwrap_or(Value::Null);
    let has_cred = payload
        .get("has_credential")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let credential = payload.get("credential").cloned().unwrap_or(Value::Null);
    let has_secret = payload
        .get("has_secret")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let login = payload.get("login").filter(|v| !v.is_null());
    let pairing_code = payload
        .get("pairing_code")
        .and_then(Value::as_str)
        .unwrap_or("");
    let moment = py_int_or_zero(payload.get("moment_ms"));

    let cur_val = Value::Object(value.clone());
    let keep_status = session_owns_status(Some(&cur_val));
    let enabled = update.get("enabled").and_then(Value::as_bool);
    let make_status = |st: &str| {
        json!({
            "state": st,
            "detail": "",
            "updatedAtMs": moment,
            "connectedAtMs": Value::Null,
        })
    };

    if update.contains_key("appId")
        || (app_id.as_str().is_some_and(|s| !s.is_empty())
            && value
                .get("appId")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty))
    {
        value.insert("appId".into(), app_id);
    }
    if has_cred {
        value.insert("credential".into(), credential.clone());
    }
    let pair = update.get("pair").and_then(Value::as_bool);
    let has_ident = value.get("identity").map(|v| !v.is_null()).unwrap_or(false);
    let has_pairing = value.get("pairing").map(|v| !v.is_null()).unwrap_or(false);
    if pair == Some(false) {
        value.insert("pairing".into(), Value::Null);
    } else if channel != "wechat"
        && (pair == Some(true)
            || (!has_ident && !has_pairing && (has_secret || enabled == Some(true))))
    {
        value.insert(
            "pairing".into(),
            json!({ "code": pairing_code, "createdAtMs": moment }),
        );
    }
    if let Some(lg) = login {
        value.insert("enabled".into(), json!(true));
        value.insert(
            "login".into(),
            json!({
                "state": "waiting",
                "qrcode": lg.get("qrcode").cloned().unwrap_or(Value::Null),
                "content": py_str_or_empty(lg.get("content")),
                "detail": "",
                "startedAtMs": moment,
            }),
        );
        value.insert("status".into(), make_status("authorizing"));
        if value
            .get("frontierAtMs")
            .map(Value::is_null)
            .unwrap_or(true)
        {
            value.insert("frontierAtMs".into(), json!(moment));
        }
        return Ok(json!({ "account": Value::Object(value) }));
    }
    let login_flag = update.get("login").and_then(Value::as_bool);
    if login_flag == Some(false) {
        value.insert("login".into(), Value::Null);
    }
    let cur_enabled = value
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cur_cred_name = py_str_or_empty(value.get("credential").and_then(|c| c.get("name")));

    if enabled == Some(true) {
        value.insert("enabled".into(), json!(true));
        if value
            .get("frontierAtMs")
            .map(Value::is_null)
            .unwrap_or(true)
        {
            value.insert("frontierAtMs".into(), json!(moment));
        }
        if !keep_status {
            value.insert("status".into(), make_status("starting"));
        }
    } else if enabled == Some(false)
        || (has_cred && credential.is_null() && cur_enabled)
        || (login_flag == Some(false) && cur_cred_name.is_empty())
    {
        value.insert("enabled".into(), json!(false));
        value.insert("status".into(), make_status("disabled"));
    } else if (has_secret || update.contains_key("appId")) && cur_enabled && !keep_status {
        value.insert("status".into(), make_status("starting"));
    }

    Ok(json!({ "account": Value::Object(value) }))
}

pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "channels.wechat.client_version" => Ok(json!({ "version": wechat_client_version() })),
        "channels.wechat.trusted_base" => {
            let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
            let cfg = payload
                .get("configured")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({ "base": wechat_trusted_base(url, cfg) }))
        }
        "channels.wechat.send_refusal" => {
            match wechat_send_refusal(payload.get("code"), payload.get("detail")) {
                Some((code, raw)) => Ok(json!({ "refusal": [code, raw] })),
                None => Ok(json!({ "refusal": Value::Null })),
            }
        }
        "channels.wechat.message_text" => {
            let items = payload
                .get("items")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!({ "text": wechat_message_text(items) }))
        }
        "channels.wechat.cdn_url" => {
            let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
            let mut params: Vec<(String, String)> = Vec::new();
            if let Some(pobj) = payload.get("params").and_then(Value::as_object) {
                for (k, v) in pobj {
                    params.push((k.clone(), py_str_or_empty(Some(v))));
                }
            }
            Ok(json!({ "url": wechat_cdn_url(payload.get("full"), path, &params)? }))
        }
        "channels.wechat.normalize_image" => {
            let item = payload.get("item").unwrap_or(&Value::Null);
            Ok(json!({ "media": wechat_normalize_image(item) }))
        }
        "channels.wechat.normalize_file" => {
            let item = payload.get("item").unwrap_or(&Value::Null);
            let gm = payload.get("guessed_mime").and_then(Value::as_str);
            Ok(json!({ "media": wechat_normalize_file(item, gm) }))
        }
        "channels.wechat.normalize_inbound" => {
            let msg = payload.get("message").unwrap_or(&Value::Null);
            let fm = payload.get("file_mimes").unwrap_or(&Value::Null);
            Ok(json!({ "inbound": wechat_normalize_inbound(msg, fm) }))
        }
        "channels.qq.msg_seq" => {
            let item_id = payload.get("item_id").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "seq": qq_msg_seq(item_id) }))
        }
        "channels.qq.normalize" => {
            let event = payload.get("event").and_then(Value::as_str).unwrap_or("");
            let data = payload.get("data").unwrap_or(&Value::Null);
            Ok(json!({ "inbound": qq_normalize(event, data) }))
        }
        "channels.qq.passive_allowed" => {
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            let reply = payload.get("reply").unwrap_or(&Value::Null);
            let now_s = payload.get("now_s").and_then(Value::as_f64).unwrap_or(0.0);
            Ok(json!({ "allowed": qq_passive_allowed(kind, reply, now_s) }))
        }
        "channels.wecom.normalize" => {
            let body = payload.get("body").unwrap_or(&Value::Null);
            Ok(json!({ "inbound": wecom_normalize(body) }))
        }
        "channels.wecom.classify_send_frame" => {
            let frame = payload.get("frame").filter(|v| !v.is_null());
            Ok(json!({ "result": wecom_classify_send_frame(frame) }))
        }
        "channels.bots.validate_update" => {
            let ch = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            let update = payload.get("update").unwrap_or(&Value::Null);
            let account = payload.get("account").unwrap_or(&Value::Null);
            bots_validate_update(ch, update, account)
        }
        "channels.bots.apply_update" => bots_apply_update(payload),
        "channels.bots.session_binding" => {
            let acc = payload.get("account").unwrap_or(&Value::Null);
            Ok(json!({ "binding": bots_session_binding(acc) }))
        }
        "channels.bots.code_matches" => {
            let text = py_str_or_empty(payload.get("text"));
            let code = py_str_or_empty(payload.get("code"));
            Ok(json!({ "matches": bots_code_matches(&text, &code) }))
        }
        _ => Err(RpcError::unknown_op(op)),
    }
}

#[cfg(test)]
mod webhook_url_security_tests {
    use super::*;

    #[test]
    fn webhook_validate_target_url_blocks_private_metadata_loopback_and_credentials() {
        for blocked in [
            "http://127.0.0.1:15000/hook",
            "https://127.0.0.1/hook",
            "https://localhost/hook",
            "https://localhost./hook",
            "https://[::1]/hook",
            "https://10.0.0.1/hook",
            "https://172.16.0.5/hook",
            "https://192.168.1.10/hook",
            "https://169.254.169.254/latest/meta-data/",
            "https://[::ffff:169.254.169.254]/latest/meta-data/",
            "https://[fe80::1]/hook",
            "https://[fc00::1]/hook",
            "https://100.64.0.1/hook",
            "https://0.0.0.0/hook",
            "https://service.local/hook",
            "https://metadata.google.internal/computeMetadata/v1/",
            "https://user:pass@hooks.example.com/hook",
            "http://hooks.example.com/hook",
            "file:///etc/passwd",
        ] {
            assert!(
                webhook_validate_target_url(blocked, false).is_err(),
                "must reject unsafe webhook target URL (allow_loopback=false): {blocked}"
            );
        }

        // Even when a test opts into allow_loopback=true, RFC1918 and cloud metadata MUST stay blocked.
        for still_blocked in [
            "https://10.0.0.1/hook",
            "https://169.254.169.254/latest/meta-data/",
            "https://192.168.0.1/hook",
            "https://metadata.google.internal/computeMetadata/v1/",
        ] {
            assert!(
                webhook_validate_target_url(still_blocked, true).is_err(),
                "must reject non-loopback private/metadata URL even with allow_loopback=true: {still_blocked}"
            );
        }

        assert!(webhook_validate_target_url("https://hooks.example.com/tofu", false).is_ok());
        assert!(webhook_validate_target_url("http://127.0.0.1:18080/hook", true).is_ok());
    }
}
