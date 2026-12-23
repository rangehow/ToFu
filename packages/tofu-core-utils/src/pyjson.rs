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

use crate::pycompat::py_isspace as py_space;
pub use tofu_contracts::py_compat::py_truthy_opt as truthy;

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

pub use tofu_contracts::py_compat::py_json_dumps;

/// json.dumps(value, ensure_ascii=False).
pub fn dumps_spaced(value: &Value) -> String {
    let mut out = String::new();
    tofu_contracts::py_compat::write_py_json_value::<false, _>(&mut out, value, true, false, false);
    out
}

/// Exact UTF-8 byte length of [`dumps_spaced`] with zero heap allocation.
pub fn byte_len_spaced(value: &Value) -> usize {
    tofu_contracts::py_compat::py_json_byte_len::<false>(value, true, false, false)
}

/// `json.dumps(value, sort_keys=True, ensure_ascii=False)` (default separators).
pub fn dumps_spaced_sorted(value: &Value) -> String {
    let mut out = String::new();
    tofu_contracts::py_compat::write_py_json_value::<false, _>(&mut out, value, true, true, false);
    out
}

/// `json.dumps(value, ensure_ascii=True, sort_keys=True, separators=(',', ':'))`.
pub fn dumps_sorted_ascii(value: &Value) -> String {
    let mut out = String::new();
    tofu_contracts::py_compat::write_py_json_value::<false, _>(&mut out, value, false, true, true);
    out
}

/// Exact UTF-8 byte length of [`dumps_sorted_ascii`] with zero string allocation.
pub fn byte_len_sorted_ascii(value: &Value) -> usize {
    tofu_contracts::py_compat::py_json_byte_len::<false>(value, false, true, true)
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
    fn float_exponents_remain_compatible_with_each_encoder() {
        let value = json!({"x":[1e-7, -0.0], "a":"测"});
        assert_eq!(
            dumps_spaced(&value),
            format!(r#"{{"x": [{}, -0.0], "a": "测"}}"#, value["x"][0])
        );
        assert_eq!(byte_len_spaced(&value), dumps_spaced(&value).len());
        assert_eq!(
            crate::pycompat::py_json_dumps(&value, true, true, true),
            r#"{"a":"\u6d4b","x":[1e-07,-0.0]}"#
        );
    }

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
