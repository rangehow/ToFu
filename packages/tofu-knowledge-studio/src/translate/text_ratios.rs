//! Pure-Rust character-ratio heuristics and shared Python-compatible text helpers.
//!
//! Mirrors `lib/text_lang/_ratios.py` and provides shared `TaggedKey` (`int` vs
//! `str` key preservation across JSON) and Python-exact string/whitespace helpers.

use crate::error::{StudioError, StudioResult};
use serde_json::{json, Value};

pub const CHINESE_RATIO_THRESHOLD: f64 = 0.30;
pub const ENGLISH_RATIO_THRESHOLD: f64 = 0.55;
pub const MIN_CHARS_FOR_DETECTION: usize = 8;

/// Python `str.isspace()` / regex `\s` character predicate.
#[inline]
pub fn is_py_whitespace(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\u{001c}'..='\u{001f}')
}

/// Python-exact `str.strip()`.
#[inline]
pub fn py_strip(s: &str) -> &str {
    s.trim_matches(is_py_whitespace)
}

/// Python-exact `str.rstrip()`.
#[inline]
pub fn py_rstrip(s: &str) -> &str {
    s.trim_end_matches(is_py_whitespace)
}

/// Python-exact `repr(s)` for single-line/diagnostic strings (`!r`).
pub fn py_str_repr(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\'' if quote == '\'' => out.push_str("\\'"),
            '"' if quote == '"' => out.push_str("\\\""),
            c if c < '\x20' || c == '\x7f' => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Format a Python-style list of strings for log parity (e.g. `['0', '[NT_1]']`).
pub fn py_list_str_repr(items: &[String]) -> String {
    let mut out = String::from("[");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push_str(&py_str_repr(item));
    }
    out.push(']');
    out
}

/// Unified CJK ideographs + Extension A (`[\u4e00-\u9fff\u3400-\u4dbf]`).
#[inline]
pub fn is_cjk(ch: char) -> bool {
    matches!(ch, '\u{4e00}'..='\u{9fff}' | '\u{3400}'..='\u{4dbf}')
}

/// ASCII letters and common Latin-1/Extended-A letters (`[A-Za-z\u00c0-\u024f]`).
#[inline]
pub fn is_latin(ch: char) -> bool {
    matches!(ch, 'A'..='Z' | 'a'..='z' | '\u{00c0}'..='\u{024f}')
}

/// Fraction of non-whitespace Unicode scalars that are CJK.
pub fn cjk_ratio(text: &str) -> f64 {
    if text.is_empty() {
        return 0.0;
    }
    let mut total: usize = 0;
    let mut cjk: usize = 0;
    for ch in text.chars() {
        if !is_py_whitespace(ch) {
            total += 1;
            if is_cjk(ch) {
                cjk += 1;
            }
        }
    }
    if total < MIN_CHARS_FOR_DETECTION || cjk == 0 {
        return 0.0;
    }
    cjk as f64 / total as f64
}

/// Fraction of non-whitespace Unicode scalars that are Latin.
pub fn latin_ratio(text: &str) -> f64 {
    if text.is_empty() {
        return 0.0;
    }
    let mut total: usize = 0;
    let mut latin: usize = 0;
    for ch in text.chars() {
        if !is_py_whitespace(ch) {
            total += 1;
            if is_latin(ch) {
                latin += 1;
            }
        }
    }
    if total < MIN_CHARS_FOR_DETECTION || latin == 0 {
        return 0.0;
    }
    latin as f64 / total as f64
}

pub fn is_predominantly_chinese(text: &str) -> bool {
    cjk_ratio(text) >= CHINESE_RATIO_THRESHOLD
}

pub fn is_predominantly_english(text: &str) -> bool {
    latin_ratio(text) >= ENGLISH_RATIO_THRESHOLD
}

/// Tagged Python key preserving `int` vs `str` identity across JSON IPC.
///
/// Wire encoding: `["i", 42]` for `int`, `["s", "foo"]` for `str`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TaggedKey {
    Int(i64),
    Str(String),
}

impl TaggedKey {
    pub fn from_value(v: &Value) -> StudioResult<Self> {
        if let Some(arr) = v.as_array() {
            if arr.len() == 2 {
                if let Some(tag) = arr[0].as_str() {
                    return match tag {
                        "i" => arr[1]
                            .as_i64()
                            .map(Self::Int)
                            .ok_or_else(|| StudioError::value_error("invalid int tagged key")),
                        "s" => arr[1]
                            .as_str()
                            .map(|s| Self::Str(s.to_string()))
                            .ok_or_else(|| StudioError::value_error("invalid str tagged key")),
                        _ => Err(StudioError::value_error(format!("unknown key tag: {tag}"))),
                    };
                }
            }
        }
        if let Some(i) = v.as_i64() {
            return Ok(Self::Int(i));
        }
        if let Some(s) = v.as_str() {
            return Ok(Self::Str(s.to_string()));
        }
        Err(StudioError::value_error("invalid tagged key"))
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Int(i) => json!(["i", i]),
            Self::Str(s) => json!(["s", s]),
        }
    }

    pub fn as_display_string(&self) -> String {
        match self {
            Self::Int(i) => i.to_string(),
            Self::Str(s) => s.clone(),
        }
    }
}

/// Convert a JSON value to a Python-compatible string representation.
pub fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ratios_basic() {
        assert_eq!(cjk_ratio(""), 0.0);
        assert_eq!(cjk_ratio("你好世界"), 0.0); // < 8 chars
        assert!(is_predominantly_chinese(
            "这是一段完全由中文组成的测试句子。"
        ));
        assert!(!is_predominantly_chinese(
            "This is a completely English test sentence."
        ));
        assert!(is_predominantly_english(
            "This is a completely English test sentence."
        ));
        assert!(!is_predominantly_english(
            "这是一段完全由中文组成的测试句子。"
        ));
    }

    #[test]
    fn test_py_str_repr_and_list() {
        assert_eq!(py_str_repr("hello"), "'hello'");
        assert_eq!(py_str_repr("it's"), "\"it's\"");
        assert_eq!(py_str_repr("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(py_str_repr("a\nb"), "'a\\nb'");
        assert_eq!(
            py_list_str_repr(&["0".to_string(), "[NT_1]".to_string()]),
            "['0', '[NT_1]']"
        );
    }

    #[test]
    fn test_tagged_key_distinct_int_vs_str() {
        let ki = TaggedKey::from_value(&json!(["i", 1])).unwrap();
        let ks = TaggedKey::from_value(&json!(["s", "1"])).unwrap();
        assert_ne!(ki, ks);
        assert_eq!(ki.to_value(), json!(["i", 1]));
        assert_eq!(ks.to_value(), json!(["s", "1"]));
    }
}
