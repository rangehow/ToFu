//! Full cross-protocol SSE relay for `/v1/chat/completions`, `/v1/messages`,
//! and `/v1/responses`.
//!
//! Handles OpenAI Chat ↔ Anthropic Messages ↔ OpenAI Responses streaming
//! translation including text deltas, `thinking_delta` ↔ `reasoning_content`,
//! `tool_use` ↔ `tool_calls` ↔ `function_call`, finish/stop reason mapping,
//! structured error forwarding, and real token usage accounting callbacks.

use crate::llm_wire::sse_framer::{SseEvent, SseFramer, MAX_SSE_EVENT_BYTES};
use bytes::Bytes;
use http::StatusCode;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::mpsc;

use super::{anthropic_error_body, openai_error_body};
use crate::routes::http_client::OpenedStreamResponse;
use crate::routes::llm_live::{
    is_anthropic_protocol, is_responses_protocol, provider_stream_failure,
};
use crate::routes::now_seconds;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Dialect {
    OpenAi,
    Anthropic,
    Responses,
}

impl Dialect {
    pub(super) fn from_provider(protocol: &str) -> Self {
        if is_anthropic_protocol(protocol) {
            Self::Anthropic
        } else if is_responses_protocol(protocol) {
            Self::Responses
        } else {
            Self::OpenAi
        }
    }
}

fn encode_event(event: &SseEvent) -> Bytes {
    let mut wire = String::new();
    if !event.event.is_empty() {
        wire.push_str(&format!("event: {}\n", event.event));
    }
    if !event.event_id.is_empty() {
        wire.push_str(&format!("id: {}\n", event.event_id));
    }
    if let Some(retry) = event.retry_ms {
        wire.push_str(&format!("retry: {retry}\n"));
    }
    for line in event.data.split('\n') {
        wire.push_str(&format!("data: {line}\n"));
    }
    wire.push('\n');
    Bytes::from(wire)
}

fn data_frame(event: Option<&str>, payload: &Value) -> Bytes {
    match event {
        Some(event) => Bytes::from(format!("event: {event}\ndata: {payload}\n\n")),
        None => Bytes::from(format!("data: {payload}\n\n")),
    }
}

fn stream_error(client: Dialect, detail: &str) -> Bytes {
    match client {
        Dialect::OpenAi => data_frame(
            None,
            &openai_error_body(StatusCode::BAD_GATEWAY, "upstream_error", detail),
        ),
        Dialect::Anthropic => data_frame(Some("error"), &anthropic_error_body("api_error", detail)),
        Dialect::Responses => data_frame(
            Some("error"),
            &json!({
                "type": "error",
                "error": {
                    "type": "server_error",
                    "code": "upstream_error",
                    "message": detail,
                }
            }),
        ),
    }
}

fn map_anthropic_stop_to_openai(stop: &str) -> &'static str {
    match stop {
        "tool_use" => "tool_calls",
        "max_tokens" => "length",
        "refusal" => "content_filter",
        _ => "stop",
    }
}

fn map_openai_finish_to_anthropic(finish: &str) -> &'static str {
    match finish {
        "tool_calls" | "function_call" => "tool_use",
        "length" => "max_tokens",
        _ => "end_turn",
    }
}

#[derive(Default)]
struct ToolBuffer {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AnthBlockKind {
    Thinking,
    Text,
    ToolUse(usize),
}

struct TranslatorState {
    client: Dialect,
    provider: Dialect,
    id: String,
    model: String,
    created: i64,
    // Usage tracking across all protocols
    input_tokens: u64,
    output_tokens: u64,
    input_reported: bool,
    output_reported: bool,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    // Anthropic client block tracking
    anth_started: bool,
    anth_open_block: Option<(usize, AnthBlockKind)>,
    anth_next_index: usize,
    anth_stop_reason: Option<String>,
    // OpenAI client tracking
    openai_sent_role: bool,
    openai_finish_reason: Option<String>,
    anth_block_to_tool_idx: BTreeMap<usize, usize>,
    next_tool_idx: usize,
    // Responses client tracking
    resp_started: bool,
    resp_text_item_id: Option<String>,
    resp_text_accum: String,
    resp_tools: BTreeMap<usize, ToolBuffer>,
    resp_next_output_index: usize,
    resp_tool_output_indices: BTreeMap<usize, usize>,
    completed_response: Option<Value>,
}

impl TranslatorState {
    fn new(client: Dialect, provider: Dialect, id: String, model: String) -> Self {
        Self {
            client,
            provider,
            id,
            model,
            created: now_seconds() as i64,
            input_tokens: 0,
            output_tokens: 0,
            input_reported: false,
            output_reported: false,
            cache_read_tokens: None,
            cache_write_tokens: None,
            anth_started: false,
            anth_open_block: None,
            anth_next_index: 0,
            anth_stop_reason: None,
            openai_sent_role: false,
            openai_finish_reason: None,
            anth_block_to_tool_idx: BTreeMap::new(),
            next_tool_idx: 0,
            resp_started: false,
            resp_text_item_id: None,
            resp_text_accum: String::new(),
            resp_tools: BTreeMap::new(),
            resp_next_output_index: 0,
            resp_tool_output_indices: BTreeMap::new(),
            completed_response: None,
        }
    }

    fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    fn update_usage_from_value(&mut self, value: &Value) {
        let read_cache = super::super::usage::stream_cache_tokens;
        match self.provider {
            Dialect::Anthropic => {
                for u in [
                    value.get("message").and_then(|m| m.get("usage")),
                    value.get("usage"),
                ]
                .into_iter()
                .flatten()
                {
                    if let Some(i) = u.get("input_tokens").and_then(Value::as_u64) {
                        self.input_tokens = i;
                        self.input_reported = true;
                    }
                    if let Some(o) = u.get("output_tokens").and_then(Value::as_u64) {
                        self.output_tokens = o;
                        self.output_reported = true;
                    }
                    let (r, w) = read_cache(u);
                    if let Some(v) = r {
                        self.cache_read_tokens = Some(v);
                    }
                    if let Some(v) = w {
                        self.cache_write_tokens = Some(v);
                    }
                }
            }
            Dialect::OpenAi => {
                if let Some(u) = value.get("usage") {
                    if let Some(i) = u.get("prompt_tokens").and_then(Value::as_u64) {
                        self.input_tokens = i;
                        self.input_reported = true;
                    }
                    if let Some(o) = u.get("completion_tokens").and_then(Value::as_u64) {
                        self.output_tokens = o;
                        self.output_reported = true;
                    }
                    let (r, w) = read_cache(u);
                    if let Some(v) = r {
                        self.cache_read_tokens = Some(v);
                    }
                    if let Some(v) = w {
                        self.cache_write_tokens = Some(v);
                    }
                }
            }
            Dialect::Responses => {
                let u = value
                    .get("response")
                    .and_then(|r| r.get("usage"))
                    .or_else(|| value.get("usage"));
                if let Some(u) = u {
                    if let Some(i) = u.get("input_tokens").and_then(Value::as_u64) {
                        self.input_tokens = i;
                        self.input_reported = true;
                    }
                    if let Some(o) = u.get("output_tokens").and_then(Value::as_u64) {
                        self.output_tokens = o;
                        self.output_reported = true;
                    }
                    let (r, w) = read_cache(u);
                    if let Some(v) = r {
                        self.cache_read_tokens = Some(v);
                    }
                    if let Some(v) = w {
                        self.cache_write_tokens = Some(v);
                    }
                }
            }
        }
    }

    /// Rebuild provider-native usage from streamed events and normalize it through the
    /// same authority as non-streaming responses so cache accounting matches exactly.
    fn usage_sample(&self) -> super::super::usage::ApiKeyUsageSample {
        use super::super::usage::ApiKeyUsageSample;
        let mut usage = Map::new();
        match self.provider {
            Dialect::Anthropic => {
                // Anthropic `input_tokens` is the uncached residual; cache read/write are additive.
                if self.input_reported {
                    usage.insert("input_tokens".into(), Value::from(self.input_tokens));
                }
                if self.output_reported {
                    usage.insert("output_tokens".into(), Value::from(self.output_tokens));
                }
                if let Some(v) = self.cache_read_tokens {
                    usage.insert("cache_read_input_tokens".into(), Value::from(v));
                }
                if let Some(v) = self.cache_write_tokens {
                    usage.insert("cache_creation_input_tokens".into(), Value::from(v));
                }
            }
            Dialect::OpenAi => {
                if self.input_reported {
                    usage.insert("prompt_tokens".into(), Value::from(self.input_tokens));
                }
                if self.output_reported {
                    usage.insert("completion_tokens".into(), Value::from(self.output_tokens));
                }
                if let Some(v) = self.cache_read_tokens {
                    usage.insert(
                        "prompt_tokens_details".into(),
                        json!({ "cached_tokens": v }),
                    );
                }
                if let Some(v) = self.cache_write_tokens {
                    usage.insert("cache_write_tokens".into(), Value::from(v));
                }
            }
            Dialect::Responses => {
                if self.input_reported {
                    usage.insert("input_tokens".into(), Value::from(self.input_tokens));
                }
                if self.output_reported {
                    usage.insert("output_tokens".into(), Value::from(self.output_tokens));
                }
                if self.cache_read_tokens.is_some() || self.cache_write_tokens.is_some() {
                    let mut details = Map::new();
                    if let Some(v) = self.cache_read_tokens {
                        details.insert("cached_tokens".into(), Value::from(v));
                    }
                    usage.insert("input_tokens_details".into(), Value::Object(details));
                }
                if let Some(v) = self.cache_write_tokens {
                    usage.insert("cache_write_tokens".into(), Value::from(v));
                }
            }
        }
        if usage.is_empty() {
            return ApiKeyUsageSample::default();
        }
        ApiKeyUsageSample::from_raw_usage(&Value::Object(usage))
    }

    fn initial_frames(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        if self.client == Dialect::Anthropic && self.provider != Dialect::Anthropic {
            self.anth_started = true;
            out.push(anthropic_start(&self.id, &self.model));
        } else if self.client == Dialect::Responses && self.provider != Dialect::Responses {
            self.resp_started = true;
            out.push(data_frame(
                Some("response.created"),
                &json!({
                    "type": "response.created",
                    "response": {
                        "id": self.id,
                        "object": "response",
                        "created_at": self.created,
                        "status": "in_progress",
                        "model": self.model,
                        "output": [],
                    }
                }),
            ));
            out.push(data_frame(
                Some("response.in_progress"),
                &json!({
                    "type": "response.in_progress",
                    "response": {
                        "id": self.id,
                        "object": "response",
                        "created_at": self.created,
                        "status": "in_progress",
                        "model": self.model,
                        "output": [],
                    }
                }),
            ));
        }
        out
    }

    fn translate_event(&mut self, value: &Value) -> Vec<Bytes> {
        self.update_usage_from_value(value);
        match (self.client, self.provider) {
            (Dialect::OpenAi, Dialect::Anthropic) => self.anthropic_to_openai(value),
            (Dialect::Anthropic, Dialect::OpenAi) => self.openai_to_anthropic(value),
            (Dialect::Responses, Dialect::OpenAi) => self.openai_to_responses(value),
            (Dialect::Responses, Dialect::Anthropic) => self.anthropic_to_responses(value),
            (Dialect::OpenAi, Dialect::Responses) => self.responses_to_openai(value),
            (Dialect::Anthropic, Dialect::Responses) => self.responses_to_anthropic(value),
            _ => Vec::new(),
        }
    }

    fn openai_chunk(&mut self, delta: Value, finish_reason: Option<&str>) -> Bytes {
        let mut delta_obj = delta.as_object().cloned().unwrap_or_default();
        if !self.openai_sent_role && finish_reason.is_none() {
            delta_obj.insert("role".into(), Value::String("assistant".into()));
            self.openai_sent_role = true;
        }
        data_frame(
            None,
            &json!({
                "id": self.id,
                "object": "chat.completion.chunk",
                "created": self.created,
                "model": self.model,
                "choices": [{
                    "index": 0,
                    "delta": Value::Object(delta_obj),
                    "finish_reason": finish_reason,
                }],
            }),
        )
    }

    fn anthropic_to_openai(&mut self, value: &Value) -> Vec<Bytes> {
        let mut out = Vec::new();
        let event_type = value["type"].as_str().unwrap_or_default();
        match event_type {
            "content_block_start" => {
                let block_idx = value["index"].as_u64().unwrap_or(0) as usize;
                let cb = &value["content_block"];
                if cb["type"].as_str() == Some("tool_use") {
                    let tool_idx = self.next_tool_idx;
                    self.next_tool_idx += 1;
                    self.anth_block_to_tool_idx.insert(block_idx, tool_idx);
                    let id = cb["id"].as_str().unwrap_or("call_0");
                    let name = cb["name"].as_str().unwrap_or("");
                    out.push(self.openai_chunk(
                        json!({
                            "tool_calls": [{
                                "index": tool_idx,
                                "id": id,
                                "type": "function",
                                "function": { "name": name, "arguments": "" }
                            }]
                        }),
                        None,
                    ));
                }
            }
            "content_block_delta" => {
                let block_idx = value["index"].as_u64().unwrap_or(0) as usize;
                let delta = &value["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(text) = delta["text"].as_str() {
                            out.push(self.openai_chunk(json!({ "content": text }), None));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(thinking) = delta["thinking"].as_str() {
                            out.push(
                                self.openai_chunk(json!({ "reasoning_content": thinking }), None),
                            );
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = delta["partial_json"].as_str() {
                            let tool_idx =
                                *self.anth_block_to_tool_idx.get(&block_idx).unwrap_or(&0);
                            out.push(self.openai_chunk(
                                json!({
                                    "tool_calls": [{
                                        "index": tool_idx,
                                        "function": { "arguments": partial }
                                    }]
                                }),
                                None,
                            ));
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(stop) = value["delta"]["stop_reason"].as_str() {
                    let finish = map_anthropic_stop_to_openai(stop);
                    self.openai_finish_reason = Some(finish.to_owned());
                }
            }
            _ => {}
        }
        out
    }

    fn close_anthropic_block(&mut self, out: &mut Vec<Bytes>) {
        if let Some((idx, _)) = self.anth_open_block.take() {
            out.push(data_frame(
                Some("content_block_stop"),
                &json!({ "type": "content_block_stop", "index": idx }),
            ));
        }
    }

    fn ensure_anthropic_block(
        &mut self,
        kind: AnthBlockKind,
        content_block: Value,
        out: &mut Vec<Bytes>,
    ) -> usize {
        if let Some((idx, open_kind)) = self.anth_open_block {
            if open_kind == kind {
                return idx;
            }
            self.close_anthropic_block(out);
        }
        let idx = self.anth_next_index;
        self.anth_next_index += 1;
        self.anth_open_block = Some((idx, kind));
        out.push(data_frame(
            Some("content_block_start"),
            &json!({
                "type": "content_block_start",
                "index": idx,
                "content_block": content_block,
            }),
        ));
        idx
    }

    fn openai_to_anthropic(&mut self, value: &Value) -> Vec<Bytes> {
        let mut out = Vec::new();
        let choice = &value["choices"][0];
        let delta = &choice["delta"];

        if let Some(thinking) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .and_then(Value::as_str)
        {
            if !thinking.is_empty() {
                let idx = self.ensure_anthropic_block(
                    AnthBlockKind::Thinking,
                    json!({"type": "thinking", "thinking": ""}),
                    &mut out,
                );
                out.push(data_frame(
                    Some("content_block_delta"),
                    &json!({
                        "type": "content_block_delta",
                        "index": idx,
                        "delta": { "type": "thinking_delta", "thinking": thinking },
                    }),
                ));
            }
        }
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            if !text.is_empty() {
                let idx = self.ensure_anthropic_block(
                    AnthBlockKind::Text,
                    json!({"type": "text", "text": ""}),
                    &mut out,
                );
                out.push(data_frame(
                    Some("content_block_delta"),
                    &json!({
                        "type": "content_block_delta",
                        "index": idx,
                        "delta": { "type": "text_delta", "text": text },
                    }),
                ));
            }
        }
        if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let tool_idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let id = tc.get("id").and_then(Value::as_str).unwrap_or("");
                let name = tc["function"]
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let args = tc["function"]
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let block_idx = self.ensure_anthropic_block(
                    AnthBlockKind::ToolUse(tool_idx),
                    json!({
                        "type": "tool_use",
                        "id": if id.is_empty() { format!("toolu_{tool_idx}") } else { id.to_owned() },
                        "name": name,
                        "input": {},
                    }),
                    &mut out,
                );
                if !args.is_empty() {
                    out.push(data_frame(
                        Some("content_block_delta"),
                        &json!({
                            "type": "content_block_delta",
                            "index": block_idx,
                            "delta": { "type": "input_json_delta", "partial_json": args },
                        }),
                    ));
                }
            }
        }
        if let Some(finish) = choice.get("finish_reason").and_then(Value::as_str) {
            if !finish.trim().is_empty() {
                self.anth_stop_reason = Some(map_openai_finish_to_anthropic(finish).to_owned());
            }
        }
        out
    }

    fn emit_responses_text_delta(&mut self, text: &str, out: &mut Vec<Bytes>) {
        if text.is_empty() {
            return;
        }
        let item_id = if let Some(ref existing) = self.resp_text_item_id {
            existing.clone()
        } else {
            let id = format!("msg_{}", self.id);
            let output_idx = self.resp_next_output_index;
            self.resp_next_output_index += 1;
            self.resp_text_item_id = Some(id.clone());
            out.push(data_frame(
                Some("response.output_item.added"),
                &json!({
                    "type": "response.output_item.added",
                    "output_index": output_idx,
                    "item": {
                        "id": id,
                        "type": "message",
                        "role": "assistant",
                        "status": "in_progress",
                        "content": [],
                    }
                }),
            ));
            out.push(data_frame(
                Some("response.content_part.added"),
                &json!({
                    "type": "response.content_part.added",
                    "item_id": id,
                    "output_index": output_idx,
                    "content_index": 0,
                    "part": { "type": "output_text", "text": "", "annotations": [] }
                }),
            ));
            id
        };
        self.resp_text_accum.push_str(text);
        out.push(data_frame(
            Some("response.output_text.delta"),
            &json!({
                "type": "response.output_text.delta",
                "item_id": item_id,
                "output_index": 0,
                "content_index": 0,
                "delta": text,
            }),
        ));
    }

    fn emit_responses_tool_delta(
        &mut self,
        tool_idx: usize,
        id: Option<&str>,
        name: Option<&str>,
        args_delta: &str,
        out: &mut Vec<Bytes>,
    ) {
        let is_new = !self.resp_tools.contains_key(&tool_idx);
        let entry = self.resp_tools.entry(tool_idx).or_default();
        if let Some(id_str) = id.filter(|s| !s.is_empty()) {
            entry.id = id_str.to_owned();
        } else if entry.id.is_empty() {
            entry.id = format!("call_{tool_idx}");
        }
        if let Some(name_str) = name.filter(|s| !s.is_empty()) {
            entry.name = name_str.to_owned();
        }
        let call_id = entry.id.clone();
        let fn_name = entry.name.clone();
        let output_idx = if is_new {
            let oi = self.resp_next_output_index;
            self.resp_next_output_index += 1;
            self.resp_tool_output_indices.insert(tool_idx, oi);
            out.push(data_frame(
                Some("response.output_item.added"),
                &json!({
                    "type": "response.output_item.added",
                    "output_index": oi,
                    "item": {
                        "id": format!("fc_{call_id}"),
                        "type": "function_call",
                        "call_id": call_id,
                        "name": fn_name,
                        "arguments": "",
                        "status": "in_progress",
                    }
                }),
            ));
            oi
        } else {
            *self.resp_tool_output_indices.get(&tool_idx).unwrap_or(&0)
        };
        if !args_delta.is_empty() {
            if let Some(buf) = self.resp_tools.get_mut(&tool_idx) {
                buf.arguments.push_str(args_delta);
            }
            out.push(data_frame(
                Some("response.function_call_arguments.delta"),
                &json!({
                    "type": "response.function_call_arguments.delta",
                    "item_id": format!("fc_{call_id}"),
                    "output_index": output_idx,
                    "delta": args_delta,
                }),
            ));
        }
    }

    fn openai_to_responses(&mut self, value: &Value) -> Vec<Bytes> {
        let mut out = Vec::new();
        let delta = &value["choices"][0]["delta"];
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            self.emit_responses_text_delta(text, &mut out);
        }
        if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let tool_idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let id = tc.get("id").and_then(Value::as_str);
                let name = tc["function"].get("name").and_then(Value::as_str);
                let args = tc["function"]
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                self.emit_responses_tool_delta(tool_idx, id, name, args, &mut out);
            }
        }
        out
    }

    fn anthropic_to_responses(&mut self, value: &Value) -> Vec<Bytes> {
        let mut out = Vec::new();
        match value["type"].as_str().unwrap_or_default() {
            "content_block_start" => {
                let idx = value["index"].as_u64().unwrap_or(0) as usize;
                let cb = &value["content_block"];
                if cb["type"].as_str() == Some("tool_use") {
                    self.emit_responses_tool_delta(
                        idx,
                        cb["id"].as_str(),
                        cb["name"].as_str(),
                        "",
                        &mut out,
                    );
                }
            }
            "content_block_delta" => {
                let idx = value["index"].as_u64().unwrap_or(0) as usize;
                let delta = &value["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(t) = delta["text"].as_str() {
                            self.emit_responses_text_delta(t, &mut out);
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = delta["partial_json"].as_str() {
                            self.emit_responses_tool_delta(idx, None, None, partial, &mut out);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        out
    }

    fn responses_to_openai(&mut self, value: &Value) -> Vec<Bytes> {
        let mut out = Vec::new();
        match value["type"].as_str().unwrap_or_default() {
            "response.output_text.delta" => {
                if let Some(delta) = value["delta"].as_str() {
                    out.push(self.openai_chunk(json!({ "content": delta }), None));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning.delta" => {
                if let Some(delta) = value["delta"].as_str() {
                    out.push(self.openai_chunk(json!({ "reasoning_content": delta }), None));
                }
            }
            "response.output_item.added" => {
                let item = &value["item"];
                if item["type"].as_str() == Some("function_call") {
                    let oi = value["output_index"].as_u64().unwrap_or(0) as usize;
                    let tool_idx = self.next_tool_idx;
                    self.next_tool_idx += 1;
                    self.anth_block_to_tool_idx.insert(oi, tool_idx);
                    out.push(self.openai_chunk(
                        json!({
                            "tool_calls": [{
                                "index": tool_idx,
                                "id": item["call_id"].as_str().or(item["id"].as_str()).unwrap_or("call_0"),
                                "type": "function",
                                "function": {
                                    "name": item["name"].as_str().unwrap_or(""),
                                    "arguments": ""
                                }
                            }]
                        }),
                        None,
                    ));
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = value["delta"].as_str() {
                    let oi = value["output_index"].as_u64().unwrap_or(0) as usize;
                    let tool_idx = *self.anth_block_to_tool_idx.get(&oi).unwrap_or(&0);
                    out.push(self.openai_chunk(
                        json!({
                            "tool_calls": [{
                                "index": tool_idx,
                                "function": { "arguments": delta }
                            }]
                        }),
                        None,
                    ));
                }
            }
            "response.completed" => {
                let has_calls = !self.anth_block_to_tool_idx.is_empty();
                self.openai_finish_reason =
                    Some(if has_calls { "tool_calls" } else { "stop" }.to_owned());
            }
            _ => {}
        }
        out
    }

    fn responses_to_anthropic(&mut self, value: &Value) -> Vec<Bytes> {
        let mut out = Vec::new();
        match value["type"].as_str().unwrap_or_default() {
            "response.output_text.delta" => {
                if let Some(text) = value["delta"].as_str() {
                    let idx = self.ensure_anthropic_block(
                        AnthBlockKind::Text,
                        json!({"type": "text", "text": ""}),
                        &mut out,
                    );
                    out.push(data_frame(
                        Some("content_block_delta"),
                        &json!({
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": { "type": "text_delta", "text": text },
                        }),
                    ));
                }
            }
            "response.output_item.added" => {
                let item = &value["item"];
                if item["type"].as_str() == Some("function_call") {
                    let oi = value["output_index"].as_u64().unwrap_or(0) as usize;
                    self.ensure_anthropic_block(
                        AnthBlockKind::ToolUse(oi),
                        json!({
                            "type": "tool_use",
                            "id": item["call_id"].as_str().or(item["id"].as_str()).unwrap_or("toolu_0"),
                            "name": item["name"].as_str().unwrap_or(""),
                            "input": {},
                        }),
                        &mut out,
                    );
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = value["delta"].as_str() {
                    let oi = value["output_index"].as_u64().unwrap_or(0) as usize;
                    let idx = self.ensure_anthropic_block(
                        AnthBlockKind::ToolUse(oi),
                        json!({"type": "tool_use", "id": format!("toolu_{oi}"), "name": "", "input": {}}),
                        &mut out,
                    );
                    out.push(data_frame(
                        Some("content_block_delta"),
                        &json!({
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": { "type": "input_json_delta", "partial_json": delta },
                        }),
                    ));
                }
            }
            "response.completed" => {
                let has_tools =
                    matches!(self.anth_open_block, Some((_, AnthBlockKind::ToolUse(_))));
                self.anth_stop_reason =
                    Some(if has_tools { "tool_use" } else { "end_turn" }.to_owned());
            }
            _ => {}
        }
        out
    }

    fn final_frames(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        if self.client == self.provider {
            return out;
        }
        match self.client {
            Dialect::OpenAi => {
                let finish = self
                    .openai_finish_reason
                    .clone()
                    .unwrap_or_else(|| "stop".to_owned());
                out.push(self.openai_chunk(json!({}), Some(&finish)));
                if self.total_tokens() > 0 {
                    out.push(data_frame(
                        None,
                        &json!({
                            "id": self.id,
                            "object": "chat.completion.chunk",
                            "created": self.created,
                            "model": self.model,
                            "choices": [],
                            "usage": {
                                "prompt_tokens": self.input_tokens,
                                "completion_tokens": self.output_tokens,
                                "total_tokens": self.total_tokens(),
                            }
                        }),
                    ));
                }
            }
            Dialect::Anthropic => {
                self.close_anthropic_block(&mut out);
                let stop_reason = self
                    .anth_stop_reason
                    .clone()
                    .unwrap_or_else(|| "end_turn".to_owned());
                out.push(data_frame(
                    Some("message_delta"),
                    &json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": stop_reason, "stop_sequence": Value::Null },
                        "usage": {
                            "input_tokens": self.input_tokens,
                            "output_tokens": self.output_tokens,
                        }
                    }),
                ));
                out.push(data_frame(
                    Some("message_stop"),
                    &json!({ "type": "message_stop" }),
                ));
            }
            Dialect::Responses => {
                let mut output_items = Vec::new();
                if let Some(ref item_id) = self.resp_text_item_id {
                    let text = self.resp_text_accum.clone();
                    out.push(data_frame(
                        Some("response.output_text.done"),
                        &json!({
                            "type": "response.output_text.done",
                            "item_id": item_id,
                            "output_index": 0,
                            "content_index": 0,
                            "text": text,
                        }),
                    ));
                    let msg_item = json!({
                        "id": item_id,
                        "type": "message",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{ "type": "output_text", "text": text, "annotations": [] }],
                    });
                    out.push(data_frame(
                        Some("response.output_item.done"),
                        &json!({
                            "type": "response.output_item.done",
                            "output_index": 0,
                            "item": msg_item,
                        }),
                    ));
                    output_items.push(msg_item);
                }
                for (tool_idx, buf) in &self.resp_tools {
                    let oi = *self.resp_tool_output_indices.get(tool_idx).unwrap_or(&0);
                    let fc_id = format!("fc_{}", buf.id);
                    out.push(data_frame(
                        Some("response.function_call_arguments.done"),
                        &json!({
                            "type": "response.function_call_arguments.done",
                            "item_id": fc_id,
                            "output_index": oi,
                            "arguments": buf.arguments,
                        }),
                    ));
                    let fc_item = json!({
                        "id": fc_id,
                        "type": "function_call",
                        "call_id": buf.id,
                        "name": buf.name,
                        "arguments": buf.arguments,
                        "status": "completed",
                    });
                    out.push(data_frame(
                        Some("response.output_item.done"),
                        &json!({
                            "type": "response.output_item.done",
                            "output_index": oi,
                            "item": fc_item,
                        }),
                    ));
                    output_items.push(fc_item);
                }
                let completed_response = json!({
                    "id": self.id,
                    "object": "response",
                    "created_at": self.created,
                    "status": "completed",
                    "model": self.model,
                    "output": output_items,
                    "output_text": self.resp_text_accum,
                    "usage": {
                        "input_tokens": self.input_tokens,
                        "output_tokens": self.output_tokens,
                        "total_tokens": self.total_tokens(),
                    }
                });
                self.completed_response = Some(completed_response.clone());
                out.push(data_frame(
                    Some("response.completed"),
                    &json!({
                        "type": "response.completed",
                        "response": completed_response,
                    }),
                ));
            }
        }
        out
    }
}

pub(super) async fn relay_opened(
    client: Dialect,
    provider: Dialect,
    id: String,
    model: String,
    opened: OpenedStreamResponse,
    sender: mpsc::Sender<Bytes>,
    on_usage: Option<Arc<dyn Fn(super::super::usage::ApiKeyUsageSample) + Send + Sync>>,
    on_complete: Option<Arc<dyn Fn(Value) + Send + Sync>>,
) {
    const MALFORMED: &str = "Provider returned an invalid streaming event.";
    const PROVIDER_ERROR: &str = "Provider returned a streaming error.";
    const DONE: &[u8] = b"data: [DONE]\n\n";

    let mut state = TranslatorState::new(client, provider, id, model);
    for frame in state.initial_frames() {
        if sender.send(frame).await.is_err() {
            return;
        }
    }

    let mut framer =
        SseFramer::new(MAX_SSE_EVENT_BYTES).expect("the provider SSE event limit is positive");
    let (line_sender, mut lines) = mpsc::channel::<String>(64);
    let mut transport =
        crate::spawn_task(async move { opened.stream_lines_into(line_sender).await });
    let mut completed = false;
    let mut terminal = None;
    let mut terminal_update = None;
    let mut passthrough_completed_response: Option<Value> = None;
    let mut error: Option<String> = None;

    'relay: while let Some(mut line) = tokio::select! {
        _ = sender.closed() => {
            transport.abort();
            return;
        }
        line = lines.recv() => line,
    } {
        line.push('\n');
        let Ok(events) = framer.feed(line.into_bytes()) else {
            error = Some(MALFORMED.to_owned());
            break;
        };
        if framer.drain_issues().count != 0 {
            error = Some(MALFORMED.to_owned());
            break;
        }
        for mut event in events {
            let data = event.data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
                error = Some(MALFORMED.to_owned());
                break 'relay;
            };
            let event_type = value["type"].as_str().unwrap_or_default();
            if event.event == "error"
                || !value["error"].is_null()
                || event_type == "error"
                || event_type == "response.failed"
            {
                error = Some(PROVIDER_ERROR.to_owned());
                break 'relay;
            }
            let finished = match provider {
                Dialect::OpenAi => value["choices"][0]["finish_reason"]
                    .as_str()
                    .is_some_and(|reason| !reason.trim().is_empty()),
                Dialect::Anthropic => event_type == "message_stop",
                Dialect::Responses => {
                    matches!(event_type, "response.completed" | "response.incomplete")
                }
            };
            completed |= finished;

            if client == provider {
                state.update_usage_from_value(&value);
                if provider == Dialect::Responses
                    && matches!(event_type, "response.completed" | "response.incomplete")
                    && value["response"].is_object()
                {
                    passthrough_completed_response = Some(value["response"].clone());
                }
                if matches!(provider, Dialect::Anthropic | Dialect::Responses)
                    && event.event.is_empty()
                    && !event_type.is_empty()
                {
                    event.event = event_type.to_owned();
                }
                let frame = encode_event(&event);
                if finished {
                    terminal = Some(frame);
                    continue;
                }
                if (provider == Dialect::Anthropic
                    && event_type == "message_delta"
                    && !value["delta"]["stop_reason"].is_null())
                    || (provider == Dialect::OpenAi && completed && value["usage"].is_object())
                {
                    terminal_update = Some(frame);
                    continue;
                }
                if sender.send(frame).await.is_err() {
                    transport.abort();
                    return;
                }
            } else {
                for frame in state.translate_event(&value) {
                    if sender.send(frame).await.is_err() {
                        transport.abort();
                        return;
                    }
                }
            }
        }
    }
    drop(lines);

    let failure = if let Some(error) = error {
        transport.abort();
        Some(error)
    } else {
        framer.finalize();
        let framing_failed = framer.drain_issues().count != 0;
        let result = tokio::select! {
            _ = sender.closed() => {
                transport.abort();
                return;
            }
            result = &mut transport => result,
        };
        provider_stream_failure(result, completed && !framing_failed)
    };
    if let Some(failure) = failure {
        if sender.send(stream_error(client, &failure)).await.is_ok() && client == Dialect::OpenAi {
            let _ = sender.send(Bytes::from_static(DONE)).await;
        }
        return;
    }

    if let Some(cb) = on_usage {
        cb(state.usage_sample());
    }

    if client == provider {
        if let (Some(cb), Some(resp_obj)) = (on_complete, passthrough_completed_response) {
            cb(resp_obj);
        }
        match client {
            Dialect::OpenAi => {
                for frame in [terminal, terminal_update].into_iter().flatten() {
                    if sender.send(frame).await.is_err() {
                        return;
                    }
                }
                let _ = sender.send(Bytes::from_static(DONE)).await;
            }
            Dialect::Anthropic => {
                for frame in [terminal_update, terminal].into_iter().flatten() {
                    if sender.send(frame).await.is_err() {
                        return;
                    }
                }
            }
            Dialect::Responses => {
                if let Some(frame) = terminal {
                    let _ = sender.send(frame).await;
                }
            }
        }
    } else {
        for frame in state.final_frames() {
            if sender.send(frame).await.is_err() {
                return;
            }
        }
        if let (Some(cb), Some(resp_obj)) = (on_complete, state.completed_response.take()) {
            cb(resp_obj);
        }
        if client == Dialect::OpenAi {
            let _ = sender.send(Bytes::from_static(DONE)).await;
        }
    }
}

fn anthropic_start(id: &str, model: &str) -> Bytes {
    data_frame(
        Some("message_start"),
        &json!({
            "type": "message_start",
            "message": {
                "id": id,
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": model,
                "stop_reason": Value::Null,
                "usage": { "input_tokens": 0, "output_tokens": 0 },
            },
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::usage::ApiKeyUsageSample;

    fn state(provider: Dialect) -> TranslatorState {
        TranslatorState::new(
            Dialect::OpenAi,
            provider,
            "id".to_owned(),
            "model".to_owned(),
        )
    }

    fn state_for(client: Dialect, provider: Dialect) -> TranslatorState {
        TranslatorState::new(client, provider, "id".to_owned(), "model".to_owned())
    }

    fn data_payloads(frames: &[Bytes]) -> Vec<Value> {
        frames
            .iter()
            .filter_map(|frame| {
                let text = std::str::from_utf8(frame).ok()?;
                let payload = text.lines().find_map(|line| line.strip_prefix("data: "))?;
                serde_json::from_str(payload).ok()
            })
            .collect()
    }

    #[test]
    fn anthropic_stream_cache_usage_matches_non_stream() {
        let mut st = state(Dialect::Anthropic);
        st.update_usage_from_value(&json!({
            "type": "message_start",
            "message": {
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 1,
                    "cache_read_input_tokens": 100,
                    "cache_creation_input_tokens": 5
                }
            }
        }));
        st.update_usage_from_value(&json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn" },
            "usage": { "output_tokens": 20 }
        }));
        let non_stream = json!({
            "input_tokens": 10,
            "output_tokens": 20,
            "cache_read_input_tokens": 100,
            "cache_creation_input_tokens": 5
        });
        let expected = ApiKeyUsageSample::from_raw_usage(&non_stream);
        let got = st.usage_sample();
        assert_eq!(got, expected);
        // Anthropic input_tokens is the uncached residual: never subtract cache_read again.
        assert_eq!(got.input_tokens, Some(10));
        assert_eq!(got.output_tokens, Some(20));
        assert_eq!(got.cache_read_tokens, Some(100));
        assert_eq!(got.cache_write_tokens, Some(5));
        assert_eq!(got.uncached_input_tokens, Some(10));
        assert_eq!(got.total_tokens, 135);
        // Client-facing frame total is input 10 + output 20 = 30; cache read/write (100/5)
        // are additive accounting only and must never be double-counted into total_tokens.
        assert_eq!(st.total_tokens(), 30);
        assert_ne!(st.total_tokens(), got.total_tokens);
    }

    #[test]
    fn translated_frames_report_input_plus_output_total_without_cache_double_count() {
        // Anthropic provider -> OpenAI client: 10 input, 20 output, 100 cache read, 5 cache write.
        let mut st = state_for(Dialect::OpenAi, Dialect::Anthropic);
        st.update_usage_from_value(&json!({
            "type": "message_start",
            "message": {
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 1,
                    "cache_read_input_tokens": 100,
                    "cache_creation_input_tokens": 5
                }
            }
        }));
        assert_eq!(st.total_tokens(), 11);
        st.update_usage_from_value(&json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn" },
            "usage": { "output_tokens": 20 }
        }));
        assert_eq!(st.total_tokens(), 30);
        let frames = st.final_frames();
        let usage = data_payloads(&frames)
            .into_iter()
            .find_map(|payload| payload.get("usage").cloned())
            .expect("translated OpenAI stream must emit a usage chunk");
        assert_eq!(usage["prompt_tokens"], 10);
        assert_eq!(usage["completion_tokens"], 20);
        assert_eq!(usage["total_tokens"], 30);
        // Persisted accounting still carries the additive cache split (10 + 5 + 100 + 20).
        assert_eq!(st.usage_sample().total_tokens, 135);

        // Anthropic provider -> Responses client: same 10/20/30 frame total.
        let mut resp = state_for(Dialect::Responses, Dialect::Anthropic);
        resp.update_usage_from_value(&json!({
            "message": {
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 20,
                    "cache_read_input_tokens": 100,
                    "cache_creation_input_tokens": 5
                }
            }
        }));
        let frames = resp.final_frames();
        let completed = data_payloads(&frames)
            .into_iter()
            .find(|payload| payload["type"] == "response.completed")
            .expect("translated Responses stream must emit response.completed");
        assert_eq!(completed["response"]["usage"]["input_tokens"], 10);
        assert_eq!(completed["response"]["usage"]["output_tokens"], 20);
        assert_eq!(completed["response"]["usage"]["total_tokens"], 30);

        // OpenAI provider with cache read/write: total stays prompt + completion (1050),
        // not prompt + completion + cache (1750) and not uncached + completion (350).
        let mut oai = state_for(Dialect::OpenAi, Dialect::OpenAi);
        oai.update_usage_from_value(&json!({
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 50,
                "total_tokens": 1050,
                "cache_write_tokens": 100,
                "prompt_tokens_details": { "cached_tokens": 600 }
            }
        }));
        assert_eq!(oai.total_tokens(), 1050);
        let sample = oai.usage_sample();
        assert_eq!(sample.total_tokens, 1050);
        assert_eq!(sample.uncached_input_tokens, Some(300));
    }

    #[test]
    fn stream_null_cache_fields_stay_unknown_while_reported_zero_stays_known() {
        // Explicit nulls are unknown, never coerced into reported zeros.
        let mut unknown = state(Dialect::OpenAi);
        unknown.update_usage_from_value(&json!({
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "cache_read_tokens": null,
                "cache_write_tokens": null,
                "prompt_tokens_details": { "cached_tokens": null }
            }
        }));
        let got = unknown.usage_sample();
        assert_eq!(got.input_tokens, Some(100));
        assert_eq!(got.output_tokens, Some(20));
        assert_eq!(got.cache_read_tokens, None);
        assert_eq!(got.cache_write_tokens, None);
        assert_eq!(got.uncached_input_tokens, Some(100));
        assert_eq!(got.total_tokens, 120);
        assert_eq!(unknown.total_tokens(), 120);

        // Explicit zeros are reported and stay Some(0), distinguishable from missing.
        let mut zeros = state(Dialect::OpenAi);
        zeros.update_usage_from_value(&json!({
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "prompt_tokens_details": { "cached_tokens": 0 },
                "cache_write_tokens": 0
            }
        }));
        let got = zeros.usage_sample();
        assert_eq!(got.cache_read_tokens, Some(0));
        assert_eq!(got.cache_write_tokens, Some(0));
        assert_eq!(got.uncached_input_tokens, Some(100));
        assert_eq!(got.total_tokens, 120);
        assert_eq!(zeros.total_tokens(), 120);
    }

    #[test]
    fn openai_stream_cache_usage_matches_non_stream_and_subtracts_read_and_write() {
        let mut st = state(Dialect::OpenAi);
        let non_stream = json!({
            "prompt_tokens": 1000,
            "completion_tokens": 50,
            "total_tokens": 1050,
            "cache_write_tokens": 100,
            "prompt_tokens_details": { "cached_tokens": 600 }
        });
        st.update_usage_from_value(&json!({ "usage": non_stream.clone() }));
        let expected = ApiKeyUsageSample::from_raw_usage(&non_stream);
        let got = st.usage_sample();
        assert_eq!(got, expected);
        assert_eq!(got.input_tokens, Some(1000));
        assert_eq!(got.output_tokens, Some(50));
        assert_eq!(got.cache_read_tokens, Some(600));
        assert_eq!(got.cache_write_tokens, Some(100));
        assert_eq!(got.uncached_input_tokens, Some(300));
        assert_eq!(got.total_tokens, 1050);
    }

    #[test]
    fn responses_stream_cache_usage_matches_non_stream() {
        let mut st = state(Dialect::Responses);
        let non_stream = json!({
            "input_tokens": 1000,
            "output_tokens": 50,
            "total_tokens": 1050,
            "input_tokens_details": { "cached_tokens": 600 }
        });
        st.update_usage_from_value(&json!({ "response": { "usage": non_stream.clone() } }));
        let expected = ApiKeyUsageSample::from_raw_usage(&non_stream);
        let got = st.usage_sample();
        assert_eq!(got, expected);
        assert_eq!(got.input_tokens, Some(1000));
        assert_eq!(got.output_tokens, Some(50));
        assert_eq!(got.cache_read_tokens, Some(600));
        assert_eq!(got.cache_write_tokens, None);
        assert_eq!(got.uncached_input_tokens, Some(400));
        assert_eq!(got.total_tokens, 1050);
    }

    #[test]
    fn stream_reads_all_shared_cache_read_aliases() {
        let cases = [
            json!({ "prompt_cache_hit_tokens": 600u64 }),
            json!({ "cached_tokens": 600u64 }),
            json!({ "effectiveCachedTokens": 600u64 }),
            json!({ "cached_content_token_count": 600u64 }),
            json!({ "cachedContentTokenCount": 600u64 }),
            json!({ "cacheReadTokens": 600u64 }),
            json!({ "cache_read_tokens": 600u64 }),
            json!({ "prompt_tokens_details": { "cached_tokens": 600u64 } }),
            json!({ "input_tokens_details": { "cached_tokens": 600u64 } }),
        ];
        for extra in cases {
            let mut st = state(Dialect::OpenAi);
            let mut usage = json!({ "prompt_tokens": 1000u64, "completion_tokens": 10u64 });
            for (key, value) in extra.as_object().unwrap() {
                usage[key] = value.clone();
            }
            st.update_usage_from_value(&json!({ "usage": usage.clone() }));
            let expected = ApiKeyUsageSample::from_raw_usage(&usage);
            let got = st.usage_sample();
            assert_eq!(got, expected, "alias mismatch for {extra}");
            assert_eq!(
                got.cache_read_tokens,
                Some(600),
                "alias mismatch for {extra}"
            );
            assert_eq!(got.cache_write_tokens, None, "alias mismatch for {extra}");
            assert_eq!(
                got.uncached_input_tokens,
                Some(400),
                "alias mismatch for {extra}"
            );
        }
    }

    #[test]
    fn stream_reads_all_shared_cache_write_aliases() {
        let cases = [
            json!({ "cache_write_tokens": 100u64 }),
            json!({ "cacheWriteTokens": 100u64 }),
            json!({ "prompt_tokens_details": { "cache_write_tokens": 100u64 } }),
            json!({ "prompt_tokens_details": { "cache_creation_input_tokens": 100u64 } }),
            json!({ "input_tokens_details": { "cache_write_tokens": 100u64 } }),
            json!({ "input_tokens_details": { "cache_creation_input_tokens": 100u64 } }),
        ];
        for extra in cases {
            let mut st = state(Dialect::OpenAi);
            let mut usage = json!({ "prompt_tokens": 1000u64, "completion_tokens": 10u64 });
            for (key, value) in extra.as_object().unwrap() {
                usage[key] = value.clone();
            }
            st.update_usage_from_value(&json!({ "usage": usage.clone() }));
            let expected = ApiKeyUsageSample::from_raw_usage(&usage);
            let got = st.usage_sample();
            assert_eq!(got, expected, "alias mismatch for {extra}");
            assert_eq!(
                got.cache_write_tokens,
                Some(100),
                "alias mismatch for {extra}"
            );
            assert_eq!(
                got.uncached_input_tokens,
                Some(900),
                "alias mismatch for {extra}"
            );
        }
    }

    #[test]
    fn anthropic_stream_reads_flat_and_nested_cache_aliases_without_double_subtraction() {
        let mut st = state(Dialect::Anthropic);
        st.update_usage_from_value(&json!({
            "message": {
                "usage": {
                    "input_tokens": 10u64,
                    "output_tokens": 20u64,
                    "cache_read_tokens": 100u64,
                    "cache_creation_input_tokens": 5u64
                }
            }
        }));
        let got = st.usage_sample();
        assert_eq!(got.input_tokens, Some(10));
        assert_eq!(got.cache_read_tokens, Some(100));
        assert_eq!(got.cache_write_tokens, Some(5));
        assert_eq!(got.uncached_input_tokens, Some(10));
        assert_eq!(got.total_tokens, 135);

        // The Anthropic residual key also parses as a cache-read alias without double subtraction.
        let mut residual = state(Dialect::Anthropic);
        residual.update_usage_from_value(&json!({
            "message": {
                "usage": {
                    "input_tokens": 10u64,
                    "output_tokens": 20u64,
                    "cache_read_input_tokens": 100u64
                }
            }
        }));
        let got = residual.usage_sample();
        assert_eq!(got.cache_read_tokens, Some(100));
        assert_eq!(got.cache_write_tokens, None);
        assert_eq!(got.uncached_input_tokens, Some(10));
        assert_eq!(got.total_tokens, 130);
    }

    #[test]
    fn stream_without_cache_fields_keeps_them_unknown_and_empty_stream_is_default() {
        let mut st = state(Dialect::OpenAi);
        st.update_usage_from_value(&json!({
            "usage": { "prompt_tokens": 100, "completion_tokens": 20 }
        }));
        let got = st.usage_sample();
        assert_eq!(got.input_tokens, Some(100));
        assert_eq!(got.output_tokens, Some(20));
        assert_eq!(got.cache_read_tokens, None);
        assert_eq!(got.cache_write_tokens, None);
        assert_eq!(got.uncached_input_tokens, Some(100));
        assert_eq!(got.total_tokens, 120);
        assert_eq!(
            state(Dialect::Anthropic).usage_sample(),
            ApiKeyUsageSample::default()
        );
        assert_eq!(
            state(Dialect::Responses).usage_sample(),
            ApiKeyUsageSample::default()
        );
        assert_eq!(
            state(Dialect::OpenAi).usage_sample(),
            ApiKeyUsageSample::default()
        );
    }
}
