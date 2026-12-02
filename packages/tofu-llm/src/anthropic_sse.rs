//! Stateful Anthropic SSE event translator (`lib/llm/anthropic_outbound/_sse.py`).

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::anthropic_inbound::{
    convert_anthropic_usage, format_python_json, is_replay_state_block, map_stop_reason,
    model_refusal_details, replayable_content_blocks, MAX_TOOL_NAME_CHARS, MAX_TOOL_USE_ID_CHARS,
};

pub const MAX_CONTENT_BLOCK_INDEX: usize = 4095;

pub struct AnthropicSseTranslator {
    pub model: String,
    pub tool_name_reverse: HashMap<String, String>,
    block_types: HashMap<usize, String>,
    anthropic_blocks: BTreeMap<usize, Value>,
    anthropic_input_json: BTreeMap<usize, String>,
    usage_raw: Map<String, Value>,
    block_start_identity: BTreeMap<usize, Value>,
    block_stopped: HashSet<usize>,
    initial_complete_input: HashSet<usize>,
    replayed_tool_starts: usize,
    pub model_refusal: Option<Value>,
}

impl AnthropicSseTranslator {
    pub fn new(model: String) -> Self {
        Self {
            model,
            tool_name_reverse: HashMap::new(),
            block_types: HashMap::new(),
            anthropic_blocks: BTreeMap::new(),
            anthropic_input_json: BTreeMap::new(),
            usage_raw: Map::new(),
            block_start_identity: BTreeMap::new(),
            block_stopped: HashSet::new(),
            initial_complete_input: HashSet::new(),
            replayed_tool_starts: 0,
            model_refusal: None,
        }
    }

    pub fn set_tool_name_reverse(&mut self, map: HashMap<String, String>) {
        self.tool_name_reverse = map;
    }

    pub fn tool_call_evidence(&self, call_ids: &HashSet<String>) -> Value {
        let matched: Vec<usize> = self
            .block_start_identity
            .iter()
            .filter_map(|(&index, block)| {
                let obj = block.as_object()?;
                if obj.get("type").and_then(Value::as_str) == Some("tool_use")
                    && obj
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| call_ids.contains(id))
                {
                    Some(index)
                } else {
                    None
                }
            })
            .collect();
        let sample: Vec<usize> = if matched.len() > 6 {
            let mut s = matched[..3].to_vec();
            s.extend_from_slice(&matched[matched.len() - 3..]);
            s
        } else {
            matched.clone()
        };
        json!({
            "wireProtocol": "anthropic",
            "wireMatchedPositions": matched.len(),
            "wirePositionSample": sample,
            "wireReplayedToolStarts": self.replayed_tool_starts,
        })
    }

    pub fn anthropic_content_blocks(&self) -> Vec<Value> {
        let blocks: Vec<Value> = self.anthropic_blocks.values().cloned().collect();
        if !blocks.iter().any(is_replay_state_block) {
            return Vec::new();
        }
        replayable_content_blocks(&blocks)
    }

    fn protocol_error(message: &str) -> Vec<Value> {
        vec![json!({
            "error": {
                "message": format!("invalid Anthropic stream: {message}"),
                "type": "server_error",
                "http_code": "500",
            }
        })]
    }

    fn block_index(event: &Map<String, Value>) -> Option<usize> {
        let val = event.get("index")?;
        if val.is_boolean() {
            return None;
        }
        let idx = val.as_i64()?;
        if idx >= 0 && (idx as usize) <= MAX_CONTENT_BLOCK_INDEX {
            Some(idx as usize)
        } else {
            None
        }
    }

    fn values_equal(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Null, Value::Null) => true,
            (Value::Bool(x), Value::Bool(y)) => x == y,
            (Value::Number(x), Value::Number(y)) => {
                x == y || (x.as_f64().is_some() && x.as_f64() == y.as_f64())
            }
            (Value::String(x), Value::String(y)) => x == y,
            (Value::Array(x), Value::Array(y)) => {
                x.len() == y.len()
                    && x.iter()
                        .zip(y.iter())
                        .all(|(i, j)| Self::values_equal(i, j))
            }
            (Value::Object(x), Value::Object(y)) => {
                x.len() == y.len()
                    && x.iter()
                        .all(|(k, vx)| y.get(k).is_some_and(|vy| Self::values_equal(vx, vy)))
            }
            _ => false,
        }
    }

    fn capture_delta(&mut self, idx: usize, delta: &Map<String, Value>) {
        let Some(block) = self
            .anthropic_blocks
            .get_mut(&idx)
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        let dtype = delta.get("type").and_then(Value::as_str).unwrap_or("");
        match dtype {
            "text_delta" => {
                let prev = block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let add = delta.get("text").and_then(Value::as_str).unwrap_or("");
                block.insert("text".into(), Value::String(format!("{prev}{add}")));
            }
            "thinking_delta" => {
                let prev = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let add = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                block.insert("thinking".into(), Value::String(format!("{prev}{add}")));
            }
            "signature_delta" => {
                let prev = block
                    .get("signature")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let add = delta.get("signature").and_then(Value::as_str).unwrap_or("");
                block.insert("signature".into(), Value::String(format!("{prev}{add}")));
            }
            "compaction_delta" => {
                block.insert(
                    "content".into(),
                    delta.get("content").cloned().unwrap_or(Value::Null),
                );
            }
            "input_json_delta" => {
                let partial = delta
                    .get("partial_json")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let entry = self.anthropic_input_json.entry(idx).or_default();
                entry.push_str(partial);
                let parsed: Result<Value, _> = if entry.is_empty() {
                    Ok(Value::Object(Map::new()))
                } else {
                    serde_json::from_str(entry)
                };
                if let Ok(val) = parsed {
                    block.insert("input".into(), val);
                }
            }
            _ => {}
        }
    }

    pub fn translate(&mut self, data_str: &str) -> Vec<Value> {
        let Ok(ev_val) = serde_json::from_str::<Value>(data_str) else {
            return Vec::new();
        };
        let Some(ev) = ev_val.as_object() else {
            return Self::protocol_error("event must be an object");
        };
        let etype = match ev.get("type") {
            None => "",
            Some(Value::String(s)) => s.as_str(),
            _ => return Self::protocol_error("event.type must be text"),
        };

        if etype == "message_start" {
            let Some(message) = ev.get("message").and_then(Value::as_object) else {
                return Self::protocol_error("message_start.message must be an object");
            };
            let usage_opt = message.get("usage");
            let usage_map = match usage_opt {
                None | Some(Value::Null) => None,
                Some(Value::Object(m)) => Some(m),
                _ => return Self::protocol_error("message_start usage must be an object or null"),
            };
            if let Some(u) = usage_map {
                if !u.is_empty() {
                    self.usage_raw = u.clone();
                    let converted =
                        convert_anthropic_usage(Some(&Value::Object(self.usage_raw.clone())));
                    return vec![json!({
                        "choices": [{"delta": {}}],
                        "usage": Value::Object(converted),
                    })];
                }
            }
            return Vec::new();
        }

        if etype == "content_block_start" {
            let Some(idx) = Self::block_index(ev) else {
                return Self::protocol_error("content_block_start index must be a bounded integer");
            };
            let Some(block) = ev.get("content_block").and_then(Value::as_object) else {
                return Self::protocol_error("content_block_start content_block must be an object");
            };
            let Some(btype) = block.get("type").and_then(Value::as_str) else {
                return Self::protocol_error(
                    "content_block_start block type must be non-empty text",
                );
            };
            if btype.is_empty() {
                return Self::protocol_error(
                    "content_block_start block type must be non-empty text",
                );
            }
            if self.block_types.contains_key(&idx) && !self.block_start_identity.contains_key(&idx)
            {
                return Self::protocol_error(
                    "content_block_start arrived after a standalone delta",
                );
            }
            let mut normalized_block = block.clone();
            let mut initial_delta = Map::new();
            let mut initial_input_json = String::new();

            if btype == "text" {
                let initial_text = match block.get("text") {
                    None | Some(Value::Null) => "",
                    Some(Value::String(s)) => s.as_str(),
                    _ => {
                        return Self::protocol_error(
                            "text block initial text must be text or null",
                        );
                    }
                };
                normalized_block.insert("text".into(), Value::String(initial_text.to_owned()));
                if !initial_text.is_empty() {
                    initial_delta.insert("content".into(), Value::String(initial_text.to_owned()));
                }
            } else if btype == "thinking" {
                let initial_thinking = match block.get("thinking") {
                    None | Some(Value::Null) => "",
                    Some(Value::String(s)) => s.as_str(),
                    _ => {
                        return Self::protocol_error(
                            "thinking block initial thinking must be text or null",
                        );
                    }
                };
                let initial_signature = match block.get("signature") {
                    None | Some(Value::Null) => "",
                    Some(Value::String(s)) => s.as_str(),
                    _ => {
                        return Self::protocol_error(
                            "thinking block initial signature must be text or null",
                        );
                    }
                };
                normalized_block.insert(
                    "thinking".into(),
                    Value::String(initial_thinking.to_owned()),
                );
                if block.contains_key("signature") {
                    normalized_block.insert(
                        "signature".into(),
                        Value::String(initial_signature.to_owned()),
                    );
                }
                if !initial_thinking.is_empty() {
                    initial_delta.insert(
                        "reasoning_content".into(),
                        Value::String(initial_thinking.to_owned()),
                    );
                }
                if !initial_signature.is_empty() {
                    initial_delta.insert(
                        "thinking_signature".into(),
                        Value::String(initial_signature.to_owned()),
                    );
                }
            } else if btype == "tool_use" || btype == "server_tool_use" {
                let initial_input = match block.get("input") {
                    None | Some(Value::Null) => Map::new(),
                    Some(Value::Object(m)) => m.clone(),
                    _ => {
                        return Self::protocol_error(&format!(
                            "{btype} initial input must be an object or null"
                        ));
                    }
                };
                let non_empty = !initial_input.is_empty();
                let inp_val = Value::Object(initial_input);
                if non_empty {
                    initial_input_json = format_python_json(&inp_val);
                }
                normalized_block.insert("input".into(), inp_val);
            } else if btype == "compaction" {
                if let Some(ic) = block.get("content") {
                    if !ic.is_null() && !ic.is_string() {
                        return Self::protocol_error(
                            "compaction initial content must be text or null",
                        );
                    }
                }
            }

            let identity = Value::Object(normalized_block.clone());
            if let Some(prior) = self.block_start_identity.get(&idx) {
                if !Self::values_equal(prior, &identity) {
                    return Self::protocol_error(
                        "content block index was reused with a different identity",
                    );
                }
                if btype == "tool_use" {
                    self.replayed_tool_starts += 1;
                }
                return Vec::new();
            }
            self.block_start_identity.insert(idx, identity);
            self.block_types.insert(idx, btype.to_owned());
            self.anthropic_blocks
                .insert(idx, Value::Object(normalized_block));
            if (btype == "tool_use" || btype == "server_tool_use") && !initial_input_json.is_empty()
            {
                self.anthropic_input_json
                    .insert(idx, initial_input_json.clone());
                self.initial_complete_input.insert(idx);
            }
            if btype == "tool_use" {
                let raw_name = match block.get("name") {
                    None => "",
                    Some(Value::String(s)) => s.as_str(),
                    _ => return Self::protocol_error("tool_use name must be text"),
                };
                if raw_name.is_empty() || raw_name.chars().count() > MAX_TOOL_NAME_CHARS {
                    return Self::protocol_error("tool_use name must be bounded non-empty text");
                }
                let raw_id = match block.get("id") {
                    None => "",
                    Some(Value::String(s)) => s.as_str(),
                    _ => return Self::protocol_error("tool_use id must be text"),
                };
                if raw_id.is_empty() || raw_id.chars().count() > MAX_TOOL_USE_ID_CHARS {
                    return Self::protocol_error("tool_use id must be bounded non-empty text");
                }
                let name = self
                    .tool_name_reverse
                    .get(raw_name)
                    .map(String::as_str)
                    .unwrap_or(raw_name);
                return vec![json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": idx,
                                "id": raw_id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": initial_input_json,
                                },
                            }]
                        }
                    }]
                })];
            }
            if !initial_delta.is_empty() {
                return vec![json!({"choices": [{"delta": Value::Object(initial_delta)}]})];
            }
            return Vec::new();
        }

        if etype == "content_block_delta" {
            let Some(idx) = Self::block_index(ev) else {
                return Self::protocol_error("content_block_delta index must be a bounded integer");
            };
            if self.block_stopped.contains(&idx) {
                return Self::protocol_error("content_block_delta arrived after its block stop");
            }
            let Some(delta_orig) = ev.get("delta").and_then(Value::as_object) else {
                return Self::protocol_error("content_block_delta delta must be an object");
            };
            let Some(dtype) = delta_orig.get("type").and_then(Value::as_str) else {
                return Self::protocol_error("content_block_delta type must be non-empty text");
            };
            if dtype.is_empty() {
                return Self::protocol_error("content_block_delta type must be non-empty text");
            }
            if let std::collections::hash_map::Entry::Vacant(e) = self.block_types.entry(idx) {
                let inferred = match dtype {
                    "text_delta" => Some("text"),
                    "thinking_delta" | "signature_delta" => Some("thinking"),
                    _ => None,
                };
                let Some(inf) = inferred else {
                    return Self::protocol_error(
                        "content_block_delta arrived before its block start",
                    );
                };
                e.insert(inf.to_owned());
                self.anthropic_blocks.insert(idx, json!({"type": inf}));
            }
            let mut delta = delta_orig.clone();
            let text_field = match dtype {
                "text_delta" => Some("text"),
                "thinking_delta" => Some("thinking"),
                "signature_delta" => Some("signature"),
                "compaction_delta" => Some("content"),
                "input_json_delta" => Some("partial_json"),
                _ => None,
            };
            if let Some(tf) = text_field {
                match delta.get(tf) {
                    None => {}
                    Some(Value::Null) => {
                        delta.insert(tf.to_owned(), Value::String(String::new()));
                    }
                    Some(Value::String(_)) => {}
                    _ => {
                        return Self::protocol_error(&format!("{dtype}.{tf} must be text or null"));
                    }
                }
            }
            let block_type = self.block_types.get(&idx).map(String::as_str).unwrap_or("");
            let valid_type = match dtype {
                "text_delta" => block_type == "text",
                "thinking_delta" | "signature_delta" => block_type == "thinking",
                "compaction_delta" => block_type == "compaction",
                "input_json_delta" => matches!(block_type, "tool_use" | "server_tool_use"),
                _ => true,
            };
            if !valid_type {
                return Self::protocol_error(&format!(
                    "{dtype} is invalid for '{block_type}' block {idx}"
                ));
            }
            if dtype == "input_json_delta" && self.initial_complete_input.contains(&idx) {
                return Self::protocol_error(
                    "input_json_delta followed an already-complete initial input",
                );
            }
            self.capture_delta(idx, &delta);
            return match dtype {
                "text_delta" => vec![json!({
                    "choices": [{"delta": {"content": delta.get("text").and_then(Value::as_str).unwrap_or("")}}]
                })],
                "thinking_delta" => vec![json!({
                    "choices": [{"delta": {"reasoning_content": delta.get("thinking").and_then(Value::as_str).unwrap_or("")}}]
                })],
                "signature_delta" => vec![json!({
                    "choices": [{"delta": {"thinking_signature": delta.get("signature").and_then(Value::as_str).unwrap_or("")}}]
                })],
                "input_json_delta" => {
                    if self.block_types.get(&idx).map(String::as_str) != Some("tool_use") {
                        return Vec::new();
                    }
                    vec![json!({
                        "choices": [{"delta": {"tool_calls": [{
                            "index": idx,
                            "function": {"arguments": delta.get("partial_json").and_then(Value::as_str).unwrap_or("")},
                        }]}}]
                    })]
                }
                _ => Vec::new(),
            };
        }

        if etype == "content_block_stop" {
            let Some(idx) = Self::block_index(ev) else {
                return Self::protocol_error("content_block_stop index must be a bounded integer");
            };
            if !self.block_types.contains_key(&idx) {
                return Self::protocol_error("content_block_stop arrived before its block start");
            }
            if self.block_stopped.contains(&idx) {
                return Vec::new();
            }
            if matches!(
                self.block_types.get(&idx).map(String::as_str),
                Some("tool_use" | "server_tool_use")
            ) {
                if let Some(raw_input) = self.anthropic_input_json.get(&idx) {
                    if !raw_input.is_empty() {
                        let Ok(parsed) = serde_json::from_str::<Value>(raw_input) else {
                            return Self::protocol_error(
                                "tool input JSON was incomplete at block stop",
                            );
                        };
                        if !parsed.is_object() {
                            return Self::protocol_error(
                                "tool input JSON must decode to an object",
                            );
                        }
                        if let Some(b) = self
                            .anthropic_blocks
                            .get_mut(&idx)
                            .and_then(Value::as_object_mut)
                        {
                            b.insert("input".into(), parsed);
                        }
                    }
                }
            }
            self.block_stopped.insert(idx);
            return Vec::new();
        }

        if etype == "message_delta" {
            let Some(delta) = ev.get("delta").and_then(Value::as_object) else {
                return Self::protocol_error("message_delta delta must be an object");
            };
            let mut choice0 = json!({"delta": {}});
            let stop = delta.get("stop_reason");
            if let Some(s) = stop {
                if !s.is_null() && !s.is_string() {
                    return Self::protocol_error("message_delta stop_reason must be text or null");
                }
                if let Some(sr) = s.as_str() {
                    if !sr.is_empty() {
                        if let Some(fr) = map_stop_reason(Some(s)) {
                            choice0
                                .as_object_mut()
                                .unwrap()
                                .insert("finish_reason".into(), Value::String(fr));
                        }
                        if let Some(refusal) =
                            model_refusal_details(Some(s), delta.get("stop_details"))
                        {
                            self.model_refusal = Some(refusal);
                        }
                    }
                }
            }
            let raw_usage = ev.get("usage");
            if let Some(u) = raw_usage {
                if !u.is_null() && !u.is_object() {
                    return Self::protocol_error("message_delta usage must be an object or null");
                }
            }
            let mut chunk = Map::new();
            chunk.insert("choices".into(), Value::Array(vec![choice0]));
            if let Some(u) = raw_usage.and_then(Value::as_object) {
                if !u.is_empty() {
                    for (k, v) in u {
                        if v.is_null() {
                            continue;
                        }
                        if k == "output_tokens" {
                            self.usage_raw.insert(k.clone(), v.clone());
                        } else {
                            let prev_i = self.usage_raw.get(k).and_then(|pv| {
                                pv.as_i64()
                                    .or_else(|| pv.as_str().and_then(|s| s.parse().ok()))
                            });
                            let next_i = v
                                .as_i64()
                                .or_else(|| v.as_str().and_then(|s| s.parse().ok()));
                            match (prev_i, next_i) {
                                (Some(a), Some(b)) => {
                                    self.usage_raw.insert(k.clone(), json!(a.max(b)));
                                }
                                (None, Some(b)) => {
                                    let prev_zero =
                                        self.usage_raw.get(k).is_none_or(Value::is_null);
                                    if prev_zero {
                                        self.usage_raw.insert(k.clone(), json!(b.max(0)));
                                    } else {
                                        self.usage_raw.insert(k.clone(), v.clone());
                                    }
                                }
                                _ => {
                                    self.usage_raw.insert(k.clone(), v.clone());
                                }
                            }
                        }
                    }
                    let converted =
                        convert_anthropic_usage(Some(&Value::Object(self.usage_raw.clone())));
                    chunk.insert("usage".into(), Value::Object(converted));
                }
            }
            return vec![Value::Object(chunk)];
        }

        if etype == "message_stop" {
            let entries: Vec<(usize, String)> = self
                .anthropic_input_json
                .iter()
                .map(|(&i, s)| (i, s.clone()))
                .collect();
            for (idx, raw_input) in entries {
                if raw_input.is_empty() {
                    continue;
                }
                let Ok(parsed) = serde_json::from_str::<Value>(&raw_input) else {
                    return Self::protocol_error(&format!(
                        "tool input JSON for block {idx} was incomplete at message stop"
                    ));
                };
                if !parsed.is_object() {
                    return Self::protocol_error(&format!(
                        "tool input JSON for block {idx} must decode to an object"
                    ));
                }
                if let Some(b) = self
                    .anthropic_blocks
                    .get_mut(&idx)
                    .and_then(Value::as_object_mut)
                {
                    b.insert("input".into(), parsed);
                }
            }
            return vec![Value::String("[DONE]".to_owned())];
        }

        if etype == "error" {
            let err_obj = match ev.get("error").and_then(Value::as_object) {
                None => {
                    let mut m = Map::new();
                    m.insert(
                        "message".into(),
                        Value::String("anthropic stream error".to_owned()),
                    );
                    m
                }
                Some(e) => {
                    let mut m = e.clone();
                    if !m.get("message").is_some_and(Value::is_string) {
                        m.insert(
                            "message".into(),
                            Value::String("anthropic stream error".to_owned()),
                        );
                    }
                    if m.contains_key("type") && !m.get("type").is_some_and(Value::is_string) {
                        m.insert("type".into(), Value::String("server_error".to_owned()));
                    }
                    m
                }
            };
            return vec![json!({"error": Value::Object(err_obj)})];
        }

        Vec::new()
    }
}
