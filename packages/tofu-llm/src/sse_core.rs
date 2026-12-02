//! Pure-Rust transport-agnostic SSE chunk accumulator, MiniMax `<think>` demux,
//! tool-call slot-splitting/reissue state machine, SSE-embedded error classifier,
//! and finalize/anomaly projection (`lib/llm/_sse_core.py`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::errors::{
    classified_to_value, classify_http_error, is_prompt_too_long, provider_error_http_status,
    repair_mojibake, ClassifyHttpErrorInput,
};
use crate::stream_result::is_gateway_limit_response;

pub const INTERNAL_TOOL_PREFIXES: &[&str] = &["antml:", "anthropic.", "__"];
pub const MAX_CONSECUTIVE_PARSE_ERRORS: usize = 10;
pub const MAX_TOOL_CALL_INDEX: usize = 4095;
pub const MAX_TOOL_CALL_ID_CHARS: usize = 512;
const MAX_TOOL_PROGRESS_KEY_CHARS: usize = 560;

const ANTHROPIC_MODEL_EVENT_TYPES: &[&str] = &[
    "message_start",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
    "message_delta",
    "message_stop",
];

pub fn foreign_chat_payload_protocol(payload: &Value) -> &'static str {
    let Some(obj) = payload.as_object() else {
        return "";
    };
    if obj.contains_key("choices") || obj.get("error").is_some_and(|v| !v.is_null()) {
        return "";
    }
    let Some(kind) = obj.get("type").and_then(Value::as_str) else {
        return "";
    };
    if ANTHROPIC_MODEL_EVENT_TYPES.contains(&kind) {
        return "anthropic";
    }
    if kind.starts_with("response.") {
        return "responses";
    }
    ""
}

fn status_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"status code[:\s]+(\d{3})").unwrap())
}

const SSE_QUOTA_PATTERNS: &[&str] = &[
    "too many tokens",
    "too many requests",
    "quota exceeded",
    "rate exceeded",
    "tokens per day",
    "tokens per minute",
    "requests per day",
    "requests per minute",
    "throttling",
    "throttled",
];

const SSE_RETRYABLE_PATTERNS: &[&str] = &[
    "负载较高",
    "server overload",
    "service overload",
    "capacity",
    "try again later",
    "稍后重试",
    "temporarily unavailable",
];

const SSE_NON_RETRYABLE_PATTERNS: &[&str] = &[
    "not support model",
    "invalid api key",
    "unauthorized",
    "forbidden",
    "not found",
    "plan not support",
    "permission denied",
];

#[allow(clippy::too_many_arguments)]
pub fn classify_sse_error(
    eo: &Value,
    model: &str,
    max_tokens: i64,
    credential_present: bool,
    produced_output: bool,
    detected_token_limit: Option<i64>,
    trace_id: &str,
    now: f64,
) -> Value {
    let raw_err_text = match eo.as_object() {
        Some(obj) => obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        None => match eo {
            Value::String(s) => s.clone(),
            Value::Null => "None".to_owned(),
            other => other.to_string(),
        },
    };
    let mut err_text = repair_mojibake(&raw_err_text);
    let err_lower = err_text.to_lowercase();

    if let Some(structured_status) = provider_error_http_status(eo) {
        let wrapped =
            repair_mojibake(&serde_json::to_string(&json!({"error": eo})).unwrap_or_default());
        let mut classified = classify_http_error(&ClassifyHttpErrorInput {
            status_code: i64::from(structured_status),
            err_msg: wrapped,
            model: model.to_owned(),
            max_tokens,
            credential_present,
            detected_token_limit,
            now,
        });
        let is_repair_err = matches!(
            classified.exception_class.as_str(),
            "UnsupportedRequestParameterError"
                | "ThinkingBlockBindingError"
                | "MissingRequestHeaderError"
        );
        if is_repair_err && produced_output {
            classified.exception_class = "BadRequestError".to_owned();
        }
        let mut out = classified_to_value(&classified);
        out.as_object_mut()
            .unwrap()
            .insert("source".into(), Value::String("structured_http".to_owned()));
        return out;
    }

    if let Some(limit) = detected_token_limit {
        if limit > 0 {
            return json!({
                "source": "sse",
                "exception_class": "ModelLimitError",
                "display_msg": format!("SSE error (token limit): {err_text}"),
                "detected_limit": limit,
            });
        }
    }
    if is_prompt_too_long(&err_text) {
        return json!({
            "source": "sse",
            "exception_class": "PromptTooLongError",
            "display_msg": format!("SSE error: {err_text}"),
        });
    }

    let sse_err_type = eo
        .as_object()
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut sse_http_code = match eo.as_object().and_then(|o| o.get("http_code")) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    if sse_http_code.is_empty() {
        if let Some(caps) = status_code_re().captures(&err_lower) {
            sse_http_code = caps.get(1).unwrap().as_str().to_owned();
        }
    }

    let is_non_retryable = SSE_NON_RETRYABLE_PATTERNS
        .iter()
        .any(|p| err_lower.contains(p));
    let is_quota = !is_non_retryable
        && (sse_http_code == "429" || SSE_QUOTA_PATTERNS.iter().any(|p| err_lower.contains(p)));
    let is_retryable = !is_non_retryable
        && !is_quota
        && (sse_err_type == "server_error"
            || sse_http_code.starts_with('5')
            || SSE_RETRYABLE_PATTERNS.iter().any(|p| err_lower.contains(p)));

    let clip180: String = err_text.chars().take(180).collect();
    if is_quota {
        return json!({
            "source": "sse",
            "exception_class": "RateLimitError",
            "display_msg": format!("SSE error: {err_text}"),
            "reason": format!("HTTP 429: {clip180}"),
            "is_gateway": false,
            "status_code": 0,
        });
    }
    if is_retryable {
        let status: i64 =
            if !sse_http_code.is_empty() && sse_http_code.bytes().all(|b| b.is_ascii_digit()) {
                sse_http_code.parse::<i64>().unwrap_or(500)
            } else {
                500
            };
        if matches!(status, 502..=504) {
            return json!({
                "source": "sse",
                "exception_class": "RateLimitError",
                "display_msg": format!("SSE error: {err_text}"),
                "is_gateway": true,
                "reason": format!("HTTP {status}: {clip180}"),
                "status_code": 0,
            });
        }
        return json!({
            "source": "sse",
            "exception_class": "RetryableAPIError",
            "display_msg": format!("SSE error: {err_text}"),
            "status_code": status,
        });
    }

    if err_text.is_empty() {
        let t_disp = if sse_err_type.is_empty() {
            "?"
        } else {
            sse_err_type
        };
        let c_disp = if sse_http_code.is_empty() {
            "?"
        } else {
            sse_http_code.as_str()
        };
        let m_disp = if model.is_empty() { "?" } else { model };
        err_text = format!(
            "<empty error body> sse_type={t_disp} http_code={c_disp} model={m_disp} trace={trace_id}"
        );
    }
    json!({
        "source": "sse",
        "exception_class": "ProviderStreamError",
        "display_msg": format!("SSE error: {err_text}"),
    })
}

fn py_type_name(val: &Value) -> &'static str {
    match val {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

#[derive(Default)]
struct StepEffects {
    stop: bool,
    thinking_deltas: Vec<String>,
    content_deltas: Vec<String>,
    ready_tool_calls: Vec<Value>,
    tool_progress_events: Vec<Value>,
    malformed: Vec<Value>,
    anomalies: Vec<Value>,
    provider_finish: bool,
    done: bool,
    sse_error: Option<Value>,
    parse_error_abort: Option<String>,
}

impl StepEffects {
    fn into_value(self) -> Value {
        json!({
            "stop": self.stop,
            "thinking_deltas": self.thinking_deltas,
            "content_deltas": self.content_deltas,
            "ready_tool_calls": self.ready_tool_calls,
            "tool_progress_events": self.tool_progress_events,
            "malformed": self.malformed,
            "anomalies": self.anomalies,
            "provider_finish": self.provider_finish,
            "done": self.done,
            "sse_error": self.sse_error,
            "parse_error_abort": self.parse_error_abort,
        })
    }
}

pub struct SseAccumulatorEngine {
    pub model: String,
    pub trace_id: String,
    pub mm_mode: bool,
    pub mm_in_think: bool,
    pub mm_buf: String,
    pub sent_tool_names: HashSet<String>,
    pub content: String,
    pub thinking_text: String,
    pub thinking_signature: String,
    pub tool_calls_acc: BTreeMap<usize, Value>,
    pub finish_reason: Option<String>,
    pub usage: Option<Value>,
    pub saw_done: bool,
    pub saw_finish_reason: bool,
    pub chunk_count: usize,
    pub aborted_by_client: bool,
    pub protocol_mismatch_stop: bool,
    pub consecutive_parse_errors: usize,
    pub malformed_frame_count: usize,
    progress_tool_slots: HashSet<String>,
    pub tc_obs_index_absent: usize,
    pub tc_obs_name_reissue: usize,
    tc_unindexed_slot: Option<usize>,
    tc_index_map: HashMap<usize, usize>,
    pub tc_obs_slot_split: usize,
}

impl SseAccumulatorEngine {
    pub fn new(
        model: String,
        trace_id: String,
        mm_mode: bool,
        sent_tool_names: HashSet<String>,
    ) -> Self {
        Self {
            model,
            trace_id,
            mm_mode,
            mm_in_think: false,
            mm_buf: String::new(),
            sent_tool_names,
            content: String::new(),
            thinking_text: String::new(),
            thinking_signature: String::new(),
            tool_calls_acc: BTreeMap::new(),
            finish_reason: None,
            usage: None,
            saw_done: false,
            saw_finish_reason: false,
            chunk_count: 0,
            aborted_by_client: false,
            protocol_mismatch_stop: false,
            consecutive_parse_errors: 0,
            malformed_frame_count: 0,
            progress_tool_slots: HashSet::new(),
            tc_obs_index_absent: 0,
            tc_obs_name_reissue: 0,
            tc_unindexed_slot: None,
            tc_index_map: HashMap::new(),
            tc_obs_slot_split: 0,
        }
    }

    pub fn produced_output(&self) -> bool {
        !self.content.is_empty()
            || !self.thinking_text.is_empty()
            || !self.thinking_signature.is_empty()
            || !self.tool_calls_acc.is_empty()
            || !self.mm_buf.is_empty()
    }

    pub fn snapshot(&self) -> Value {
        let mut tc_map = Map::new();
        for (k, v) in &self.tool_calls_acc {
            tc_map.insert(k.to_string(), v.clone());
        }
        json!({
            "content": self.content,
            "thinking_text": self.thinking_text,
            "thinking_signature": self.thinking_signature,
            "tool_calls_acc": Value::Object(tc_map),
            "finish_reason": self.finish_reason,
            "usage": self.usage,
            "saw_done": self.saw_done,
            "saw_finish_reason": self.saw_finish_reason,
            "chunk_count": self.chunk_count,
            "aborted_by_client": self.aborted_by_client,
            "protocol_mismatch_stop": self.protocol_mismatch_stop,
            "consecutive_parse_errors": self.consecutive_parse_errors,
            "malformed_frame_count": self.malformed_frame_count,
            "produced_output": self.produced_output(),
            "tc_obs_index_absent": self.tc_obs_index_absent,
            "tc_obs_name_reissue": self.tc_obs_name_reissue,
            "tc_obs_slot_split": self.tc_obs_slot_split,
        })
    }

    fn record_malformed(&mut self, effects: &mut StepEffects, count: usize, diag: String) {
        self.malformed_frame_count += count;
        effects
            .malformed
            .push(json!({"count": count, "diagnostics": [diag]}));
    }

    pub fn feed_openai_payload(&mut self, data_str: &str) -> Value {
        let mut effects = StepEffects::default();
        if self.protocol_mismatch_stop {
            effects.stop = true;
            return effects.into_value();
        }
        if data_str == "[DONE]" {
            self.saw_done = true;
            effects.done = true;
            effects.stop = true;
            return effects.into_value();
        }
        if data_str.trim().is_empty() {
            return effects.into_value();
        }
        self.chunk_count += 1;

        let chunk: Value = match serde_json::from_str(data_str) {
            Ok(v) => v,
            Err(_) => {
                self.consecutive_parse_errors += 1;
                let diag = format!(
                    "invalid_json: chunk={} error=JSONDecodeError",
                    self.chunk_count
                );
                self.record_malformed(&mut effects, 1, diag);
                if self.consecutive_parse_errors >= MAX_CONSECUTIVE_PARSE_ERRORS {
                    effects.anomalies.push(json!({
                        "reason": "parse_error",
                        "consecutive_errors": self.consecutive_parse_errors,
                        "chunk_count": self.chunk_count,
                        "model": if self.model.is_empty() { "?" } else { self.model.as_str() },
                    }));
                    effects.parse_error_abort = Some(format!(
                        "{} consecutive SSE parse errors — stream appears corrupt",
                        self.consecutive_parse_errors
                    ));
                }
                return effects.into_value();
            }
        };

        self.consecutive_parse_errors = 0;
        let foreign = foreign_chat_payload_protocol(&chunk);
        if !foreign.is_empty() {
            self.protocol_mismatch_stop = true;
            let diag = format!(
                "protocol_mismatch: {foreign} model payload received on an OpenAI Chat stream"
            );
            self.record_malformed(&mut effects, 1, diag);
            effects.anomalies.push(json!({
                "reason": "protocol_mismatch",
                "foreign_protocol": foreign,
                "model": self.model,
            }));
            effects.stop = true;
            return effects.into_value();
        }

        self.process_openai_chunk_into(&chunk, &mut effects);
        effects.into_value()
    }

    pub fn process_openai_chunk(&mut self, chunk: &Value) -> Value {
        let mut effects = StepEffects::default();
        self.process_openai_chunk_into(chunk, &mut effects);
        effects.into_value()
    }

    pub fn process_translated_chunks(&mut self, items: &[Value]) -> Value {
        let mut effects = StepEffects::default();
        for item in items {
            if item.as_str() == Some("[DONE]") {
                self.saw_done = true;
                effects.done = true;
                effects.stop = true;
                break;
            }
            if let Some(s) = item.as_str() {
                match serde_json::from_str::<Value>(s) {
                    Ok(parsed) => {
                        self.process_openai_chunk_into(&parsed, &mut effects);
                        if effects.sse_error.is_some() {
                            break;
                        }
                    }
                    Err(_) => {
                        self.record_malformed(
                            &mut effects,
                            1,
                            "invalid_translated_json: error=JSONDecodeError".to_owned(),
                        );
                    }
                }
            } else {
                self.process_openai_chunk_into(item, &mut effects);
                if effects.sse_error.is_some() {
                    break;
                }
            }
        }
        effects.into_value()
    }

    fn process_openai_chunk_into(&mut self, chunk: &Value, effects: &mut StepEffects) {
        let Some(obj) = chunk.as_object() else {
            self.record_malformed(
                effects,
                1,
                "invalid_json_shape: provider event was not an object".to_owned(),
            );
            return;
        };
        if let Some(err) = obj.get("error") {
            if !err.is_null() {
                effects.sse_error = Some(err.clone());
                return;
            }
        }
        if let Some(u) = obj.get("usage") {
            if is_truthy(u) {
                if u.is_object() {
                    self.usage = Some(u.clone());
                } else {
                    self.record_malformed(
                        effects,
                        1,
                        "invalid_usage: expected an object".to_owned(),
                    );
                }
            }
        }

        let choices = match obj.get("choices") {
            None => &[] as &[Value],
            Some(Value::Array(a)) => a.as_slice(),
            _ => {
                self.record_malformed(effects, 1, "invalid_choices: expected an array".to_owned());
                return;
            }
        };
        if choices.is_empty() {
            return;
        }
        let Some(choice) = choices[0].as_object() else {
            self.record_malformed(effects, 1, "invalid_choice: expected an object".to_owned());
            return;
        };

        if choice.contains_key("message") && !choice.contains_key("delta") {
            self.record_malformed(
                effects,
                1,
                "unexpected_message_snapshot: SSE choice lacks delta".to_owned(),
            );
        }
        let empty = Map::new();
        let delta = match choice.get("delta") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(m)) => m,
            _ => {
                self.record_malformed(effects, 1, "invalid_delta: expected an object".to_owned());
                &empty
            }
        };
        if let Some(fr) = choice.get("finish_reason") {
            if is_truthy(fr) {
                if let Some(s) = fr.as_str() {
                    self.finish_reason = Some(s.to_owned());
                    self.saw_finish_reason = true;
                    effects.provider_finish = true;
                } else {
                    self.record_malformed(
                        effects,
                        1,
                        "invalid_finish_reason: expected a string".to_owned(),
                    );
                }
            }
        }
        if let Some(cu) = choice.get("usage") {
            if is_truthy(cu) {
                if cu.is_object() {
                    self.usage = Some(cu.clone());
                } else {
                    self.record_malformed(
                        effects,
                        1,
                        "invalid_choice_usage: expected an object".to_owned(),
                    );
                }
            }
        }
        self.handle_delta(delta, effects);
    }

    fn handle_delta(&mut self, delta: &Map<String, Value>, effects: &mut StepEffects) {
        let mut td = String::new();
        for key in ["thinking", "reasoning_content", "reasoning"] {
            let Some(val) = delta.get(key) else {
                continue;
            };
            if val.is_null() {
                continue;
            }
            if let Some(s) = val.as_str() {
                if !s.is_empty() {
                    td = s.to_owned();
                    break;
                }
            } else {
                self.record_malformed(effects, 1, format!("invalid_{key}: expected a string"));
            }
        }
        if td.is_empty() && delta.get("role").and_then(Value::as_str) == Some("thinking") {
            match delta.get("content") {
                None | Some(Value::Null) => {}
                Some(Value::String(s)) => td = s.clone(),
                _ => self.record_malformed(
                    effects,
                    1,
                    "invalid_thinking_content: expected a string".to_owned(),
                ),
            }
        }

        if let Some(rd_val) = delta.get("reasoning_details") {
            if let Some(rd_parts) = rd_val.as_array() {
                if td.is_empty() {
                    let mut parts = Vec::new();
                    for detail in rd_parts {
                        let Some(dobj) = detail.as_object() else {
                            self.record_malformed(
                                effects,
                                1,
                                "invalid_reasoning_detail: expected an object".to_owned(),
                            );
                            continue;
                        };
                        let dt = dobj
                            .get("thinking")
                            .filter(|v| is_truthy(v))
                            .or_else(|| dobj.get("text"));
                        match dt {
                            None | Some(Value::Null) => {}
                            Some(Value::String(s)) => parts.push(s.as_str()),
                            _ => self.record_malformed(
                                effects,
                                1,
                                "invalid_reasoning_text: expected a string".to_owned(),
                            ),
                        }
                    }
                    td = parts.concat();
                }
                for detail in rd_parts {
                    let Some(dobj) = detail.as_object() else {
                        continue;
                    };
                    let Some(sig) = dobj.get("signature") else {
                        continue;
                    };
                    if !is_truthy(sig) {
                        continue;
                    }
                    if let Some(s) = sig.as_str() {
                        self.thinking_signature.push_str(s);
                    } else {
                        self.record_malformed(
                            effects,
                            1,
                            "invalid_reasoning_signature: expected a string".to_owned(),
                        );
                    }
                }
            } else if !rd_val.is_null() {
                self.record_malformed(
                    effects,
                    1,
                    "invalid_reasoning_details: expected an array".to_owned(),
                );
            }
        }

        if !td.is_empty() {
            self.thinking_text.push_str(&td);
            effects.thinking_deltas.push(td);
        }

        if let Some(tsig) = delta.get("thinking_signature") {
            if is_truthy(tsig) {
                if let Some(s) = tsig.as_str() {
                    self.thinking_signature.push_str(s);
                } else {
                    self.record_malformed(
                        effects,
                        1,
                        "invalid_thinking_signature: expected a string".to_owned(),
                    );
                }
            }
        }

        if delta.contains_key("content")
            && delta.get("role").and_then(Value::as_str) != Some("thinking")
        {
            let cd = match delta.get("content") {
                None | Some(Value::Null) => "",
                Some(Value::String(s)) => s.as_str(),
                _ => {
                    self.record_malformed(
                        effects,
                        1,
                        "invalid_content_delta: expected a string".to_owned(),
                    );
                    ""
                }
            };
            if !cd.is_empty() {
                if self.mm_mode {
                    self.feed_minimax(cd, effects);
                } else {
                    self.content.push_str(cd);
                    effects.content_deltas.push(cd.to_owned());
                }
            }
        }

        let tc_list: &[Value] = match delta.get("tool_calls") {
            None | Some(Value::Null) => &[],
            Some(Value::Array(a)) => a.as_slice(),
            _ => {
                self.record_malformed(
                    effects,
                    1,
                    "invalid_tool_calls: expected an array".to_owned(),
                );
                &[]
            }
        };

        for tc_val in tc_list {
            let Some(tc_orig) = tc_val.as_object() else {
                self.record_malformed(
                    effects,
                    1,
                    "invalid_tool_delta: tool delta was not an object".to_owned(),
                );
                continue;
            };
            let mut incoming_id = String::new();
            if let Some(raw_id) = tc_orig.get("id") {
                if !raw_id.is_null() {
                    if let Some(s) = raw_id.as_str() {
                        if s.chars().count() > MAX_TOOL_CALL_ID_CHARS {
                            self.record_malformed(
                                effects,
                                1,
                                format!(
                                    "invalid_tool_id: identifier exceeded {MAX_TOOL_CALL_ID_CHARS} characters"
                                ),
                            );
                        } else {
                            incoming_id = s.to_owned();
                        }
                    } else {
                        self.record_malformed(
                            effects,
                            1,
                            format!(
                                "invalid_tool_id: expected a string, got {}",
                                py_type_name(raw_id)
                            ),
                        );
                    }
                }
            }

            let mut fn_name_opt: Option<String> = None;
            let mut fn_args_opt: Option<String> = None;
            match tc_orig.get("function") {
                None | Some(Value::Null) => {}
                Some(Value::Object(fobj)) => {
                    if let Some(rn) = fobj.get("name") {
                        if !rn.is_null() {
                            if let Some(s) = rn.as_str() {
                                fn_name_opt = Some(s.to_owned());
                            } else {
                                self.record_malformed(
                                    effects,
                                    1,
                                    format!(
                                        "invalid_tool_name: expected a string, got {}",
                                        py_type_name(rn)
                                    ),
                                );
                                fn_name_opt = Some(String::new());
                            }
                        }
                    }
                    if let Some(ra) = fobj.get("arguments") {
                        if !ra.is_null() {
                            if let Some(s) = ra.as_str() {
                                fn_args_opt = Some(s.to_owned());
                            } else {
                                self.record_malformed(
                                    effects,
                                    1,
                                    format!(
                                        "invalid_tool_arguments_delta: expected a string, got {}",
                                        py_type_name(ra)
                                    ),
                                );
                            }
                        }
                    }
                }
                Some(other) => {
                    self.record_malformed(
                        effects,
                        1,
                        format!(
                            "invalid_tool_function: expected an object, got {}",
                            py_type_name(other)
                        ),
                    );
                }
            }

            let caller_present = tc_orig.contains_key("caller");
            let caller_value = tc_orig.get("caller").cloned().unwrap_or(Value::Null);
            if caller_present && !caller_value.is_null() && !caller_value.is_object() {
                self.record_malformed(
                    effects,
                    1,
                    format!(
                        "invalid_tool_caller: expected an object, got {}",
                        py_type_name(&caller_value)
                    ),
                );
            }

            let progress_key: String = if !incoming_id.is_empty() {
                incoming_id
                    .chars()
                    .take(MAX_TOOL_PROGRESS_KEY_CHARS)
                    .collect()
            } else {
                let raw_pi = tc_orig.get("index");
                let pi_str = match raw_pi {
                    None => "missing".to_owned(),
                    Some(Value::String(s)) => s.chars().take(MAX_TOOL_PROGRESS_KEY_CHARS).collect(),
                    Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n
                        .to_string()
                        .chars()
                        .take(MAX_TOOL_PROGRESS_KEY_CHARS)
                        .collect(),
                    Some(Value::Bool(b)) => {
                        if *b {
                            "True".to_owned()
                        } else {
                            "False".to_owned()
                        }
                    }
                    Some(other) => format!("<{}>", py_type_name(other)),
                };
                format!("index:{pi_str}")
                    .chars()
                    .take(MAX_TOOL_PROGRESS_KEY_CHARS)
                    .collect()
            };

            let recognized = fn_name_opt.as_deref().is_some_and(|n| !n.trim().is_empty());
            let new_recognized = recognized && self.progress_tool_slots.insert(progress_key);
            effects.tool_progress_events.push(json!({
                "recognized": new_recognized,
                "argument_delta": fn_args_opt.as_deref().unwrap_or(""),
                "name": fn_name_opt,
                "call_id": incoming_id,
            }));

            if !tc_orig.contains_key("index") {
                self.tc_obs_index_absent += 1;
                if self.tc_obs_index_absent == 1 {
                    effects.anomalies.push(json!({
                        "reason": "tool_call_index_absent",
                        "model": self.model,
                        "trace": self.trace_id,
                        "chunks": self.chunk_count,
                    }));
                }
            }

            let raw_upstream_idx = tc_orig.get("index");
            let mut upstream_idx: Option<usize> = None;
            if let Some(val) = raw_upstream_idx {
                if !val.is_boolean() {
                    if let Some(n) = val.as_i64() {
                        if n >= 0 && (n as usize) <= MAX_TOOL_CALL_INDEX {
                            upstream_idx = Some(n as usize);
                        }
                    } else if let Some(s) = val.as_str() {
                        let trimmed = s.trim();
                        if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                            let digits = trimmed.trim_start_matches('0');
                            let digits = if digits.is_empty() { "0" } else { digits };
                            if digits.len() <= 4 {
                                if let Ok(n) = digits.parse::<usize>() {
                                    if n <= MAX_TOOL_CALL_INDEX {
                                        upstream_idx = Some(n);
                                    }
                                }
                            }
                        }
                    }
                }
                if upstream_idx.is_none() {
                    self.record_malformed(
                        effects,
                        1,
                        format!(
                            "invalid_tool_index: expected an integer between 0 and {MAX_TOOL_CALL_INDEX}, got {}",
                            py_type_name(val)
                        ),
                    );
                }
            }

            let mut idx: usize = if let Some(ui) = upstream_idx {
                self.tc_index_map.get(&ui).copied().unwrap_or(ui)
            } else {
                let next = self.tc_unindexed_slot.unwrap_or_else(|| {
                    self.tool_calls_acc.keys().next_back().map_or(0, |&m| m + 1)
                });
                self.tc_unindexed_slot = Some(next);
                next
            };

            if !self.tool_calls_acc.contains_key(&idx) {
                if idx > 0 {
                    if let Some(prev) = self.tool_calls_acc.get(&(idx - 1)) {
                        let prev_name = prev
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !prev_name.is_empty() {
                            effects.ready_tool_calls.push(prev.clone());
                        }
                    }
                }
                self.tool_calls_acc.insert(
                    idx,
                    json!({
                        "id": "",
                        "type": "function",
                        "function": {"name": "", "arguments": ""},
                    }),
                );
            }

            let mut slot_id_before = self.tool_calls_acc[&idx]
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();

            if !incoming_id.is_empty()
                && !slot_id_before.is_empty()
                && incoming_id != slot_id_before
            {
                self.tc_obs_slot_split += 1;
                effects.anomalies.push(json!({
                    "reason": "tool_call_slot_split",
                    "model": self.model,
                    "trace": self.trace_id,
                    "slot": idx,
                    "previous_id": slot_id_before,
                    "incoming_id": incoming_id,
                    "chunks": self.chunk_count,
                }));
                idx = self.tool_calls_acc.keys().next_back().map_or(0, |&m| m + 1);
                self.tc_unindexed_slot = Some(idx);
                if let Some(ui) = upstream_idx {
                    self.tc_index_map.insert(ui, idx);
                }
                self.tool_calls_acc.insert(
                    idx,
                    json!({
                        "id": incoming_id,
                        "type": "function",
                        "function": {"name": "", "arguments": ""},
                    }),
                );
                slot_id_before.clear();
            } else if !incoming_id.is_empty() {
                self.tool_calls_acc
                    .get_mut(&idx)
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .insert("id".into(), Value::String(incoming_id.clone()));
            }

            if let Some(ec) = tc_orig.get("extra_content") {
                if is_truthy(ec) {
                    self.tool_calls_acc
                        .get_mut(&idx)
                        .unwrap()
                        .as_object_mut()
                        .unwrap()
                        .insert("extra_content".into(), ec.clone());
                }
            }
            if caller_present {
                self.tool_calls_acc
                    .get_mut(&idx)
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .insert("caller".into(), caller_value.clone());
            }

            let mut ignore_reissued_arguments = false;
            if let Some(ref incoming_name) = fn_name_opt {
                if !incoming_name.is_empty() {
                    let prev_name = self.tool_calls_acc[&idx]["function"]["name"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    let new_id = !incoming_id.is_empty()
                        && !slot_id_before.is_empty()
                        && incoming_id != slot_id_before;
                    if prev_name.is_empty() {
                        self.tool_calls_acc.get_mut(&idx).unwrap()["function"]["name"] =
                            Value::String(incoming_name.clone());
                    } else if &prev_name == incoming_name && !new_id {
                        if let Some(ref inc_args) = fn_args_opt {
                            let cur_args = self.tool_calls_acc[&idx]["function"]["arguments"]
                                .as_str()
                                .unwrap_or("");
                            if !inc_args.is_empty() && inc_args == cur_args {
                                ignore_reissued_arguments = true;
                            }
                        }
                    } else if !new_id
                        && self.tc_is_name_fragment(&prev_name, incoming_name, &incoming_id, idx)
                    {
                        self.tool_calls_acc.get_mut(&idx).unwrap()["function"]["name"] =
                            Value::String(format!("{prev_name}{incoming_name}"));
                    } else {
                        self.tc_obs_slot_split += 1;
                        effects.anomalies.push(json!({
                            "reason": "tool_call_slot_split",
                            "model": self.model,
                            "trace": self.trace_id,
                            "slot": idx,
                            "prev_name": prev_name,
                            "incoming_name": incoming_name,
                            "chunks": self.chunk_count,
                        }));
                        if !slot_id_before.is_empty() {
                            self.tool_calls_acc.get_mut(&idx).unwrap()["id"] =
                                Value::String(slot_id_before);
                        } else if !incoming_id.is_empty() {
                            self.tool_calls_acc.get_mut(&idx).unwrap()["id"] =
                                Value::String(String::new());
                        }
                        idx = self.tool_calls_acc.keys().next_back().map_or(0, |&m| m + 1);
                        self.tc_unindexed_slot = Some(idx);
                        if let Some(ui) = upstream_idx {
                            self.tc_index_map.insert(ui, idx);
                        }
                        let mut new_tc = Map::new();
                        new_tc.insert("id".into(), Value::String(incoming_id.clone()));
                        new_tc.insert("type".into(), Value::String("function".to_owned()));
                        new_tc.insert(
                            "function".into(),
                            json!({"name": incoming_name, "arguments": ""}),
                        );
                        if let Some(ec) = tc_orig.get("extra_content") {
                            if is_truthy(ec) {
                                new_tc.insert("extra_content".into(), ec.clone());
                            }
                        }
                        if caller_present {
                            new_tc.insert("caller".into(), caller_value.clone());
                        }
                        self.tool_calls_acc.insert(idx, Value::Object(new_tc));
                    }
                }
            }

            if let Some(ref args_delta) = fn_args_opt {
                if !ignore_reissued_arguments {
                    let prev_args = self.tool_calls_acc[&idx]["function"]["arguments"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    self.tool_calls_acc.get_mut(&idx).unwrap()["function"]["arguments"] =
                        Value::String(format!("{prev_args}{args_delta}"));
                }
            }
        }
    }

    fn tc_is_name_fragment(
        &self,
        prev_name: &str,
        incoming: &str,
        incoming_id: &str,
        idx: usize,
    ) -> bool {
        let Some(slot) = self.tool_calls_acc.get(&idx) else {
            return true;
        };
        let slot_id = slot.get("id").and_then(Value::as_str).unwrap_or("");
        if !incoming_id.is_empty() && !slot_id.is_empty() && incoming_id != slot_id {
            return false;
        }
        let slot_args = slot
            .get("function")
            .and_then(|f| f.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !slot_args.is_empty() {
            return false;
        }
        if self.sent_tool_names.is_empty() {
            return true;
        }
        let joined = format!("{prev_name}{incoming}");
        let prev_complete = self.sent_tool_names.contains(prev_name);
        let joined_plausible = self.sent_tool_names.contains(&joined)
            || self.sent_tool_names.iter().any(|n| n.starts_with(&joined));
        joined_plausible && !prev_complete
    }

    fn feed_minimax(&mut self, cd: &str, effects: &mut StepEffects) {
        self.mm_buf.push_str(cd);
        while !self.mm_buf.is_empty() {
            if self.mm_in_think {
                if let Some(end_idx) = self.mm_buf.find("</think>") {
                    let think_part = self.mm_buf[..end_idx].to_owned();
                    if !think_part.is_empty() {
                        self.thinking_text.push_str(&think_part);
                        effects.thinking_deltas.push(think_part);
                    }
                    self.mm_buf.drain(..end_idx + "</think>".len());
                    self.mm_in_think = false;
                } else {
                    let chunk = std::mem::take(&mut self.mm_buf);
                    self.thinking_text.push_str(&chunk);
                    effects.thinking_deltas.push(chunk);
                }
            } else if let Some(start_idx) = self.mm_buf.find("<think>") {
                let before = self.mm_buf[..start_idx].to_owned();
                if !before.is_empty() {
                    self.content.push_str(&before);
                    effects.content_deltas.push(before);
                }
                self.mm_buf.drain(..start_idx + "<think>".len());
                self.mm_in_think = true;
            } else {
                let chars: Vec<(usize, char)> = self.mm_buf.char_indices().collect();
                let tail_start = if chars.len() > 7 {
                    chars[chars.len() - 7].0
                } else {
                    0
                };
                if chars.len() > 7 && self.mm_buf[tail_start..].contains('<') {
                    let lt_rel = self.mm_buf[tail_start..].rfind('<').unwrap();
                    let safe_end = tail_start + lt_rel;
                    let safe = self.mm_buf[..safe_end].to_owned();
                    if !safe.is_empty() {
                        self.content.push_str(&safe);
                        effects.content_deltas.push(safe);
                    }
                    self.mm_buf.drain(..safe_end);
                    break;
                } else {
                    let chunk = std::mem::take(&mut self.mm_buf);
                    self.content.push_str(&chunk);
                    effects.content_deltas.push(chunk);
                }
            }
        }
    }

    pub fn last_tool_call(&self) -> Option<Value> {
        let (_, call) = self.tool_calls_acc.iter().next_back()?;
        let name = call
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if name.is_empty() {
            None
        } else {
            Some(call.clone())
        }
    }

    pub fn finalize_core(&mut self, semantic_progress_timeout_s: f64) -> Value {
        let mut flush_thinking = Vec::new();
        let mut flush_content = Vec::new();
        if self.mm_mode && !self.mm_buf.is_empty() {
            let chunk = std::mem::take(&mut self.mm_buf);
            if self.mm_in_think {
                self.thinking_text.push_str(&chunk);
                flush_thinking.push(chunk);
            } else {
                self.content.push_str(&chunk);
                flush_content.push(chunk);
            }
        }

        if self.mm_mode && !self.thinking_text.is_empty() {
            if let Some(Value::Object(ref mut u)) = self.usage {
                if !u.contains_key("reasoning_tokens") {
                    if let Some(rt) = u
                        .get("completion_tokens_details")
                        .and_then(Value::as_object)
                        .and_then(|ctd| ctd.get("reasoning_tokens"))
                        .cloned()
                    {
                        if !rt.is_boolean() && rt.as_f64().is_some_and(|v| v > 0.0) {
                            u.insert("reasoning_tokens".into(), rt);
                        }
                    }
                }
            }
        }

        let tool_calls_seen = self.tool_calls_acc.len();
        let mut filtered: BTreeMap<usize, Value> = BTreeMap::new();
        for (&idx, tc_entry) in &self.tool_calls_acc {
            let fn_name = tc_entry
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if INTERNAL_TOOL_PREFIXES
                .iter()
                .any(|p| fn_name.starts_with(p))
            {
                continue;
            }
            let mut copy = tc_entry.clone();
            let args_blank = copy
                .get("function")
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .is_empty();
            if args_blank {
                if let Some(f) = copy.get_mut("function").and_then(Value::as_object_mut) {
                    f.insert("arguments".into(), Value::String("{}".to_owned()));
                }
            }
            filtered.insert(idx, copy);
        }
        self.tool_calls_acc = filtered;

        let mut unknown_tool_anomalies: Vec<Value> = Vec::new();
        if !self.tool_calls_acc.is_empty() && !self.sent_tool_names.is_empty() {
            for (&idx, tc) in &self.tool_calls_acc {
                let nm = tc["function"]["name"].as_str().unwrap_or("");
                if nm.is_empty() || self.sent_tool_names.contains(nm) {
                    continue;
                }
                let args = tc["function"]["arguments"].as_str().unwrap_or("");
                let parse_src = if args.is_empty() { "{}" } else { args };
                let args_valid = serde_json::from_str::<Value>(parse_src).is_ok();
                unknown_tool_anomalies.push(json!({
                    "slot": idx,
                    "name": nm,
                    "tc_id": tc.get("id").cloned().unwrap_or(Value::Null),
                    "args_valid_json": args_valid,
                    "args_len": args.chars().count(),
                    "obs_name_reissue": self.tc_obs_name_reissue,
                    "obs_index_absent": self.tc_obs_index_absent,
                }));
            }
        }

        let provider_finish_reason = self.finish_reason.clone();
        let finish_reason = provider_finish_reason
            .clone()
            .unwrap_or_else(|| "stop".to_owned());

        let mut msg = Map::new();
        msg.insert("role".into(), Value::String("assistant".to_owned()));
        if !self.thinking_text.is_empty() {
            msg.insert(
                "reasoning_content".into(),
                Value::String(self.thinking_text.clone()),
            );
        }
        if !self.thinking_signature.is_empty() {
            msg.insert(
                "thinking_signature".into(),
                Value::String(self.thinking_signature.clone()),
            );
        }
        if !self.tool_calls_acc.is_empty() {
            let tcs: Vec<Value> = self.tool_calls_acc.values().cloned().collect();
            msg.insert("tool_calls".into(), Value::Array(tcs));
            if !self.content.is_empty() {
                msg.insert("content".into(), Value::String(self.content.clone()));
            }
        } else {
            msg.insert("content".into(), Value::String(self.content.clone()));
        }

        let empty_response = !self.aborted_by_client
            && self.saw_finish_reason
            && provider_finish_reason.as_deref() == Some("stop")
            && self.content.trim().is_empty()
            && self.tool_calls_acc.is_empty();

        let gateway_limit_response = !self.aborted_by_client
            && self.saw_finish_reason
            && self.tool_calls_acc.is_empty()
            && is_gateway_limit_response(Some(&self.content), provider_finish_reason.as_deref(), 0);

        let tool_calls_void: Option<&str> = if !self.aborted_by_client
            && matches!(
                provider_finish_reason.as_deref(),
                Some("tool_calls" | "tool_use")
            )
            && self.tool_calls_acc.is_empty()
            && self.chunk_count > 0
        {
            Some(if tool_calls_seen > 0 {
                "filtered"
            } else {
                "gateway_no_payload"
            })
        } else {
            None
        };

        let stream_state = if self.aborted_by_client {
            "client_aborted"
        } else if self.malformed_frame_count > 0 {
            "malformed_stream"
        } else if semantic_progress_timeout_s > 0.0 {
            "semantic_progress_timeout"
        } else if !self.saw_finish_reason {
            "premature_close"
        } else if tool_calls_void.is_some() {
            "tool_payload_missing"
        } else if empty_response {
            "empty_response"
        } else if gateway_limit_response {
            "gateway_limit_response"
        } else {
            "provider_finished"
        };

        json!({
            "flush_thinking": flush_thinking,
            "flush_content": flush_content,
            "message": Value::Object(msg),
            "provider_finish_reason": provider_finish_reason,
            "finish_reason": finish_reason,
            "usage": self.usage,
            "tool_calls_seen": tool_calls_seen,
            "tool_calls_count": self.tool_calls_acc.len(),
            "unknown_tool_anomalies": unknown_tool_anomalies,
            "empty_response": empty_response,
            "gateway_limit_response": gateway_limit_response,
            "tool_calls_void": tool_calls_void,
            "stream_state": stream_state,
            "saw_done": self.saw_done,
            "saw_finish_reason": self.saw_finish_reason,
            "malformed_frame_count": self.malformed_frame_count,
            "chunk_count": self.chunk_count,
            "content_len": self.content.chars().count(),
            "thinking_len": self.thinking_text.chars().count(),
        })
    }
}

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}
