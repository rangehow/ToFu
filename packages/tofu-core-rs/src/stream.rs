//! Provider stream parsing, ported from Python's production byte path:
//! `SSEByteStream` + `SSEFramer` (`packages/tofu-core-rs/src/engine`, `_sse_framer`)
//! → `SSEAccumulator.feed_event` (`packages/tofu-core-rs/src/engine`, with the Anthropic
//! and Responses translators and in-stream error classification) →
//! `finalize`, projected with `packages/tofu-core-utils/src/cost_engine.rs` usage normalisation.
//!
//! Python is the oracle: `tests/fixtures/stream_golden.json` comes from
//! `packages/tofu-xtask/src`. The request body is `{model, max_tokens}`
//! (no tools, so tool-name fragments are joined without a toolset oracle).
//! Python's process-global side effect (`_learn_model_limit`) is returned as
//! `Raised::learned_limit`. Protocol-private replay sidecars
//! (`_responses_items`, `_anthropic_content_blocks`) are not projected.
//! An input outside the port returns `Unsupported`, never guessed output.

mod anthropic;
pub(crate) mod errors;
mod framer;
mod gemini;
mod pattern;
mod py;
mod reasoning;
mod responses;
mod usage;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{json, Map, Value};

use crate::canonical::{Result, Unsupported};
use crate::wire::Protocol;

pub(crate) use anthropic::{
    verified_stream_usage as verified_anthropic_stream_usage, AnthropicBillingTracker,
    VerifiedAnthropicBilling,
};
pub use errors::{LearnedLimit, Raised};
pub(crate) use framer::MAX_SSE_EVENT_BYTES;
pub use usage::Normalized;

use anthropic::AnthropicTranslator;
use errors::{handle_sse_error, ErrorContext, Flow, Stop};
use framer::FrameRef;
use gemini::GeminiTranslator;
use py::truthy;
use responses::ResponsesTranslator;

/// One translated item: an OpenAI-shaped chunk, a zero-wrapper hot delta, or `[DONE]`.
pub(crate) enum Translated {
    Chunk(Value),
    TextDelta(String),
    ThinkingDelta(String),
    SignatureDelta(String),
    ToolArgDelta { index: usize, arguments: String },
    BlockClosed(usize),
    Done,
}

enum Translator {
    Chat,
    Anthropic(Box<AnthropicTranslator>),
    Responses(Box<ResponsesTranslator>),
    Gemini(Box<GeminiTranslator>),
}

const MAX_CONSECUTIVE_PARSE_ERRORS: u32 = 10;
pub(crate) const MAX_TOOL_CALL_INDEX: usize = 4095;
const MAX_TOOL_CALL_ID_CHARS: usize = 512;
const INTERNAL_TOOL_PREFIXES: [&str; 3] = ["antml:", "anthropic.", "__"];
const ANTHROPIC_MODEL_EVENT_TYPES: [&str; 6] = [
    "message_start",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
    "message_delta",
    "message_stop",
];
const GATEWAY_LIMIT_MAX_CHARS: usize = 120;
const GATEWAY_LIMIT_PHRASES: [&str; 8] = [
    "当前小时请求过于频繁",
    "请求过于频繁",
    "rate limit exceeded",
    "too many requests",
    "请求频率过高",
    "已达到 rate limit",
    "quota exceeded",
    "超出频率限制",
];

/// The finalized `ProviderStreamResult`, projected without nondeterministic
/// fields (trace ids, timings, request receipts, wire fingerprints).
#[derive(Debug, Clone, PartialEq)]
pub struct Finished {
    pub message: Map<String, Value>,
    pub provider_finish_reason: Option<String>,
    pub saw_done: bool,
    pub saw_finish_reason: bool,
    pub malformed_frame_count: u64,
    pub state: &'static str,
    pub model_refusal: Option<Value>,
    pub usage: Map<String, Value>,
    pub normalized: Normalized,
    pub convention: &'static str,
    pub split_input: (i64, i64),
    /// Opaque Responses API `reasoning` items carrying `encrypted_content`
    /// (captured from `response.output_item.done` / `response.completed`) so
    /// multi-round tool loops can replay them losslessly into `input[]` without
    /// altering `Finished.message` or golden stream projections.
    pub responses_reasoning_items: Vec<Value>,
    /// Ordered, provider-private output for a stateless Persistent tool round.
    pub(crate) responses_persistent_output: Option<Value>,
}

impl Finished {
    /// The tuple-compatibility finish reason (`stop` when none was seen).
    pub fn finish_reason(&self) -> &str {
        self.provider_finish_reason.as_deref().unwrap_or("stop")
    }

    /// `_refusal.is_model_refusal`.
    pub fn is_model_refusal(&self) -> bool {
        self.state == "provider_finished" && self.finish_reason() == "content_filter"
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StreamOutcome {
    Raised(Raised),
    Finished(Box<Finished>),
}

impl StreamOutcome {
    /// The golden-fixture projection (`gen_stream_golden.project`).
    pub fn to_json(&self) -> Value {
        match self {
            Self::Raised(raised) => json!({ "error": raised.to_json() }),
            Self::Finished(done) => json!({
                "message": done.message,
                "provider_finish_reason": done.provider_finish_reason,
                "finish_reason": done.finish_reason(),
                "saw_done": done.saw_done,
                "saw_finish_reason": done.saw_finish_reason,
                "malformed_frame_count": done.malformed_frame_count,
                "state": done.state,
                "model_refusal": done.model_refusal,
                "is_model_refusal": done.is_model_refusal(),
                "usage": done.usage,
                "normalized": done.normalized.to_json(),
                "convention": done.convention,
                "split_input": [done.split_input.0, done.split_input.1],
            }),
        }
    }
}

/// Parse one complete SSE response body exactly as the Python production path
/// does for a `{model}` request (no `max_tokens`) on `protocol`.
pub fn parse(
    protocol: Protocol,
    model: &str,
    trace_id: &str,
    body: &[u8],
) -> Result<StreamOutcome> {
    parse_request(protocol, model, None, trace_id, body)
}

/// Incremental delta emitted as SSE chunks arrive over a live stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncrementalDelta {
    Text(String),
    Thinking(String),
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
}

/// Result of feeding one raw byte chunk into [`StreamParser`].
#[derive(Debug, Clone, PartialEq)]
pub enum FeedResult {
    /// Continue feeding subsequent chunks from the transport.
    Continue,
    /// Stream reached `[DONE]` or a protocol-mismatch stop.
    Done,
    /// Provider emitted an in-stream error event.
    Raised(Raised),
}

/// Auxiliary metadata captured in a single streaming pass so callers never
/// buffer HTTP-200 raw SSE bodies or re-parse streams at EOF.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct StreamFinishMeta {
    pub response_id: Option<String>,
    pub verified_anthropic_billing: Option<VerifiedAnthropicBilling>,
}

/// Incremental JSON object completion tracker updated in O(delta_len) using
/// SIMD byte scanning (`memchr2`/`memchr3`) so `serde_json::from_str` is only
/// invoked once the root `{...}` object reaches balanced brace depth 0.
#[derive(Default, Debug, Clone, Copy)]
struct ToolArgJsonState {
    brace_depth: usize,
    in_string: bool,
    escaped: bool,
    seen_open_brace: bool,
    invalid: bool,
}

impl ToolArgJsonState {
    #[inline]
    fn feed(&mut self, delta: &str) {
        if self.invalid || delta.is_empty() {
            return;
        }
        let bytes = delta.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if !self.seen_open_brace {
                match bytes[i] {
                    b' ' | b'\t' | b'\r' | b'\n' => {
                        i += 1;
                    }
                    b'{' => {
                        self.seen_open_brace = true;
                        self.brace_depth = 1;
                        i += 1;
                    }
                    _ => {
                        self.invalid = true;
                        return;
                    }
                }
            } else if self.in_string {
                if self.escaped {
                    self.escaped = false;
                    i += 1;
                    continue;
                }
                match memchr::memchr2(b'"', b'\\', &bytes[i..]) {
                    Some(rel) => {
                        let pos = i + rel;
                        if bytes[pos] == b'\\' {
                            self.escaped = true;
                        } else {
                            self.in_string = false;
                        }
                        i = pos + 1;
                    }
                    None => return,
                }
            } else if self.brace_depth == 0 {
                match bytes[i] {
                    b' ' | b'\t' | b'\r' | b'\n' => {
                        i += 1;
                    }
                    _ => {
                        self.invalid = true;
                        return;
                    }
                }
            } else {
                match memchr::memchr3(b'"', b'{', b'}', &bytes[i..]) {
                    Some(rel) => {
                        let pos = i + rel;
                        match bytes[pos] {
                            b'"' => self.in_string = true,
                            b'{' => self.brace_depth += 1,
                            b'}' => self.brace_depth -= 1,
                            _ => {}
                        }
                        i = pos + 1;
                    }
                    None => return,
                }
            }
        }
    }

    #[inline]
    fn is_candidate_complete_object(&self) -> bool {
        !self.invalid && self.seen_open_brace && !self.in_string && self.brace_depth == 0
    }
}

/// Incremental SSE parser wrapping [`framer::IncrementalFramer`] and the P4
/// [`Accumulator`], emitting text, thinking/reasoning, and completed tool-call
/// deltas as chunks arrive while producing the exact same finalized
/// [`StreamOutcome`] as [`parse_request`].
pub struct StreamParser {
    framer: framer::IncrementalFramer,
    accumulator: Accumulator,
    stopped: bool,
    raised: Option<Raised>,
    emitted_content_len: usize,
    emitted_thinking_len: usize,
    emitted_tool_slots: BTreeSet<usize>,
}

impl StreamParser {
    pub fn new(protocol: Protocol, model: &str, max_tokens: Option<i64>, trace_id: &str) -> Self {
        let translator = match protocol {
            Protocol::OpenAi => Translator::Chat,
            Protocol::Anthropic => Translator::Anthropic(Box::default()),
            Protocol::Responses => Translator::Responses(Box::default()),
            Protocol::Gemini => Translator::Gemini(Box::default()),
        };
        let mut accumulator = Accumulator::new(model, trace_id, translator);
        accumulator.max_tokens = max_tokens.unwrap_or(0);
        if protocol == Protocol::Anthropic {
            accumulator.anthropic_billing = Some(AnthropicBillingTracker::default());
        }
        Self {
            framer: framer::IncrementalFramer::new(),
            accumulator,
            stopped: false,
            raised: None,
            emitted_content_len: 0,
            emitted_thinking_len: 0,
            emitted_tool_slots: BTreeSet::new(),
        }
    }

    /// Provider-assigned response / message identifier captured during streaming.
    pub fn response_id(&self) -> Option<&str> {
        self.accumulator.response_id()
    }

    /// Accumulated assistant text decoded so far (useful on mid-stream cancel or drop).
    pub fn partial_text(&self) -> &str {
        &self.accumulator.content
    }

    /// Accumulated reasoning/thinking text decoded so far.
    pub fn partial_thinking(&self) -> &str {
        &self.accumulator.thinking
    }

    /// Any provider-reported usage already observed mid-stream (e.g. Anthropic
    /// `message_start` input/cache counts or Gemini `usageMetadata`).
    pub fn partial_usage(&self) -> Option<Value> {
        self.accumulator
            .usage
            .as_ref()
            .filter(|m| !m.is_empty())
            .cloned()
            .map(Value::Object)
    }

    /// Observe trailing HTTP-200 bytes arriving after `FeedResult::Done` solely
    /// to preserve billing integrity without buffering raw SSE bodies.
    pub(crate) fn feed_trailing(&mut self, chunk: &[u8]) {
        let Some(billing) = self.accumulator.anthropic_billing.as_mut() else {
            return;
        };
        if self
            .framer
            .feed_bytes_each(chunk, |_| {
                billing.invalidate();
                Ok(())
            })
            .is_err()
        {
            billing.invalidate();
        }
    }

    /// Feed a newly arrived byte slice, emitting ready deltas immediately.
    pub fn feed(
        &mut self,
        chunk: &[u8],
        on_delta: &mut dyn FnMut(IncrementalDelta),
    ) -> Result<FeedResult> {
        if let Some(raised) = &self.raised {
            return Ok(FeedResult::Raised(raised.clone()));
        }
        if self.stopped {
            self.feed_trailing(chunk);
            return Ok(FeedResult::Done);
        }
        let framer = &mut self.framer;
        let accumulator = &mut self.accumulator;
        let stopped = &mut self.stopped;
        let raised = &mut self.raised;
        let emitted_content_len = &mut self.emitted_content_len;
        let emitted_thinking_len = &mut self.emitted_thinking_len;
        let emitted_tool_slots = &mut self.emitted_tool_slots;

        let flow = framer.feed_bytes_each(chunk, |frame| {
            if *stopped {
                if let Some(billing) = accumulator.anthropic_billing.as_mut() {
                    billing.invalidate();
                }
                return Ok(());
            }
            match frame {
                FrameRef::Issue => {
                    accumulator.malformed += 1;
                    if let Some(billing) = accumulator.anthropic_billing.as_mut() {
                        billing.invalidate();
                    }
                    Ok(())
                }
                FrameRef::Event(data) => match accumulator.feed_payload(data) {
                    Ok(stop) => {
                        emit_ready_deltas_from(
                            accumulator,
                            emitted_content_len,
                            emitted_thinking_len,
                            emitted_tool_slots,
                            on_delta,
                        );
                        if stop {
                            *stopped = true;
                        }
                        Ok(())
                    }
                    Err(Stop::Raise(err)) => {
                        *stopped = true;
                        *raised = Some((*err).clone());
                        Err(Stop::Raise(err))
                    }
                    Err(Stop::Unsupported(what)) => Err(Stop::Unsupported(what)),
                },
            }
        });
        match flow {
            Ok(()) => {
                if let Some(err) = &self.raised {
                    Ok(FeedResult::Raised(err.clone()))
                } else if self.stopped {
                    Ok(FeedResult::Done)
                } else {
                    Ok(FeedResult::Continue)
                }
            }
            Err(Stop::Raise(err)) => {
                self.stopped = true;
                self.raised = Some((*err).clone());
                Ok(FeedResult::Raised(*err))
            }
            Err(Stop::Unsupported(what)) => {
                if let Some(billing) = self.accumulator.anthropic_billing.as_mut() {
                    billing.invalidate();
                }
                Err(Unsupported(format!("stream: {what}")).into())
            }
        }
    }

    /// Finalize at transport EOF, emitting any remaining deltas on a clean finish.
    pub fn finish(self, on_delta: &mut dyn FnMut(IncrementalDelta)) -> Result<StreamOutcome> {
        let (outcome, _) = self.finish_with_meta(on_delta)?;
        Ok(outcome)
    }

    /// Finalize at transport EOF and return single-pass response/billing metadata.
    pub(crate) fn finish_with_meta(
        mut self,
        on_delta: &mut dyn FnMut(IncrementalDelta),
    ) -> Result<(StreamOutcome, StreamFinishMeta)> {
        if let Some(raised) = self.raised.take() {
            let meta = StreamFinishMeta {
                response_id: self.accumulator.response_id().map(str::to_owned),
                verified_anthropic_billing: None,
            };
            return Ok((StreamOutcome::Raised(raised), meta));
        }
        let truncated = match std::mem::take(&mut self.framer).finish_truncated() {
            Ok(truncated) => truncated,
            Err(Stop::Raise(raised)) => {
                let meta = StreamFinishMeta {
                    response_id: self.accumulator.response_id().map(str::to_owned),
                    verified_anthropic_billing: None,
                };
                return Ok((StreamOutcome::Raised(*raised), meta));
            }
            Err(Stop::Unsupported(what)) => {
                return Err(Unsupported(format!("stream: {what}")).into());
            }
        };
        if truncated {
            if let Some(billing) = self.accumulator.anthropic_billing.as_mut() {
                billing.invalidate();
            }
            if !self.stopped {
                self.accumulator.malformed += 1;
            }
        }
        let meta = StreamFinishMeta {
            response_id: self.accumulator.response_id().map(str::to_owned),
            verified_anthropic_billing: self
                .accumulator
                .anthropic_billing
                .take()
                .and_then(AnthropicBillingTracker::finalize),
        };
        let ordered_slot_keys: Vec<usize> = self
            .accumulator
            .tool_calls
            .iter()
            .filter_map(|(&idx, slot)| {
                let name = slot_str(slot, "name");
                (!INTERNAL_TOOL_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(prefix)))
                .then_some(idx)
            })
            .collect();
        match self.accumulator.finalize() {
            Ok(finished) => {
                if finished.state == "provider_finished" && !finished.is_model_refusal() {
                    if let Some(thinking) = finished
                        .message
                        .get("reasoning_content")
                        .and_then(Value::as_str)
                    {
                        if thinking.len() > self.emitted_thinking_len {
                            on_delta(IncrementalDelta::Thinking(
                                thinking[self.emitted_thinking_len..].to_owned(),
                            ));
                            self.emitted_thinking_len = thinking.len();
                        }
                    }
                    if let Some(content) = finished.message.get("content").and_then(Value::as_str) {
                        if content.len() > self.emitted_content_len {
                            on_delta(IncrementalDelta::Text(
                                content[self.emitted_content_len..].to_owned(),
                            ));
                            self.emitted_content_len = content.len();
                        }
                    }
                    if let Some(calls) =
                        finished.message.get("tool_calls").and_then(Value::as_array)
                    {
                        for (slot_key, call) in ordered_slot_keys.into_iter().zip(calls.iter()) {
                            if self.emitted_tool_slots.insert(slot_key) {
                                let id = call["id"].as_str().unwrap_or("").to_owned();
                                let name =
                                    call["function"]["name"].as_str().unwrap_or("").to_owned();
                                let arguments = call["function"]["arguments"]
                                    .as_str()
                                    .unwrap_or("{}")
                                    .to_owned();
                                if !name.is_empty() {
                                    on_delta(IncrementalDelta::ToolCall {
                                        id,
                                        name,
                                        arguments,
                                    });
                                }
                            }
                        }
                    }
                }
                Ok((StreamOutcome::Finished(Box::new(finished)), meta))
            }
            Err(Stop::Raise(raised)) => Ok((StreamOutcome::Raised(*raised), meta)),
            Err(Stop::Unsupported(what)) => Err(Unsupported(format!("stream: {what}")).into()),
        }
    }
}

fn emit_ready_deltas_from(
    accumulator: &mut Accumulator,
    emitted_content_len: &mut usize,
    emitted_thinking_len: &mut usize,
    emitted_tool_slots: &mut BTreeSet<usize>,
    on_delta: &mut dyn FnMut(IncrementalDelta),
) {
    if accumulator.thinking.len() > *emitted_thinking_len {
        let delta = accumulator.thinking[*emitted_thinking_len..].to_owned();
        *emitted_thinking_len = accumulator.thinking.len();
        on_delta(IncrementalDelta::Thinking(delta));
    }
    if accumulator.content.len() > *emitted_content_len {
        let delta = accumulator.content[*emitted_content_len..].to_owned();
        *emitted_content_len = accumulator.content.len();
        on_delta(IncrementalDelta::Text(delta));
    }
    if accumulator.dirty_tool_slots.is_empty() && !accumulator.recheck_all_tool_slots {
        return;
    }
    let recheck_all = accumulator.recheck_all_tool_slots;
    accumulator.recheck_all_tool_slots = false;
    let mut candidates = std::mem::take(&mut accumulator.dirty_tool_slots);
    if recheck_all {
        candidates.clear();
        candidates.extend(
            accumulator
                .tool_calls
                .keys()
                .copied()
                .filter(|idx| !emitted_tool_slots.contains(idx)),
        );
    } else if candidates.len() > 1 {
        candidates.sort_unstable();
        candidates.dedup();
    }

    let max_slot = accumulator.tool_calls.keys().next_back().copied();
    let saw_finish = accumulator.saw_finish_reason;
    let mut ready: Vec<(usize, String, String, String)> = Vec::new();
    for idx in candidates {
        if emitted_tool_slots.contains(&idx) {
            continue;
        }
        let Some(slot) = accumulator.tool_calls.get(&idx) else {
            continue;
        };
        let name = slot_str(slot, "name");
        if name.is_empty()
            || INTERNAL_TOOL_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }
        let raw_args = slot_str(slot, "arguments");
        let closed_by_next_or_finish = accumulator.is_tool_slot_closed(idx)
            || max_slot.is_some_and(|max| max > idx)
            || saw_finish;
        if !closed_by_next_or_finish {
            let candidate_complete = accumulator
                .tool_arg_states
                .get(&idx)
                .is_some_and(ToolArgJsonState::is_candidate_complete_object);
            if !candidate_complete
                || !serde_json::from_str::<Value>(raw_args).is_ok_and(|value| value.is_object())
            {
                continue;
            }
        }
        let arguments = if py::strip(raw_args).is_empty() {
            "{}".to_owned()
        } else {
            raw_args.to_owned()
        };
        ready.push((
            idx,
            slot_str(slot, "id").to_owned(),
            name.to_owned(),
            arguments,
        ));
    }
    for (idx, id, name, arguments) in ready {
        emitted_tool_slots.insert(idx);
        on_delta(IncrementalDelta::ToolCall {
            id,
            name,
            arguments,
        });
    }
}

/// [`parse`] for a `{model, max_tokens}` request; `max_tokens` only shapes
/// `ModelLimitError.requested_limit`.
pub fn parse_request(
    protocol: Protocol,
    model: &str,
    max_tokens: Option<i64>,
    trace_id: &str,
    body: &[u8],
) -> Result<StreamOutcome> {
    let translator = match protocol {
        Protocol::OpenAi => Translator::Chat,
        Protocol::Anthropic => Translator::Anthropic(Box::default()),
        Protocol::Responses => Translator::Responses(Box::default()),
        Protocol::Gemini => Translator::Gemini(Box::default()),
    };
    let mut accumulator = Accumulator::new(model, trace_id, translator);
    accumulator.max_tokens = max_tokens.unwrap_or(0);
    match accumulator.run(body) {
        Ok(finished) => Ok(StreamOutcome::Finished(Box::new(finished))),
        Err(Stop::Raise(raised)) => Ok(StreamOutcome::Raised(*raised)),
        Err(Stop::Unsupported(what)) => Err(Unsupported(format!("stream: {what}")).into()),
    }
}

fn is_minimax(model: &str) -> bool {
    let lower = model.to_lowercase();
    lower.contains("minimax") || lower == "m2-her"
}

fn new_slot(id: &str, name: &str) -> Map<String, Value> {
    let mut slot = Map::new();
    slot.insert("id".into(), json!(id));
    slot.insert("type".into(), json!("function"));
    slot.insert("function".into(), json!({"name": name, "arguments": ""}));
    slot
}

fn slot_str<'a>(slot: &'a Map<String, Value>, key: &str) -> &'a str {
    match key {
        "id" => slot["id"].as_str().unwrap_or(""),
        field => slot["function"][field].as_str().unwrap_or(""),
    }
}

fn set_function(slot: &mut Map<String, Value>, field: &str, value: String) {
    if let Some(function) = slot.get_mut("function").and_then(Value::as_object_mut) {
        function.insert(field.into(), Value::String(value));
    }
}

fn append_function_str(slot: &mut Map<String, Value>, field: &str, delta: &str) {
    if delta.is_empty() {
        return;
    }
    if let Some(function) = slot.get_mut("function").and_then(Value::as_object_mut) {
        if let Some(Value::String(existing)) = function.get_mut(field) {
            existing.push_str(delta);
            return;
        }
        function.insert(field.into(), Value::String(delta.to_owned()));
    }
}

/// `is_gateway_limit_response` for a tool-call-free body.
fn is_gateway_limit_response(content: &str, finish_reason: Option<&str>) -> bool {
    if finish_reason != Some("stop") {
        return false;
    }
    let text = py::strip(content);
    if text.is_empty() || py::char_len(text) > GATEWAY_LIMIT_MAX_CHARS {
        return false;
    }
    let lowered = text.to_lowercase();
    GATEWAY_LIMIT_PHRASES
        .iter()
        .any(|phrase| lowered.contains(phrase) || text.contains(phrase))
}

struct Accumulator {
    model: String,
    trace_id: String,
    max_tokens: i64,
    translator: Translator,
    mm_mode: bool,
    content: String,
    thinking: String,
    signature: String,
    redacted_thinking: String,
    tool_calls: BTreeMap<usize, Map<String, Value>>,
    tool_arg_states: HashMap<usize, ToolArgJsonState>,
    dirty_tool_slots: Vec<usize>,
    recheck_all_tool_slots: bool,
    finish_reason: Option<String>,
    usage: Option<Map<String, Value>>,
    saw_done: bool,
    saw_finish_reason: bool,
    chunk_count: u64,
    protocol_mismatch_stop: bool,
    mm_in_think: bool,
    mm_buf: String,
    consecutive_parse_errors: u32,
    malformed: u64,
    tc_unindexed_slot: Option<usize>,
    tc_index_map: HashMap<usize, usize>,
    response_id: Option<String>,
    anthropic_billing: Option<AnthropicBillingTracker>,
}

impl Accumulator {
    fn new(model: &str, trace_id: &str, translator: Translator) -> Self {
        Self {
            model: model.to_owned(),
            trace_id: trace_id.to_owned(),
            max_tokens: 0,
            translator,
            mm_mode: is_minimax(model),
            content: String::new(),
            thinking: String::new(),
            signature: String::new(),
            redacted_thinking: String::new(),
            tool_calls: BTreeMap::new(),
            tool_arg_states: HashMap::new(),
            dirty_tool_slots: Vec::new(),
            recheck_all_tool_slots: false,
            finish_reason: None,
            usage: None,
            saw_done: false,
            saw_finish_reason: false,
            chunk_count: 0,
            protocol_mismatch_stop: false,
            mm_in_think: false,
            mm_buf: String::new(),
            consecutive_parse_errors: 0,
            malformed: 0,
            tc_unindexed_slot: None,
            tc_index_map: HashMap::new(),
            response_id: None,
            anthropic_billing: None,
        }
    }

    fn response_id(&self) -> Option<&str> {
        if let Some(id) = self.response_id.as_deref() {
            return Some(id);
        }
        match &self.translator {
            Translator::Chat => None,
            Translator::Anthropic(t) => t.response_id.as_deref(),
            Translator::Responses(t) => t.response_id.as_deref(),
            Translator::Gemini(t) => t.response_id.as_deref(),
        }
    }

    /// `SSEByteStream.feed` + `finalize`, then `SSEAccumulator.finalize`.
    fn run(&mut self, body: &[u8]) -> Flow<Finished> {
        let mut framer = framer::IncrementalFramer::new();
        let mut stopped = false;
        framer.feed_bytes_each(body, |frame| {
            if stopped {
                return Ok(());
            }
            match frame {
                FrameRef::Issue => self.malformed += 1,
                FrameRef::Event(data) => {
                    if self.feed_payload(data)? {
                        stopped = true;
                    }
                }
            }
            Ok(())
        })?;
        let truncated = framer.finish_truncated()?;
        if !stopped && truncated {
            self.malformed += 1;
        }
        self.finalize()
    }

    fn record_parse_error(&mut self) -> Flow<bool> {
        self.consecutive_parse_errors += 1;
        self.malformed += 1;
        if self.consecutive_parse_errors >= MAX_CONSECUTIVE_PARSE_ERRORS {
            return Err(Raised::retryable(
                format!(
                    "{} consecutive SSE parse errors \u{2014} stream appears corrupt",
                    self.consecutive_parse_errors
                ),
                0,
            )
            .into());
        }
        Ok(false)
    }

    fn feed_payload(&mut self, data: &str) -> Flow<bool> {
        if self.protocol_mismatch_stop {
            if let Some(billing) = self.anthropic_billing.as_mut() {
                billing.invalidate();
            }
            return Ok(true);
        }
        if data == "[DONE]" {
            if let Some(billing) = self.anthropic_billing.as_mut() {
                billing.invalidate();
            }
            self.saw_done = true;
            return Ok(true);
        }
        if py::strip(data).is_empty() {
            if let Some(billing) = self.anthropic_billing.as_mut() {
                billing.invalidate();
            }
            return Ok(false);
        }
        self.chunk_count += 1;
        if !matches!(self.translator, Translator::Chat) {
            return self.feed_translated(data);
        }
        let Some(chunk) = py::loads(data)? else {
            return self.record_parse_error();
        };
        self.consecutive_parse_errors = 0;
        if let Some(object) = chunk.as_object() {
            if self.response_id.is_none() {
                if let Some(id) = object
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    self.response_id = Some(id.to_owned());
                }
            }
            let foreign = !object.contains_key("choices")
                && matches!(object.get("error"), None | Some(Value::Null))
                && object
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| {
                        ANTHROPIC_MODEL_EVENT_TYPES.contains(&kind) || kind.starts_with("response.")
                    });
            if foreign {
                self.protocol_mismatch_stop = true;
                self.malformed += 1;
                return Ok(true);
            }
        }
        self.process_chunk(&chunk)?;
        Ok(false)
    }

    fn feed_translated(&mut self, data: &str) -> Flow<bool> {
        let Some(event) = py::loads(data)? else {
            if let Some(billing) = self.anthropic_billing.as_mut() {
                billing.invalidate();
            }
            return self.record_parse_error();
        };
        let Some(event) = event.as_object() else {
            if let Some(billing) = self.anthropic_billing.as_mut() {
                billing.invalidate();
            }
            return self.record_parse_error();
        };
        self.consecutive_parse_errors = 0;
        if let Some(billing) = self.anthropic_billing.as_mut() {
            billing.observe_event(event);
        }
        let items = match &mut self.translator {
            Translator::Anthropic(translator) => translator.translate(event)?,
            Translator::Responses(translator) => translator.translate(event)?,
            Translator::Gemini(translator) => translator.translate(event)?,
            Translator::Chat => return Ok(false),
        };
        for item in items {
            match item {
                Translated::Done => {
                    self.saw_done = true;
                    return Ok(true);
                }
                Translated::Chunk(chunk) => self.process_chunk(&chunk)?,
                Translated::TextDelta(text) => {
                    if !text.is_empty() {
                        if self.mm_mode {
                            self.feed_minimax(&text);
                        } else {
                            self.content.push_str(&text);
                        }
                    }
                }
                Translated::ThinkingDelta(text) => {
                    if !text.is_empty() {
                        self.thinking.push_str(&text);
                    }
                }
                Translated::SignatureDelta(sig) => {
                    if !sig.is_empty() {
                        self.signature.push_str(&sig);
                    }
                }
                Translated::ToolArgDelta { index, arguments } => {
                    self.tool_arg_delta_fast(index, &arguments);
                }
                Translated::BlockClosed(upstream_idx) => {
                    let mapped = self
                        .tc_index_map
                        .get(&upstream_idx)
                        .copied()
                        .unwrap_or(upstream_idx);
                    self.dirty_tool_slots.push(mapped);
                }
            }
        }
        Ok(false)
    }

    fn tool_arg_delta_fast(&mut self, upstream: usize, arguments: &str) {
        let idx = self
            .tc_index_map
            .get(&upstream)
            .copied()
            .unwrap_or(upstream);
        let inserted = !self.tool_calls.contains_key(&idx);
        if inserted {
            self.tool_calls.insert(idx, new_slot("", ""));
            self.recheck_all_tool_slots = true;
        }
        let slot = self.tool_calls.get_mut(&idx).expect("slot exists");
        append_function_str(slot, "arguments", arguments);
        self.tool_arg_states.entry(idx).or_default().feed(arguments);
        self.dirty_tool_slots.push(idx);
    }

    fn process_chunk(&mut self, chunk: &Value) -> Flow<()> {
        let Some(chunk) = chunk.as_object() else {
            self.malformed += 1;
            return Ok(());
        };
        if let Some(error) = chunk.get("error").filter(|e| !e.is_null()) {
            let ctx = ErrorContext {
                model: &self.model,
                trace_id: &self.trace_id,
                max_tokens: self.max_tokens,
                produced_output: self.produced_output(),
            };
            return Err(handle_sse_error(error, &ctx));
        }
        if let Some(usage) = chunk.get("usage").filter(|u| truthy(Some(u))) {
            match usage {
                Value::Object(usage) => self.usage = Some(usage.clone()),
                _ => self.malformed += 1,
            }
        }
        let choices = match chunk.get("choices") {
            None => return Ok(()),
            Some(Value::Array(choices)) => choices,
            Some(_) => {
                self.malformed += 1;
                return Ok(());
            }
        };
        let Some(choice) = choices.first() else {
            return Ok(());
        };
        let Some(choice) = choice.as_object() else {
            self.malformed += 1;
            return Ok(());
        };
        if choice.contains_key("message") && !choice.contains_key("delta") {
            self.malformed += 1;
        }
        let empty = Map::new();
        let delta = match choice.get("delta") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(delta)) => delta,
            Some(_) => {
                self.malformed += 1;
                &empty
            }
        };
        if let Some(finish) = choice.get("finish_reason").filter(|f| truthy(Some(f))) {
            match finish {
                Value::String(finish) => {
                    self.finish_reason = Some(finish.clone());
                    if !self.saw_finish_reason {
                        self.saw_finish_reason = true;
                        self.recheck_all_tool_slots = true;
                    }
                }
                _ => self.malformed += 1,
            }
        }
        if let Some(usage) = choice.get("usage").filter(|u| truthy(Some(u))) {
            match usage {
                Value::Object(usage) => self.usage = Some(usage.clone()),
                _ => self.malformed += 1,
            }
        }
        self.handle_delta(delta)
    }

    fn handle_delta(&mut self, delta: &Map<String, Value>) -> Flow<()> {
        let mut reasoning_ref: Option<&str> = None;
        for key in ["thinking", "reasoning_content", "reasoning"] {
            match delta.get(key) {
                None | Some(Value::Null) => continue,
                Some(Value::String(text)) => {
                    if !text.is_empty() {
                        reasoning_ref = Some(text.as_str());
                        break;
                    }
                }
                Some(_) => self.malformed += 1,
            }
        }
        let role_thinking = delta.get("role").and_then(Value::as_str) == Some("thinking");
        if reasoning_ref.is_none() && role_thinking {
            match delta.get("content") {
                None | Some(Value::Null) => {}
                Some(Value::String(text)) if !text.is_empty() => {
                    reasoning_ref = Some(text.as_str());
                }
                Some(Value::String(_)) => {}
                Some(_) => self.malformed += 1,
            }
        }
        let mut reasoning_owned = String::new();
        match delta.get("reasoning_details") {
            Some(Value::Array(details)) => {
                if reasoning_ref.is_none() {
                    for detail in details {
                        let Some(detail) = detail.as_object() else {
                            self.malformed += 1;
                            continue;
                        };
                        let text = detail
                            .get("thinking")
                            .filter(|v| truthy(Some(v)))
                            .or_else(|| detail.get("text"));
                        match text {
                            None | Some(Value::Null) => {}
                            Some(Value::String(text)) => reasoning_owned.push_str(text),
                            Some(_) => self.malformed += 1,
                        }
                    }
                }
                for detail in details.iter().filter_map(Value::as_object) {
                    match detail.get("signature").filter(|v| truthy(Some(v))) {
                        None => {}
                        Some(Value::String(signature)) => self.signature.push_str(signature),
                        Some(_) => self.malformed += 1,
                    }
                }
            }
            None | Some(Value::Null) => {}
            Some(_) => self.malformed += 1,
        }
        if let Some(reasoning) = reasoning_ref {
            self.thinking.push_str(reasoning);
        } else if !reasoning_owned.is_empty() {
            self.thinking.push_str(&reasoning_owned);
        }
        match delta.get("thinking_signature").filter(|v| truthy(Some(v))) {
            None => {}
            Some(Value::String(signature)) => self.signature.push_str(signature),
            Some(_) => self.malformed += 1,
        }
        match delta.get("redacted_thinking").filter(|v| truthy(Some(v))) {
            None => {}
            Some(Value::String(data)) => self.redacted_thinking.push_str(data),
            Some(_) => self.malformed += 1,
        }
        if delta.contains_key("content") && !role_thinking {
            let text = match &delta["content"] {
                Value::Null => "",
                Value::String(text) => text.as_str(),
                _ => {
                    self.malformed += 1;
                    ""
                }
            };
            if !text.is_empty() {
                if self.mm_mode {
                    self.feed_minimax(text);
                } else {
                    self.content.push_str(text);
                }
            }
        }
        match delta.get("tool_calls") {
            None | Some(Value::Null) => Ok(()),
            Some(Value::Array(calls)) => calls.iter().try_for_each(|call| self.tool_delta(call)),
            Some(_) => {
                self.malformed += 1;
                Ok(())
            }
        }
    }

    /// One `tool_calls` delta of `_handle_delta`.
    fn tool_delta(&mut self, call: &Value) -> Flow<()> {
        let Some(call) = call.as_object() else {
            self.malformed += 1;
            return Ok(());
        };
        let incoming_id = match call.get("id") {
            None | Some(Value::Null) => "",
            Some(Value::String(id)) if py::char_len(id) > MAX_TOOL_CALL_ID_CHARS => {
                self.malformed += 1;
                ""
            }
            Some(Value::String(id)) => id.as_str(),
            Some(_) => {
                self.malformed += 1;
                ""
            }
        };
        let empty = Map::new();
        let function = match call.get("function") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(function)) => function,
            Some(_) => {
                self.malformed += 1;
                &empty
            }
        };
        let caller = call.get("caller");
        if caller.is_some_and(|c| !c.is_null() && !c.is_object()) {
            self.malformed += 1;
        }
        let name = match function.get("name") {
            None | Some(Value::Null) => "",
            Some(Value::String(name)) => name.as_str(),
            Some(_) => {
                self.malformed += 1;
                ""
            }
        };
        let arguments: Option<&str> = match function.get("arguments") {
            None | Some(Value::Null) => None,
            Some(Value::String(arguments)) => Some(arguments.as_str()),
            Some(_) => {
                self.malformed += 1;
                None
            }
        };
        let upstream = match call.get("index") {
            None => None,
            Some(raw) => {
                let parsed = match raw {
                    Value::Number(number) => number
                        .as_u64()
                        .and_then(|index| usize::try_from(index).ok())
                        .filter(|&index| index <= MAX_TOOL_CALL_INDEX),
                    Value::String(text) => {
                        let trimmed = py::strip(text);
                        if !trimmed.is_empty()
                            && trimmed.chars().all(|ch| py::decimal(ch).is_some())
                        {
                            let digits = trimmed.trim_start_matches('0');
                            let digits: Vec<char> = if digits.is_empty() {
                                vec!['0']
                            } else {
                                digits.chars().collect()
                            };
                            if digits.len() > 4 {
                                None
                            } else if digits.iter().all(|ch| py::decimal(*ch).is_some()) {
                                py::decimal_value(&digits, MAX_TOOL_CALL_INDEX as i64)
                                    .map(|index| index as usize)
                            } else {
                                let digits: String = digits.iter().collect();
                                return Err(Raised::plain(
                                    "ValueError",
                                    format!(
                                        "invalid literal for int() with base 10: {}",
                                        py::repr(&digits)?
                                    ),
                                )
                                .into());
                            }
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if parsed.is_none() {
                    self.malformed += 1;
                }
                parsed
            }
        };
        let mut idx = match upstream {
            Some(upstream) => self
                .tc_index_map
                .get(&upstream)
                .copied()
                .unwrap_or(upstream),
            None => {
                let idx = self.tc_unindexed_slot.unwrap_or_else(|| {
                    self.tool_calls
                        .keys()
                        .next_back()
                        .map_or(0, |last| last + 1)
                });
                self.tc_unindexed_slot = Some(idx);
                idx
            }
        };
        if let std::collections::btree_map::Entry::Vacant(e) = self.tool_calls.entry(idx) {
            e.insert(new_slot("", ""));
            self.recheck_all_tool_slots = true;
        }
        let mut slot_id_before = slot_str(&self.tool_calls[&idx], "id").to_owned();
        let next_slot = |calls: &BTreeMap<usize, Map<String, Value>>| {
            calls.keys().next_back().map_or(0, |last| last + 1)
        };
        if !incoming_id.is_empty() && !slot_id_before.is_empty() && incoming_id != slot_id_before {
            idx = next_slot(&self.tool_calls);
            self.tc_unindexed_slot = Some(idx);
            if let Some(upstream) = upstream {
                self.tc_index_map.insert(upstream, idx);
            }
            self.tool_calls.insert(idx, new_slot(incoming_id, ""));
            self.tool_arg_states.remove(&idx);
            self.recheck_all_tool_slots = true;
            slot_id_before.clear();
        } else if !incoming_id.is_empty() {
            self.tool_calls
                .get_mut(&idx)
                .expect("slot exists")
                .insert("id".into(), json!(incoming_id));
        }
        let extra_content = call.get("extra_content").filter(|v| truthy(Some(v)));
        let slot = self.tool_calls.get_mut(&idx).expect("slot exists");
        if let Some(extra) = extra_content {
            slot.insert("extra_content".into(), extra.clone());
        }
        if let Some(caller) = caller {
            slot.insert("caller".into(), caller.clone());
        }
        let mut ignore_reissued_arguments = false;
        if !name.is_empty() {
            let previous = slot_str(&self.tool_calls[&idx], "name").to_owned();
            let new_id = !incoming_id.is_empty()
                && !slot_id_before.is_empty()
                && incoming_id != slot_id_before;
            if previous.is_empty() {
                set_function(
                    self.tool_calls.get_mut(&idx).expect("slot exists"),
                    "name",
                    name.to_owned(),
                );
            } else if previous == name && !new_id {
                let accumulated = slot_str(&self.tool_calls[&idx], "arguments");
                if arguments.is_some_and(|args| !args.is_empty() && args == accumulated) {
                    ignore_reissued_arguments = true;
                }
            } else if !new_id && self.is_name_fragment(incoming_id, idx) {
                set_function(
                    self.tool_calls.get_mut(&idx).expect("slot exists"),
                    "name",
                    previous + name,
                );
            } else {
                let slot = self.tool_calls.get_mut(&idx).expect("slot exists");
                if !slot_id_before.is_empty() {
                    slot.insert("id".into(), json!(slot_id_before));
                } else if !incoming_id.is_empty() {
                    slot.insert("id".into(), json!(""));
                }
                idx = next_slot(&self.tool_calls);
                self.tc_unindexed_slot = Some(idx);
                if let Some(upstream) = upstream {
                    self.tc_index_map.insert(upstream, idx);
                }
                let mut fresh = new_slot(incoming_id, name);
                if let Some(extra) = extra_content {
                    fresh.insert("extra_content".into(), extra.clone());
                }
                if let Some(caller) = caller {
                    fresh.insert("caller".into(), caller.clone());
                }
                self.tool_calls.insert(idx, fresh);
                self.tool_arg_states.remove(&idx);
                self.recheck_all_tool_slots = true;
            }
        }
        if let Some(arguments) = arguments.filter(|_| !ignore_reissued_arguments) {
            let slot = self.tool_calls.get_mut(&idx).expect("slot exists");
            append_function_str(slot, "arguments", arguments);
            self.tool_arg_states.entry(idx).or_default().feed(arguments);
        }
        self.dirty_tool_slots.push(idx);
        Ok(())
    }

    /// `SSEAccumulator.produced_output`.
    fn produced_output(&self) -> bool {
        !self.content.is_empty()
            || !self.thinking.is_empty()
            || !self.signature.is_empty()
            || !self.tool_calls.is_empty()
            || !self.mm_buf.is_empty()
    }

    fn is_tool_slot_closed(&self, idx: usize) -> bool {
        let upstream_idx = self
            .tc_index_map
            .iter()
            .find_map(|(&u, &mapped)| (mapped == idx).then_some(u))
            .unwrap_or(idx);
        let Ok(slot_i64) = i64::try_from(upstream_idx) else {
            return false;
        };
        match &self.translator {
            Translator::Chat => false,
            Translator::Anthropic(translator) => translator.is_block_stopped(slot_i64),
            Translator::Responses(translator) => translator.is_slot_completed(slot_i64),
            Translator::Gemini(translator) => translator.is_slot_closed(upstream_idx),
        }
    }

    /// `_tc_is_name_fragment` with no offered toolset.
    fn is_name_fragment(&self, incoming_id: &str, idx: usize) -> bool {
        let slot = &self.tool_calls[&idx];
        let slot_id = slot_str(slot, "id");
        if !incoming_id.is_empty() && !slot_id.is_empty() && incoming_id != slot_id {
            return false;
        }
        slot_str(slot, "arguments").is_empty()
    }

    fn feed_minimax(&mut self, text: &str) {
        const OPEN_TAG: &str = "<think>";
        const CLOSE_TAG: &str = "</think>";
        self.mm_buf.push_str(text);
        while !self.mm_buf.is_empty() {
            if self.mm_in_think {
                match self.mm_buf.find(CLOSE_TAG) {
                    None => {
                        let keep = partial_tag_suffix_len(&self.mm_buf, CLOSE_TAG);
                        let flush_len = self.mm_buf.len() - keep;
                        if flush_len > 0 {
                            self.thinking.push_str(&self.mm_buf[..flush_len]);
                            self.mm_buf = self.mm_buf[flush_len..].to_owned();
                        }
                        break;
                    }
                    Some(end) => {
                        self.thinking.push_str(&self.mm_buf[..end]);
                        self.mm_buf = self.mm_buf[end + CLOSE_TAG.len()..].to_owned();
                        self.mm_in_think = false;
                    }
                }
                continue;
            }
            match self.mm_buf.find(OPEN_TAG) {
                None => {
                    let keep = partial_tag_suffix_len(&self.mm_buf, OPEN_TAG);
                    let flush_len = self.mm_buf.len() - keep;
                    if flush_len > 0 {
                        self.content.push_str(&self.mm_buf[..flush_len]);
                        self.mm_buf = self.mm_buf[flush_len..].to_owned();
                    }
                    break;
                }
                Some(start) => {
                    self.content.push_str(&self.mm_buf[..start]);
                    self.mm_buf = self.mm_buf[start + OPEN_TAG.len()..].to_owned();
                    self.mm_in_think = true;
                }
            }
        }
    }

    fn finalize(&mut self) -> Flow<Finished> {
        if self.mm_mode && !self.mm_buf.is_empty() {
            let rest = std::mem::take(&mut self.mm_buf);
            if self.mm_in_think {
                self.thinking.push_str(&rest);
            } else {
                self.content.push_str(&rest);
            }
        }
        if self.mm_mode && !self.thinking.is_empty() {
            if let Some(usage) = self.usage.as_mut().filter(|u| !u.is_empty()) {
                let reasoning = match usage.get("completion_tokens_details") {
                    None => json!(0),
                    Some(Value::Object(details)) => {
                        details.get("reasoning_tokens").cloned().unwrap_or(json!(0))
                    }
                    Some(_) => json!(0),
                };
                let positive = reasoning
                    .as_number()
                    .and_then(serde_json::Number::as_f64)
                    .is_some_and(|n| n > 0.0);
                if positive && !usage.contains_key("reasoning_tokens") {
                    usage.insert("reasoning_tokens".into(), reasoning);
                }
            }
        }
        let mut tool_calls = Vec::new();
        for slot in std::mem::take(&mut self.tool_calls).into_values() {
            let name = slot_str(&slot, "name");
            if INTERNAL_TOOL_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
            {
                continue;
            }
            let mut slot = slot;
            if py::strip(slot_str(&slot, "arguments")).is_empty() {
                set_function(&mut slot, "arguments", "{}".into());
            }
            tool_calls.push(Value::Object(slot));
        }

        let provider_finish = self.finish_reason.clone();
        let mut message = Map::new();
        message.insert("role".into(), json!("assistant"));
        if !self.thinking.is_empty() {
            message.insert("reasoning_content".into(), json!(self.thinking));
        }
        if !self.signature.is_empty() {
            message.insert("thinking_signature".into(), json!(self.signature));
        }
        if !self.redacted_thinking.is_empty() {
            message.insert("redacted_thinking".into(), json!(self.redacted_thinking));
        }
        let has_tool_calls = !tool_calls.is_empty();
        if !has_tool_calls {
            message.insert("content".into(), json!(self.content));
        } else {
            message.insert("tool_calls".into(), Value::Array(tool_calls));
            if !self.content.is_empty() {
                message.insert("content".into(), json!(self.content));
            }
        }
        if let Some(usage) = self.usage.as_mut().filter(|u| !u.is_empty()) {
            usage::canonicalize_usage_cache_keys(usage)?;
        }

        let finish = provider_finish.as_deref();
        let empty_response = self.saw_finish_reason
            && finish == Some("stop")
            && py::strip(&self.content).is_empty()
            && !has_tool_calls;
        let gateway_limit = self.saw_finish_reason
            && !has_tool_calls
            && is_gateway_limit_response(&self.content, finish);
        let tool_payload_missing = matches!(finish, Some("tool_calls" | "tool_use"))
            && !has_tool_calls
            && self.chunk_count > 0;
        let state = if self.malformed > 0 {
            "malformed_stream"
        } else if !self.saw_finish_reason {
            "premature_close"
        } else if tool_payload_missing {
            "tool_payload_missing"
        } else if empty_response {
            "empty_response"
        } else if gateway_limit {
            "gateway_limit_response"
        } else {
            "provider_finished"
        };
        let usage = self.usage.take().unwrap_or_default();
        let model_refusal = match &self.translator {
            Translator::Anthropic(translator) => translator.model_refusal.clone(),
            Translator::Gemini(translator) => translator.model_refusal.clone(),
            _ => None,
        };
        let (responses_reasoning_items, responses_persistent_output) = match &mut self.translator {
            Translator::Responses(t) => (
                t.take_encrypted_reasoning_items(),
                t.persistent_output.take(),
            ),
            _ => (Vec::new(), None),
        };
        let normalized = usage::normalize_usage(&usage)?;
        let convention = usage::usage_cache_convention(&usage)?;
        let split_input = usage::split_input_tokens(&usage)?;
        let projected: Map<String, Value> = usage
            .into_iter()
            .filter(|(key, _)| {
                !key.starts_with('_') && key != "trace_id" && key != "stream_elapsed_ms"
            })
            .collect();
        Ok(Finished {
            message,
            provider_finish_reason: provider_finish,
            saw_done: self.saw_done,
            saw_finish_reason: self.saw_finish_reason,
            malformed_frame_count: self.malformed,
            state,
            model_refusal,
            usage: projected,
            normalized,
            convention,
            split_input,
            responses_reasoning_items,
            responses_persistent_output,
        })
    }
}

/// Length of the longest non-empty proper prefix of ASCII `tag` that appears
/// as a suffix of `buf`. Because `tag` is pure ASCII, `buf.len() - len` is
/// guaranteed to be a valid UTF-8 character boundary.
fn partial_tag_suffix_len(buf: &str, tag: &str) -> usize {
    let bytes = buf.as_bytes();
    let tag_bytes = tag.as_bytes();
    let max_check = bytes.len().min(tag_bytes.len().saturating_sub(1));
    for len in (1..=max_check).rev() {
        if bytes[bytes.len() - len..] == tag_bytes[..len] {
            return len;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimax_acc() -> Accumulator {
        Accumulator::new("minimax-m1", "test-mm", Translator::Chat)
    }

    #[test]
    fn feed_minimax_handles_split_open_and_close_think_tags_across_chunks() {
        // Split closing tag `</thi` + `nk>hello` must not swallow reply into thinking.
        let mut acc = minimax_acc();
        for chunk in ["<think>reasoning</thi", "nk>hello"] {
            acc.feed_minimax(chunk);
        }
        let finished = acc.finalize().unwrap();
        assert_eq!(finished.message["reasoning_content"], json!("reasoning"));
        assert_eq!(finished.message["content"], json!("hello"));

        // Split opening tag `<thi` + `nk>thought</think>answer`.
        let mut acc = minimax_acc();
        for chunk in ["<thi", "nk>thought</think>answer"] {
            acc.feed_minimax(chunk);
        }
        let finished = acc.finalize().unwrap();
        assert_eq!(finished.message["reasoning_content"], json!("thought"));
        assert_eq!(finished.message["content"], json!("answer"));

        // Character-by-character split including UTF-8 prefix and false `<` angle bracket.
        let mut acc = minimax_acc();
        let full = "你好<x><think>深思</think>答案";
        for ch in full.chars() {
            let mut buf = [0u8; 4];
            acc.feed_minimax(ch.encode_utf8(&mut buf));
        }
        let finished = acc.finalize().unwrap();
        assert_eq!(finished.message["reasoning_content"], json!("深思"));
        assert_eq!(finished.message["content"], json!("你好<x>答案"));
    }

    #[test]
    fn feed_translated_trips_consecutive_parse_error_circuit_breaker() {
        let mut acc = Accumulator::new(
            "claude-opus-4",
            "test-anth",
            Translator::Anthropic(Box::default()),
        );
        for _ in 0..(MAX_CONSECUTIVE_PARSE_ERRORS - 1) {
            assert!(!acc.feed_payload("not-json").unwrap());
        }
        let err = acc
            .feed_payload("not-json")
            .expect_err("10th consecutive parse error on translated stream must trip breaker");
        assert!(matches!(err, Stop::Raise(_)));
    }

    #[test]
    fn usage_and_gemini_saturating_math_and_tool_index_caps_do_not_overflow() {
        // Extreme token counts saturate instead of panicking on i64 overflow.
        let mut gemini = GeminiTranslator::default();
        let ev = json!({
            "usageMetadata": {
                "promptTokenCount": i64::MAX,
                "candidatesTokenCount": i64::MAX,
                "thoughtsTokenCount": 100
            }
        });
        let items = gemini.translate(ev.as_object().unwrap()).unwrap();
        assert_eq!(items.len(), 1);

        let anth_usage = json!({
            "input_tokens": i64::MAX,
            "output_tokens": 10,
            "cache_creation_input_tokens": 100,
            "cache_read_input_tokens": 200
        });
        let converted = usage::convert_anthropic_usage(anth_usage.as_object().unwrap()).unwrap();
        assert_eq!(converted["prompt_tokens"], json!(i64::MAX));
        assert_eq!(converted["total_tokens"], json!(i64::MAX));

        // Gemini tool call index cap rejects calls beyond MAX_TOOL_CALL_INDEX.
        let mut g_cap = GeminiTranslator::default();
        for _ in 0..=MAX_TOOL_CALL_INDEX {
            let call = json!({
                "candidates": [{"content": {"parts": [{"functionCall": {"name": "ping", "args": {}}}]}}]
            });
            let _ = g_cap.translate(call.as_object().unwrap()).unwrap();
        }
        let over = json!({
            "candidates": [{"content": {"parts": [{"functionCall": {"name": "ping", "args": {}}}]}}]
        });
        let over_items = g_cap.translate(over.as_object().unwrap()).unwrap();
        assert!(matches!(
            over_items.first(),
            Some(Translated::Chunk(v)) if v.get("error").is_some()
        ));

        // Responses tool call index cap rejects calls beyond MAX_OUTPUT_INDEX.
        let mut r_cap = ResponsesTranslator::default();
        for i in 0..=MAX_TOOL_CALL_INDEX {
            let ev = json!({
                "type": "response.output_item.added",
                "output_index": i,
                "item": {
                    "type": "function_call",
                    "id": format!("fc_{i}"),
                    "call_id": format!("call_{i}"),
                    "name": "ping",
                    "arguments": "{}"
                }
            });
            let _ = r_cap.translate(ev.as_object().unwrap()).unwrap();
        }
        let over_r = json!({
            "type": "response.output_item.added",
            "item": {
                "type": "function_call",
                "id": "fc_over",
                "call_id": "call_over",
                "name": "ping",
                "arguments": "{}"
            }
        });
        let over_r_items = r_cap.translate(over_r.as_object().unwrap()).unwrap();
        assert!(matches!(
            over_r_items.first(),
            Some(Translated::Chunk(v)) if v.get("error").is_some()
        ));
    }
}
