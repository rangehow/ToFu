//! Stateful OpenAI Responses API SSE → OpenAI chat.completion.chunk translator
//! (`lib/llm/responses_outbound/_sse.py`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::errors::{invalid_encrypted_content_error_object, INVALID_ENCRYPTED_CONTENT_CODE};
use crate::responses_inbound::{
    is_capture_item_type, multi_agent_message_is_user_visible, program_needs_followup,
    responses_input_usage_evidence, responses_usage_to_openai, retained_response_item,
    MAX_RESPONSE_ITEM_ID_CHARS, MAX_RESPONSE_OUTPUT_INDEX, MAX_RESPONSE_TOOL_NAME_CHARS,
};
use crate::responses_reasoning::ReasoningSummaryReconciler;
use crate::responses_replay::{
    capture_custom_calls, capture_phase_messages, capture_replay_order_with_limits,
    custom_arguments, MAX_REPLAY_MESSAGE_TEXT_BYTES, MAX_REPLAY_ORDER_ENTRIES,
};

const KNOWN_IGNORED_EVENTS: &[&str] = &[
    "response.created",
    "response.in_progress",
    "response.queued",
    "response.content_part.added",
    "response.content_part.done",
    "response.output_text.done",
    "response.refusal.done",
    "response.function_call_arguments.done",
    "keepalive",
    "response.metadata",
];

const KNOWN_PROGRESS_PREFIXES: &[&str] = &[
    "response.tool_search_call.",
    "response.web_search_call.",
    "response.file_search_call.",
    "response.code_interpreter_call.",
    "response.shell_call.",
    "response.computer_call.",
    "response.multi_agent_",
];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PositionKey {
    OutputIndex(usize),
    ItemId(String),
}

#[derive(Clone, Debug)]
struct SlotIdentity {
    kind: String,
    call_id: String,
    name: String,
    caller_present: bool,
    caller: Value,
    agent: Value,
    initial_arguments: String,
}

impl SlotIdentity {
    fn same_as(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.call_id == other.call_id
            && self.name == other.name
            && self.caller_present == other.caller_present
            && values_equal(&self.caller, &other.caller)
            && values_equal(&self.agent, &other.agent)
            && self.initial_arguments == other.initial_arguments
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
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(i, j)| values_equal(i, j))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, vx)| y.get(k).is_some_and(|vy| values_equal(vx, vy)))
        }
        _ => false,
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub struct ResponsesSseTranslator {
    pub model: String,
    pub allowed_custom_names: HashSet<String>,
    custom_emitted: HashSet<usize>,
    pub reasoning_replay: bool,
    pub unreplayed_reasoning_noted: bool,
    tc_count: usize,
    item_slot: HashMap<String, usize>,
    ambiguous_item_ids: HashSet<String>,
    output_index_slot: HashMap<usize, usize>,
    slot_arguments: HashMap<usize, String>,
    slot_identity: HashMap<usize, SlotIdentity>,
    function_position_slot: HashMap<PositionKey, usize>,
    function_position_identity: HashMap<PositionKey, SlotIdentity>,
    hidden_text_output_indices: HashSet<usize>,
    emitted_text_chars: usize,
    emitted_text_digest: Sha256,
    pub tool_name_reverse: HashMap<String, String>,
    pub response_items: Vec<Value>,
    response_item_positions: HashMap<PositionKey, usize>,
    pub response_id: String,
    pub response_output: Vec<Value>,
    pub responses_input_usage: Option<Value>,
    pub unknown_event_types: BTreeSet<String>,
    pub unknown_item_types: BTreeSet<String>,
    reasoning: ReasoningSummaryReconciler,
}

impl ResponsesSseTranslator {
    pub fn new(
        model: String,
        reasoning_replay: bool,
        allowed_custom_names: HashSet<String>,
    ) -> Self {
        Self {
            model,
            allowed_custom_names,
            custom_emitted: HashSet::new(),
            reasoning_replay,
            unreplayed_reasoning_noted: false,
            tc_count: 0,
            item_slot: HashMap::new(),
            ambiguous_item_ids: HashSet::new(),
            output_index_slot: HashMap::new(),
            slot_arguments: HashMap::new(),
            slot_identity: HashMap::new(),
            function_position_slot: HashMap::new(),
            function_position_identity: HashMap::new(),
            hidden_text_output_indices: HashSet::new(),
            emitted_text_chars: 0,
            emitted_text_digest: Sha256::new(),
            tool_name_reverse: HashMap::new(),
            response_items: Vec::new(),
            response_item_positions: HashMap::new(),
            response_id: String::new(),
            response_output: Vec::new(),
            responses_input_usage: None,
            unknown_event_types: BTreeSet::new(),
            unknown_item_types: BTreeSet::new(),
            reasoning: ReasoningSummaryReconciler::new(
                MAX_RESPONSE_OUTPUT_INDEX,
                MAX_RESPONSE_ITEM_ID_CHARS,
            ),
        }
    }

    pub fn set_tool_name_reverse(&mut self, map: HashMap<String, String>) {
        self.tool_name_reverse = map;
    }

    pub fn state_snapshot(&self) -> Value {
        json!({
            "response_items": self.response_items,
            "response_id": self.response_id,
            "response_output": self.response_output,
            "responses_input_usage": self.responses_input_usage,
            "unknown_event_types": self.unknown_event_types.iter().cloned().collect::<Vec<_>>(),
            "unknown_item_types": self.unknown_item_types.iter().cloned().collect::<Vec<_>>(),
            "unreplayed_reasoning_noted": self.unreplayed_reasoning_noted,
        })
    }

    pub fn set_response_id(&mut self, response_id: String) {
        self.response_id = response_id;
    }

    pub fn finalized_response_items(&self, message: &Map<String, Value>) -> Vec<Value> {
        self.finalized_response_items_with_limits(
            message,
            MAX_REPLAY_ORDER_ENTRIES,
            MAX_REPLAY_MESSAGE_TEXT_BYTES,
        )
    }

    pub fn finalized_response_items_with_limits(
        &self,
        message: &Map<String, Value>,
        max_entries: usize,
        max_text_bytes: usize,
    ) -> Vec<Value> {
        let mut items = capture_replay_order_with_limits(
            &self.response_output,
            message,
            &self.response_items,
            &self.tool_name_reverse,
            max_entries,
            max_text_bytes,
        );
        if let Some(marker) =
            capture_custom_calls(&self.response_output, message, &self.tool_name_reverse)
        {
            items.push(marker);
        }
        items
    }

    fn protocol_error(message: &str) -> Vec<Value> {
        vec![json!({
            "error": {
                "message": format!("invalid Responses stream: {message}"),
                "type": "server_error",
                "http_code": "500",
            }
        })]
    }

    fn terminal_usage(&mut self, response: &Value) -> Map<String, Value> {
        self.responses_input_usage = Some(responses_input_usage_evidence(Some(response)));
        responses_usage_to_openai(response.get("usage"))
    }

    fn retains(&mut self, item: &Value) -> bool {
        if retained_response_item(item, self.reasoning_replay) {
            return true;
        }
        if item
            .as_object()
            .and_then(|o| o.get("type"))
            .and_then(Value::as_str)
            == Some("reasoning")
        {
            self.unreplayed_reasoning_noted = true;
        }
        false
    }

    fn capture_response_items(
        &mut self,
        items: &[Value],
        output_indices: Option<&[Option<i64>]>,
        authoritative: bool,
    ) {
        if authoritative {
            let mut saved = Vec::new();
            for item in items {
                if self.retains(item) {
                    saved.push(item.clone());
                }
            }
            saved.extend(capture_phase_messages(items));
            self.response_items = saved;
            self.response_item_positions.clear();
            return;
        }
        for (pos, item) in items.iter().enumerate() {
            if !self.retains(item) {
                continue;
            }
            let out_idx = output_indices
                .and_then(|arr| arr.get(pos).copied())
                .flatten();
            let item_id = item
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let position_key = match out_idx {
                Some(i) if i >= 0 => Some(PositionKey::OutputIndex(i as usize)),
                _ => item_id.map(|s| PositionKey::ItemId(s.to_owned())),
            };
            if let Some(ref pk) = position_key {
                if let Some(&prior_pos) = self.response_item_positions.get(pk) {
                    self.response_items[prior_pos] = item.clone();
                    continue;
                }
                self.response_item_positions
                    .insert(pk.clone(), self.response_items.len());
            }
            self.response_items.push(item.clone());
        }
    }

    fn observe_item_type(&mut self, item: &Value) {
        let Some(itype) = item
            .as_object()
            .and_then(|o| o.get("type"))
            .and_then(Value::as_str)
        else {
            return;
        };
        if itype.is_empty()
            || is_capture_item_type(itype)
            || matches!(itype, "message" | "function_call" | "custom_tool_call")
        {
            return;
        }
        self.unknown_item_types.insert(itype.to_owned());
    }

    fn chunk(
        &mut self,
        delta: Option<Map<String, Value>>,
        finish_reason: Option<&str>,
        usage: Option<Map<String, Value>>,
    ) -> Value {
        let delta_map = delta.unwrap_or_default();
        if let Some(text) = delta_map.get("content").and_then(Value::as_str) {
            if !text.is_empty() {
                self.emitted_text_chars += text.chars().count();
                self.emitted_text_digest.update(text.as_bytes());
            }
        }
        let mut obj = Map::new();
        obj.insert("id".into(), Value::String("chatcmpl-responses".to_owned()));
        obj.insert(
            "object".into(),
            Value::String("chat.completion.chunk".to_owned()),
        );
        obj.insert("created".into(), json!(unix_secs()));
        obj.insert("model".into(), Value::String(self.model.clone()));
        obj.insert(
            "choices".into(),
            json!([{
                "index": 0,
                "delta": Value::Object(delta_map),
                "finish_reason": finish_reason,
            }]),
        );
        if let Some(u) = usage {
            if !u.is_empty() {
                obj.insert("usage".into(), Value::Object(u));
            }
        }
        Value::Object(obj)
    }

    fn reasoning_chunks(&mut self, texts: Vec<String>) -> Vec<Value> {
        texts
            .into_iter()
            .map(|t| {
                let mut d = Map::new();
                d.insert("reasoning_content".into(), Value::String(t));
                self.chunk(Some(d), None, None)
            })
            .collect()
    }

    fn reconcile_terminal_text(&mut self, output: &[Value]) -> Result<Vec<Value>, String> {
        let mut parts: Vec<String> = Vec::new();
        let mut snapshot_complete = true;
        for item_val in output {
            let Some(item) = item_val.as_object() else {
                continue;
            };
            if item.get("type").and_then(Value::as_str) != Some("message")
                || !multi_agent_message_is_user_visible(item)
            {
                continue;
            }
            let content = match item.get("content") {
                None | Some(Value::Null) => &[] as &[Value],
                Some(Value::Array(a)) => a.as_slice(),
                _ => return Err("terminal message content must be an array".to_owned()),
            };
            let mut item_has_text = false;
            for part_val in content {
                let Some(part) = part_val.as_object() else {
                    return Err("terminal message content part must be an object".to_owned());
                };
                let Some(ptype) = part.get("type").and_then(Value::as_str) else {
                    return Err("terminal message part type must be text".to_owned());
                };
                let field = match ptype {
                    "output_text" => "text",
                    "refusal" => "refusal",
                    _ => continue,
                };
                match part.get(field) {
                    None | Some(Value::Null) => {
                        snapshot_complete = false;
                    }
                    Some(Value::String(s)) => {
                        item_has_text = true;
                        parts.push(s.clone());
                    }
                    _ => return Err("terminal message text must be text or null".to_owned()),
                }
            }
            snapshot_complete = snapshot_complete && item_has_text;
        }
        if !snapshot_complete || parts.is_empty() {
            return Ok(Vec::new());
        }
        let complete_text = parts.concat();
        let split_byte = if self.emitted_text_chars == 0 {
            0
        } else {
            match complete_text
                .char_indices()
                .nth(self.emitted_text_chars - 1)
            {
                Some((i, ch)) => i + ch.len_utf8(),
                None => {
                    return Err("terminal message contradicts the emitted text prefix".to_owned());
                }
            }
        };
        let prefix = &complete_text[..split_byte];
        let expected = self.emitted_text_digest.clone().finalize();
        if Sha256::digest(prefix.as_bytes()) != expected {
            return Err("terminal message contradicts the emitted text prefix".to_owned());
        }
        let suffix = &complete_text[split_byte..];
        if suffix.is_empty() {
            Ok(Vec::new())
        } else {
            let mut d = Map::new();
            d.insert("content".into(), Value::String(suffix.to_owned()));
            Ok(vec![self.chunk(Some(d), None, None)])
        }
    }

    fn slot_for(&self, event: &Map<String, Value>) -> Result<Option<usize>, String> {
        let item_id = match event.get("item_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                if s.chars().count() > MAX_RESPONSE_ITEM_ID_CHARS {
                    return Err("item_id exceeds the bounded identity size".to_owned());
                }
                if s.is_empty() {
                    None
                } else {
                    Some(s.as_str())
                }
            }
            _ => return Err("item_id must be text or null".to_owned()),
        };
        let output_index = match event.get("output_index") {
            None | Some(Value::Null) => None,
            Some(v) if !v.is_boolean() => match v.as_i64() {
                Some(n) if n >= 0 && (n as usize) <= MAX_RESPONSE_OUTPUT_INDEX => Some(n as usize),
                _ => return Err("output_index must be a bounded integer or null".to_owned()),
            },
            _ => return Err("output_index must be a bounded integer or null".to_owned()),
        };

        let mut slots: Vec<usize> = Vec::new();
        if let Some(iid) = item_id {
            if self.ambiguous_item_ids.contains(iid) {
                if output_index.is_none() {
                    let clip: String = iid.chars().take(80).collect();
                    return Err(format!(
                        "ambiguous function-call item_id '{clip}'; output_index is required"
                    ));
                }
            } else {
                match self.item_slot.get(iid) {
                    Some(&slot) => slots.push(slot),
                    None => {
                        let clip: String = iid.chars().take(80).collect();
                        return Err(format!("unknown function-call item_id '{clip}'"));
                    }
                }
            }
        }
        if let Some(oi) = output_index {
            match self.output_index_slot.get(&oi) {
                Some(&slot) => slots.push(slot),
                None => return Err(format!("unknown function-call output_index {oi}")),
            }
        }
        if !slots.is_empty() {
            if slots.iter().any(|&s| s != slots[0]) {
                return Err("item_id and output_index resolve to different calls".to_owned());
            }
            return Ok(Some(slots[0]));
        }
        Ok(if self.tc_count > 0 {
            Some(self.tc_count - 1)
        } else {
            None
        })
    }

    fn complete_arguments(
        &mut self,
        slot: usize,
        complete_val: Option<&Value>,
        event_type: &str,
    ) -> Result<Vec<Value>, String> {
        let Some(complete) = complete_val.and_then(Value::as_str) else {
            return Err(format!("{event_type} complete arguments must be text"));
        };
        let accumulated = self.slot_arguments.get(&slot).cloned().unwrap_or_default();
        let is_custom = self
            .slot_identity
            .get(&slot)
            .is_some_and(|id| id.kind == "custom_tool_call");
        if is_custom {
            if !complete.starts_with(&accumulated) {
                return Err(format!(
                    "{event_type} complete input disagrees with streamed prefix for slot {slot}"
                ));
            }
            self.slot_arguments.insert(slot, complete.to_owned());
            if self.custom_emitted.contains(&slot) {
                if complete != accumulated {
                    return Err(format!(
                        "{event_type} changed completed custom input for slot {slot}"
                    ));
                }
                return Ok(Vec::new());
            }
            self.custom_emitted.insert(slot);
            let mut d = Map::new();
            d.insert(
                "tool_calls".into(),
                json!([{
                    "index": slot,
                    "function": {"arguments": custom_arguments(complete)},
                }]),
            );
            return Ok(vec![self.chunk(Some(d), None, None)]);
        }
        if complete == accumulated {
            return Ok(Vec::new());
        }
        if !complete.starts_with(&accumulated) {
            return Err(format!(
                "{event_type} complete arguments disagree with streamed prefix for slot {slot}"
            ));
        }
        let suffix = &complete[accumulated.len()..];
        self.slot_arguments.insert(slot, complete.to_owned());
        if suffix.is_empty() {
            return Ok(Vec::new());
        }
        let mut d = Map::new();
        d.insert(
            "tool_calls".into(),
            json!([{
                "index": slot,
                "function": {"arguments": suffix},
            }]),
        );
        Ok(vec![self.chunk(Some(d), None, None)])
    }

    fn reconcile_terminal_function_calls(
        &mut self,
        output: &[Value],
        event_type: &str,
        output_indices: Option<&[Option<Value>]>,
    ) -> Result<Vec<Value>, String> {
        let mut chunks = Vec::new();
        let mut seen_slots: HashSet<usize> = HashSet::new();
        for (pos, item_val) in output.iter().enumerate() {
            let Some(item) = item_val.as_object() else {
                continue;
            };
            let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
            if !matches!(itype, "function_call" | "custom_tool_call") {
                continue;
            }
            let out_idx_val: Option<Value> = match output_indices {
                Some(arr) if pos < arr.len() => arr[pos].clone(),
                _ => Some(Value::Number((pos as u64).into())),
            };
            let mut route = Map::new();
            if let Some(id_v) = item.get("id") {
                route.insert("item_id".into(), id_v.clone());
            }
            if let Some(ref oiv) = out_idx_val {
                if !oiv.is_boolean() {
                    if let Some(n) = oiv.as_i64() {
                        if n >= 0 && self.output_index_slot.contains_key(&(n as usize)) {
                            route.insert("output_index".into(), oiv.clone());
                        }
                    }
                }
            }
            let slot = match self.slot_for(&route)? {
                Some(s) => s,
                None => {
                    return Err(format!("{event_type} function call had no started slot"));
                }
            };
            if !seen_slots.insert(slot) {
                return Err(format!("{event_type} repeats a call slot"));
            }
            let Some(identity) = self.slot_identity.get(&slot).cloned() else {
                return Err(format!("{event_type} function call had no started slot"));
            };
            if identity.kind != itype {
                return Err(format!("{event_type} call kind changed for slot {slot}"));
            }
            for field in ["call_id", "name"] {
                let val = match item.get(field) {
                    None => "",
                    Some(Value::String(s)) => s.as_str(),
                    _ => return Err(format!("{event_type} function_call.{field} must be text")),
                };
                let expected = if field == "call_id" {
                    identity.call_id.as_str()
                } else {
                    identity.name.as_str()
                };
                if !val.is_empty() && expected != val {
                    return Err(format!(
                        "{event_type} function_call.{field} changed for slot {slot}"
                    ));
                }
            }
            if item.contains_key("caller") {
                let cur_caller = item.get("caller").unwrap_or(&Value::Null);
                if !identity.caller_present || !values_equal(&identity.caller, cur_caller) {
                    return Err(format!(
                        "{event_type} function_call.caller changed for slot {slot}"
                    ));
                }
            }
            let arg_field = if itype == "custom_tool_call" {
                "input"
            } else {
                "arguments"
            };
            if arg_field == "input" {
                let status_ok = match item.get("status") {
                    None | Some(Value::Null) => true,
                    Some(Value::String(s)) => s == "completed",
                    _ => false,
                };
                if !status_ok {
                    return Err(format!("{event_type} custom tool call is not completed"));
                }
                if !item.get("input").is_some_and(Value::is_string) {
                    return Err(format!("{event_type} custom input must be text"));
                }
            }
            if item.contains_key(arg_field) {
                let completed = self.complete_arguments(slot, item.get(arg_field), event_type)?;
                chunks.extend(completed);
            }
        }
        Ok(chunks)
    }

    fn custom_terminal_error(&self, output: &[Value]) -> Option<&'static str> {
        let expected = self
            .slot_identity
            .values()
            .filter(|id| id.kind == "custom_tool_call")
            .count();
        let actual = output
            .iter()
            .filter(|item| {
                item.as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    == Some("custom_tool_call")
            })
            .count();
        if actual != expected || self.custom_emitted.len() != expected {
            Some("terminal output does not account for every custom call")
        } else {
            None
        }
    }

    fn parse_terminal_response(
        event: &Map<String, Value>,
        event_type: &str,
    ) -> Result<(Value, Vec<Value>), Vec<Value>> {
        let Some(resp) = event.get("response").filter(|v| v.is_object()) else {
            return Err(Self::protocol_error(&format!(
                "{event_type}.response must be an object"
            )));
        };
        let raw_output = resp.get("output");
        let output: Vec<Value> = match raw_output {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.clone(),
            _ => {
                return Err(Self::protocol_error(&format!(
                    "{event_type}.response.output must be an array or null"
                )));
            }
        };
        if output.iter().any(|item| !item.is_object()) {
            return Err(Self::protocol_error(&format!(
                "{event_type}.response.output contains a non-object item"
            )));
        }
        Ok((resp.clone(), output))
    }

    pub fn translate(&mut self, data_str: &str) -> Vec<Value> {
        let ev_val = match serde_json::from_str::<Value>(data_str) {
            Ok(v) => v,
            Err(err) => {
                let msg = err.to_string();
                if (msg.contains("surrogate") || msg.contains("hex escape"))
                    && data_str.contains("custom_tool_call")
                {
                    return Self::protocol_error("custom tool input must be valid UTF-8");
                }
                return Vec::new();
            }
        };
        let Some(event) = ev_val.as_object() else {
            return Self::protocol_error("event must be an object");
        };
        let etype = match event.get("type") {
            None => "",
            Some(Value::String(s)) => s.as_str(),
            _ => return Self::protocol_error("event.type must be text"),
        };
        let mut out: Vec<Value> = Vec::new();

        if etype == "response.output_text.delta" {
            let output_index = match event.get("output_index") {
                None | Some(Value::Null) => None,
                Some(v) if !v.is_boolean() => match v.as_i64() {
                    Some(n) if n >= 0 && (n as usize) <= MAX_RESPONSE_OUTPUT_INDEX => {
                        Some(n as usize)
                    }
                    _ => {
                        return Self::protocol_error(
                            "output_text.delta output_index must be a bounded integer",
                        );
                    }
                },
                _ => {
                    return Self::protocol_error(
                        "output_text.delta output_index must be a bounded integer",
                    );
                }
            };
            let agent = event.get("agent");
            if let Some(a) = agent {
                if !a.is_null() {
                    let Some(aobj) = a.as_object() else {
                        return Self::protocol_error(
                            "output_text.delta agent must be an object or null",
                        );
                    };
                    if aobj
                        .get("agent_name")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                    {
                        return Self::protocol_error(
                            "output_text.delta agent_name must be non-empty text",
                        );
                    }
                }
            }
            let delta = match event.get("delta") {
                None | Some(Value::Null) => "",
                Some(Value::String(s)) => s.as_str(),
                _ => return Self::protocol_error("output_text.delta delta must be text or null"),
            };
            let hidden_by_agent = agent
                .and_then(Value::as_object)
                .is_some_and(|a| a.get("agent_name").and_then(Value::as_str) != Some("/root"));
            let hidden_by_index =
                output_index.is_some_and(|oi| self.hidden_text_output_indices.contains(&oi));
            if !hidden_by_index && !hidden_by_agent {
                let mut d = Map::new();
                d.insert("content".into(), Value::String(delta.to_owned()));
                out.push(self.chunk(Some(d), None, None));
            }
        } else if etype == "response.refusal.delta" {
            let delta = match event.get("delta") {
                None | Some(Value::Null) => "",
                Some(Value::String(s)) => s.as_str(),
                _ => return Self::protocol_error("refusal.delta delta must be text or null"),
            };
            let mut d = Map::new();
            d.insert("content".into(), Value::String(delta.to_owned()));
            out.push(self.chunk(Some(d), None, None));
        } else if matches!(
            etype,
            "response.reasoning_summary_text.delta"
                | "response.reasoning_text.delta"
                | "response.reasoning_summary_text.done"
                | "response.reasoning_text.done"
                | "response.reasoning_summary_part.added"
                | "response.reasoning_summary_part.done"
        ) {
            match self.reasoning.event(event) {
                Ok(texts) => out.extend(self.reasoning_chunks(texts)),
                Err(err) => return Self::protocol_error(&err),
            }
        } else if etype == "response.output_item.added" {
            let Some(item_val) = event.get("item").filter(|v| v.is_object()) else {
                return Self::protocol_error("output_item.added item must be an object");
            };
            let item = item_val.as_object().unwrap();
            self.observe_item_type(item_val);
            let output_index = match event.get("output_index") {
                None | Some(Value::Null) => None,
                Some(v) if !v.is_boolean() => match v.as_i64() {
                    Some(n) if n >= 0 && (n as usize) <= MAX_RESPONSE_OUTPUT_INDEX => {
                        Some(n as usize)
                    }
                    _ => {
                        return Self::protocol_error(
                            "output_item.added output_index must be a bounded integer",
                        );
                    }
                },
                _ => {
                    return Self::protocol_error(
                        "output_item.added output_index must be a bounded integer",
                    );
                }
            };
            if let Some(ia) = item.get("agent") {
                if !ia.is_null() {
                    let valid = ia
                        .as_object()
                        .and_then(|a| a.get("agent_name"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty());
                    if !valid {
                        return Self::protocol_error(
                            "output_item.added agent must carry a non-empty text agent_name",
                        );
                    }
                }
            }
            let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
            if itype == "message" {
                if let Some(oi) = output_index {
                    if !multi_agent_message_is_user_visible(item) {
                        self.hidden_text_output_indices.insert(oi);
                    }
                }
            }
            if itype == "reasoning" {
                match self.reasoning.item(item, event.get("output_index"), true) {
                    Ok(texts) => out.extend(self.reasoning_chunks(texts)),
                    Err(err) => return Self::protocol_error(&err),
                }
            }
            if matches!(itype, "function_call" | "custom_tool_call") {
                let is_custom = itype == "custom_tool_call";
                if is_custom
                    && !item
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|n| self.allowed_custom_names.contains(n))
                {
                    return Self::protocol_error("unadvertised custom tool call");
                }
                let item_id = match item.get("id") {
                    None | Some(Value::Null) => "",
                    Some(Value::String(s)) => {
                        if s.chars().count() > MAX_RESPONSE_ITEM_ID_CHARS {
                            return Self::protocol_error(
                                "function_call item.id exceeds the bounded identity size",
                            );
                        }
                        s.as_str()
                    }
                    _ => return Self::protocol_error("function_call item.id must be text or null"),
                };
                let call_id = match item.get("call_id") {
                    None => "",
                    Some(Value::String(s)) => {
                        if s.chars().count() > MAX_RESPONSE_ITEM_ID_CHARS {
                            return Self::protocol_error(
                                "function_call call_id exceeds the bounded identity size",
                            );
                        }
                        s.as_str()
                    }
                    _ => return Self::protocol_error("function_call call_id must be text"),
                };
                let raw_name = match item.get("name") {
                    None => "",
                    Some(Value::String(s)) => {
                        if s.chars().count() > MAX_RESPONSE_TOOL_NAME_CHARS {
                            return Self::protocol_error(
                                "function_call name exceeds the bounded identity size",
                            );
                        }
                        s.as_str()
                    }
                    _ => return Self::protocol_error("function_call name must be text"),
                };
                let initial_arg_val = if is_custom {
                    item.get("input")
                } else {
                    item.get("arguments")
                };
                let initial_arguments = match initial_arg_val {
                    None | Some(Value::Null) => "",
                    Some(Value::String(s)) => s.as_str(),
                    _ => {
                        return Self::protocol_error(
                            "function_call arguments must be text or null",
                        );
                    }
                };
                let raw_caller = item.get("caller").cloned().unwrap_or(Value::Null);
                let caller_present = item.contains_key("caller") && !raw_caller.is_null();
                let agent = match item.get("agent") {
                    Some(v) if !v.is_null() => v.clone(),
                    _ => event.get("agent").cloned().unwrap_or(Value::Null),
                };
                if !agent.is_null() {
                    let Some(aobj) = agent.as_object() else {
                        return Self::protocol_error(
                            "function_call agent must be an object or null",
                        );
                    };
                    if aobj
                        .get("agent_name")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                    {
                        return Self::protocol_error(
                            "function_call agent_name must be non-empty text",
                        );
                    }
                }
                let position_key = match output_index {
                    Some(oi) => Some(PositionKey::OutputIndex(oi)),
                    None if !item_id.is_empty() => Some(PositionKey::ItemId(item_id.to_owned())),
                    None => None,
                };
                let identity = SlotIdentity {
                    kind: itype.to_owned(),
                    call_id: call_id.to_owned(),
                    name: raw_name.to_owned(),
                    caller_present,
                    caller: raw_caller.clone(),
                    agent: agent.clone(),
                    initial_arguments: initial_arguments.to_owned(),
                };
                if let Some(ref pk) = position_key {
                    if let Some(prior_id) = self.function_position_identity.get(pk) {
                        if !prior_id.same_as(&identity) {
                            return Self::protocol_error(
                                "function_call response position was reused with different identity fields",
                            );
                        }
                        return out;
                    }
                }
                let slot = self.tc_count;
                self.tc_count += 1;
                if let Some(pk) = position_key {
                    self.function_position_slot.insert(pk.clone(), slot);
                    self.function_position_identity.insert(pk, identity.clone());
                }
                if !item_id.is_empty() && !self.ambiguous_item_ids.contains(item_id) {
                    match self.item_slot.get(item_id).copied() {
                        None => {
                            self.item_slot.insert(item_id.to_owned(), slot);
                        }
                        Some(prior) if prior != slot => {
                            self.item_slot.remove(item_id);
                            self.ambiguous_item_ids.insert(item_id.to_owned());
                        }
                        _ => {}
                    }
                }
                if let Some(oi) = output_index {
                    if let Some(&prior) = self.output_index_slot.get(&oi) {
                        if prior != slot {
                            return Self::protocol_error(
                                "function_call output_index was reused by another call",
                            );
                        }
                    }
                    self.output_index_slot.insert(oi, slot);
                }
                self.slot_arguments
                    .insert(slot, initial_arguments.to_owned());
                self.slot_identity.insert(slot, identity);

                let restored_name = self
                    .tool_name_reverse
                    .get(raw_name)
                    .map(String::as_str)
                    .unwrap_or(raw_name);
                let mut tc = Map::new();
                tc.insert("index".into(), json!(slot));
                tc.insert("id".into(), Value::String(call_id.to_owned()));
                tc.insert("type".into(), Value::String("function".to_owned()));
                tc.insert(
                    "function".into(),
                    json!({
                        "name": restored_name,
                        "arguments": if is_custom { "" } else { initial_arguments },
                    }),
                );
                if caller_present {
                    tc.insert("caller".into(), raw_caller);
                }
                if let Some(agent_name) = agent
                    .as_object()
                    .and_then(|a| a.get("agent_name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if !tc.contains_key("caller") {
                        tc.insert("caller".into(), json!({"type": "multi_agent"}));
                    }
                    if let Some(caller_obj) = tc.get_mut("caller").and_then(Value::as_object_mut) {
                        caller_obj
                            .insert("agent_name".into(), Value::String(agent_name.to_owned()));
                    }
                }
                let mut d = Map::new();
                d.insert("tool_calls".into(), Value::Array(vec![Value::Object(tc)]));
                out.push(self.chunk(Some(d), None, None));
            }
        } else if matches!(
            etype,
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta"
        ) {
            let delta = match event.get("delta") {
                None | Some(Value::Null) => "",
                Some(Value::String(s)) => s.as_str(),
                _ => {
                    return Self::protocol_error(
                        "function_call_arguments.delta delta must be text or null",
                    );
                }
            };
            let slot = match self.slot_for(event) {
                Ok(Some(s)) => s,
                Ok(None) => {
                    return Self::protocol_error(
                        "function_call_arguments.delta arrived before a function call",
                    );
                }
                Err(e) => {
                    return Self::protocol_error(&format!("function_call_arguments.delta {e}"));
                }
            };
            let is_custom = etype == "response.custom_tool_call_input.delta";
            let slot_is_custom = self
                .slot_identity
                .get(&slot)
                .is_some_and(|id| id.kind == "custom_tool_call");
            if slot_is_custom != is_custom {
                return Self::protocol_error("call argument event kind does not match slot");
            }
            if self.custom_emitted.contains(&slot) {
                return Self::protocol_error("custom input delta arrived after completion");
            }
            self.slot_arguments.entry(slot).or_default().push_str(delta);
            if !is_custom {
                let mut d = Map::new();
                d.insert(
                    "tool_calls".into(),
                    json!([{
                        "index": slot,
                        "function": {"arguments": delta},
                    }]),
                );
                out.push(self.chunk(Some(d), None, None));
            }
        } else if matches!(
            etype,
            "response.function_call_arguments.done" | "response.custom_tool_call_input.done"
        ) {
            let slot = match self.slot_for(event) {
                Ok(Some(s)) => s,
                Ok(None) => {
                    return Self::protocol_error(
                        "function_call_arguments.done arrived before a function call",
                    );
                }
                Err(e) => {
                    return Self::protocol_error(&format!("function_call_arguments.done {e}"));
                }
            };
            let is_custom = etype == "response.custom_tool_call_input.done";
            let slot_is_custom = self
                .slot_identity
                .get(&slot)
                .is_some_and(|id| id.kind == "custom_tool_call");
            if slot_is_custom != is_custom {
                return Self::protocol_error("call argument event kind does not match slot");
            }
            let arg_val = event.get(if is_custom { "input" } else { "arguments" });
            match self.complete_arguments(slot, arg_val, etype) {
                Ok(chunks) => out.extend(chunks),
                Err(err) => return Self::protocol_error(&err),
            }
        } else if etype == "response.output_item.done" {
            let Some(item_val) = event.get("item").filter(|v| v.is_object()) else {
                return Self::protocol_error("output_item.done item must be an object");
            };
            let item = item_val.as_object().unwrap();
            self.observe_item_type(item_val);
            let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(itype, "function_call" | "custom_tool_call") {
                let indices = [event.get("output_index").cloned()];
                match self.reconcile_terminal_function_calls(
                    std::slice::from_ref(item_val),
                    etype,
                    Some(&indices),
                ) {
                    Ok(chunks) => out.extend(chunks),
                    Err(err) => return Self::protocol_error(&err),
                }
            }
            if itype == "reasoning" {
                match self.reasoning.item(item, event.get("output_index"), false) {
                    Ok(texts) => out.extend(self.reasoning_chunks(texts)),
                    Err(err) => return Self::protocol_error(&err),
                }
            }
            let out_idx = event
                .get("output_index")
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_i64);
            self.capture_response_items(std::slice::from_ref(item_val), Some(&[out_idx]), false);
        } else if etype == "response.completed" {
            let (resp, response_output) = match Self::parse_terminal_response(event, etype) {
                Ok(pair) => pair,
                Err(err_chunks) => return err_chunks,
            };
            self.response_id = resp
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            self.response_output = response_output.clone();
            for item in &response_output {
                self.observe_item_type(item);
            }
            self.capture_response_items(&response_output, None, true);
            match self.reconcile_terminal_function_calls(&response_output, etype, None) {
                Ok(chunks) => out.extend(chunks),
                Err(err) => return Self::protocol_error(&err),
            }
            if let Some(err) = self.custom_terminal_error(&response_output) {
                return Self::protocol_error(err);
            }
            let finish = if self.tc_count > 0 {
                "tool_calls"
            } else {
                "stop"
            };
            match self.reconcile_terminal_text(&response_output) {
                Ok(chunks) => out.extend(chunks),
                Err(err) => return Self::protocol_error(&err),
            }
            match self.reasoning.terminal(&response_output) {
                Ok(texts) => out.extend(self.reasoning_chunks(texts)),
                Err(err) => return Self::protocol_error(&err),
            }
            let mut usage = self.terminal_usage(&resp);
            if program_needs_followup(&response_output) {
                usage.insert("_program_pending".into(), Value::Bool(true));
            }
            let usage_opt = if usage.is_empty() { None } else { Some(usage) };
            out.push(self.chunk(None, Some(finish), usage_opt));
            out.push(Value::String("[DONE]".to_owned()));
        } else if etype == "response.incomplete" {
            let (resp, response_output) = match Self::parse_terminal_response(event, etype) {
                Ok(pair) => pair,
                Err(err_chunks) => return err_chunks,
            };
            self.response_id = resp
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            self.response_output = response_output.clone();
            for item in &response_output {
                self.observe_item_type(item);
            }
            self.capture_response_items(&response_output, None, true);
            match self.reconcile_terminal_function_calls(&response_output, etype, None) {
                Ok(chunks) => out.extend(chunks),
                Err(err) => return Self::protocol_error(&err),
            }
            if let Some(err) = self.custom_terminal_error(&response_output) {
                return Self::protocol_error(err);
            }
            let Some(details) = resp.get("incomplete_details").and_then(Value::as_object) else {
                return Self::protocol_error(
                    "response.incomplete incomplete_details must be an object",
                );
            };
            let reason = match details.get("reason") {
                None => "",
                Some(Value::String(s)) => s.as_str(),
                _ => return Self::protocol_error("response.incomplete reason must be text"),
            };
            if reason != "max_output_tokens" {
                let r_display = if reason.is_empty() {
                    "missing reason"
                } else {
                    reason
                };
                let r_type = if reason.is_empty() {
                    "server_error"
                } else {
                    reason
                };
                out.push(json!({
                    "error": {
                        "message": format!("response.incomplete: {r_display}"),
                        "type": r_type,
                    }
                }));
            } else {
                match self.reconcile_terminal_text(&response_output) {
                    Ok(chunks) => out.extend(chunks),
                    Err(err) => return Self::protocol_error(&err),
                }
                match self.reasoning.terminal(&response_output) {
                    Ok(texts) => out.extend(self.reasoning_chunks(texts)),
                    Err(err) => return Self::protocol_error(&err),
                }
                let mut usage = self.terminal_usage(&resp);
                if program_needs_followup(&response_output) {
                    usage.insert("_program_pending".into(), Value::Bool(true));
                }
                let usage_opt = if usage.is_empty() { None } else { Some(usage) };
                out.push(self.chunk(None, Some("length"), usage_opt));
            }
            out.push(Value::String("[DONE]".to_owned()));
        } else if matches!(etype, "error" | "response.failed" | "response.error") {
            let resp = event.get("response");
            if let Some(r) = resp {
                if !r.is_null() && !r.is_object() {
                    return Self::protocol_error(&format!(
                        "{etype}.response must be an object or null"
                    ));
                }
            }
            let raw_err = resp
                .and_then(Value::as_object)
                .and_then(|r| r.get("error"))
                .filter(|v| !v.is_null())
                .or_else(|| event.get("error").filter(|v| !v.is_null()))
                .or_else(|| {
                    if etype == "error" {
                        Some(&ev_val)
                    } else {
                        None
                    }
                });
            let mut err = raw_err
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if invalid_encrypted_content_error_object(&Value::Object(err.clone())) {
                err.insert(
                    "code".into(),
                    Value::String(INVALID_ENCRYPTED_CONTENT_CODE.to_owned()),
                );
            }
            let code = err
                .get("code")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(etype)
                .to_owned();
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(etype)
                .to_owned();
            let err_type = err
                .get("type")
                .filter(|v| match v {
                    Value::Null => false,
                    Value::String(s) => !s.is_empty(),
                    _ => true,
                })
                .cloned()
                .unwrap_or_else(|| Value::String(code.clone()));
            err.insert(
                "message".into(),
                Value::String(format!("{code}: {message}")),
            );
            err.insert("type".into(), err_type);
            out.push(json!({"error": Value::Object(err)}));
        } else if !etype.is_empty()
            && !KNOWN_IGNORED_EVENTS.contains(&etype)
            && !KNOWN_PROGRESS_PREFIXES.iter().any(|p| etype.starts_with(p))
        {
            self.unknown_event_types.insert(etype.to_owned());
        }

        out
    }
}
