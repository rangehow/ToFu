//! Python-compatible JSON semantics, equality, text bounding, and shared contract helpers.

#![forbid(unsafe_code)]

use serde_json::{json, Map, Value};

pub const JS_MAX_SAFE_INT: i64 = 9_007_199_254_740_991;
pub const COUNT_MAX: i64 = 2_147_483_647;
pub const MAX_EXECUTION_ID_CHARS: usize = 256;
pub const MAX_LLM_ROUND_TEXT_CHARS: usize = 64;

/// Python `==` between two JSON-decoded values (`1 == 1.0 == True`, `0 == 0.0 == False`).
pub fn py_eq(left: &Value, right: &Value) -> bool {
    fn numeric(value: &Value) -> Option<f64> {
        match value {
            Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
            Value::Number(number) => number.as_f64(),
            _ => None,
        }
    }
    match (left, right) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|other| py_eq(v, other)))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| py_eq(x, y))
        }
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Null, Value::Null) => true,
        _ => match (numeric(left), numeric(right)) {
            (Some(a), Some(b)) => match (left.as_i64(), right.as_i64()) {
                (Some(x), Some(y)) => x == y,
                _ => a == b,
            },
            _ => false,
        },
    }
}

/// Python `bool(value)` truthiness on JSON values.
pub fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else {
                n.as_f64().is_some_and(|f| f != 0.0)
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// Python `str.isspace()` for one Unicode scalar.
pub fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python `str.strip()`.
pub fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

/// Take up to `limit` Unicode scalar values.
pub fn chars_prefix(s: &str, limit: usize) -> String {
    s.chars().take(limit).collect()
}

/// Exact Python `float.__repr__`-style formatting for finite JSON floats.
pub fn py_float_repr(f: f64) -> String {
    if !f.is_finite() {
        return if f.is_nan() {
            "nan".to_owned()
        } else if f.is_sign_negative() {
            "-inf".to_owned()
        } else {
            "inf".to_owned()
        };
    }
    if f == 0.0 {
        return if f.is_sign_negative() {
            "-0.0".to_owned()
        } else {
            "0.0".to_owned()
        };
    }
    let s = format!("{f}");
    if !s.contains('.') && !s.contains('e') && !s.contains('E') {
        format!("{s}.0")
    } else {
        s
    }
}

/// Python `str(value)` for JSON values.
pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                py_float_repr(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_str_repr(k), py_repr(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// Python `repr(s)` for a string (single-quoted unless containing `'` without `"`).
pub fn py_str_repr(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn py_repr(value: &Value) -> String {
    match value {
        Value::String(s) => py_str_repr(s),
        _ => py_str(value),
    }
}

/// JSON string escaping matching Python `json.dumps(..., ensure_ascii=...)`.
fn write_json_string(out: &mut String, s: &str, ensure_ascii: bool) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if ensure_ascii && (c as u32) > 0x7f => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Exact Python `json.dumps` with configurable `sort_keys`, `ensure_ascii`, `compact` separators.
pub fn py_json_dumps(value: &Value, sort_keys: bool, ensure_ascii: bool, compact: bool) -> String {
    fn write(out: &mut String, value: &Value, sort_keys: bool, ensure_ascii: bool, compact: bool) {
        let item_sep = if compact { "," } else { ", " };
        let key_sep = if compact { ":" } else { ": " };
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    out.push_str(&i.to_string());
                } else if let Some(u) = n.as_u64() {
                    out.push_str(&u.to_string());
                } else {
                    out.push_str(&py_float_repr(n.as_f64().unwrap_or(0.0)));
                }
            }
            Value::String(s) => write_json_string(out, s, ensure_ascii),
            Value::Array(items) => {
                out.push('[');
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        out.push_str(item_sep);
                    }
                    write(out, item, sort_keys, ensure_ascii, compact);
                }
                out.push(']');
            }
            Value::Object(map) => {
                out.push('{');
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                if sort_keys {
                    entries.sort_by(|a, b| a.0.cmp(b.0));
                }
                for (idx, (k, v)) in entries.into_iter().enumerate() {
                    if idx > 0 {
                        out.push_str(item_sep);
                    }
                    write_json_string(out, k, ensure_ascii);
                    out.push_str(key_sep);
                    write(out, v, sort_keys, ensure_ascii, compact);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    write(&mut out, value, sort_keys, ensure_ascii, compact);
    out
}

/// Strict Python integer (`isinstance(v, int) and not isinstance(v, bool)`).
pub fn strict_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// Non-negative integer coercion matching Python `int(value)` (rejecting bools/negatives).
pub fn nonnegative_int(value: &Value, maximum: i64) -> Option<i64> {
    let parsed = match value {
        Value::Bool(_) | Value::Null | Value::Array(_) | Value::Object(_) => return None,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                if u > i64::MAX as u64 {
                    return Some(maximum);
                }
                u as i64
            } else {
                let f = n.as_f64()?;
                if !f.is_finite() {
                    return None;
                }
                let t = f.trunc();
                if t > i64::MAX as f64 {
                    return Some(maximum);
                }
                if t < i64::MIN as f64 {
                    return None;
                }
                t as i64
            }
        }
        Value::String(s) => {
            let trimmed = py_strip(s);
            trimmed.parse::<i64>().ok()?
        }
    };
    if parsed >= 0 {
        Some(parsed.min(maximum))
    } else {
        None
    }
}

/// `_identity_int`: strict int or decimal string <= 10 chars, 0..=JS_MAX_SAFE_INT.
pub fn identity_int(value: &Value) -> Option<i64> {
    let parsed = match value {
        Value::Number(n) => n.as_i64()?,
        Value::String(s) => {
            if s.is_empty() || s.chars().count() > 10 || !s.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            s.parse::<i64>().ok()?
        }
        _ => return None,
    };
    if (0..=JS_MAX_SAFE_INT).contains(&parsed) {
        Some(parsed)
    } else {
        None
    }
}

/// `packages/tofu-front-rs/host/src/routes/logs`.
pub fn bound_text(text: &str, max_chars: usize) -> String {
    let limit = max_chars.max(128);
    let chars: Vec<char> = text.chars().collect();
    let total = chars.len();
    if total <= limit {
        return text.to_owned();
    }
    let marker_reserve = format!("\n\u{2026} <log policy omitted {total} chars> \u{2026}\n");
    let reserve_chars = marker_reserve.chars().count();
    let available = limit.saturating_sub(reserve_chars).max(32);
    let head = ((available as f64) * 0.62) as usize;
    let tail = available.saturating_sub(head);
    let head_text: String = chars[..head.min(total)].iter().collect();
    let tail_start = total.saturating_sub(tail);
    let tail_text: String = chars[tail_start..].iter().collect();
    let omitted = total
        .saturating_sub(head_text.chars().count())
        .saturating_sub(tail_text.chars().count());
    let marker = format!("\n\u{2026} <log policy omitted {omitted} chars> \u{2026}\n");
    format!("{head_text}{marker}{tail_text}")
}

/// `packages/tofu-front-rs/host/src/routes/logs`.
pub fn text_value(value: &Value, max_chars: Option<usize>) -> String {
    let s = py_str(value);
    match max_chars {
        None => s,
        Some(limit) => bound_text(&s, limit),
    }
}

/// `packages/tofu-core-rs/src/tools_catalog`.
pub fn identity_text(value: Option<&Value>) -> String {
    let Some(v) = value else {
        return String::new();
    };
    let raw = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_i64() {
            Some(i) => i.to_string(),
            None => return String::new(),
        },
        _ => return String::new(),
    };
    let text: String = py_strip(&raw)
        .chars()
        .take(MAX_EXECUTION_ID_CHARS)
        .collect();
    if text.starts_with("@dispatching:") {
        String::new()
    } else {
        text
    }
}

/// `packages/tofu-core-rs/src/tools_catalog`.
pub fn execution_identity(value: &Value) -> (String, String) {
    let Some(map) = value.as_object() else {
        return (String::new(), String::new());
    };
    let attempt = map
        .get("attemptId")
        .filter(|v| py_truthy(v))
        .or_else(|| map.get("_attemptId"));
    let task = map
        .get("taskId")
        .filter(|v| py_truthy(v))
        .or_else(|| map.get("_taskId"));
    (identity_text(attempt), identity_text(task))
}

/// `packages/tofu-core-rs/src/tools_catalog`.
pub fn execution_llm_round(value: &Value) -> Option<Value> {
    let map = value.as_object()?;
    let raw = map.get("llmRound")?;
    if let Some(i) = strict_int(raw) {
        return Some(Value::from(i));
    }
    if let Some(s) = raw.as_str() {
        let normalized = py_strip(s);
        if !normalized.is_empty() && normalized.chars().count() <= MAX_LLM_ROUND_TEXT_CHARS {
            return Some(Value::String(normalized.to_owned()));
        }
    }
    None
}

/// `packages/tofu-core-rs/src/tools_catalog`.
pub fn tool_rejection_descriptor(source: &Value) -> Option<Map<String, Value>> {
    let map = source.as_object()?;
    for field in ["rejection", "_rejected", "rejected"] {
        if let Some(Value::Object(desc)) = map.get(field) {
            if desc.get("kind").is_some_and(py_truthy) {
                return Some(desc.clone());
            }
        }
    }
    if let Some(result) = map.get("result") {
        if let Some(desc) = tool_rejection_descriptor(result) {
            return Some(desc);
        }
    }
    if let Some(Value::Array(results)) = map.get("results") {
        for item in results {
            if let Some(desc) = tool_rejection_descriptor(item) {
                return Some(desc);
            }
        }
    }
    None
}

/// `packages/tofu-core-rs/src/tools_catalog`.
pub fn is_unavailable_tool_rejection(source: &Value) -> bool {
    tool_rejection_descriptor(source)
        .is_some_and(|desc| desc.get("kind").and_then(Value::as_str) == Some("hallucinated"))
}

/// `packages/tofu-model-routing/src`.
pub fn legacy_route_snapshot(model_id: &str, provider_id: &str, route_id: &str) -> Value {
    let mid = py_strip(model_id);
    let pid = py_strip(provider_id);
    let rid = py_strip(route_id);
    let actual_model = if !mid.is_empty() {
        json!({"creator_id": "legacy", "model_id": mid})
    } else {
        Value::Null
    };
    json!({
        "contract_version": "tofu.route-snapshot/v2",
        "legacy": true,
        "selected_model": Value::Null,
        "provider_scoped_selection": Value::Null,
        "preferred_provider_id": pid,
        "actual_model": actual_model,
        "provider_id": pid,
        "offering_id": "",
        "deployment_id": rid,
        "connection_id": "",
        "credential": Value::Null,
        "wire_model_id": mid,
        "transitions": [],
        "degradation_reasons": ["legacy_turn_projection"],
        "recorded_at": 0.0,
    })
}

/// Python `round(x)` (banker's rounding: round half to even) as `i64`.
pub fn py_round_i64(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// `packages/tofu-core-utils/src`.
pub fn canonical_image_ref(value: &Value) -> String {
    let Some(s) = value.as_str() else {
        return String::new();
    };
    if s.is_empty() {
        return String::new();
    }
    match s.find("/api/images/") {
        Some(idx) => s[idx..].to_owned(),
        None => String::new(),
    }
}

/// `packages/tofu-turn-lifecycle/src`.
pub fn trim_tool_round_for_persist(round: &Value) -> (Value, bool) {
    let Some(map) = round.as_object() else {
        return (round.clone(), false);
    };
    let has_pub = map.contains_key("_toolResultPublicationClosed");
    let is_done = map.get("status").and_then(Value::as_str) == Some("done");
    let transient = [
        "_partialOutput",
        "_partialOutputTotalChars",
        "_partialOutputTruncated",
    ];
    let has_transient = is_done && transient.iter().any(|k| map.contains_key(*k));
    if !has_pub && !has_transient {
        return (round.clone(), false);
    }
    let mut out = map.clone();
    out.shift_remove("_toolResultPublicationClosed");
    if has_transient {
        for k in transient {
            out.shift_remove(k);
        }
    }
    (Value::Object(out), true)
}

/// Check if a JSON object is a synthetic inbox round (`packages/tofu-tasks/src/segments`).
pub fn is_synthetic_inbox_round(round: &Value) -> bool {
    let Some(map) = round.as_object() else {
        return false;
    };
    if map.get("_inboxInject").is_some_and(py_truthy) {
        return true;
    }
    let name = map
        .get("toolName")
        .or_else(|| map.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    matches!(
        name,
        "inbox_inject"
            | "peer_inbox_inject"
            | "user_steer_inject"
            | "background_command_inject"
            | "swarm_inbox_inject"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pycompat_primitives_equality_json_and_tool_round_helpers() {
        assert_eq!(py_strip(" \t\u{3000}abc\u{00a0}\n"), "abc");
        assert!(!py_truthy(&Value::Null));
        assert!(!py_truthy(&json!(0)));
        assert!(!py_truthy(&json!(0.0)));
        assert!(!py_truthy(&json!("")));
        assert!(!py_truthy(&json!([])));
        assert!(!py_truthy(&json!({})));
        assert!(py_truthy(&json!(1)));
        assert!(py_truthy(&json!("x")));
        assert_eq!(py_str(&Value::Null), "None");
        assert_eq!(py_str(&json!(true)), "True");
        assert_eq!(py_str(&json!(false)), "False");
        assert_eq!(py_str(&json!(42)), "42");
        assert_eq!(py_repr(&json!("a'b")), "\"a'b\"");
        assert_eq!(py_repr(&json!("plain")), "'plain'");

        // Python-style numeric equality (1 == 1.0 == true)
        assert!(py_eq(&json!(1), &json!(1.0)));
        assert!(py_eq(&json!(1), &json!(true)));
        assert!(py_eq(&json!(0), &json!(false)));
        assert!(!py_eq(&json!(1), &json!("1")));
        assert_eq!(strict_int(&json!(true)), None);
        assert_eq!(strict_int(&json!(7)), Some(7));
        assert_eq!(strict_int(&json!(7.0)), None);

        assert_eq!(py_round_i64(2.5), 2);
        assert_eq!(py_round_i64(3.5), 4);
        assert_eq!(
            py_json_dumps(&json!({"b": 1, "a": "café"}), true, true, true),
            r#"{"a":"caf\u00e9","b":1}"#
        );

        // execution_identity filters @dispatching: placeholders and falls back to _attemptId/_taskId
        assert_eq!(
            execution_identity(&json!({"_attemptId": "att-1", "taskId": "@dispatching:1"})),
            ("att-1".to_owned(), String::new())
        );
        assert_eq!(execution_llm_round(&json!({"llmRound": 3})), Some(json!(3)));
        assert_eq!(
            execution_llm_round(&json!({"llmRound": "  r2  "})),
            Some(json!("r2"))
        );

        // tool_rejection_descriptor recurses through result & results
        assert!(is_unavailable_tool_rejection(&json!({
            "results": [{"result": {"_rejected": {"kind": "hallucinated", "tool": "nope"}}}]
        })));
        assert!(!is_unavailable_tool_rejection(&json!({
            "rejection": {"kind": "permission"}
        })));

        // canonical_image_ref & trim_tool_round_for_persist & is_synthetic_inbox_round
        assert_eq!(
            canonical_image_ref(&json!("https://host/api/images/abc.png?x=1")),
            "/api/images/abc.png?x=1"
        );
        assert_eq!(canonical_image_ref(&json!("https://host/other.png")), "");

        let (trimmed, changed) = trim_tool_round_for_persist(&json!({
            "status": "done",
            "_toolResultPublicationClosed": true,
            "_partialOutput": "chunk",
            "toolName": "bash",
        }));
        assert!(changed);
        assert!(trimmed.get("_toolResultPublicationClosed").is_none());
        assert!(trimmed.get("_partialOutput").is_none());
        assert_eq!(trimmed["toolName"], "bash");

        assert!(is_synthetic_inbox_round(&json!({"_inboxInject": true})));
        assert!(is_synthetic_inbox_round(
            &json!({"toolName": "user_steer_inject"})
        ));
        assert!(!is_synthetic_inbox_round(&json!({"toolName": "read_file"})));
    }
}
