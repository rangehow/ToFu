//! Pure-Rust HTTP error classification, provider error-body parsing,
//! mojibake repair, quota/subscription/transient detection, and repairable
//! parameter/header extraction (replaces pure-domain logic in `lib/llm/llm_errors.py`).

use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const ERR_BODY_LIMIT: usize = 4000;
pub const MAX_SUBSCRIPTION_RESET_S: f64 = 366.0 * 86400.0;
pub const INVALID_ENCRYPTED_CONTENT_CODE: &str = "invalid_encrypted_content";

pub const ROUTE_MISSING_MARKERS: &[&str] = &[
    "model_not_found",
    "no such model",
    "unsupported model",
    "unsupported_model",
    "model not supported",
    "invalid model name",
    "不支持的模型类型",
];

pub const GATEWAY_PROTOCOL_UNSUPPORTED_MARKERS: &[&str] =
    &["不支持协议", "does not support protocol"];

const IMAGE_ERROR_PATTERNS: &[&str] = &[
    "image dimensions exceed",
    "exceed max allowed size",
    "could not process image",
    "invalid image",
    "image is too large",
    "image resolution exceed",
];

const PROMPT_TOO_LONG_PATTERNS: &[&str] = &[
    "prompt is too long",
    "context length exceeded",
    "maximum context length",
    "prompt too long",
    "input too long",
    "exceeds the model",
    "token limit",
    "context_length_exceeded",
    "max_prompt_tokens",
    "request too large",
];

const QUOTA_EXHAUSTED_PATTERNS: &[&str] = &[
    "insufficient_quota",
    "insufficient quota",
    "exceeded your current quota",
    "check your plan and billing",
    "insufficient_balance",
    "insufficient balance",
    "credit_balance_too_low",
    "credit balance is too low",
    "credit balance is insufficient",
    "billing_not_active",
    "account_deactivated",
    "quota_exceeded",
    "payment required",
    "out of credits",
    "余额不足",
    "额度不足",
    "余额为零",
    "欠费",
];

const UPSTREAM_TRANSIENT_PATTERNS: &[&str] = &[
    "请稍后",
    "请稍候",
    "稍后重试",
    "稍后再试",
    "稍后再尝试",
    "try again later",
    "temporarily unavailable",
    "overloaded",
    "负载较高",
    "负载高",
];

const GATEWAY_ROUTING_TRANSIENT_PATTERNS: &[&str] = &[
    "resolve groups failed",
    "model unsupported by selected groups",
];

const WRAPPED_UPSTREAM_STATUS_PATTERNS: &[&str] = &["bad response status code"];

const GATEWAY_INTERNAL_FAULT_PATTERNS: &[&str] =
    &["nested exception is java.lang.outofmemoryerror"];

const MULTIMODAL_FETCH_TRANSIENT_PATTERNS: &[&str] = &[
    "temporary multimodal download failure",
    "download the media resource timed out",
];

const SUBSCRIPTION_QUOTA_PATTERNS: &[&str] = &[
    "usage_limit_reached",
    "selected model is at capacity",
    "reached your 5-hour usage limit",
    "reached your weekly (7-day) usage limit",
    "reached your monthly usage limit",
    "usage limit reached",
];

const BILLING_ACTION_PATTERNS: &[&str] = &[
    "extra usage",
    "upgrade",
    "top up",
    "top-up",
    "recharge",
    "add credit",
    "add funds",
    "billing",
    "充值",
    "升级",
];

const SHARED_PROJECT_LIMIT_PATTERN_GROUPS: &[&[&str]] = &[
    &["reached project", "tpm rate limit"],
    &["reached project", "rpm rate limit"],
    &["reached project", "concurrency rate limit"],
    &["app:", "在模型:", "每分钟请求次数超过限制"],
];

const CREDENTIAL_HEADER_NAMES: &[&str] =
    &["authorization", "api-key", "x-api-key", "x-goog-api-key"];

const MISSING_CREDENTIAL_PHRASES: &[&str] = &[
    "missing api key",
    "api key is missing",
    "api key missing",
    "api key is required",
    "api key required",
    "no api key provided",
    "api key not provided",
    "missing authorization header",
    "authorization header is missing",
    "authorization header required",
    "no authorization header provided",
    "缺少 api key",
    "未提供 api key",
];

const CREDENTIAL_ERROR_403_MARKERS: &[&str] = &[
    "invalid_api_key",
    "invalid api key",
    "invalid api-key",
    "api key has been revoked",
    "api key has expired",
    "api key is invalid",
    "api key is revoked",
    "api key is expired",
    "invalid_token",
    "token has been revoked",
    "token has expired",
];

const PLAIN_INPUT_POLICY_REJECTION: &str =
    "invalid_prompt: Invalid prompt: your prompt was flagged as potentially violating our usage policy";

const GENERATED_HEADER_UNSAFE: &[&str] = &[
    "auth",
    "key",
    "token",
    "secret",
    "password",
    "cookie",
    "credential",
    "signature",
    "proxy",
    "host",
    "content-length",
    "transfer-encoding",
];

const GENERATED_HEADER_SUFFIXES: &[&str] = &[
    "session",
    "session-id",
    "sessionid",
    "request-id",
    "requestid",
    "trace-id",
    "traceid",
    "correlation-id",
    "correlationid",
    "idempotency-key",
];

const MISSING_HEADER_STOPWORDS: &[&str] = &[
    "a", "an", "header", "is", "missing", "required", "request", "the",
];

pub fn repairable_parameter_canonical(wire_name: &str) -> Option<&'static str> {
    match wire_name {
        "temperature" => Some("temperature"),
        "top_p" => Some("top_p"),
        "top_k" => Some("top_k"),
        "presence_penalty" => Some("presence_penalty"),
        "frequency_penalty" => Some("frequency_penalty"),
        "stop" | "stop_sequences" => Some("stop"),
        "seed" => Some("seed"),
        "parallel_tool_calls" => Some("parallel_tool_calls"),
        "logprobs" => Some("logprobs"),
        "effort" | "reasoning_effort" => Some("reasoning_effort"),
        "thinking.display" | "thinking.enabled.display" | "thinking.adaptive.display" => {
            Some("thinking.display")
        }
        _ => None,
    }
}

fn provider_error_status_from_code(code: &str) -> Option<u16> {
    match code {
        "rate_limit_exceeded"
        | "rate_limit_error"
        | "insufficient_quota"
        | "usage_limit_reached" => Some(429),
        "server_error" | "api_error" | "internal_error" => Some(500),
        "overloaded" | "overloaded_error" => Some(529),
        "invalid_api_key" | "authentication_error" => Some(401),
        "permission_error" | "permission_denied" => Some(403),
        "not_found_error" => Some(404),
        "invalid_request_error" | "context_length_exceeded" | "invalid_encrypted_content" => {
            Some(400)
        }
        "content_filter" | "content_policy_violation" => Some(450),
        "request_too_large" => Some(413),
        _ => None,
    }
}

struct ErrorRegexes {
    api_http_prefix: Regex,
    input_param: Regex,
    invalid_encrypted_msg: Regex,
    wrapped_overload: Regex,
    upstream_status: Regex,
    error_code: Regex,
    header_name: Regex,
    thinking_binding: Regex,
    resets_in_seconds: Regex,
    resets_at: Regex,
    natural_reset: Regex,
    natural_reset_part: Regex,
    model_does_not_exist: Regex,
    distributor_no_channel: Regex,
    request_id_suffix: Regex,
    request_id_split: Regex,
    norm_sep: Regex,
    norm_ws: Regex,
    // Unsupported parameter phrases (indices 2 and 4 enforce lookbehind manually)
    up_unsupported: Regex,
    up_unknown: Regex,
    up_extra_inputs: Regex,
    up_not_supported_model: Regex,
    up_cannot_represent: Regex,
    // Missing header phrases
    mh_missing_header_after: Regex,
    mh_required_header_after: Regex,
    mh_missing_before_header: Regex,
    mh_header_missing_after: Regex,
    mh_name_header_missing: Regex,
    mh_request_missing: Regex,
    mh_name_required: Regex,
}

fn regexes() -> &'static ErrorRegexes {
    static RE: OnceLock<ErrorRegexes> = OnceLock::new();
    RE.get_or_init(|| {
        let param_path = r"[A-Za-z_][A-Za-z0-9_.\[\]]*";
        let mh_name = r#"["'`]?(?P<name>[!#$%&*+.^_|~0-9A-Za-z-]{1,128})["'`]?"#;
        ErrorRegexes {
            api_http_prefix: Regex::new(r"^(API HTTP \d+:\s*)").unwrap(),
            input_param: Regex::new(
                r"^input(?:(?:\[([0-9]{1,10})\]|\.([0-9]{1,10})))?(\.encrypted_content)?$",
            )
            .unwrap(),
            invalid_encrypted_msg: Regex::new(
                r"^The encrypted content for item [A-Za-z0-9_-]{1,256} could not be verified\.",
            )
            .unwrap(),
            wrapped_overload: Regex::new(
                r#"(?i)(?:No matching constant for \[(?:429|529)\]|"status"\s*:\s*(?:429|529)|status[_\s]*code["\s:]*(?:429|529))"#,
            )
            .unwrap(),
            upstream_status: Regex::new(r#""upstreamstatus":(\d{3})"#).unwrap(),
            error_code: Regex::new(r"^[A-Za-z0-9_.:-]{1,64}$").unwrap(),
            header_name: Regex::new(r"^[!#$%&'*+.^_`|~0-9A-Za-z-]{1,128}$").unwrap(),
            thinking_binding: Regex::new(
                r"messages\.\d+\.content\.\d+:\s*Invalid `signature` in `thinking` block\.\s*The block is bound to a different conversation",
            )
            .unwrap(),
            resets_in_seconds: Regex::new(r#"["']resets_in_seconds["']\s*:\s*(\d+(?:\.\d+)?)"#)
                .unwrap(),
            resets_at: Regex::new(r#"["']resets_at["']\s*:\s*(\d+(?:\.\d+)?)"#).unwrap(),
            natural_reset: Regex::new(
                r"(?i)(?:\bresets?\s+(?:in|after)|try\s+again\s+in)\s+((?:\d+(?:\.\d+)?\s*(?:d|days?|h|hrs?|hours?|m|mins?|minutes?|s|secs?|seconds?)\s*)+)",
            )
            .unwrap(),
            natural_reset_part: Regex::new(
                r"(?i)(\d+(?:\.\d+)?)\s*(d|days?|h|hrs?|hours?|m|mins?|minutes?|s|secs?|seconds?)",
            )
            .unwrap(),
            model_does_not_exist: Regex::new(
                r#"\bmodel(?:\s+(?:`[^`]+`|'[^']+'|"[^"]+"|\S+))?\s+does not exist\b"#,
            )
            .unwrap(),
            distributor_no_channel: Regex::new(r"(?i)无可用渠道\s*[（(]\s*distributor\s*[）)]")
                .unwrap(),
            request_id_suffix: Regex::new(r"(?i)\s*[（(]\s*request id\s*[:：][^)）]*[)）]\s*$")
                .unwrap(),
            request_id_split: Regex::new(r"(?i)\s+\(request id:").unwrap(),
            norm_sep: Regex::new(r"[_-]+").unwrap(),
            norm_ws: Regex::new(r"\s+").unwrap(),
            up_unsupported: Regex::new(&format!(r#"Unsupported parameter:\s*['"`]?(?P<name>{param_path})"#))
                .unwrap(),
            up_unknown: Regex::new(&format!(r#"Unknown parameter:\s*['"`]?(?P<name>{param_path})"#))
                .unwrap(),
            up_extra_inputs: Regex::new(&format!(r"(?P<name>{param_path}):\s*Extra inputs are not permitted"))
                .unwrap(),
            up_not_supported_model: Regex::new(&format!(
                r#"['"`](?P<name>{param_path})['"`]\s+is not supported with this model"#
            ))
            .unwrap(),
            up_cannot_represent: Regex::new(&format!(
                r"(?i)(?P<name>{param_path})\s*:\s*cannot be represented by\b"
            ))
            .unwrap(),
            mh_missing_header_after: Regex::new(&format!(
                r"(?i)\bmissing\s+(?:required\s+)?(?:request\s+)?header\s*[:=\-]?\s*{mh_name}"
            ))
            .unwrap(),
            mh_required_header_after: Regex::new(&format!(
                r"(?i)\brequired\s+(?:request\s+)?header\s*[:=\-]?\s*{mh_name}"
            ))
            .unwrap(),
            mh_missing_before_header: Regex::new(&format!(
                r"(?i)\bmissing\s+(?P<after>{mh_name}\s+(?:request\s+)?header\b)"
            ))
            .unwrap(),
            mh_header_missing_after: Regex::new(&format!(
                r"(?i)\bheader\s+{mh_name}\s+(?:is\s+)?(?:missing|required|absent)\b"
            ))
            .unwrap(),
            mh_name_header_missing: Regex::new(&format!(
                r"(?i){mh_name}\s+header\s+(?:is\s+)?(?:missing|required|absent)\b"
            ))
            .unwrap(),
            mh_request_missing: Regex::new(&format!(
                r"(?i)\brequest\s+is\s+missing\s+{mh_name}"
            ))
            .unwrap(),
            mh_name_required: Regex::new(&format!(
                r"(?i){mh_name}\s+(?:is\s+)?(?:required|missing|absent)\b"
            ))
            .unwrap(),
        }
    })
}

fn has_cjk(s: &str) -> bool {
    s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

fn cp1252_byte(c: char) -> Option<u8> {
    let code = c as u32;
    if code <= 0x7F || (0xA0..=0xFF).contains(&code) {
        return Some(code as u8);
    }
    match c {
        '\u{20AC}' => Some(0x80),
        '\u{201A}' => Some(0x82),
        '\u{0192}' => Some(0x83),
        '\u{201E}' => Some(0x84),
        '\u{2026}' => Some(0x85),
        '\u{2020}' => Some(0x86),
        '\u{2021}' => Some(0x87),
        '\u{02C6}' => Some(0x88),
        '\u{2030}' => Some(0x89),
        '\u{0160}' => Some(0x8A),
        '\u{2039}' => Some(0x8B),
        '\u{0152}' => Some(0x8C),
        '\u{017D}' => Some(0x8E),
        '\u{2018}' => Some(0x91),
        '\u{2019}' => Some(0x92),
        '\u{201C}' => Some(0x93),
        '\u{201D}' => Some(0x94),
        '\u{2022}' => Some(0x95),
        '\u{2013}' => Some(0x96),
        '\u{2014}' => Some(0x97),
        '\u{02DC}' => Some(0x98),
        '\u{2122}' => Some(0x99),
        '\u{0161}' => Some(0x9A),
        '\u{203A}' => Some(0x9B),
        '\u{0153}' => Some(0x9C),
        '\u{017E}' => Some(0x9E),
        '\u{0178}' => Some(0x9F),
        _ => None,
    }
}

pub fn repair_mojibake(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    if !text
        .chars()
        .any(|ch| ('\u{0080}'..='\u{00ff}').contains(&ch) || ch == '\u{201a}')
    {
        return text.to_owned();
    }
    let raw: Vec<u8> = if text.chars().all(|ch| (ch as u32) <= 0xFF) {
        text.chars().map(|ch| ch as u8).collect()
    } else {
        let mut buf = Vec::with_capacity(text.len());
        for ch in text.chars() {
            match cp1252_byte(ch) {
                Some(b) => buf.push(b),
                None => return text.to_owned(),
            }
        }
        buf
    };
    let Ok(repaired) = String::from_utf8(raw) else {
        return text.to_owned();
    };
    if has_cjk(&repaired) && !has_cjk(text) {
        repaired
    } else {
        text.to_owned()
    }
}

pub fn normalize_invalid_encrypted_param(param: Option<&str>) -> Option<String> {
    let raw = param?;
    let caps = regexes().input_param.captures(raw)?;
    let idx = caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str());
    let suffix = caps.get(3).map(|m| m.as_str()).unwrap_or("");
    let mut out = String::from("input");
    if let Some(i_str) = idx {
        if let Ok(n) = i_str.parse::<u64>() {
            out.push('[');
            out.push_str(&n.to_string());
            out.push(']');
        }
    }
    out.push_str(suffix);
    Some(out)
}

pub fn invalid_encrypted_content_error_object(error: &Value) -> bool {
    let Some(obj) = error.as_object() else {
        return false;
    };
    if obj.get("code").and_then(Value::as_str) == Some(INVALID_ENCRYPTED_CONTENT_CODE) {
        return true;
    }
    let code_truthy = match obj.get("code") {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    };
    if code_truthy {
        return false;
    }
    obj.get("message")
        .and_then(Value::as_str)
        .is_some_and(|msg| regexes().invalid_encrypted_msg.is_match(msg))
}

pub fn parse_invalid_encrypted_content(text: &str) -> Option<Option<String>> {
    let payload = strip_api_prefix(text).trim();
    if !payload.starts_with('{') {
        return None;
    }
    let data: Value = serde_json::from_str(payload).ok()?;
    let obj = data.as_object()?;
    let error = obj.get("error").unwrap_or(&data);
    if !invalid_encrypted_content_error_object(error) {
        return None;
    }
    let raw_param = error
        .as_object()
        .and_then(|e| e.get("param"))
        .and_then(Value::as_str);
    Some(normalize_invalid_encrypted_param(raw_param))
}

pub fn project_error_body(text: &str) -> String {
    let Some(param) = parse_invalid_encrypted_content(text) else {
        return text.to_owned();
    };
    let mut fields = Map::new();
    fields.insert(
        "code".into(),
        Value::String(INVALID_ENCRYPTED_CONTENT_CODE.to_owned()),
    );
    if let Some(p) = param {
        fields.insert("param".into(), Value::String(p));
    }
    let mut root = Map::new();
    root.insert("error".into(), Value::Object(fields));
    // Match Python json.dumps default separators (", ", ": ")
    format_python_json_simple(&Value::Object(root))
}

fn format_python_json_simple(val: &Value) -> String {
    match val {
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        serde_json::to_string(k).unwrap_or_default(),
                        format_python_json_simple(v)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        _ => serde_json::to_string(val).unwrap_or_default(),
    }
}

fn strip_api_prefix(text: &str) -> &str {
    if let Some(m) = regexes().api_http_prefix.find(text) {
        &text[m.end()..]
    } else {
        text
    }
}

pub fn summarize_error_body(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let (prefix, rest) = match regexes().api_http_prefix.find(text) {
        Some(m) => (&text[..m.end()], text[m.end()..].trim()),
        None => ("", text.trim()),
    };
    if !rest.starts_with('{') {
        return text.to_owned();
    }
    let Ok(data) = serde_json::from_str::<Value>(rest) else {
        return text.to_owned();
    };
    let msg = data
        .as_object()
        .and_then(|d| d.get("error"))
        .and_then(Value::as_object)
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str);
    if let Some(m) = msg {
        if !m.trim().is_empty() {
            return format!("{prefix}{m}");
        }
    }
    text.to_owned()
}

pub fn provider_error_projection(text: &str) -> (Option<Map<String, Value>>, String) {
    let payload = strip_api_prefix(text).trim();
    if !payload.starts_with('{') {
        return (None, text.to_owned());
    }
    let Ok(data) = serde_json::from_str::<Value>(payload) else {
        return (None, text.to_owned());
    };
    let Some(data_obj) = data.as_object() else {
        return (None, text.to_owned());
    };
    let error_val = data_obj.get("error").unwrap_or(&data);
    let Some(err_obj) = error_val.as_object() else {
        return (None, text.to_owned());
    };
    let msg = err_obj
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| text.to_owned());
    (Some(err_obj.clone()), msg)
}

pub fn is_provider_input_policy_error(error: &Value) -> bool {
    let Some(obj) = error.as_object() else {
        return false;
    };
    if obj.get("code").and_then(Value::as_str) != Some("invalid_prompt") {
        return false;
    }
    obj.get("message").and_then(Value::as_str).is_some_and(|m| {
        m.to_lowercase()
            .contains("flagged as potentially violating our usage policy")
    })
}

pub fn is_plain_provider_input_policy_error(text: &str) -> bool {
    let payload = strip_api_prefix(text).trim();
    payload == PLAIN_INPUT_POLICY_REJECTION
        || payload
            .strip_suffix('.')
            .is_some_and(|s| s == PLAIN_INPUT_POLICY_REJECTION)
}

pub fn provider_error_http_status(error: &Value) -> Option<u16> {
    let obj = error.as_object()?;
    for field in ["http_code", "status_code", "status", "code"] {
        if let Some(val) = obj.get(field) {
            match val {
                Value::Bool(_) => continue,
                Value::Number(n) => {
                    if let Some(v) = n.as_i64() {
                        if (400..=599).contains(&v) {
                            return Some(v as u16);
                        }
                    }
                }
                Value::String(s)
                    if s.len() == 3 && s.is_ascii() && s.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    if let Ok(v) = s.parse::<u16>() {
                        if (400..=599).contains(&v) {
                            return Some(v);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    for field in ["code", "type"] {
        if let Some(s) = obj.get(field).and_then(Value::as_str) {
            if let Some(status) = provider_error_status_from_code(s) {
                return Some(status);
            }
        }
    }
    if invalid_encrypted_content_error_object(error) || is_provider_input_policy_error(error) {
        return Some(400);
    }
    None
}

fn prev_char_before(text: &str, byte_idx: usize) -> Option<char> {
    if byte_idx == 0 {
        None
    } else {
        text[..byte_idx].chars().next_back()
    }
}

fn is_param_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '[' | ']')
}

fn is_header_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

pub fn unsupported_request_parameter(text: &str) -> Option<(String, String)> {
    if text.is_empty() {
        return None;
    }
    let re = regexes();
    let (error, message) = provider_error_projection(text);
    let mut names: BTreeSet<String> = BTreeSet::new();

    for rx in [
        &re.up_unsupported,
        &re.up_unknown,
        &re.up_not_supported_model,
    ] {
        for caps in rx.captures_iter(&message) {
            if let Some(m) = caps.name("name") {
                names.insert(m.as_str().to_owned());
            }
        }
    }
    for rx in [&re.up_extra_inputs, &re.up_cannot_represent] {
        let mut pos = 0usize;
        while pos <= message.len() {
            let Some(caps) = rx.captures_at(&message, pos) else {
                break;
            };
            let full = caps.get(0).unwrap();
            let valid_prev =
                !prev_char_before(&message, full.start()).is_some_and(is_param_path_char);
            if valid_prev {
                if let Some(m) = caps.name("name") {
                    names.insert(m.as_str().to_owned());
                }
            }
            if full.end() > pos {
                pos = full.end();
            } else if pos < message.len() {
                pos += message[pos..].chars().next().map_or(1, char::len_utf8);
            } else {
                break;
            }
        }
    }

    let mut code = String::new();
    if let Some(err) = error.as_ref() {
        let raw_code = err.get("code").and_then(Value::as_str);
        let raw_param = err.get("param").and_then(Value::as_str);
        if matches!(
            raw_code,
            Some("unsupported_parameter" | "unknown_parameter")
        ) {
            if let Some(p) = raw_param {
                if !p.is_empty() {
                    names.insert(p.to_owned());
                }
            }
        }
        for c in [raw_code, err.get("type").and_then(Value::as_str)]
            .into_iter()
            .flatten()
        {
            if re.error_code.is_match(c) {
                code = c.to_owned();
                break;
            }
        }
    }

    if names.len() != 1 {
        return None;
    }
    let single = names.into_iter().next()?;
    let canonical = repairable_parameter_canonical(&single)?;
    Some((canonical.to_owned(), code))
}

pub fn safe_generated_header_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() || !regexes().header_name.is_match(trimmed) {
        return String::new();
    }
    let lower = trimmed.to_lowercase();
    let canonical = lower.replace('_', "-");
    if let Some(prefix) = canonical.strip_suffix("idempotency-key") {
        if GENERATED_HEADER_UNSAFE.iter().any(|m| prefix.contains(m)) {
            return String::new();
        }
        return lower;
    }
    if GENERATED_HEADER_UNSAFE.iter().any(|m| lower.contains(m)) {
        return String::new();
    }
    if GENERATED_HEADER_SUFFIXES
        .iter()
        .any(|s| canonical.ends_with(&s.replace('_', "-")))
    {
        return lower;
    }
    String::new()
}

pub fn missing_request_header(text: &str) -> Option<(String, String)> {
    if text.is_empty() {
        return None;
    }
    let re = regexes();
    let (error, message) = provider_error_projection(text);
    let mut names: BTreeSet<String> = BTreeSet::new();

    for rx in [
        &re.mh_missing_header_after,
        &re.mh_required_header_after,
        &re.mh_header_missing_after,
        &re.mh_request_missing,
    ] {
        for caps in rx.captures_iter(&message) {
            if let Some(m) = caps.name("name") {
                names.insert(m.as_str().to_owned());
            }
        }
    }

    // `\bmissing\s+(?!required\b)(?P<name>...)\s+(?:request\s+)?header\b`
    for caps in re.mh_missing_before_header.captures_iter(&message) {
        if let Some(after) = caps.name("after") {
            let after_s = after.as_str();
            let starts_required_word = after_s
                .get(..8)
                .is_some_and(|p| p.eq_ignore_ascii_case("required"))
                && !after_s[8..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            if !starts_required_word {
                if let Some(m) = caps.name("name") {
                    names.insert(m.as_str().to_owned());
                }
            }
        }
    }

    // Lookbehind `(?<![A-Za-z0-9_-])` patterns
    for rx in [&re.mh_name_header_missing, &re.mh_name_required] {
        let mut pos = 0usize;
        while pos <= message.len() {
            let Some(caps) = rx.captures_at(&message, pos) else {
                break;
            };
            let full = caps.get(0).unwrap();
            let valid_prev =
                !prev_char_before(&message, full.start()).is_some_and(is_header_word_char);
            if valid_prev {
                if let Some(m) = caps.name("name") {
                    names.insert(m.as_str().to_owned());
                }
            }
            if full.end() > pos {
                pos = full.end();
            } else if pos < message.len() {
                pos += message[pos..].chars().next().map_or(1, char::len_utf8);
            } else {
                break;
            }
        }
    }

    let mut code = String::new();
    if let Some(err) = error.as_ref() {
        let raw_code = err.get("code").and_then(Value::as_str);
        let raw_type = err.get("type").and_then(Value::as_str);
        let raw_param = err.get("param").and_then(Value::as_str);
        for c in [raw_code, raw_type].into_iter().flatten() {
            if re.error_code.is_match(c) {
                code = c.to_owned();
                break;
            }
        }
        if let Some(p) = raw_param {
            if !p.is_empty() {
                let code_or_type = raw_code.or(raw_type).unwrap_or("").to_lowercase();
                if !names.is_empty()
                    || code_or_type.contains("missing")
                    || code_or_type.contains("required")
                {
                    names.insert(p.to_owned());
                }
            }
        }
    }

    let mut safe: BTreeSet<String> = BTreeSet::new();
    for raw_name in names {
        let low = raw_name.trim().to_lowercase();
        if MISSING_HEADER_STOPWORDS.contains(&low.as_str()) {
            continue;
        }
        let norm = safe_generated_header_name(&raw_name);
        if norm.is_empty() {
            return None;
        }
        safe.insert(norm);
    }
    if safe.len() != 1 {
        return None;
    }
    Some((safe.into_iter().next()?, code))
}

pub fn is_thinking_binding_mismatch(text: &str) -> bool {
    regexes().thinking_binding.is_match(text)
}

pub fn is_image_error(err_msg: &str) -> bool {
    let lower = err_msg.to_lowercase();
    IMAGE_ERROR_PATTERNS.iter().any(|p| lower.contains(p))
}

pub fn is_prompt_too_long(err_msg: &str) -> bool {
    let lower = err_msg.to_lowercase();
    PROMPT_TOO_LONG_PATTERNS.iter().any(|p| lower.contains(p))
}

pub fn is_quota_exhausted(err_msg: &str) -> bool {
    if err_msg.is_empty() {
        return false;
    }
    let lower = err_msg.to_lowercase();
    QUOTA_EXHAUSTED_PATTERNS.iter().any(|p| lower.contains(p))
}

pub fn billing_action_required(err_msg: &str) -> bool {
    if err_msg.is_empty() {
        return false;
    }
    let lower = err_msg.to_lowercase();
    BILLING_ACTION_PATTERNS.iter().any(|p| lower.contains(p))
}

pub fn is_subscription_quota_error(err_msg: &str) -> bool {
    if err_msg.is_empty() {
        return false;
    }
    let lower = err_msg.to_lowercase();
    SUBSCRIPTION_QUOTA_PATTERNS
        .iter()
        .any(|p| lower.contains(p))
}

fn natural_reset_unit_s(unit: &str) -> f64 {
    match unit {
        "d" | "day" | "days" => 86400.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
        "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
        "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
        _ => 0.0,
    }
}

pub fn natural_reset_seconds(err_msg: &str) -> Option<f64> {
    let re = regexes();
    let caps = re.natural_reset.captures(err_msg)?;
    let span = caps.get(1)?.as_str();
    let mut total = 0.0;
    for part in re.natural_reset_part.captures_iter(span) {
        let num: f64 = part.get(1)?.as_str().parse().ok()?;
        let unit = part.get(2)?.as_str().to_lowercase();
        total += num * natural_reset_unit_s(&unit);
    }
    if total <= 0.0 || total > MAX_SUBSCRIPTION_RESET_S {
        return None;
    }
    Some(total.max(1.0))
}

pub fn parse_subscription_retry_after(err_msg: &str, now: f64) -> Option<f64> {
    if err_msg.is_empty() {
        return None;
    }
    let re = regexes();
    if let Some(caps) = re.resets_in_seconds.captures(err_msg) {
        if let Ok(seconds) = caps.get(1).unwrap().as_str().parse::<f64>() {
            if seconds > 0.0 && seconds <= MAX_SUBSCRIPTION_RESET_S {
                return Some(seconds.max(1.0));
            }
        }
    }
    if let Some(caps) = re.resets_at.captures(err_msg) {
        if let Ok(ts) = caps.get(1).unwrap().as_str().parse::<f64>() {
            let delta = ts - now;
            if delta > 0.0 && delta <= MAX_SUBSCRIPTION_RESET_S {
                return Some(delta.max(1.0));
            }
        }
    }
    natural_reset_seconds(err_msg)
}

pub fn is_shared_project_limit(err_msg: &str) -> bool {
    if err_msg.is_empty() {
        return false;
    }
    let lower = err_msg.to_lowercase();
    SHARED_PROJECT_LIMIT_PATTERN_GROUPS
        .iter()
        .any(|group| group.iter().all(|phrase| lower.contains(phrase)))
}

pub fn is_wrapped_overload(error_text: &str) -> bool {
    regexes().wrapped_overload.is_match(error_text)
}

pub fn is_stream_only_error(error_text: &str) -> bool {
    let lower = error_text.to_lowercase();
    lower.contains("only support stream")
        || lower.contains("only supports stream")
        || lower.contains("enable the stream parameter")
        || lower.contains("stream mode only")
        || lower.contains("stream must be set to true")
        || lower.contains("\"stream\" must be set to true")
        || lower.contains("'stream' must be set to true")
}

pub fn is_route_missing_error(err_msg: &str) -> bool {
    if err_msg.is_empty() {
        return false;
    }
    let lower = err_msg.to_lowercase();
    if ROUTE_MISSING_MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }
    let (_, message) = provider_error_projection(err_msg);
    let text = if message.is_empty() {
        lower
    } else {
        message.to_lowercase()
    };
    regexes().model_does_not_exist.is_match(&text)
}

pub fn route_unavailable_evidence(err_msg: &str) -> Option<(String, String)> {
    if err_msg.is_empty() {
        return None;
    }
    let re = regexes();
    let (error, message) = provider_error_projection(err_msg);
    let code = error
        .as_ref()
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str);
    let evidence = if code == Some("model_not_found") {
        "model_not_found".to_owned()
    } else if re.distributor_no_channel.is_match(&message)
        || re.distributor_no_channel.is_match(err_msg)
    {
        "distributor_no_channel".to_owned()
    } else {
        return None;
    };
    let msg_no_prefix = strip_api_prefix(&message);
    let stripped = re
        .request_id_suffix
        .replace(msg_no_prefix.trim(), "")
        .into_owned();
    let bounded: String = stripped.chars().take(160).collect();
    Some((evidence, bounded))
}

pub fn has_outbound_credential(headers: &Map<String, Value>) -> bool {
    let mut final_headers: HashMap<String, &Value> = HashMap::new();
    for (k, v) in headers {
        final_headers.insert(k.trim().to_lowercase(), v);
    }
    for (name, val) in final_headers {
        if !CREDENTIAL_HEADER_NAMES.contains(&name.as_str()) {
            continue;
        }
        let raw_owned = match val {
            Value::Null => String::new(),
            Value::String(s) => s.trim().to_owned(),
            other => other.to_string().trim().to_owned(),
        };
        if raw_owned.is_empty() {
            continue;
        }
        if name == "authorization" {
            let (scheme, has_sep, payload) = match raw_owned.split_once(' ') {
                Some((s, p)) => (s, true, p),
                None => (raw_owned.as_str(), false, ""),
            };
            if matches!(scheme.to_lowercase().as_str(), "bearer" | "basic" | "token")
                && (!has_sep || payload.trim().is_empty())
            {
                continue;
            }
        }
        return true;
    }
    false
}

pub fn claims_credential_missing(error_text: &str) -> bool {
    if error_text.is_empty() {
        return false;
    }
    let re = regexes();
    let lower = error_text.to_lowercase();
    let s1 = re.norm_sep.replace_all(&lower, " ");
    let normalized = re.norm_ws.replace_all(&s1, " ");
    MISSING_CREDENTIAL_PHRASES
        .iter()
        .any(|phrase| normalized.contains(phrase))
}

pub fn is_credential_error(status_code: i64, message: &str) -> bool {
    let lower = message.to_lowercase();
    if claims_credential_missing(&lower) {
        return false;
    }
    if status_code == 401 {
        return true;
    }
    status_code == 403
        && CREDENTIAL_ERROR_403_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
}

pub fn is_upstream_vendor_transient(err_msg: &str) -> bool {
    if err_msg.is_empty() {
        return false;
    }
    let lower = err_msg.to_lowercase();
    let squashed = lower.replace(' ', "");
    if UPSTREAM_TRANSIENT_PATTERNS
        .iter()
        .any(|p| lower.contains(p))
        || GATEWAY_ROUTING_TRANSIENT_PATTERNS
            .iter()
            .any(|p| lower.contains(p))
        || GATEWAY_INTERNAL_FAULT_PATTERNS
            .iter()
            .any(|p| lower.contains(p))
        || WRAPPED_UPSTREAM_STATUS_PATTERNS
            .iter()
            .any(|p| lower.contains(p))
    {
        return true;
    }
    let repaired = repair_mojibake(err_msg);
    if repaired != err_msg {
        let rep_lower = repaired.to_lowercase();
        if UPSTREAM_TRANSIENT_PATTERNS
            .iter()
            .any(|p| rep_lower.contains(p))
        {
            return true;
        }
    }
    if !squashed.contains("\"source\":\"upstream_vendor\"") {
        return false;
    }
    if let Some(caps) = regexes().upstream_status.captures(&squashed) {
        if let Ok(up) = caps.get(1).unwrap().as_str().parse::<u16>() {
            if up < 500 && !matches!(up, 408 | 429) {
                return false;
            }
        }
    }
    !squashed.contains("\"type\":\"invalid_request_error\"")
}

pub fn is_multimodal_fetch_transient(err_msg: &str) -> bool {
    if err_msg.is_empty() {
        return false;
    }
    let lower = err_msg.to_lowercase();
    MULTIMODAL_FETCH_TRANSIENT_PATTERNS
        .iter()
        .any(|p| lower.contains(p))
}

pub fn sanitize_transport_base_url(base_url: &str) -> String {
    if base_url.is_empty() {
        return String::new();
    }
    // Strip fragment and query first, matching Python urllib.parse.urlsplit.
    let no_frag = base_url.split('#').next().unwrap_or("");
    let no_query = no_frag.split('?').next().unwrap_or("");
    if let Some(idx) = no_query.find("://") {
        let scheme = &no_query[..idx];
        let rest = &no_query[idx + 3..];
        let (netloc, path) = match rest.find('/') {
            Some(slash) => (&rest[..slash], &rest[slash..]),
            None => (rest, ""),
        };
        let authority = netloc.rsplit('@').next().unwrap_or(netloc);
        if scheme.is_empty() && authority.is_empty() {
            path.to_owned()
        } else {
            format!("{}://{}{}", scheme.to_lowercase(), authority, path)
        }
    } else if let Some(rest) = no_query.strip_prefix("//") {
        let (netloc, path) = match rest.find('/') {
            Some(slash) => (&rest[..slash], &rest[slash..]),
            None => (rest, ""),
        };
        let authority = netloc.rsplit('@').next().unwrap_or(netloc);
        format!("//{authority}{path}")
    } else {
        no_query.to_owned()
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClassifyHttpErrorInput {
    pub status_code: i64,
    pub err_msg: String,
    pub model: String,
    pub max_tokens: i64,
    pub credential_present: bool,
    pub detected_token_limit: Option<i64>,
    pub now: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClassifiedHttpError {
    pub exception_class: String,
    pub display_msg: String,
    pub status_code: i64,
    pub is_quota: bool,
    pub is_gateway: bool,
    pub is_shared_contention: bool,
    pub is_subscription_quota: bool,
    pub is_credential_delivery_anomaly: bool,
    pub retry_after_s: Option<f64>,
    pub reason: String,
    pub param: Option<String>,
    pub header: String,
    pub error_code: String,
    pub gateway_message: String,
    pub detected_limit: Option<i64>,
    pub refusal_category: Option<String>,
    pub refusal_explanation: Option<String>,
    pub log_level: String,
    pub log_tag: String,
}

impl ClassifiedHttpError {
    fn base(exception_class: &str, display_msg: String) -> Self {
        Self {
            exception_class: exception_class.to_owned(),
            display_msg,
            status_code: 0,
            is_quota: false,
            is_gateway: false,
            is_shared_contention: false,
            is_subscription_quota: false,
            is_credential_delivery_anomaly: false,
            retry_after_s: None,
            reason: String::new(),
            param: None,
            header: String::new(),
            error_code: String::new(),
            gateway_message: String::new(),
            detected_limit: None,
            refusal_category: None,
            refusal_explanation: None,
            log_level: String::new(),
            log_tag: String::new(),
        }
    }
}

pub fn classify_http_error(input: &ClassifyHttpErrorInput) -> ClassifiedHttpError {
    let status = input.status_code;
    let err_msg = input.err_msg.as_str();

    if let Some(param) = parse_invalid_encrypted_content(err_msg) {
        let mut out = ClassifiedHttpError::base(
            "InvalidEncryptedContentError",
            "Responses encrypted state rejected (invalid_encrypted_content); stopped without replay or changes to conversation history.".to_owned(),
        );
        out.status_code = 400;
        out.param = param;
        out.log_level = "warning".to_owned();
        out.log_tag = "invalid_encrypted_content".to_owned();
        return out;
    }

    let display_msg = summarize_error_body(err_msg);

    if status == 429 {
        if is_subscription_quota_error(err_msg) {
            let retry_after = parse_subscription_retry_after(err_msg, input.now);
            let mut out = ClassifiedHttpError::base("RateLimitError", display_msg.clone());
            out.status_code = 429;
            out.is_subscription_quota = true;
            out.retry_after_s = retry_after;
            out.reason = truncate_chars(&display_msg, 200);
            out.log_level = "warning".to_owned();
            out.log_tag = "subscription_quota_429".to_owned();
            return out;
        }
        if is_quota_exhausted(err_msg) {
            let mut out = ClassifiedHttpError::base("RateLimitError", display_msg.clone());
            out.status_code = 429;
            out.is_quota = true;
            out.reason = truncate_chars(&display_msg, 200);
            out.log_level = "warning".to_owned();
            out.log_tag = "quota_exhausted_429".to_owned();
            return out;
        }
        if is_shared_project_limit(err_msg) {
            let mut out = ClassifiedHttpError::base("RateLimitError", display_msg.clone());
            out.status_code = 429;
            out.is_shared_contention = true;
            out.reason = truncate_chars(&display_msg, 200);
            out.log_level = "debug".to_owned();
            out.log_tag = "shared_contention_429".to_owned();
            return out;
        }
        let mut out = ClassifiedHttpError::base("RateLimitError", display_msg);
        out.status_code = 429;
        return out;
    }

    if status == 402 {
        let mut out = ClassifiedHttpError::base("RateLimitError", display_msg.clone());
        out.status_code = 402;
        out.is_quota = true;
        out.reason = truncate_chars(&display_msg, 200);
        out.log_level = "warning".to_owned();
        out.log_tag = "payment_required_402".to_owned();
        return out;
    }

    if status == 450 {
        let mut out = ClassifiedHttpError::base("ContentFilterError", display_msg);
        out.status_code = 450;
        out.log_level = "warning".to_owned();
        out.log_tag = "content_filter_450".to_owned();
        return out;
    }

    if matches!(status, 401 | 403) {
        if input.credential_present && claims_credential_missing(err_msg) {
            let mut out = ClassifiedHttpError::base("RateLimitError", display_msg);
            out.status_code = status;
            out.is_gateway = true;
            out.is_credential_delivery_anomaly = true;
            out.reason = "credential_delivery_anomaly".to_owned();
            out.log_level = "warning".to_owned();
            out.log_tag = "credential_delivery_anomaly".to_owned();
            return out;
        }
        if is_upstream_vendor_transient(err_msg) {
            let mut out = ClassifiedHttpError::base("RateLimitError", display_msg.clone());
            out.status_code = status;
            out.is_gateway = true;
            out.reason = format!("HTTP {status}: {}", truncate_chars(&display_msg, 180));
            out.log_level = "warning".to_owned();
            out.log_tag = "upstream_transient_auth".to_owned();
            return out;
        }
        let mut out = ClassifiedHttpError::base("PermissionError_", display_msg);
        out.status_code = status;
        out.log_level = "warning".to_owned();
        out.log_tag = "permission_error".to_owned();
        return out;
    }

    if status == 413 {
        let mut out = ClassifiedHttpError::base("PromptTooLongError", display_msg);
        out.status_code = 413;
        out.log_level = "warning".to_owned();
        out.log_tag = "prompt_too_long_413".to_owned();
        return out;
    }

    if status == 400 {
        let (error_object, _) = provider_error_projection(err_msg);
        let is_policy = match error_object {
            Some(ref map) => is_provider_input_policy_error(&Value::Object(map.clone())),
            None => is_plain_provider_input_policy_error(err_msg),
        };
        if is_policy {
            let mut out = ClassifiedHttpError::base("ProviderInputPolicyError", display_msg);
            out.status_code = 400;
            out.log_level = "warning".to_owned();
            out.log_tag = "provider_input_policy".to_owned();
            return out;
        }
        if is_quota_exhausted(err_msg) {
            let mut out = ClassifiedHttpError::base("RateLimitError", display_msg.clone());
            out.status_code = 400;
            out.is_quota = true;
            out.reason = truncate_chars(&display_msg, 200);
            out.log_level = "warning".to_owned();
            out.log_tag = "quota_exhausted_400".to_owned();
            return out;
        }
        if is_route_missing_error(err_msg) {
            let mut out = ClassifiedHttpError::base("ModelRouteMissingError", display_msg);
            out.status_code = 0;
            out.log_level = "warning".to_owned();
            out.log_tag = "route_missing_400".to_owned();
            return out;
        }
        if let Some(limit) = input.detected_token_limit {
            if limit > 0 {
                let mut out = ClassifiedHttpError::base("ModelLimitError", display_msg);
                out.status_code = 400;
                out.detected_limit = Some(limit);
                return out;
            }
        }
        if is_thinking_binding_mismatch(err_msg) {
            let mut out = ClassifiedHttpError::base("ThinkingBlockBindingError", display_msg);
            out.status_code = 400;
            out.log_level = "warning".to_owned();
            out.log_tag = "thinking_binding_400".to_owned();
            return out;
        }
        if let Some((param, code)) = unsupported_request_parameter(err_msg) {
            let mut out =
                ClassifiedHttpError::base("UnsupportedRequestParameterError", display_msg);
            out.status_code = 400;
            out.param = Some(param);
            out.error_code = code;
            out.log_level = "warning".to_owned();
            out.log_tag = "unsupported_param_400".to_owned();
            return out;
        }
        if let Some((header, code)) = missing_request_header(err_msg) {
            let mut out = ClassifiedHttpError::base("MissingRequestHeaderError", display_msg);
            out.status_code = 400;
            out.header = header;
            out.error_code = code;
            out.log_level = "warning".to_owned();
            out.log_tag = "missing_header_400".to_owned();
            return out;
        }
        if is_image_error(err_msg) {
            let mut out = ClassifiedHttpError::base("InvalidImageError", display_msg);
            out.status_code = 400;
            out.log_level = "warning".to_owned();
            out.log_tag = "image_error_400".to_owned();
            return out;
        }
        if is_prompt_too_long(err_msg) {
            let mut out = ClassifiedHttpError::base("PromptTooLongError", display_msg);
            out.status_code = 400;
            out.log_level = "warning".to_owned();
            out.log_tag = "prompt_too_long_400".to_owned();
            return out;
        }
        if is_stream_only_error(err_msg) {
            let mut out = ClassifiedHttpError::base("StreamOnlyError", display_msg);
            out.status_code = 400;
            out.log_level = "warning".to_owned();
            out.log_tag = "stream_only_400".to_owned();
            return out;
        }
        if is_multimodal_fetch_transient(err_msg) {
            let mut out = ClassifiedHttpError::base("RetryableAPIError", display_msg);
            out.status_code = 400;
            out.log_level = "warning".to_owned();
            out.log_tag = "multimodal_fetch_400".to_owned();
            return out;
        }
        if is_upstream_vendor_transient(err_msg) {
            let mut out = ClassifiedHttpError::base("RateLimitError", display_msg.clone());
            out.status_code = 400;
            out.is_gateway = true;
            out.reason = format!("HTTP 400: {}", truncate_chars(&display_msg, 180));
            out.log_level = "warning".to_owned();
            out.log_tag = "upstream_transient_400".to_owned();
            return out;
        }
        if is_subscription_quota_error(err_msg) {
            let retry_after = parse_subscription_retry_after(err_msg, input.now);
            let mut out = ClassifiedHttpError::base("RateLimitError", display_msg.clone());
            out.status_code = 400;
            out.is_subscription_quota = true;
            out.retry_after_s = retry_after;
            out.reason = format!("HTTP 400: {}", truncate_chars(&display_msg, 180));
            out.log_level = "warning".to_owned();
            out.log_tag = "subscription_quota_400".to_owned();
            return out;
        }
        let mut out = ClassifiedHttpError::base("BadRequestError", display_msg);
        out.status_code = 400;
        out.log_level = "error".to_owned();
        out.log_tag = "bad_request_400".to_owned();
        return out;
    }

    if (500..=599).contains(&status) {
        let normalized_message = strip_api_prefix(&display_msg).trim();
        if normalized_message
            .to_lowercase()
            .starts_with("user sensitive words detected:")
        {
            let explanation = regexes()
                .request_id_split
                .splitn(normalized_message, 2)
                .next()
                .unwrap_or(normalized_message)
                .to_owned();
            let mut out = ClassifiedHttpError::base("ModelRefusalError", display_msg);
            out.status_code = status;
            out.refusal_category = Some("user_sensitive_words".to_owned());
            out.refusal_explanation = Some(explanation);
            return out;
        }
        if let Some((error_code, gateway_message)) = route_unavailable_evidence(err_msg) {
            let mut out = ClassifiedHttpError::base("ModelRouteUnavailableError", display_msg);
            out.status_code = status;
            out.is_gateway = true;
            out.error_code = error_code;
            out.gateway_message = gateway_message;
            out.log_level = "debug".to_owned();
            out.log_tag = "route_unavailable_5xx".to_owned();
            return out;
        }
    }

    if matches!(status, 502..=504) {
        let mut out = ClassifiedHttpError::base("RateLimitError", display_msg.clone());
        out.status_code = status;
        out.is_gateway = true;
        out.reason = format!("HTTP {status}: {}", truncate_chars(&display_msg, 180));
        out.log_level = "warning".to_owned();
        out.log_tag = "gateway_throttle_5xx".to_owned();
        return out;
    }

    if matches!(status, 404 | 422) {
        let lower = err_msg.to_lowercase();
        if status == 404
            && GATEWAY_PROTOCOL_UNSUPPORTED_MARKERS
                .iter()
                .any(|m| lower.contains(m))
        {
            let mut out = ClassifiedHttpError::base("ModelRouteMissingError", display_msg);
            out.status_code = 404;
            out.log_level = "warning".to_owned();
            out.log_tag = "protocol_unsupported_404".to_owned();
            return out;
        }
        let mut out = ClassifiedHttpError::base("RequestScopedError", display_msg);
        out.status_code = status;
        out.log_level = "warning".to_owned();
        out.log_tag = "request_scoped".to_owned();
        return out;
    }

    if is_subscription_quota_error(err_msg) {
        let retry_after = parse_subscription_retry_after(err_msg, input.now);
        let mut out = ClassifiedHttpError::base("RateLimitError", display_msg.clone());
        out.status_code = status;
        out.is_subscription_quota = true;
        out.retry_after_s = retry_after;
        out.reason = format!("HTTP {status}: {}", truncate_chars(&display_msg, 180));
        out.log_level = "warning".to_owned();
        out.log_tag = "subscription_quota_other".to_owned();
        return out;
    }

    if matches!(status, 500 | 529) {
        if status == 500 && is_wrapped_overload(err_msg) {
            let mut out = ClassifiedHttpError::base("RateLimitError", display_msg);
            out.status_code = 500;
            out.log_level = "warning".to_owned();
            out.log_tag = "wrapped_overload_500".to_owned();
            return out;
        }
        let mut out = ClassifiedHttpError::base("RetryableAPIError", display_msg);
        out.status_code = status;
        return out;
    }

    let mut out = ClassifiedHttpError::base("Exception", display_msg);
    out.status_code = status;
    out.log_level = "error".to_owned();
    out.log_tag = "generic_error".to_owned();
    out
}

pub fn decode_error_body_text(raw: &[u8], encoding: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let enc = encoding.to_lowercase().replace('_', "-");
    if matches!(
        enc.as_str(),
        "" | "iso-8859-1" | "latin-1" | "latin1" | "ascii" | "utf-8"
    ) {
        let text = match std::str::from_utf8(raw) {
            Ok(s) => s.to_owned(),
            Err(_) => String::from_utf8_lossy(raw).into_owned(),
        };
        return project_error_body(&repair_mojibake(&text));
    }
    let text = String::from_utf8_lossy(raw).into_owned();
    project_error_body(&repair_mojibake(&text))
}

pub fn classified_to_value(c: &ClassifiedHttpError) -> Value {
    json!({
        "exception_class": c.exception_class,
        "display_msg": c.display_msg,
        "status_code": c.status_code,
        "is_quota": c.is_quota,
        "is_gateway": c.is_gateway,
        "is_shared_contention": c.is_shared_contention,
        "is_subscription_quota": c.is_subscription_quota,
        "is_credential_delivery_anomaly": c.is_credential_delivery_anomaly,
        "retry_after_s": c.retry_after_s,
        "reason": c.reason,
        "param": c.param,
        "header": c.header,
        "error_code": c.error_code,
        "gateway_message": c.gateway_message,
        "detected_limit": c.detected_limit,
        "refusal_category": c.refusal_category,
        "refusal_explanation": c.refusal_explanation,
        "log_level": c.log_level,
        "log_tag": c.log_tag,
    })
}

/// Format a floating-point value using Python's `{val:g}` specifier (6 sig digits).
pub fn format_python_g(v: f64) -> String {
    if v.is_nan() {
        return "nan".to_owned();
    }
    if v.is_infinite() {
        return if v.is_sign_negative() {
            "-inf".to_owned()
        } else {
            "inf".to_owned()
        };
    }
    if v == 0.0 {
        return if v.is_sign_negative() {
            "-0".to_owned()
        } else {
            "0".to_owned()
        };
    }
    let neg = v.is_sign_negative();
    let sign = if neg { "-" } else { "" };
    let sci = format!("{:.5e}", v.abs());
    let Some((mant, exp_str)) = sci.split_once('e') else {
        return format!("{v}");
    };
    let exp: i32 = exp_str.parse().unwrap_or(0);
    let digits_all: String = mant.chars().filter(|&c| c != '.').collect();
    let trimmed = digits_all.trim_end_matches('0');
    let digits = if trimmed.is_empty() { "0" } else { trimmed };

    if !(-4..6).contains(&exp) {
        let exp_sign = if exp < 0 { '-' } else { '+' };
        let exp_abs = exp.unsigned_abs();
        if digits.len() == 1 {
            format!("{sign}{digits}e{exp_sign}{exp_abs:02}")
        } else {
            format!(
                "{sign}{}.{}e{exp_sign}{exp_abs:02}",
                &digits[..1],
                &digits[1..]
            )
        }
    } else if exp < 0 {
        let zeros = "0".repeat((-exp - 1) as usize);
        format!("{sign}0.{zeros}{digits}")
    } else {
        let int_digits = (exp + 1) as usize;
        if digits.len() <= int_digits {
            let zeros = "0".repeat(int_digits - digits.len());
            format!("{sign}{digits}{zeros}")
        } else {
            format!("{sign}{}.{}", &digits[..int_digits], &digits[int_digits..])
        }
    }
}

/// Build the sanitized base URL, error kind, and message for `RequestTransportError`.
pub fn format_transport_message(
    failure_stage: &str,
    reason: &str,
    base_url: &str,
    timeout_seconds: Option<f64>,
    request_bytes: Option<i64>,
) -> Value {
    let sanitized_url = sanitize_transport_base_url(base_url);
    let error_kind = if reason == "timeout" {
        "timeout"
    } else {
        "network"
    };
    let label = match failure_stage {
        "upload" => "Request upload",
        "read" => "Response read",
        "pool" => "Local connection pool wait",
        "tls" => "TLS handshake",
        "connection" => "Transport connection",
        _ => "Request transport",
    };
    let mut message = String::from(label);
    message.push_str(if reason == "timeout" {
        " timed out"
    } else {
        " failed"
    });
    if let Some(ts) = timeout_seconds {
        message.push_str(&format!(" (timeout budget: {}s)", format_python_g(ts)));
    }
    if let Some(bytes) = request_bytes {
        message.push_str(&format!("; request body: {bytes} bytes"));
    }
    if !sanitized_url.is_empty() {
        message.push_str(&format!("; endpoint: {sanitized_url}"));
    }
    if reason != "timeout" {
        message.push_str(&format!("; reason: {reason}"));
    }
    json!({
        "base_url": sanitized_url,
        "error_kind": error_kind,
        "message": message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_repair_mojibake_preserves_valid_and_repairs_cjk() {
        assert_eq!(repair_mojibake("plain ascii"), "plain ascii");
        assert_eq!(repair_mojibake("café"), "café");
        assert_eq!(repair_mojibake("请求失败"), "请求失败");
        let garbled: String = "请求失败，请稍后再尝试"
            .as_bytes()
            .iter()
            .map(|&b| b as char)
            .collect();
        assert_eq!(repair_mojibake(&garbled), "请求失败，请稍后再尝试");
    }

    #[test]
    fn test_classify_429_variants() {
        let res = classify_http_error(&ClassifyHttpErrorInput {
            status_code: 429,
            err_msg: r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":3600}}"#.into(),
            model: "gpt-5".into(),
            max_tokens: 1024,
            credential_present: true,
            detected_token_limit: None,
            now: 1_700_000_000.0,
        });
        assert_eq!(res.exception_class, "RateLimitError");
        assert!(res.is_subscription_quota);
        assert_eq!(res.retry_after_s, Some(3600.0));
    }

    #[test]
    fn test_unsupported_parameter_and_missing_header() {
        let p = unsupported_request_parameter(
            r#"{"error":{"message":"Unsupported parameter: 'temperature'","code":"unsupported_parameter"}}"#,
        );
        assert_eq!(
            p,
            Some(("temperature".into(), "unsupported_parameter".into()))
        );

        let h = missing_request_header(
            r#"{"error":{"message":"Missing required request header: x-opencode-session","code":"MissingSessionID"}}"#,
        );
        assert_eq!(
            h,
            Some(("x-opencode-session".into(), "MissingSessionID".into()))
        );
        assert_eq!(safe_generated_header_name("Authorization"), "");
    }
}
