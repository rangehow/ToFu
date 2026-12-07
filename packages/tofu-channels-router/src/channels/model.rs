//! Channel vocabulary, thread keys, bot ID encoding/decoding, validation, and outbox views.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::channels::contracts::{channels_contract, with_current_overrides};
use crate::error::RpcError;
use crate::util::py_str_or_empty;

const GITHUB_PREFIX: &str = "github:";
const ORDER_KEY_WIDTH: usize = 32;
const SECONDS_DIGITS: usize = 10;
const DIGEST_DIGITS: usize = 22;

const BASE32_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

pub const SENDER_KINDS: &[&str] = &["user", "bot", "system"];
pub const MEDIA_KINDS: &[&str] = &["image", "file", "voice"];
pub const MEDIA_STATES: &[&str] = &["pending", "attached", "failed"];
pub const QUOTED_ATTACHMENT_KINDS: &[&str] = &["image", "file", "voice", "video"];
pub const CHANGE_KINDS: &[&str] = &["edit", "recall"];
pub const SESSION_REPORTED_STATES: &[&str] =
    &["starting", "authorizing", "connected", "disconnected"];

static THREAD_KEY_RE: OnceLock<Regex> = OnceLock::new();
static EVENT_ID_RE: OnceLock<Regex> = OnceLock::new();
static EXTERNAL_ID_RE: OnceLock<Regex> = OnceLock::new();
static GITHUB_THREAD_RE: OnceLock<Regex> = OnceLock::new();
static PROVIDER_KEY_RE: OnceLock<Regex> = OnceLock::new();

fn thread_key_re() -> &'static Regex {
    THREAD_KEY_RE.get_or_init(|| {
        let pat = channels_contract()["$defs"]["ThreadKey"]["pattern"]
            .as_str()
            .expect("ThreadKey pattern");
        Regex::new(&format!("^(?:{pat})$")).expect("valid ThreadKey regex")
    })
}

fn event_id_re() -> &'static Regex {
    EVENT_ID_RE.get_or_init(|| {
        let pat = channels_contract()["$defs"]["EventId"]["pattern"]
            .as_str()
            .expect("EventId pattern");
        Regex::new(&format!("^(?:{pat})$")).expect("valid EventId regex")
    })
}

fn external_id_re() -> &'static Regex {
    EXTERNAL_ID_RE.get_or_init(|| Regex::new(r"^[0-9]{1,32}$").expect("valid external_id regex"))
}

fn github_thread_re() -> &'static Regex {
    GITHUB_THREAD_RE.get_or_init(|| {
        Regex::new(r"^[a-z0-9][a-z0-9-]{0,38}/[a-z0-9._-]{1,100}#[1-9][0-9]{0,9}$")
            .expect("valid github thread regex")
    })
}

fn provider_key_re() -> &'static Regex {
    PROVIDER_KEY_RE.get_or_init(|| Regex::new(r"^[a-z2-7]{1,128}$").expect("valid provider key"))
}

pub fn contract_channels() -> Vec<String> {
    let mut base: Vec<String> = channels_contract()["$defs"]["Channel"]["enum"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    with_current_overrides(|ov| {
        if let Some(o) = ov {
            for ch in &o.channels {
                if !base.contains(ch) {
                    base.push(ch.clone());
                }
            }
        }
    });
    base
}

pub fn bot_channels() -> Vec<String> {
    let mut base: Vec<String> = channels_contract()["x-botChannels"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    with_current_overrides(|ov| {
        if let Some(o) = ov {
            for ch in &o.bot_channels {
                if !base.contains(ch) {
                    base.push(ch.clone());
                }
            }
        }
    });
    base
}

pub fn outbox_states() -> HashSet<String> {
    channels_contract()["$defs"]["OutboxState"]["enum"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn outbox_authorities() -> HashSet<String> {
    channels_contract()["$defs"]["OutboxAuthority"]["enum"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn disclosure_label() -> &'static str {
    channels_contract()["x-disclosureLabel"]
        .as_str()
        .unwrap_or("[Tofu 代发]")
}

pub fn channel_trait_str(channel: &str, field: &str) -> String {
    if let Some(found) = with_current_overrides(|ov| {
        ov.and_then(|o| o.traits.get(channel))
            .and_then(|c| c.get(field))
            .and_then(Value::as_str)
            .map(ToString::to_string)
    }) {
        return found;
    }
    channels_contract()["x-channelTraits"]
        .get(channel)
        .and_then(|c| c.get(field))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub fn channel_trait_bool(channel: &str, field: &str) -> bool {
    if let Some(found) = with_current_overrides(|ov| {
        ov.and_then(|o| o.traits.get(channel))
            .and_then(|c| c.get(field))
            .and_then(Value::as_bool)
    }) {
        return found;
    }
    channels_contract()["x-channelTraits"]
        .get(channel)
        .and_then(|c| c.get(field))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn channel_has_traits(channel: &str) -> bool {
    if with_current_overrides(|ov| ov.map(|o| o.traits.contains_key(channel)).unwrap_or(false)) {
        return true;
    }
    channels_contract()["x-channelTraits"]
        .get(channel)
        .is_some()
}

pub fn require_external_id(value: Option<&Value>, field_name: &str) -> Result<String, RpcError> {
    let text = py_str_or_empty(value);
    if !external_id_re().is_match(&text) {
        return Err(RpcError::channel(
            "invalid_external_id",
            format!("{field_name} must be a provider numeric ID"),
        ));
    }
    Ok(text)
}

pub fn require_external_id_str(text: &str, field_name: &str) -> Result<String, RpcError> {
    if !external_id_re().is_match(text) {
        return Err(RpcError::channel(
            "invalid_external_id",
            format!("{field_name} must be a provider numeric ID"),
        ));
    }
    Ok(text.to_string())
}

fn canonical_github(text: &str) -> String {
    format!(
        "{GITHUB_PREFIX}{}",
        text[GITHUB_PREFIX.len()..].to_lowercase()
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadKey {
    pub channel: String,
    pub kind: String,
    pub external_id: String,
}

impl ThreadKey {
    pub fn new(channel: &str, kind: &str, external_id: &str) -> Result<Self, RpcError> {
        let channels = contract_channels();
        let bots = bot_channels();
        let valid_kind = match channel {
            "dx" => matches!(kind, "gid" | "uid" | "pid"),
            "github" => kind == "issue",
            c if bots.iter().any(|b| b == c) => matches!(kind, "uid" | "gid"),
            other => with_current_overrides(|ov| {
                ov.and_then(|o| o.kinds.get(other))
                    .map(|ks| ks.iter().any(|k| k == kind))
                    .unwrap_or(false)
            }),
        };
        if !channels.iter().any(|c| c == channel) || !valid_kind {
            return Err(RpcError::channel(
                "invalid_thread",
                "Invalid channel thread key",
            ));
        }
        let valid = if channel == "github" {
            let repo_ok = external_id
                .split_once('#')
                .and_then(|(repo_full, _)| repo_full.split_once('/'))
                .map(|(_, repo)| repo != "." && repo != "..")
                .unwrap_or(false);
            github_thread_re().is_match(external_id) && repo_ok
        } else if bots.iter().any(|b| b == channel) {
            provider_key_re().is_match(external_id)
        } else {
            external_id_re().is_match(external_id)
        };
        if !valid {
            return Err(RpcError::channel(
                "invalid_thread",
                "Invalid channel thread key",
            ));
        }
        Ok(Self {
            channel: channel.to_string(),
            kind: kind.to_string(),
            external_id: external_id.to_string(),
        })
    }

    pub fn parse(text: &str) -> Result<Self, RpcError> {
        let normalized = if text.len() >= GITHUB_PREFIX.len()
            && text.is_char_boundary(GITHUB_PREFIX.len())
            && text[..GITHUB_PREFIX.len()].eq_ignore_ascii_case(GITHUB_PREFIX)
        {
            canonical_github(text)
        } else {
            text.to_string()
        };
        let has_overrides =
            with_current_overrides(|ov| ov.map(|o| !o.channels.is_empty()).unwrap_or(false));
        if !has_overrides && !thread_key_re().is_match(&normalized) {
            return Err(RpcError::channel(
                "invalid_thread",
                "Thread key must look like dx:gid:<digits> or github:<owner>/<repo>#<number>",
            ));
        }
        if let Some(rest) = normalized.strip_prefix(GITHUB_PREFIX) {
            return Self::new("github", "issue", rest);
        }
        let mut parts = normalized.splitn(3, ':');
        let ch = parts.next().unwrap_or("");
        let kind = parts.next().unwrap_or("");
        let ext = parts.next().unwrap_or("");
        if ch.is_empty() || kind.is_empty() || ext.is_empty() {
            return Err(RpcError::channel(
                "invalid_thread",
                "Thread key must look like dx:gid:<digits> or github:<owner>/<repo>#<number>",
            ));
        }
        Self::new(ch, kind, ext)
    }

    pub fn as_str_repr(&self) -> String {
        if self.channel == "github" {
            format!("{GITHUB_PREFIX}{}", self.external_id)
        } else {
            format!("{}:{}:{}", self.channel, self.kind, self.external_id)
        }
    }

    pub fn is_private(&self) -> bool {
        self.kind == "uid"
    }

    pub fn to_json(&self) -> Value {
        json!({
            "channel": self.channel,
            "kind": self.kind,
            "external_id": self.external_id,
            "str": self.as_str_repr(),
        })
    }
}

pub fn parse_event_id(text: &str) -> Result<(ThreadKey, String), RpcError> {
    let normalized = if text.len() >= GITHUB_PREFIX.len()
        && text.is_char_boundary(GITHUB_PREFIX.len())
        && text[..GITHUB_PREFIX.len()].eq_ignore_ascii_case(GITHUB_PREFIX)
    {
        canonical_github(text)
    } else {
        text.to_string()
    };
    let has_overrides =
        with_current_overrides(|ov| ov.map(|o| !o.channels.is_empty()).unwrap_or(false));
    if !has_overrides && !event_id_re().is_match(&normalized) {
        return Err(RpcError::channel(
            "invalid_event_id",
            "Event ID must look like dx:gid:<digits>/<digits> or github:<owner>/<repo>#<number>/<digits>",
        ));
    }
    let (thread_part, ext_part) = normalized
        .rsplit_once('/')
        .ok_or_else(|| {
            RpcError::channel(
                "invalid_event_id",
                "Event ID must look like dx:gid:<digits>/<digits> or github:<owner>/<repo>#<number>/<digits>",
            )
        })?;
    if !external_id_re().is_match(ext_part) {
        return Err(RpcError::channel(
            "invalid_event_id",
            "Event ID must look like dx:gid:<digits>/<digits> or github:<owner>/<repo>#<number>/<digits>",
        ));
    }
    let tk = ThreadKey::parse(thread_part).map_err(|_| {
        RpcError::channel(
            "invalid_event_id",
            "Event ID must look like dx:gid:<digits>/<digits> or github:<owner>/<repo>#<number>/<digits>",
        )
    })?;
    Ok((tk, ext_part.to_string()))
}

pub fn order_key(external_id: &str) -> Result<String, RpcError> {
    let valid = require_external_id_str(external_id, "external_id")?;
    if valid.len() >= ORDER_KEY_WIDTH {
        Ok(valid)
    } else {
        let mut out = String::with_capacity(ORDER_KEY_WIDTH);
        for _ in 0..(ORDER_KEY_WIDTH - valid.len()) {
            out.push('0');
        }
        out.push_str(&valid);
        Ok(out)
    }
}

pub fn external_id_after(left: &str, right: Option<&str>) -> Result<bool, RpcError> {
    let Some(r) = right else {
        return Ok(true);
    };
    if r.is_empty() {
        return Ok(true);
    }
    let l_num = left
        .trim()
        .parse::<u128>()
        .map_err(|_| RpcError::value(format!("invalid literal for int(): '{left}'")))?;
    let r_num = r
        .trim()
        .parse::<u128>()
        .map_err(|_| RpcError::value(format!("invalid literal for int(): '{r}'")))?;
    Ok(l_num > r_num)
}

pub fn approval_code(item_id: &str) -> String {
    let len = channels_contract()["x-assistant"]["approvalCodeLength"]
        .as_u64()
        .unwrap_or(6) as usize;
    item_id
        .chars()
        .skip(2)
        .take(len)
        .collect::<String>()
        .to_uppercase()
}

pub fn session_owns_status(account: Option<&Value>) -> bool {
    let Some(obj) = account.and_then(Value::as_object) else {
        return false;
    };
    let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    if !enabled {
        return false;
    }
    let state = obj
        .get("status")
        .and_then(|s| s.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("");
    SESSION_REPORTED_STATES.contains(&state)
}

/// Unpadded lowercase RFC 4648 base32 encoding (matches `lib.channels.bots.ids.encode`).
pub fn bot_encode(provider_id: &str) -> Result<String, RpcError> {
    if provider_id.is_empty() {
        return Err(RpcError::channel(
            "invalid_thread",
            "A provider ID is required",
        ));
    }
    let bytes = provider_id.as_bytes();
    let mut out = String::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for &b in bytes {
        buffer = (buffer << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let idx = ((buffer >> bits) & 0x1f) as usize;
            out.push(BASE32_ALPHABET[idx] as char);
        }
    }
    if bits > 0 {
        let idx = ((buffer << (5 - bits)) & 0x1f) as usize;
        out.push(BASE32_ALPHABET[idx] as char);
    }
    Ok(out)
}

/// Unpadded lowercase RFC 4648 base32 decoding (matches `lib.channels.bots.ids.decode`).
pub fn bot_decode(key: &str) -> Result<String, RpcError> {
    let upper = key.to_ascii_uppercase();
    // Validate base32 length modulo 8: valid unpadded lengths mod 8 are 0, 2, 4, 5, 7.
    let rem = upper.len() % 8;
    if !matches!(rem, 0 | 2 | 4 | 5 | 7) {
        return Err(RpcError::channel("invalid_thread", "Not a bot thread key"));
    }
    let mut bytes: Vec<u8> = Vec::with_capacity((upper.len() * 5) / 8);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for ch in upper.bytes() {
        let val = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'2'..=b'7' => ch - b'2' + 26,
            _ => {
                return Err(RpcError::channel("invalid_thread", "Not a bot thread key"));
            }
        };
        buffer = (buffer << 5) | u32::from(val);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    // RFC 4648 non-canonical trailing bits: Python `base64.b32decode` actually ignores trailing
    // bits inside the final quantum when padded with `=`, so we match its exact decode output.
    String::from_utf8(bytes)
        .map_err(|_| RpcError::channel("invalid_thread", "Not a bot thread key"))
}

/// Compute `10-digit seconds + 22-digit (sha256(provider_message_id) % 10^22)`.
pub fn bot_external_id(seconds: i64, provider_message_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(provider_message_id.as_bytes());
    let digest = hasher.finalize();
    // Compute 256-bit big-endian integer modulo 10^22 cleanly using u128.
    let modulus: u128 = 10_u128.pow(DIGEST_DIGITS as u32);
    let mut rem: u128 = 0;
    for &byte in digest.as_slice() {
        rem = (rem * 256 + u128::from(byte)) % modulus;
    }
    if seconds < 0 {
        format!(
            "-{:0width$}{:0dwidth$}",
            seconds.unsigned_abs(),
            rem,
            width = SECONDS_DIGITS - 1,
            dwidth = DIGEST_DIGITS
        )
    } else {
        format!("{seconds:0SECONDS_DIGITS$}{rem:0DIGEST_DIGITS$}")
    }
}

/// Project an outbox item record into `OutboxItemView`.
pub fn outbox_item_view(record: &Value, thread_title: &str) -> Result<Value, RpcError> {
    let obj = record
        .as_object()
        .ok_or_else(|| RpcError::value("record must be an object"))?;
    let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
    let thread = obj.get("thread").and_then(Value::as_str).unwrap_or("");
    let text = obj.get("text").and_then(Value::as_str).unwrap_or("");
    let state = obj.get("state").and_then(Value::as_str).unwrap_or("");
    let origin = obj.get("origin").and_then(Value::as_object);

    let evidence = if thread.starts_with("wechat:") {
        match state {
            "sent" => Some("acceptance_unverified"),
            "unknown" => Some("delivery_unconfirmed"),
            _ => None,
        }
    } else {
        None
    };

    let mut attachments_view: Vec<Value> = Vec::new();
    if let Some(arr) = obj.get("attachments").and_then(Value::as_array) {
        for (index, att) in arr.iter().enumerate() {
            if let Some(aobj) = att.as_object() {
                let mut item = Map::new();
                item.insert("index".into(), json!(index));
                item.insert(
                    "name".into(),
                    aobj.get("name").cloned().unwrap_or(json!("")),
                );
                item.insert(
                    "type".into(),
                    aobj.get("type").cloned().unwrap_or(json!("")),
                );
                item.insert(
                    "size".into(),
                    json!(aobj.get("size").and_then(Value::as_i64).unwrap_or(0)),
                );
                item.insert(
                    "sha256".into(),
                    aobj.get("sha256").cloned().unwrap_or(json!("")),
                );
                item.insert(
                    "kind".into(),
                    aobj.get("kind").cloned().unwrap_or(json!("")),
                );
                item.insert(
                    "renditionOf".into(),
                    aobj.get("renditionOf").cloned().unwrap_or(Value::Null),
                );
                let att_state = aobj
                    .get("state")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("pending");
                item.insert("state".into(), json!(att_state));
                item.insert(
                    "error".into(),
                    aobj.get("error").cloned().unwrap_or(Value::Null),
                );
                if let Some(conf) = aobj.get("confirmation") {
                    if !conf.is_null() && conf.as_str().map(|s| !s.is_empty()).unwrap_or(true) {
                        item.insert("confirmation".into(), conf.clone());
                    }
                }
                if let Some(proj) = aobj
                    .get("source")
                    .and_then(|s| s.get("project"))
                    .and_then(Value::as_str)
                {
                    if !proj.is_empty() {
                        item.insert("project".into(), json!(proj));
                    }
                }
                attachments_view.push(Value::Object(item));
            }
        }
    }

    let mut out = Map::new();
    if let Some(ev) = evidence {
        out.insert("deliveryEvidence".into(), json!(ev));
    }
    out.insert("id".into(), json!(id));
    out.insert("thread".into(), json!(thread));
    out.insert("threadTitle".into(), json!(thread_title));
    out.insert("text".into(), json!(text));
    out.insert(
        "replyTo".into(),
        obj.get("replyTo").cloned().unwrap_or(Value::Null),
    );
    out.insert("state".into(), json!(state));
    out.insert(
        "origin".into(),
        json!({
            "kind": origin.and_then(|o| o.get("kind")).and_then(Value::as_str).unwrap_or("tool"),
            "conversationId": origin.and_then(|o| o.get("conversationId")).and_then(Value::as_str).unwrap_or(""),
            "turnId": origin.and_then(|o| o.get("turnId")).and_then(Value::as_str).unwrap_or(""),
        }),
    );
    out.insert(
        "createdAtMs".into(),
        json!(obj.get("createdAtMs").and_then(Value::as_i64).unwrap_or(0)),
    );
    out.insert(
        "updatedAtMs".into(),
        json!(obj.get("updatedAtMs").and_then(Value::as_i64).unwrap_or(0)),
    );
    out.insert(
        "externalId".into(),
        obj.get("externalId").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "error".into(),
        obj.get("error").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "errorDetail".into(),
        obj.get("errorDetail").cloned().unwrap_or(Value::Null),
    );
    out.insert("attachments".into(), Value::Array(attachments_view));
    out.insert("approvalCode".into(), json!(approval_code(id)));
    let authority = obj
        .get("authority")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("nonhuman");
    out.insert("authority".into(), json!(authority));
    out.insert(
        "decision".into(),
        obj.get("decision").cloned().unwrap_or(Value::Null),
    );
    Ok(Value::Object(out))
}

pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "channels.model.require_external_id" => {
            let field_name = payload
                .get("field_name")
                .and_then(Value::as_str)
                .unwrap_or("external_id");
            let val = require_external_id(payload.get("value"), field_name)?;
            Ok(json!({ "external_id": val }))
        }
        "channels.model.validate_thread_key" => {
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            let external_id = payload
                .get("external_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tk = ThreadKey::new(channel, kind, external_id)?;
            Ok(tk.to_json())
        }
        "channels.model.parse_thread_key" => {
            let Some(text) = payload.get("text").and_then(Value::as_str) else {
                return Err(RpcError::channel(
                    "invalid_thread",
                    "Thread key must look like dx:gid:<digits> or github:<owner>/<repo>#<number>",
                ));
            };
            let tk = ThreadKey::parse(text)?;
            Ok(tk.to_json())
        }
        "channels.model.parse_event_id" => {
            let Some(text) = payload.get("text").and_then(Value::as_str) else {
                return Err(RpcError::channel(
                    "invalid_event_id",
                    "Event ID must look like dx:gid:<digits>/<digits> or github:<owner>/<repo>#<number>/<digits>",
                ));
            };
            let (tk, ext) = parse_event_id(text)?;
            Ok(json!({
                "thread": tk.to_json(),
                "external_id": ext,
            }))
        }
        "channels.model.order_key" => {
            let ext = payload
                .get("external_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({ "order_key": order_key(ext)? }))
        }
        "channels.model.external_id_after" => {
            let left = payload.get("left").and_then(Value::as_str).unwrap_or("");
            let right = payload.get("right").and_then(Value::as_str);
            Ok(json!({ "after": external_id_after(left, right)? }))
        }
        "channels.model.approval_code" => {
            let item_id = payload.get("item_id").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "code": approval_code(item_id) }))
        }
        "channels.model.session_owns_status" => {
            Ok(json!({ "owns": session_owns_status(payload.get("account")) }))
        }
        "channels.model.outbox_item_view" => {
            let record = payload
                .get("record")
                .ok_or_else(|| RpcError::value("record required"))?;
            let title = payload
                .get("thread_title")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({ "view": outbox_item_view(record, title)? }))
        }
        "channels.bots_ids.encode" => {
            let Some(pid) = payload.get("provider_id").and_then(Value::as_str) else {
                return Err(RpcError::channel(
                    "invalid_thread",
                    "A provider ID is required",
                ));
            };
            Ok(json!({ "encoded": bot_encode(pid)? }))
        }
        "channels.bots_ids.decode" => {
            let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "decoded": bot_decode(key)? }))
        }
        "channels.bots_ids.thread_key" => {
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            let Some(pid) = payload.get("provider_id").and_then(Value::as_str) else {
                return Err(RpcError::channel(
                    "invalid_thread",
                    "A provider ID is required",
                ));
            };
            let encoded = bot_encode(pid)?;
            let tk = ThreadKey::new(channel, kind, &encoded)?;
            Ok(tk.to_json())
        }
        "channels.bots_ids.external_id" => {
            let seconds = payload
                .get("seconds")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::value("seconds must be an integer"))?;
            let msg_id = payload
                .get("provider_message_id")
                .map(crate::util::py_str)
                .unwrap_or_default();
            Ok(json!({ "external_id": bot_external_id(seconds, &msg_id) }))
        }
        _ => Err(RpcError::unknown_op(op)),
    }
}
