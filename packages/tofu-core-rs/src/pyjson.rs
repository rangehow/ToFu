//! Python-compatible JSON helpers.
//!
//! Tofu's wire bytes are produced by CPython's `json` module. Compact
//! insertion-order encoding with `ensure_ascii=False` is exactly what
//! `serde_json` (with `preserve_order`) emits for the values Tofu sends, so the
//! sealed payload uses `serde_json::to_writer`. The two other spellings Tofu
//! uses inside requests are reproduced here: `json.dumps(v,
//! ensure_ascii=False)` with the default `", "`/`": "` separators, and the
//! sorted, ASCII-escaped compact form of `decoded_result_schema`.

use serde_json::{Map, Value};

/// Python truthiness of a JSON value.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// `str.isspace()` for one character (CPython also counts U+001C..U+001F).
fn py_space(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

/// `not text.strip()`.
pub fn py_blank(text: &str) -> bool {
    text.chars().all(py_space)
}

/// `text.lstrip()`.
pub fn py_lstrip(text: &str) -> &str {
    text.trim_start_matches(py_space)
}

/// Python's `str` slicing of the first `n` characters.
pub fn py_prefix(text: &str, n: usize) -> &str {
    match text.char_indices().nth(n) {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

pub fn compact(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("JSON values always encode")
}

pub fn compact_string(value: &Value) -> String {
    String::from_utf8(compact(value)).expect("serde_json emits UTF-8")
}

struct ByteCounter(usize);

impl std::fmt::Write for ByteCounter {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0 += s.len();
        Ok(())
    }
}

fn write_escaped<W: std::fmt::Write>(out: &mut W, text: &str, ascii: bool) {
    let _ = out.write_char('"');
    let mut chunk_start = 0usize;
    for (idx, ch) in text.char_indices() {
        let escaped: Option<&'static str> = match ch {
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            '\n' => Some("\\n"),
            '\r' => Some("\\r"),
            '\t' => Some("\\t"),
            '\u{08}' => Some("\\b"),
            '\u{0c}' => Some("\\f"),
            _ => None,
        };
        if let Some(rep) = escaped {
            if chunk_start < idx {
                let _ = out.write_str(&text[chunk_start..idx]);
            }
            let _ = out.write_str(rep);
            chunk_start = idx + ch.len_utf8();
        } else if (ch as u32) < 0x20 {
            if chunk_start < idx {
                let _ = out.write_str(&text[chunk_start..idx]);
            }
            let _ = write!(out, "\\u{:04x}", ch as u32);
            chunk_start = idx + ch.len_utf8();
        } else if ascii && (ch as u32) > 0x7f {
            if chunk_start < idx {
                let _ = out.write_str(&text[chunk_start..idx]);
            }
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                let _ = write!(out, "\\u{:04x}", unit);
            }
            chunk_start = idx + ch.len_utf8();
        }
    }
    if chunk_start < text.len() {
        let _ = out.write_str(&text[chunk_start..]);
    }
    let _ = out.write_char('"');
}

fn write_value<W: std::fmt::Write>(
    out: &mut W,
    value: &Value,
    spaced: bool,
    sorted: bool,
    ascii: bool,
) {
    let (item_sep, key_sep) = if spaced { (", ", ": ") } else { (",", ":") };
    match value {
        Value::Null => {
            let _ = out.write_str("null");
        }
        Value::Bool(flag) => {
            let _ = out.write_str(if *flag { "true" } else { "false" });
        }
        Value::Number(number) => {
            let _ = write!(out, "{number}");
        }
        Value::String(text) => write_escaped(out, text, ascii),
        Value::Array(items) => {
            let _ = out.write_char('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    let _ = out.write_str(item_sep);
                }
                write_value(out, item, spaced, sorted, ascii);
            }
            let _ = out.write_char(']');
        }
        Value::Object(map) => {
            let _ = out.write_char('{');
            if sorted {
                let mut entries: Vec<(&str, &Value)> =
                    map.iter().map(|(k, v)| (k.as_str(), v)).collect();
                entries.sort_unstable_by_key(|(k, _)| *k);
                for (index, (key, val)) in entries.into_iter().enumerate() {
                    if index > 0 {
                        let _ = out.write_str(item_sep);
                    }
                    write_escaped(out, key, ascii);
                    let _ = out.write_str(key_sep);
                    write_value(out, val, spaced, sorted, ascii);
                }
            } else {
                for (index, (key, val)) in map.iter().enumerate() {
                    if index > 0 {
                        let _ = out.write_str(item_sep);
                    }
                    write_escaped(out, key, ascii);
                    let _ = out.write_str(key_sep);
                    write_value(out, val, spaced, sorted, ascii);
                }
            }
            let _ = out.write_char('}');
        }
    }
}

/// `json.dumps(value, ensure_ascii=False)`.
pub fn dumps_spaced(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value, true, false, false);
    out
}

/// Exact UTF-8 byte length of [`dumps_spaced`] with zero heap allocation.
pub fn byte_len_spaced(value: &Value) -> usize {
    let mut counter = ByteCounter(0);
    write_value(&mut counter, value, true, false, false);
    counter.0
}

/// `json.dumps(value, sort_keys=True, ensure_ascii=False)` (default separators).
pub fn dumps_spaced_sorted(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value, true, true, false);
    out
}

/// `json.dumps(value, ensure_ascii=True, sort_keys=True, separators=(',', ':'))`.
pub fn dumps_sorted_ascii(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value, false, true, true);
    out
}

/// Exact UTF-8 byte length of [`dumps_sorted_ascii`] with zero string allocation.
pub fn byte_len_sorted_ascii(value: &Value) -> usize {
    let mut counter = ByteCounter(0);
    write_value(&mut counter, value, false, true, true);
    counter.0
}

/// A copy of `map` without one key, keeping the remaining order (`dict.pop`).
pub fn without(map: &Map<String, Value>, key: &str) -> Map<String, Value> {
    map.iter()
        .filter(|(name, _)| name.as_str() != key)
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// Top-level keys that do not start with `_` (`strip_internal_request_fields`).
pub fn public_fields(map: &Map<String, Value>) -> Map<String, Value> {
    map.iter()
        .filter(|(name, _)| !name.starts_with('_'))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn spaced_and_sorted_forms_match_cpython() {
        let value = json!({"b": [1, "x\u{2019}"], "a": {"d": null, "c": true}});
        assert_eq!(
            dumps_spaced(&value),
            r#"{"b": [1, "x’"], "a": {"d": null, "c": true}}"#
        );
        assert_eq!(
            dumps_sorted_ascii(&value),
            r#"{"a":{"c":true,"d":null},"b":[1,"x\u2019"]}"#
        );
        assert_eq!(
            dumps_sorted_ascii(&json!("\u{1F600}")),
            "\"\\ud83d\\ude00\""
        );
        assert_eq!(byte_len_spaced(&value), dumps_spaced(&value).len());
        assert_eq!(
            byte_len_sorted_ascii(&value),
            dumps_sorted_ascii(&value).len()
        );
        let complex = json!({
            "emoji": "\u{1F600}",
            "ctrl": "\u{0001}\n\t\r\"\\\u{0008}\u{000c}",
            "nums": [0, -1, 12.345, 1_000_000],
            "cjk": "中文测试",
        });
        assert_eq!(byte_len_spaced(&complex), dumps_spaced(&complex).len());
        assert_eq!(
            byte_len_sorted_ascii(&complex),
            dumps_sorted_ascii(&complex).len()
        );
    }

    #[test]
    fn python_whitespace_includes_information_separators() {
        assert!(py_blank(" \u{1c}\t\u{3000}"));
        assert!(!py_blank(" a "));
        assert_eq!(py_prefix("añb", 2), "añ");
    }
}
