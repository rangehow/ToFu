//! Google Gemini native SSE stream translator (`streamGenerateContent?alt=sse`
//! -> OpenAI chat-completion chunks for the shared P4 [`super::Accumulator`]).
//!
//! Handles:
//! - Thinking / thought parts (`part.thought == true` -> `reasoning_content`,
//!   `part.thoughtSignature` -> `thinking_signature`),
//! - Standard text parts (`part.text` -> `content`),
//! - Function call parts (`part.functionCall` -> `tool_calls` with deterministic
//!   IDs when omitted, immediately closed for live incremental emission),
//! - `usageMetadata` (`promptTokenCount`, `candidatesTokenCount`,
//!   `totalTokenCount`, `cachedContentTokenCount`, `thoughtsTokenCount`),
//! - `finishReason` mapping (`STOP` -> `"stop"` or `"tool_calls"`, `MAX_TOKENS` ->
//!   `"length"`, `SAFETY`/`RECITATION`/`BLOCKLIST`/`PROHIBITED_CONTENT`/`SPII` ->
//!   `"content_filter"` with refusal details),
//! - `promptFeedback.blockReason` and top-level `error` frames.

#![forbid(unsafe_code)]

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use super::errors::Flow;
use super::py::{self, truthy};
use super::Translated;

#[derive(Default)]
pub(crate) struct GeminiTranslator {
    next_tool_index: usize,
    saw_tool_call: bool,
    saw_terminal_finish: bool,
    closed_tool_slots: HashSet<usize>,
    pub response_id: Option<String>,
    pub model_refusal: Option<Value>,
}

fn is_refusal_finish_reason(reason: &str) -> bool {
    matches!(
        reason,
        "SAFETY"
            | "RECITATION"
            | "BLOCKLIST"
            | "PROHIBITED_CONTENT"
            | "SPII"
            | "IMAGE_SAFETY"
            | "IMAGE_PROHIBITED_CONTENT"
    )
}

fn convert_gemini_usage(meta: &Map<String, Value>) -> Map<String, Value> {
    let count = |key: &str| -> i64 {
        meta.get(key)
            .and_then(|v| match v {
                Value::Number(n) => n
                    .as_i64()
                    .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                _ => None,
            })
            .unwrap_or(0)
            .max(0)
    };
    let prompt = count("promptTokenCount");
    let candidates = count("candidatesTokenCount");
    let thoughts = count("thoughtsTokenCount");
    let cached = count("cachedContentTokenCount");
    let total = {
        let raw = count("totalTokenCount");
        if raw > 0 {
            raw
        } else {
            prompt.saturating_add(candidates).saturating_add(thoughts)
        }
    };
    let mut usage = Map::new();
    usage.insert("prompt_tokens".into(), json!(prompt));
    usage.insert(
        "completion_tokens".into(),
        json!(candidates.saturating_add(thoughts)),
    );
    usage.insert("total_tokens".into(), json!(total));
    if cached > 0 {
        usage.insert("cached_content_token_count".into(), json!(cached));
        usage.insert("cache_read_tokens".into(), json!(cached));
        usage.insert(
            "prompt_tokens_details".into(),
            json!({"cached_tokens": cached}),
        );
    }
    if thoughts > 0 {
        usage.insert("thinking_tokens".into(), json!(thoughts));
        usage.insert("reasoning_tokens".into(), json!(thoughts));
        usage.insert(
            "completion_tokens_details".into(),
            json!({"reasoning_tokens": thoughts}),
        );
    }
    usage
}

impl GeminiTranslator {
    pub(crate) fn is_slot_closed(&self, index: usize) -> bool {
        self.closed_tool_slots.contains(&index)
    }

    pub(crate) fn translate(&mut self, event: &Map<String, Value>) -> Flow<Vec<Translated>> {
        if self.response_id.is_none() {
            if let Some(id) = event
                .get("responseId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                self.response_id = Some(id.to_owned());
            }
        }
        if let Some(error) = event.get("error").filter(|e| !e.is_null()) {
            let err_obj = match error {
                Value::Object(obj) => {
                    let mut mapped = obj.clone();
                    if let Some(code) = obj.get("code").and_then(Value::as_i64) {
                        mapped
                            .entry("http_code".to_owned())
                            .or_insert_with(|| json!(code.to_string()));
                    }
                    if !mapped.get("message").is_some_and(Value::is_string) {
                        mapped.insert("message".into(), json!("gemini stream error"));
                    }
                    Value::Object(mapped)
                }
                other => json!({"message": other.to_string(), "type": "server_error"}),
            };
            return Ok(vec![Translated::Chunk(json!({"error": err_obj}))]);
        }

        let usage_obj = event
            .get("usageMetadata")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
            .map(convert_gemini_usage);

        // Prompt-level safety block (no candidates returned).
        if let Some(block_reason) = event
            .get("promptFeedback")
            .and_then(|pf| pf.get("blockReason"))
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty() && *r != "BLOCK_REASON_UNSPECIFIED")
        {
            self.saw_terminal_finish = true;
            self.model_refusal = Some(json!({
                "category": py::prefix(block_reason, 64),
                "explanation": "Gemini prompt blocked by safety policy",
            }));
            let mut chunk = Map::new();
            chunk.insert(
                "choices".into(),
                json!([{"delta": {}, "finish_reason": "content_filter"}]),
            );
            let has_usage = usage_obj.is_some();
            if let Some(u) = usage_obj {
                chunk.insert("usage".into(), Value::Object(u));
            }
            let mut items = vec![Translated::Chunk(Value::Object(chunk))];
            if has_usage {
                items.push(Translated::Done);
            }
            return Ok(items);
        }

        let mut out: Vec<Translated> = Vec::new();
        let candidate = event
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_object);

        if let Some(cand) = candidate {
            let mut text_buf = String::new();
            let mut thought_buf = String::new();
            let mut part_message_sig: Option<String> = None;
            let mut tool_deltas: Vec<Value> = Vec::new();

            if let Some(parts) = cand
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts.iter().filter_map(Value::as_object) {
                    let is_thought = part.get("thought").and_then(Value::as_bool) == Some(true);
                    let part_sig = part
                        .get("thoughtSignature")
                        .or_else(|| part.get("thought_signature"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            if is_thought {
                                thought_buf.push_str(text);
                            } else {
                                text_buf.push_str(text);
                            }
                        }
                    }
                    if let Some(fc) = part.get("functionCall").and_then(Value::as_object) {
                        let name = fc
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_owned();
                        if !name.is_empty() {
                            if self.next_tool_index > super::MAX_TOOL_CALL_INDEX {
                                return Ok(vec![Translated::Chunk(json!({
                                    "error": {
                                        "message": "Gemini stream exceeded maximum tool call index",
                                        "type": "server_error",
                                        "http_code": "500",
                                    }
                                }))]);
                            }
                            let idx = self.next_tool_index;
                            self.next_tool_index = self.next_tool_index.saturating_add(1);
                            self.saw_tool_call = true;
                            self.closed_tool_slots.insert(idx);
                            let id = fc
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                                .unwrap_or_else(|| format!("call_gemini_{idx}"));
                            let args_json = match fc.get("args") {
                                Some(val @ Value::Object(_)) => {
                                    serde_json::to_string(val).unwrap_or_else(|_| "{}".to_owned())
                                }
                                Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
                                _ => "{}".to_owned(),
                            };
                            let mut tc = json!({
                                "index": idx,
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": args_json,
                                },
                            });
                            // Preserve opaque per-Part `thoughtSignature` directly
                            // on this functionCall rather than concatenating base64
                            // signatures across parts.
                            if let Some(sig) = part_sig {
                                tc["extra_content"] = json!({"google": {"thought_signature": sig}});
                            }
                            tool_deltas.push(tc);
                        }
                    } else if let Some(sig) = part_sig {
                        // Opaque per-Part base64 signature on a thought/text part:
                        // replace rather than concatenating across parts.
                        part_message_sig = Some(sig.to_owned());
                    }
                }
            }

            let finish_reason = cand
                .get("finishReason")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty() && *r != "FINISH_REASON_UNSPECIFIED");

            if finish_reason.is_none() && usage_obj.is_none() && tool_deltas.is_empty() {
                if !thought_buf.is_empty() {
                    out.push(Translated::ThinkingDelta(thought_buf));
                }
                if let Some(sig) = part_message_sig {
                    out.push(Translated::SignatureDelta(sig));
                }
                if !text_buf.is_empty() {
                    out.push(Translated::TextDelta(text_buf));
                }
            } else {
                let mut delta = Map::new();
                if !thought_buf.is_empty() {
                    delta.insert("reasoning_content".into(), json!(thought_buf));
                }
                if let Some(sig) = part_message_sig {
                    delta.insert("thinking_signature".into(), json!(sig));
                }
                if !text_buf.is_empty() {
                    delta.insert("content".into(), json!(text_buf));
                }
                if !tool_deltas.is_empty() {
                    delta.insert("tool_calls".into(), Value::Array(tool_deltas));
                }

                let has_usage = usage_obj.is_some();
                if let Some(raw_finish) = finish_reason {
                    if raw_finish == "MALFORMED_FUNCTION_CALL" {
                        return Ok(vec![Translated::Chunk(json!({
                            "error": {
                                "message": "Gemini returned MALFORMED_FUNCTION_CALL",
                                "type": "server_error",
                                "http_code": "500",
                            }
                        }))]);
                    }
                    self.saw_terminal_finish = true;
                    let mapped_finish = if is_refusal_finish_reason(raw_finish) {
                        self.model_refusal = Some(json!({
                            "category": py::prefix(raw_finish, 64),
                            "explanation": cand
                                .get("finishMessage")
                                .and_then(Value::as_str)
                                .map(|s| py::prefix(s.trim(), 500).to_owned())
                                .unwrap_or_else(|| format!("Gemini finishReason={raw_finish}")),
                        }));
                        "content_filter"
                    } else {
                        match raw_finish {
                            "STOP" => {
                                if self.saw_tool_call {
                                    "tool_calls"
                                } else {
                                    "stop"
                                }
                            }
                            "MAX_TOKENS" => "length",
                            other => other,
                        }
                    };
                    let mut choice = Map::new();
                    choice.insert("delta".into(), Value::Object(delta));
                    choice.insert("finish_reason".into(), json!(mapped_finish));
                    let mut chunk = Map::new();
                    chunk.insert("choices".into(), json!([Value::Object(choice)]));
                    if let Some(u) = usage_obj {
                        chunk.insert("usage".into(), Value::Object(u));
                    }
                    out.push(Translated::Chunk(Value::Object(chunk)));
                    if has_usage {
                        out.push(Translated::Done);
                    }
                } else if !delta.is_empty() || has_usage {
                    let mut chunk = Map::new();
                    chunk.insert("choices".into(), json!([{"delta": Value::Object(delta)}]));
                    if let Some(u) = usage_obj {
                        chunk.insert("usage".into(), Value::Object(u));
                    }
                    out.push(Translated::Chunk(Value::Object(chunk)));
                    if self.saw_terminal_finish && has_usage {
                        out.push(Translated::Done);
                    }
                }
            }
        } else if let Some(u) = usage_obj {
            if truthy(Some(&Value::Object(u.clone()))) {
                out.push(Translated::Chunk(json!({
                    "choices": [{"delta": {}}],
                    "usage": Value::Object(u),
                })));
                if self.saw_terminal_finish {
                    out.push(Translated::Done);
                }
            }
        }

        Ok(out)
    }
}
