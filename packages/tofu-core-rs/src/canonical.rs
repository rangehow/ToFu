//! Canonical request body from stored history: the `build_body` subset the
//! prototype ports (`packages/tofu-core-rs/src/engine`, `lib/llm_sanitize/`).
//!
//! Ported stages, in Python's order: API-field strip with same-role seam
//! hints, blank text-block normalization, tool-call wire-shape healing,
//! occurrence-local orphan repair, ghost-assistant drop, same-role merge,
//! empty user/tool placeholders and canonical key order. Stages the prototype
//! does not port refuse with [`Unsupported`] instead of guessing: gateway
//! blocked-term sanitizing, image projection/validation, Claude/Gemini
//! reasoning replay and tool-call ID respelling.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{json, Map, Value};

use crate::pyjson::{dumps_spaced, dumps_spaced_sorted, py_blank, py_prefix, truthy};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsupported(pub String);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unsupported by the prototype: {}", self.0)
    }
}

impl std::error::Error for Unsupported {}

/// Why a request produced no result: an input outside the port, or the
/// exception the Python oracle raises for it (class name and `str()`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Unsupported(String),
    Raised { class: String, message: String },
}

impl Error {
    pub fn raised(class: &str, message: impl Into<String>) -> Self {
        Self::Raised {
            class: class.to_owned(),
            message: message.into(),
        }
    }
}

impl From<Unsupported> for Error {
    fn from(value: Unsupported) -> Self {
        Self::Unsupported(value.0)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(what) => write!(f, "unsupported by the prototype: {what}"),
            Self::Raised { class, message } => write!(f, "{class}: {message}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

fn unsupported<T>(what: &str) -> Result<T> {
    Err(Unsupported(what.to_owned()).into())
}

const API_MESSAGE_FIELDS: [&str; 10] = [
    "role",
    "content",
    "name",
    "tool_calls",
    "tool_call_id",
    "reasoning_content",
    "thinking_signature",
    "reasoning_details",
    "cache_control",
    "_responses_reasoning_items",
];
const SEAM_SOURCE_FIELDS: [&str; 5] = [
    "_contextComposer",
    "_isMeta",
    "_isVuDirective",
    "_isObjectiveAnchor",
    "_replyDropped",
];
pub const SEAM_HINT: &str = "_tofuSameRoleSeam";
const SIDECARS: [&str; 3] = [
    "_responses_items",
    "_anthropic_content_blocks",
    "_reasoning_continuity",
];
const ASSISTANT_REPLAY_FIELDS: [&str; 7] = [
    "reasoning_content",
    "thinking_signature",
    "reasoning_details",
    "_responses_items",
    "_responses_reasoning_items",
    "_anthropic_content_blocks",
    "_reasoning_continuity",
];

/// Inputs of one canonical body (the `build_body` arguments a round uses).
pub struct BodySpec<'a> {
    pub model: &'a str,
    pub max_tokens: u64,
    pub temperature: Option<f64>,
    pub tools: Option<&'a [Value]>,
    /// The selected route's validated inference profile.
    pub inference_profile: Option<&'a Value>,
    /// `build_body`'s reasoning arguments as a JSON object:
    /// `thinking_enabled`, `thinking_depth`, `effort`, `preset` and `extra`.
    pub reasoning: Option<&'a Value>,
}

type Msg = Map<String, Value>;

fn content_has_images(content: Option<&Value>) -> bool {
    matches!(content, Some(Value::Array(blocks)) if blocks.iter().any(|block| {
        block.get("type").and_then(Value::as_str).is_some_and(|kind| kind == "image_url" || kind == "image")
    }))
}

fn strip_non_api_fields(
    messages: &[Value],
    verified_media: bool,
    allow_engine_reasoning: bool,
) -> Result<Vec<Msg>> {
    let mut cleaned = Vec::with_capacity(messages.len());
    for message in messages {
        let Some(source) = message.as_object() else {
            continue;
        };
        if content_has_images(source.get("content")) && !verified_media {
            return unsupported("image blocks (vision validation/projection)");
        }
        if !verified_media
            && source
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "video_inline"))
        {
            return unsupported("unverified video blocks");
        }
        if SIDECARS.iter().any(|key| truthy(source.get(*key)))
            || (!allow_engine_reasoning
                && (truthy(source.get("reasoning_content"))
                    || truthy(source.get("reasoning_details"))
                    || truthy(source.get("thinking_signature"))
                    || truthy(source.get("_responses_reasoning_items"))))
        {
            return unsupported("reasoning or native replay sidecars");
        }
        let seam = SEAM_SOURCE_FIELDS
            .iter()
            .any(|key| truthy(source.get(*key)));
        let mut clean: Msg = source
            .iter()
            .filter(|(key, _)| API_MESSAGE_FIELDS.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if seam {
            clean.insert(SEAM_HINT.to_owned(), Value::Bool(true));
        }
        cleaned.push(clean);
    }
    Ok(cleaned)
}

fn is_blank_text_block(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some("text")
        && match block.get("text") {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => py_blank(text),
            Some(other) => !truthy(Some(other)),
        }
}

fn is_plain_text_block(block: &Value) -> bool {
    match block.as_object() {
        Some(map) => {
            map.len() == 2
                && map.get("type").and_then(Value::as_str) == Some("text")
                && map.get("text").is_some_and(Value::is_string)
        }
        None => false,
    }
}

/// `lib.llm_sanitize.text_blocks.normalize_text_blocks` (no positions).
pub fn normalize_text_blocks(blocks: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(blocks.len());
    let mut pending: Vec<String> = Vec::new();
    let mut previous_plain = false;
    let fold_left = |out: &mut Vec<Value>, pending: &mut Vec<String>, previous_plain: bool| {
        if !pending.is_empty() && previous_plain {
            if let Some(Value::Object(last)) = out.last_mut() {
                let text = last.get("text").and_then(Value::as_str).unwrap_or("");
                let joined = format!("{text}{}", pending.concat());
                last.insert("text".to_owned(), Value::String(joined));
            }
        }
        pending.clear();
    };
    for block in blocks {
        if !is_plain_text_block(block) {
            fold_left(&mut out, &mut pending, previous_plain);
            previous_plain = false;
            if !is_blank_text_block(block) {
                out.push(block.clone());
            }
            continue;
        }
        let text = block["text"].as_str().unwrap_or("");
        if py_blank(text) {
            if !text.is_empty() {
                pending.push(text.to_owned());
            }
            continue;
        }
        let mut block = block.clone();
        if previous_plain {
            fold_left(&mut out, &mut pending, previous_plain);
        } else if !pending.is_empty() {
            let prefix = pending.concat();
            block["text"] = Value::String(format!("{prefix}{text}"));
            pending.clear();
        }
        out.push(block);
        previous_plain = true;
    }
    fold_left(&mut out, &mut pending, previous_plain);
    out
}

fn blank_tool_call_content(content: Option<&Value>) -> bool {
    match content {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => py_blank(text),
        Some(Value::Array(items)) => items.is_empty(),
        _ => false,
    }
}

/// Consuming variant of [`normalize_text_blocks`] avoiding per-block deep clones.
fn normalize_text_blocks_owned(blocks: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(blocks.len());
    let mut pending: Vec<String> = Vec::new();
    let mut previous_plain = false;
    let fold_left = |out: &mut Vec<Value>, pending: &mut Vec<String>, previous_plain: bool| {
        if !pending.is_empty() && previous_plain {
            if let Some(Value::Object(last)) = out.last_mut() {
                if let Some(Value::String(text)) = last.get_mut("text") {
                    for piece in pending.iter() {
                        text.push_str(piece);
                    }
                } else {
                    last.insert("text".to_owned(), Value::String(pending.concat()));
                }
            }
        }
        pending.clear();
    };
    for mut block in blocks {
        if !is_plain_text_block(&block) {
            fold_left(&mut out, &mut pending, previous_plain);
            previous_plain = false;
            if !is_blank_text_block(&block) {
                out.push(block);
            }
            continue;
        }
        let is_blank = block
            .get("text")
            .and_then(Value::as_str)
            .is_none_or(py_blank);
        if is_blank {
            if let Some(Value::String(text)) =
                block.as_object_mut().and_then(|map| map.get_mut("text"))
            {
                if !text.is_empty() {
                    pending.push(std::mem::take(text));
                }
            }
            continue;
        }
        if previous_plain {
            fold_left(&mut out, &mut pending, previous_plain);
        } else if !pending.is_empty() {
            let mut prefix = pending.concat();
            if let Some(Value::String(text)) =
                block.as_object_mut().and_then(|map| map.get_mut("text"))
            {
                prefix.push_str(text);
                *text = prefix;
            }
            pending.clear();
        }
        out.push(block);
        previous_plain = true;
    }
    fold_left(&mut out, &mut pending, previous_plain);
    out
}

fn strip_empty_text_blocks(messages: &mut [Msg]) {
    for message in messages.iter_mut() {
        if truthy(message.get("tool_calls"))
            && message.contains_key("content")
            && blank_tool_call_content(message.get("content"))
        {
            message.shift_remove("content");
            continue;
        }
        let needs_normalize = match message.get("content") {
            Some(Value::Array(content)) if !content.is_empty() => {
                content.iter().any(is_blank_text_block)
            }
            _ => false,
        };
        if !needs_normalize {
            continue;
        }
        let content = match message.get_mut("content") {
            Some(Value::Array(content)) => std::mem::take(content),
            _ => continue,
        };
        let orig_len = content.len();
        let kept = normalize_text_blocks_owned(content);
        if kept.len() == orig_len {
            if let Some(Value::Array(slot)) = message.get_mut("content") {
                *slot = kept;
            }
            continue;
        }
        if !kept.is_empty() {
            if let Some(Value::Array(slot)) = message.get_mut("content") {
                *slot = kept;
            }
        } else if truthy(message.get("tool_calls")) {
            message.shift_remove("content");
        } else {
            message.insert("content".to_owned(), Value::String(String::new()));
        }
    }
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn mint_tool_call_id(msg_index: usize, call_index: usize, call: &Msg) -> String {
    let without_id: Map<String, Value> = call
        .iter()
        .filter(|(key, _)| key.as_str() != "id")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let payload = dumps_spaced_sorted(&Value::Object(without_id));
    let digest = sha1_smol::Sha1::from(format!("{msg_index}:{call_index}:{payload}"))
        .digest()
        .to_string();
    format!("call_{}", &digest[..12])
}

fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => crate::pyjson::compact_string(other),
    }
}

/// `_fix_tool_call_wire_shape` (mutates `tool_calls` in-place without cloning).
fn fix_tool_call_wire_shape(messages: Vec<Msg>) -> Result<Vec<Msg>> {
    let mut out = Vec::with_capacity(messages.len());
    let mut unclaimed: Vec<(String, String)> = Vec::new();
    let mut claimed: HashSet<String> = HashSet::new();
    for (index, mut message) in messages.into_iter().enumerate() {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "assistant" && message.contains_key("tool_calls") {
            let calls = match message.get_mut("tool_calls") {
                Some(Value::Array(calls)) if !calls.is_empty() => std::mem::take(calls),
                _ => {
                    message.shift_remove("tool_calls");
                    unclaimed.clear();
                    out.push(message);
                    continue;
                }
            };
            let mut kept = Vec::with_capacity(calls.len());
            let mut kept_claims = Vec::with_capacity(calls.len());
            for (call_index, call) in calls.into_iter().enumerate() {
                let Value::Object(mut call) = call else {
                    continue;
                };
                if let Some(id) = call.get("id") {
                    if !id.is_null() && !id.is_string() {
                        let text = py_str(id);
                        call.insert("id".to_owned(), Value::String(text));
                    }
                }
                let original = match call.get("id") {
                    Some(Value::String(s)) if !s.is_empty() => s.clone(),
                    Some(value) if truthy(Some(value)) => py_str(value),
                    _ => String::new(),
                };
                let effective = if original.is_empty() || claimed.contains(&original) {
                    let base = mint_tool_call_id(index, call_index, &call);
                    let mut candidate = base.clone();
                    let mut occurrence = 1;
                    while claimed.contains(&candidate) {
                        occurrence += 1;
                        candidate = format!("{base}_{occurrence}");
                    }
                    call.insert("id".to_owned(), Value::String(candidate.clone()));
                    candidate
                } else {
                    original.clone()
                };
                claimed.insert(effective.clone());
                if call.get("type").and_then(Value::as_str) != Some("function") {
                    call.insert("type".to_owned(), json!("function"));
                }
                if !call.get("function").is_some_and(Value::is_object) {
                    call.insert("function".to_owned(), json!({}));
                }
                let function = call["function"].as_object_mut().expect("function object");
                match function.get("name") {
                    Some(Value::String(name)) if !py_blank(name) => {
                        if !valid_tool_name(name) {
                            let fixed: String = name
                                .chars()
                                .map(|c| {
                                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                                        c
                                    } else {
                                        '_'
                                    }
                                })
                                .collect();
                            let fixed = py_prefix(&fixed, 64).to_owned();
                            function.insert("name".to_owned(), Value::String(fixed));
                        }
                    }
                    _ => {
                        function.insert("name".to_owned(), json!("unnamed_tool_call"));
                    }
                }
                match function.get("arguments") {
                    Some(Value::String(_)) => {}
                    Some(value @ (Value::Object(_) | Value::Array(_))) => {
                        let text = dumps_spaced(value);
                        function.insert("arguments".to_owned(), Value::String(text));
                    }
                    _ => {
                        function.insert("arguments".to_owned(), json!("{}"));
                    }
                }
                kept.push(Value::Object(call));
                kept_claims.push((original, effective));
            }
            if kept.is_empty() {
                message.shift_remove("tool_calls");
                unclaimed.clear();
            } else {
                *message
                    .get_mut("tool_calls")
                    .expect("tool_calls slot retained") = Value::Array(kept);
                unclaimed = kept_claims;
            }
            out.push(message);
            continue;
        }
        if role == "tool" {
            let needs_stringify = message
                .get("tool_call_id")
                .is_some_and(|v| !v.is_null() && !v.is_string());
            if needs_stringify {
                let text = py_str(&message["tool_call_id"]);
                message.insert("tool_call_id".to_owned(), Value::String(text));
            }
            let id_empty = message
                .get("tool_call_id")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty);
            if id_empty {
                if unclaimed.is_empty() {
                    continue;
                }
                let (_, effective) = unclaimed.remove(0);
                message.insert("tool_call_id".to_owned(), Value::String(effective));
            } else {
                let id = message["tool_call_id"].as_str().expect("string id");
                let Some(position) = unclaimed
                    .iter()
                    .position(|(original, effective)| original == id || effective == id)
                else {
                    continue;
                };
                let (_, effective) = unclaimed.remove(position);
                if id != effective {
                    message.insert("tool_call_id".to_owned(), Value::String(effective));
                }
            }
            out.push(message);
            continue;
        }
        unclaimed.clear();
        out.push(message);
    }
    Ok(out)
}

fn survives_tool_call_strip(message: &Msg) -> bool {
    truthy(message.get("content"))
        || [
            "function_call",
            "reasoning_content",
            "reasoning_details",
            "thinking_signature",
            "_responses_items",
            "_responses_reasoning_items",
            "_anthropic_content_blocks",
        ]
        .iter()
        .any(|key| truthy(message.get(*key)))
}

fn str_field_cow<'a>(value: Option<&'a Value>) -> Cow<'a, str> {
    match value {
        Some(Value::String(s)) => Cow::Borrowed(s.trim()),
        Some(value) if truthy(Some(value)) => Cow::Owned(py_str(value).trim().to_owned()),
        _ => Cow::Borrowed(""),
    }
}

/// `_repair_adjacent_tool_runs` (moves messages and tool results in-place with zero cloning).
fn fix_orphaned_tool_calls(messages: Vec<Msg>) -> Vec<Msg> {
    let mut repaired = Vec::with_capacity(messages.len());
    let mut iter = messages.into_iter().peekable();
    while let Some(mut message) = iter.next() {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "tool" {
            continue;
        }
        let has_nonempty_calls = role == "assistant"
            && matches!(
                message.get("tool_calls"),
                Some(Value::Array(calls)) if !calls.is_empty()
            );
        if !has_nonempty_calls {
            if role == "assistant" && message.get("tool_calls").is_some_and(|v| truthy(Some(v))) {
                message.shift_remove("tool_calls");
                if survives_tool_call_strip(&message) {
                    repaired.push(message);
                }
            } else {
                repaired.push(message);
            }
            continue;
        }

        let mut tool_run = Vec::new();
        while iter
            .peek()
            .is_some_and(|next| next.get("role").and_then(Value::as_str) == Some("tool"))
        {
            tool_run.push(iter.next().expect("peeked tool message"));
        }

        let calls_len = message["tool_calls"].as_array().map_or(0, Vec::len);
        let mut positions_by_id: HashMap<String, VecDeque<usize>> =
            HashMap::with_capacity(calls_len);
        if let Some(Value::Array(calls)) = message.get("tool_calls") {
            for (call_position, call) in calls.iter().enumerate() {
                let id = str_field_cow(call.get("id"));
                if !id.is_empty() {
                    positions_by_id
                        .entry(id.into_owned())
                        .or_default()
                        .push_back(call_position);
                }
            }
        }
        let mut matched_calls = HashSet::with_capacity(calls_len);
        let mut matched_results = Vec::with_capacity(tool_run.len());
        for result in tool_run {
            let id = str_field_cow(result.get("tool_call_id"));
            if !id.is_empty() {
                if let Some(queue) = positions_by_id.get_mut(id.as_ref()) {
                    if let Some(call_position) = queue.pop_front() {
                        matched_calls.insert(call_position);
                        matched_results.push(result);
                    }
                }
            }
        }
        if matched_calls.is_empty() {
            message.shift_remove("tool_calls");
            if survives_tool_call_strip(&message) {
                repaired.push(message);
            }
        } else {
            if matched_calls.len() < calls_len {
                if let Some(Value::Array(calls)) = message.get_mut("tool_calls") {
                    let mut pos = 0usize;
                    calls.retain(|_| {
                        let keep = matched_calls.contains(&pos);
                        pos += 1;
                        keep
                    });
                }
            }
            repaired.push(message);
            repaired.extend(matched_results);
        }
    }
    repaired
}

fn drop_empty_assistant_messages(messages: Vec<Msg>) -> Vec<Msg> {
    let ghost = |message: &Msg| {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            return false;
        }
        if [
            "tool_calls",
            "function_call",
            "reasoning_content",
            "reasoning_details",
            "thinking_signature",
            "_responses_items",
            "_responses_reasoning_items",
            "_anthropic_content_blocks",
        ]
        .iter()
        .any(|key| truthy(message.get(*key)))
        {
            return false;
        }
        match message.get("content") {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => py_blank(text),
            Some(Value::Array(blocks)) => blocks.iter().all(|block| {
                block.get("type").and_then(Value::as_str) == Some("text")
                    && !block
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| !py_blank(text))
            }),
            _ => false,
        }
    };
    messages
        .into_iter()
        .filter(|message| !ghost(message))
        .collect()
}

fn without_hint(mut message: Msg) -> Msg {
    message.shift_remove(SEAM_HINT);
    message
}

fn take_content_or_empty(message: &mut Msg) -> Value {
    match message.shift_remove("content") {
        Some(value) if truthy(Some(&value)) => value,
        _ => Value::String(String::new()),
    }
}

fn as_blocks(content: Value) -> Vec<Value> {
    match content {
        Value::Array(blocks) => blocks,
        Value::String(text) if text.is_empty() => Vec::new(),
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        other => vec![other],
    }
}

/// `_merge_consecutive_same_role` (merge observability is not ported; moves in-place).
fn merge_consecutive_same_role(messages: Vec<Msg>) -> Vec<Msg> {
    let mut merged: Vec<Msg> = Vec::with_capacity(messages.len());
    for mut message in messages {
        let Some(previous) = merged.last_mut() else {
            merged.push(without_hint(message));
            continue;
        };
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        let previous_role = previous.get("role").and_then(Value::as_str).unwrap_or("");
        let has_replay = |m: &Msg| ASSISTANT_REPLAY_FIELDS.iter().any(|k| m.contains_key(*k));
        let mergeable = role == previous_role
            && (role == "user" || role == "assistant")
            && message.get("name") == previous.get("name")
            && !truthy(message.get("tool_calls"))
            && !truthy(previous.get("tool_calls"))
            && !(role == "assistant" && (has_replay(&message) || has_replay(previous)));
        if !mergeable {
            merged.push(without_hint(message));
            continue;
        }
        let left = take_content_or_empty(previous);
        let right = take_content_or_empty(&mut message);
        let combined = if left.is_array() || right.is_array() {
            let mut blocks = as_blocks(left);
            blocks.extend(as_blocks(right));
            Value::Array(blocks)
        } else {
            let mut left_str = match left {
                Value::String(s) => s,
                _ => String::new(),
            };
            let right_str = right.as_str().unwrap_or("");
            if !left_str.is_empty() && !right_str.is_empty() {
                left_str.push_str("\n\n");
            }
            left_str.push_str(right_str);
            Value::String(left_str)
        };
        previous.insert("content".to_owned(), combined);
    }
    merged
}

fn fix_empty_user_messages(messages: &mut [Msg]) {
    for message in messages.iter_mut() {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "tool" {
            continue;
        }
        let empty = match message.get("content") {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => py_blank(text),
            Some(Value::Array(blocks)) => {
                blocks.is_empty()
                    || blocks.iter().all(|block| {
                        block.is_object()
                            && block.get("type").and_then(Value::as_str) == Some("text")
                            && !block
                                .get("text")
                                .and_then(Value::as_str)
                                .is_some_and(|text| !py_blank(text))
                    })
            }
            _ => false,
        };
        if empty {
            let placeholder = if role == "tool" {
                "[empty tool result]"
            } else {
                "[empty message]"
            };
            message.insert("content".to_owned(), json!(placeholder));
        }
    }
}

fn is_canonical_key_order(map: &Msg, order: &[&str]) -> bool {
    let mut last_rank: Option<usize> = None;
    let mut in_rest = false;
    let mut last_rest: Option<&str> = None;
    for key in map.keys() {
        if let Some(pos) = order.iter().position(|&k| k == key.as_str()) {
            if in_rest || last_rank.is_some_and(|prev| pos <= prev) {
                return false;
            }
            last_rank = Some(pos);
        } else {
            in_rest = true;
            if last_rest.is_some_and(|prev| key.as_str() < prev) {
                return false;
            }
            last_rest = Some(key.as_str());
        }
    }
    true
}

fn reorder_owned(mut map: Msg, order: &[&str]) -> Msg {
    if is_canonical_key_order(&map, order) {
        return map;
    }
    let mut out = Msg::with_capacity(map.len());
    for &key in order {
        if let Some((k, v)) = map.shift_remove_entry(key) {
            out.insert(k, v);
        }
    }
    if !map.is_empty() {
        let mut rest: Vec<(String, Value)> = map.into_iter().collect();
        rest.sort_by(|a, b| a.0.cmp(&b.0));
        for (k, v) in rest {
            out.insert(k, v);
        }
    }
    out
}

const MESSAGE_ORDER: [&str; 9] = [
    "role",
    "content",
    "reasoning_content",
    "thinking_signature",
    "reasoning_details",
    "tool_calls",
    "tool_call_id",
    "name",
    "extra_content",
];

fn canonicalize(message: Msg) -> Msg {
    let mut out = reorder_owned(message, &MESSAGE_ORDER);
    if let Some(Value::Array(calls)) = out.get_mut("tool_calls") {
        for call in calls.iter_mut() {
            if let Value::Object(call_map) = call {
                let mut reordered = reorder_owned(
                    std::mem::take(call_map),
                    &["id", "type", "function", "extra_content"],
                );
                if let Some(Value::Object(function)) = reordered.get_mut("function") {
                    *function = reorder_owned(std::mem::take(function), &["name", "arguments"]);
                }
                *call_map = reordered;
            }
        }
    }
    out
}

/// `_strip_trailing_assistant_for_claude`.
fn strip_trailing_assistant_for_claude(mut messages: Vec<Msg>) -> Vec<Msg> {
    while messages
        .last()
        .is_some_and(|last| last.get("role").and_then(Value::as_str) == Some("assistant"))
    {
        let last = messages.last().expect("checked above");
        let text = match last.get("content") {
            Some(Value::Array(parts)) => parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                .map(|part| part.get("text").and_then(Value::as_str).unwrap_or(""))
                .collect::<String>(),
            Some(Value::String(text)) => text.clone(),
            _ => String::new(),
        };
        if truthy(last.get("tool_calls")) || py_blank(&text) {
            messages.pop();
            continue;
        }
        let index = messages.len() - 1;
        let mut converted = Msg::new();
        converted.insert("role".to_owned(), json!("user"));
        converted.insert(
            "content".to_owned(),
            Value::String(format!("[Your previous response for context]:\n{text}")),
        );
        messages[index] = converted;
        break;
    }
    messages
}

/// Gemini's documented sentinel for tool calls minted by another model.
const GEMINI_SKIP_SIGNATURE: &str = "skip_thought_signature_validator";

/// `_inject_gemini_thought_signatures`: the first call of every assistant
/// tool step carries a thought signature.
fn inject_gemini_thought_signatures(messages: &mut [Msg], model: &str) {
    if !crate::family::is_gemini(model) {
        return;
    }
    for message in messages.iter_mut() {
        if message.get("role").and_then(Value::as_str) != Some("assistant")
            || !truthy(message.get("tool_calls"))
        {
            continue;
        }
        let Some(Value::Array(calls)) = message.get_mut("tool_calls") else {
            continue;
        };
        let Some(Value::Object(first)) = calls.first_mut() else {
            continue;
        };
        let signed = first
            .get("extra_content")
            .and_then(|extra| extra.get("google"))
            .and_then(|google| google.get("thought_signature"))
            .is_some_and(|signature| truthy(Some(signature)));
        if signed {
            continue;
        }
        let mut extra = match first.get("extra_content") {
            Some(Value::Object(extra)) => extra.clone(),
            _ => Msg::new(),
        };
        let mut google = match extra.get("google") {
            Some(Value::Object(google)) => google.clone(),
            _ => Msg::new(),
        };
        google.insert("thought_signature".to_owned(), json!(GEMINI_SKIP_SIGNATURE));
        extra.insert("google".to_owned(), Value::Object(google));
        first.insert("extra_content".to_owned(), Value::Object(extra));
    }
}

/// Provider declarations omit harness-only catalog metadata.
///
/// `decoded_result_schema` documents local decoding/program results; the
/// provider never consumes it. Python strips it in `build_body`, so the port
/// must produce the same bytes.
fn provider_tool_definitions(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| match tool.as_object() {
            Some(map) if map.contains_key("decoded_result_schema") => {
                let mut copy = map.clone();
                copy.remove("decoded_result_schema");
                Value::Object(copy)
            }
            _ => tool.clone(),
        })
        .collect()
}

/// The canonical OpenAI-shaped body `build_body` returns for `messages`.
pub fn build_body(messages: &[Value], spec: &BodySpec<'_>) -> Result<Msg> {
    build_body_inner(messages, spec, false, false)
}

pub(crate) fn build_body_for_engine(
    messages: &[Value],
    spec: &BodySpec<'_>,
    verified_media: bool,
) -> Result<Msg> {
    build_body_inner(messages, spec, verified_media, true)
}

fn open_fence_marker(line: &str) -> Option<(char, usize, &str)> {
    let trimmed = line
        .strip_prefix("   ")
        .or_else(|| line.strip_prefix("  "))
        .or_else(|| line.strip_prefix(' '))
        .unwrap_or(line);
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    let info = trimmed[count..].trim_end_matches(['\r', '\n']);
    if first == '`' && info.contains('`') {
        return None;
    }
    Some((first, count, info.trim()))
}

fn is_closing_fence(line: &str, ch: char, min_len: usize) -> bool {
    let trimmed = line
        .strip_prefix("   ")
        .or_else(|| line.strip_prefix("  "))
        .or_else(|| line.strip_prefix(' '))
        .unwrap_or(line);
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    if count < min_len {
        return false;
    }
    trimmed[count..].trim().is_empty()
}

fn summarize_rich_ui_stub(raw_json: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(raw_json.trim()).ok()?;
    let obj = parsed.as_object()?;
    if obj.get("version").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let blocks = obj.get("blocks").and_then(Value::as_array)?;
    if blocks.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        let Some(bobj) = block.as_object() else {
            continue;
        };
        let kind = bobj.get("type").and_then(Value::as_str).unwrap_or("block");
        let label = bobj
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| bobj.get("id").and_then(Value::as_str));
        let count_hint = match kind {
            "image_gallery" => bobj
                .get("images")
                .and_then(Value::as_array)
                .map(|a| format!(" ({} images)", a.len())),
            "citations" => bobj
                .get("sources")
                .and_then(Value::as_array)
                .map(|a| format!(" ({} sources)", a.len())),
            "table" => bobj
                .get("rows")
                .and_then(Value::as_array)
                .map(|a| format!(" ({} rows)", a.len())),
            _ => None,
        }
        .unwrap_or_default();
        if let Some(lbl) = label {
            parts.push(format!("{kind}:{lbl}{count_hint}"));
        } else {
            parts.push(format!("{kind}{count_hint}"));
        }
    }
    Some(format!(
        "[Rendered interactive UI: \"{title}\" (blocks: {})]",
        parts.join(", ")
    ))
}

/// Deterministically fold closed ` ```tofu-ui ` rich-response JSON blocks in
/// historical assistant turns into a compact one-line semantic stub before
/// replaying history to the model. Durable Turn projections remain untouched.
pub fn fold_rich_ui_blocks_for_replay(text: &str) -> Cow<'_, str> {
    if !text.contains("tofu-ui") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut in_outer_fence: Option<(char, usize)> = None;
    let mut in_rich_fence: Option<(char, usize, String, String)> = None;

    for chunk in text.split_inclusive('\n') {
        if let Some((ch, min_len, ref mut opening, ref mut payload)) = in_rich_fence {
            if is_closing_fence(chunk, ch, min_len) {
                if let Some(stub) = summarize_rich_ui_stub(payload) {
                    out.push_str(&stub);
                    if chunk.ends_with('\n') {
                        out.push('\n');
                    }
                    changed = true;
                } else {
                    out.push_str(opening);
                    out.push_str(payload);
                    out.push_str(chunk);
                }
                in_rich_fence = None;
            } else {
                payload.push_str(chunk);
            }
            continue;
        }
        if let Some((ch, min_len)) = in_outer_fence {
            out.push_str(chunk);
            if is_closing_fence(chunk, ch, min_len) {
                in_outer_fence = None;
            }
            continue;
        }
        if let Some((ch, count, info)) = open_fence_marker(chunk) {
            if info == "tofu-ui" {
                in_rich_fence = Some((ch, count, chunk.to_owned(), String::new()));
                continue;
            }
            in_outer_fence = Some((ch, count));
        }
        out.push_str(chunk);
    }
    if let Some((_, _, opening, payload)) = in_rich_fence {
        out.push_str(&opening);
        out.push_str(&payload);
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

fn fold_assistant_rich_ui_for_replay(messages: &mut [Msg]) {
    for message in messages.iter_mut() {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        match message.get_mut("content") {
            Some(Value::String(s)) => {
                if let Cow::Owned(folded) = fold_rich_ui_blocks_for_replay(s) {
                    *s = folded;
                }
            }
            Some(Value::Array(blocks)) => {
                for block in blocks.iter_mut() {
                    if block.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(Value::String(s)) = block.get_mut("text") {
                            if let Cow::Owned(folded) = fold_rich_ui_blocks_for_replay(s) {
                                *s = folded;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn build_body_inner(
    messages: &[Value],
    spec: &BodySpec<'_>,
    verified_media: bool,
    allow_engine_reasoning: bool,
) -> Result<Msg> {
    if messages.is_empty() {
        return unsupported("empty message list");
    }
    if !spec.model.is_ascii() {
        return unsupported("non-ASCII model id (name-based model knowledge)");
    }
    crate::route::check_profile(spec.inference_profile)?;
    let mut clean = strip_non_api_fields(messages, verified_media, allow_engine_reasoning)?;
    fold_assistant_rich_ui_for_replay(&mut clean);
    strip_empty_text_blocks(&mut clean);
    let clean = fix_tool_call_wire_shape(clean)?;
    let clean = fix_orphaned_tool_calls(clean);
    let clean = drop_empty_assistant_messages(clean);
    let mut clean = merge_consecutive_same_role(clean);
    fix_empty_user_messages(&mut clean);
    inject_gemini_thought_signatures(&mut clean, spec.model);
    let mut body = Msg::new();
    body.insert("model".to_owned(), json!(spec.model));
    body.insert("messages".to_owned(), Value::Null);
    body.insert("max_tokens".to_owned(), json!(spec.max_tokens));
    body.insert("stream".to_owned(), json!(true));
    if let Some(tools) = spec.tools.filter(|tools| !tools.is_empty()) {
        body.insert(
            "tools".to_owned(),
            Value::Array(provider_tool_definitions(tools)),
        );
    }
    // `extra` keys land in the body before compilation, which clears every
    // ported one (wire spellings and sampling) again.
    let temperature = spec.temperature.map_or(Value::Null, |t| json!(t));
    let intent =
        crate::reasoning::capture_intent(spec.reasoning.unwrap_or(&json!({})), &temperature)?;
    crate::reasoning::compile(&mut body, spec.model, spec.inference_profile, &intent)?;
    if crate::route::is_claude(spec.model) {
        clean = strip_trailing_assistant_for_claude(clean);
    }
    let messages: Vec<Value> = clean
        .into_iter()
        .map(|message| Value::Object(canonicalize(message)))
        .collect();
    body.insert("messages".to_owned(), Value::Array(messages));
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> BodySpec<'static> {
        BodySpec {
            model: "m",
            max_tokens: 10,
            temperature: Some(1.0),
            tools: None,
            inference_profile: None,
            reasoning: None,
        }
    }

    #[test]
    fn consecutive_users_merge_and_hints_never_reach_the_body() {
        let messages = vec![
            json!({"role": "user", "content": "a"}),
            json!({"role": "user", "content": "b", "_isMeta": true}),
        ];
        let body = build_body(&messages, &spec()).unwrap();
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": "a\n\nb"}])
        );
    }

    #[test]
    fn orphaned_results_and_unanswered_calls_are_removed() {
        let messages = vec![
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": "x", "tool_calls": [
                {"id": "a", "type": "function", "function": {"name": "t", "arguments": "{}"}},
                {"id": "b", "type": "function", "function": {"name": "t", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "a", "content": "ok"}),
            json!({"role": "tool", "tool_call_id": "zzz", "content": "lost"}),
        ];
        let body = build_body(&messages, &spec()).unwrap();
        let wire = &body["messages"];
        assert_eq!(wire.as_array().unwrap().len(), 3);
        assert_eq!(wire[1]["tool_calls"].as_array().unwrap().len(), 1);
        assert_eq!(wire[2]["tool_call_id"], "a");
    }

    #[test]
    fn blank_text_folds_into_its_plain_neighbour() {
        let blocks = vec![
            json!({"type": "text", "text": "a"}),
            json!({"type": "text", "text": "  "}),
            json!({"type": "text", "text": "b"}),
        ];
        assert_eq!(
            normalize_text_blocks(&blocks),
            vec![
                json!({"type": "text", "text": "a  "}),
                json!({"type": "text", "text": "b"})
            ]
        );
    }

    #[test]
    fn unported_inputs_refuse() {
        let messages = vec![
            json!({"role": "user", "content": [{"type": "image_url", "image_url": {"url": "x"}}]}),
        ];
        let err = build_body(&messages, &spec()).unwrap_err();
        match err {
            Error::Unsupported(reason) => assert!(
                reason.contains("image") || reason.contains("media"),
                "expected media/image refusal reason, got: {reason}"
            ),
            other => panic!("expected Error::Unsupported for unverified image_url, got: {other:?}"),
        }
    }

    #[test]
    fn folds_historical_assistant_tofu_ui_blocks_without_mutating_user_or_code_fences() {
        let rich = json!({
            "version": 1,
            "title": "Latency Comparison",
            "blocks": [
                {"type": "data_chart", "id": "lat", "title": "P95 Latency", "kind": "bar", "series": []},
                {"type": "image_gallery", "id": "gal", "title": "Frames", "images": [{"id": "a1", "alt": "A"}, {"id": "a2", "alt": "B"}]}
            ]
        });
        let assistant_text = format!(
            "Summary [S1].\n\n```tofu-ui\n{rich}\n```\n\n````markdown\n```tofu-ui\n{rich}\n```\n````\nDone."
        );
        let user_text = format!("Keep user literal:\n```tofu-ui\n{rich}\n```");
        let messages = vec![
            json!({"role": "user", "content": user_text}),
            json!({"role": "assistant", "content": assistant_text}),
            json!({"role": "user", "content": "follow up"}),
        ];
        let body = build_body_for_engine(&messages, &spec(), false).unwrap();
        let wire = body["messages"].as_array().unwrap();
        assert!(wire[0]["content"].as_str().unwrap().contains("```tofu-ui"));
        let replayed = wire[1]["content"].as_str().unwrap();
        assert!(replayed.contains("Summary [S1]."));
        assert!(replayed.contains(
            "[Rendered interactive UI: \"Latency Comparison\" (blocks: data_chart:P95 Latency, image_gallery:Frames (2 images))]"
        ));
        // Nested example inside a 4-backtick markdown fence remains untouched.
        assert!(replayed.contains("````markdown\n```tofu-ui\n"));
        assert!(replayed.ends_with("Done."));
    }

    #[test]
    fn invalid_or_unclosed_tofu_ui_block_stays_verbatim() {
        let unclosed = "Intro\n```tofu-ui\n{\"version\":1";
        assert_eq!(fold_rich_ui_blocks_for_replay(unclosed), unclosed);
        let invalid = "Intro\n```tofu-ui\n{\"version\":99}\n```\nTail";
        assert_eq!(fold_rich_ui_blocks_for_replay(invalid), invalid);
    }
}
