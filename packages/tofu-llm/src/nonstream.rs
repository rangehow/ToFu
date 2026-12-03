//! Pure-Rust non-streaming chat completion response parsing, protocol
//! normalization, validation, `<think>` stripping, reasoning extraction,
//! and tool-call normalization (`lib/llm/chat.py`).

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::anthropic_inbound;
use crate::errors::{
    classified_to_value, classify_http_error, provider_error_http_status, ClassifyHttpErrorInput,
};
use crate::responses_inbound;

fn think_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<think>.*?</think>\s*").unwrap())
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

fn restore_claude_tool_names_in_choices(data: &mut Value, reverse: &Map<String, Value>) {
    if reverse.is_empty() {
        return;
    }
    let Some(choices) = data
        .as_object_mut()
        .and_then(|o| o.get_mut("choices"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for choice in choices {
        let Some(calls) = choice
            .as_object_mut()
            .and_then(|c| c.get_mut("message"))
            .and_then(Value::as_object_mut)
            .and_then(|m| m.get_mut("tool_calls"))
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for tc in calls {
            if let Some(fn_obj) = tc
                .as_object_mut()
                .and_then(|o| o.get_mut("function"))
                .and_then(Value::as_object_mut)
            {
                if let Some(name) = fn_obj.get("name").and_then(Value::as_str) {
                    if let Some(orig) = reverse.get(name) {
                        fn_obj.insert("name".to_owned(), orig.clone());
                    }
                }
            }
        }
    }
}

pub struct NonstreamParseInput<'a> {
    pub raw_body: Option<&'a str>,
    pub parsed_data: Option<&'a Value>,
    pub status_code: i64,
    pub protocol: &'a str,
    pub cloak_reverse: Option<&'a Map<String, Value>>,
    pub tool_name_reverse: Option<&'a Map<String, Value>>,
    pub reasoning_replay: bool,
    pub allowed_custom_names: &'a HashSet<String>,
    pub model: &'a str,
    pub max_tokens: i64,
    pub credential_present: bool,
    pub detected_token_limit: Option<i64>,
    pub now: f64,
}

pub fn nonstream_parse_and_normalize(input: &NonstreamParseInput<'_>) -> Value {
    let mut data = if let Some(v) = input.parsed_data {
        v.clone()
    } else if let Some(raw) = input.raw_body {
        match serde_json::from_str::<Value>(raw) {
            Ok(v) => v,
            Err(_) => {
                let preview: String = raw.chars().take(4000).collect();
                return json!({
                    "ok": false,
                    "error_kind": "invalid_json",
                    "message": format!("API returned invalid JSON (HTTP {}): {preview}", input.status_code),
                });
            }
        }
    } else {
        return json!({
            "ok": false,
            "error_kind": "invalid_shape",
            "message": "API returned invalid response shape: top-level JSON must be an object",
        });
    };

    if !data.is_object() {
        return json!({
            "ok": false,
            "error_kind": "invalid_shape",
            "message": "API returned invalid response shape: top-level JSON must be an object",
        });
    }

    if input.protocol == "responses" {
        let mut rev: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        if let Some(m) = input.tool_name_reverse {
            for (k, v) in m {
                if let Some(s) = v.as_str() {
                    rev.insert(k.clone(), s.to_owned());
                }
            }
        }
        data = responses_inbound::responses_response_to_openai(
            &data,
            &rev,
            input.reasoning_replay,
            input.allowed_custom_names,
        );
    } else if input.protocol == "anthropic" {
        data = anthropic_inbound::anthropic_response_to_openai(&data);
        if let Some(cloak) = input.cloak_reverse {
            restore_claude_tool_names_in_choices(&mut data, cloak);
        }
    }

    let Some(data_obj) = data.as_object() else {
        return json!({
            "ok": false,
            "error_kind": "invalid_shape",
            "message": "API returned invalid response shape: top-level JSON must be an object",
        });
    };

    if let Some(converted_error) = data_obj.get("error") {
        if !converted_error.is_null() {
            let error_message = converted_error
                .as_object()
                .and_then(|o| o.get("message"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("provider returned an invalid response")
                .to_owned();
            let error_status = provider_error_http_status(converted_error).unwrap_or(500);
            let error_body = if converted_error.is_object() {
                serde_json::to_string(&json!({"error": converted_error}))
                    .unwrap_or_else(|_| error_message.clone())
            } else {
                error_message
            };
            let classified = classify_http_error(&ClassifyHttpErrorInput {
                status_code: i64::from(error_status),
                err_msg: error_body.clone(),
                model: input.model.to_owned(),
                max_tokens: input.max_tokens,
                credential_present: input.credential_present,
                detected_token_limit: input.detected_token_limit,
                now: input.now,
            });
            return json!({
                "ok": false,
                "error_kind": "provider_error",
                "error_status": error_status,
                "error_body": error_body,
                "classified": classified_to_value(&classified),
            });
        }
    }

    let choices_val = data_obj.get("choices");
    let choices: &[Value] = match choices_val {
        None | Some(Value::Null) => &[],
        Some(Value::Array(arr)) => arr.as_slice(),
        Some(_) => {
            return json!({
                "ok": false,
                "error_kind": "invalid_shape",
                "message": "API returned invalid response shape: choices must be an array",
            });
        }
    };
    if choices.is_empty() {
        let dumped = serde_json::to_string(&data).unwrap_or_default();
        let preview: String = dumped.chars().take(500).collect();
        return json!({
            "ok": false,
            "error_kind": "no_choices",
            "message": format!("API returned no choices: {preview}"),
        });
    }
    let Some(first_choice) = choices[0].as_object() else {
        return json!({
            "ok": false,
            "error_kind": "invalid_shape",
            "message": "API returned invalid response shape: choices[0] must be an object",
        });
    };
    let message: Map<String, Value> = match first_choice.get("message") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return json!({
                "ok": false,
                "error_kind": "invalid_shape",
                "message": "API returned invalid response shape: choices[0].message must be an object",
            });
        }
    };

    let mut content: String = match message.get("content") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return json!({
                "ok": false,
                "error_kind": "invalid_shape",
                "message": "API returned invalid response shape: assistant content must be text or null",
            });
        }
    };

    let mut warnings: Vec<String> = Vec::new();
    let mut usage: Map<String, Value> = match data_obj.get("usage") {
        None => Map::new(),
        Some(Value::Object(u)) => u.clone(),
        Some(_) => {
            warnings.push("[chat] Ignoring malformed non-object usage payload".to_owned());
            Map::new()
        }
    };

    if let Some(fr) = first_choice.get("finish_reason") {
        if let Some(s) = fr.as_str() {
            if !s.is_empty() {
                usage.insert("finish_reason".to_owned(), Value::String(s.to_owned()));
            }
        } else if !fr.is_null() {
            warnings.push("[chat] Ignoring malformed non-string finish_reason".to_owned());
        }
    }

    let mut think_stripped: Option<(usize, usize)> = None;
    if content.contains("<think>") {
        let raw_len = content.chars().count();
        let mut stripped = think_tag_re().replace_all(&content, "").trim().to_owned();
        if let Some(idx) = stripped.find("<think>") {
            stripped = stripped[..idx].trim().to_owned();
        }
        let new_len = stripped.chars().count();
        if new_len != raw_len {
            think_stripped = Some((raw_len, new_len));
        }
        content = stripped;
    }

    if let Some(raw_calls) = message.get("tool_calls") {
        if !raw_calls.is_null() {
            let calls: Vec<Value> = if raw_calls.is_object() {
                vec![raw_calls.clone()]
            } else if let Some(arr) = raw_calls.as_array() {
                arr.clone()
            } else {
                return json!({
                    "ok": false,
                    "error_kind": "invalid_shape",
                    "message": "API returned invalid response shape: tool_calls must be an array",
                });
            };
            if !calls.is_empty() {
                usage.insert("_tool_calls".to_owned(), Value::Array(calls));
                if let Some(items) = message.get("_responses_items") {
                    if is_truthy(items) {
                        usage.insert("_responses_items".to_owned(), items.clone());
                    }
                }
            }
        }
    }

    let mut reasoning_content: Option<String> = None;
    for field in ["reasoning_content", "thinking", "reasoning"] {
        if let Some(v) = message.get(field) {
            if is_truthy(v) {
                if let Some(s) = v.as_str() {
                    reasoning_content = Some(s.to_owned());
                }
                break;
            }
        }
    }
    if reasoning_content.is_none() {
        if let Some(details) = message.get("reasoning_details").and_then(Value::as_array) {
            let mut parts = String::new();
            for part in details {
                let Some(pobj) = part.as_object() else {
                    continue;
                };
                let piece = pobj
                    .get("thinking")
                    .filter(|v| is_truthy(v))
                    .or_else(|| pobj.get("text").filter(|v| is_truthy(v)));
                if let Some(s) = piece.and_then(Value::as_str) {
                    parts.push_str(s);
                }
            }
            if !parts.is_empty() {
                reasoning_content = Some(parts);
            }
        }
    }
    if let Some(ref rc) = reasoning_content {
        if !rc.is_empty() {
            usage.insert("_reasoning_content".to_owned(), Value::String(rc.clone()));
        }
    }

    json!({
        "ok": true,
        "data": data,
        "first_choice": Value::Object(first_choice.clone()),
        "message": Value::Object(message),
        "content": content,
        "usage": Value::Object(usage),
        "reasoning_content": reasoning_content.unwrap_or_default(),
        "warnings": warnings,
        "think_stripped": think_stripped.map(|(a, b)| json!([a, b])).unwrap_or(Value::Null),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_nonstream_think_strip_and_reasoning_and_tools() {
        let data = json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": "<think>secret</think>  Hello!",
                    "reasoning_details": [{"type": "thinking", "thinking": "step 1"}, {"type": "text", "text": " step 2"}],
                    "tool_calls": {"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{}"}},
                    "_responses_items": [{"type": "reasoning"}]
                }
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        });
        let res = nonstream_parse_and_normalize(&NonstreamParseInput {
            raw_body: None,
            parsed_data: Some(&data),
            status_code: 200,
            protocol: "openai",
            cloak_reverse: None,
            tool_name_reverse: None,
            reasoning_replay: false,
            allowed_custom_names: &HashSet::new(),
            model: "test-model",
            max_tokens: 4096,
            credential_present: true,
            detected_token_limit: None,
            now: 1000.0,
        });
        assert_eq!(res["ok"], true);
        assert_eq!(res["content"], "Hello!");
        assert_eq!(res["usage"]["finish_reason"], "tool_calls");
        assert_eq!(res["usage"]["_reasoning_content"], "step 1 step 2");
        assert_eq!(res["usage"]["_tool_calls"].as_array().unwrap().len(), 1);
        assert!(res["usage"].get("_responses_items").is_some());
    }

    fn parse_openai(data: &Value) -> Value {
        nonstream_parse_and_normalize(&NonstreamParseInput {
            raw_body: None,
            parsed_data: Some(data),
            status_code: 200,
            protocol: "openai",
            cloak_reverse: None,
            tool_name_reverse: None,
            reasoning_replay: false,
            allowed_custom_names: &HashSet::new(),
            model: "test-model",
            max_tokens: 4096,
            credential_present: true,
            detected_token_limit: None,
            now: 1000.0,
        })
    }

    #[test]
    fn test_nonstream_rejects_malformed_shapes() {
        let cases = [
            (
                json!(["not", "an", "object"]),
                "top-level JSON must be an object",
            ),
            (
                json!({"choices": {"not": "an array"}}),
                "choices must be an array",
            ),
            (json!({"choices": []}), "no choices"),
            (
                json!({"choices": [["not", "an", "object"]]}),
                "choices[0] must be an object",
            ),
            (
                json!({"choices": [{"message": []}]}),
                "choices[0].message must be an object",
            ),
            (
                json!({"choices": [{"message": {"content": {"not": "text"}}}]}),
                "assistant content must be text or null",
            ),
            (
                json!({"choices": [{"message": {
                    "content": "", "tool_calls": "not-an-array",
                }}]}),
                "tool_calls must be an array",
            ),
        ];
        for (payload, needle) in cases {
            let res = parse_openai(&payload);
            assert_eq!(res["ok"], false, "{payload}");
            let message = res["message"].as_str().unwrap_or("");
            assert!(message.contains(needle), "{message:?} missing {needle:?}");
        }
    }

    #[test]
    fn test_nonstream_singleton_tool_call_object() {
        let data = json!({
            "choices": [{"finish_reason": "tool_calls", "message": {
                "content": "",
                "tool_calls": {"id": "single", "function": {
                    "name": "list_dir", "arguments": "{}"}},
            }}],
            "usage": {}
        });
        let res = parse_openai(&data);
        assert_eq!(res["ok"], true);
        assert_eq!(res["usage"]["finish_reason"], "tool_calls");
        assert_eq!(res["usage"]["_tool_calls"].as_array().unwrap().len(), 1);
        assert_eq!(res["usage"]["_tool_calls"][0]["id"], "single");
    }

    #[test]
    fn test_nonstream_error_envelope() {
        let data = json!({
            "error": {"type": "rate_limit_error", "message": "too many requests"}
        });
        let res = nonstream_parse_and_normalize(&NonstreamParseInput {
            raw_body: None,
            parsed_data: Some(&data),
            status_code: 200,
            protocol: "openai",
            cloak_reverse: None,
            tool_name_reverse: None,
            reasoning_replay: false,
            allowed_custom_names: &HashSet::new(),
            model: "test-model",
            max_tokens: 4096,
            credential_present: true,
            detected_token_limit: None,
            now: 1000.0,
        });
        assert_eq!(res["ok"], false);
        assert_eq!(res["error_kind"], "provider_error");
        assert_eq!(res["error_status"], 429);
        assert_eq!(res["classified"]["exception_class"], "RateLimitError");
    }
}
