//! Sentence-completeness helpers for the translation engine
//! (`lib/translate/engine/_split.py`).

use crate::error::StudioResult;
use crate::translate::text_ratios::py_rstrip;
use serde_json::{json, Value};

pub const SENTENCE_END_CHARS: &[char] = &[
    '。', '．', '.', '！', '!', '？', '?', '…', '～', '~', '：', ':', '；', ';', '、', ',', '，',
    ')', '）', ']', '】', '》', '」', '』', '”', '"', '\'', '`', '’', '*', '_', '>', '⟧',
];

pub fn ends_in_open_link(text: &str) -> bool {
    let t = py_rstrip(text);
    match t.rfind('[') {
        Some(opener) => !t[opener..].contains(']'),
        None => false,
    }
}

pub fn ends_midsentence(text: &str) -> bool {
    let t = py_rstrip(text);
    match t.chars().last() {
        None => false,
        Some(ch) => !SENTENCE_END_CHARS.contains(&ch),
    }
}

pub fn op_ends_in_open_link(payload: &Value) -> StudioResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    Ok(json!(ends_in_open_link(text)))
}

pub fn op_ends_midsentence(payload: &Value) -> StudioResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    Ok(json!(ends_midsentence(text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ends_midsentence_and_open_link() {
        assert!(ends_midsentence("请确认你的边界：ar"));
        assert!(!ends_midsentence("我负责场景端的耦合。"));
        assert!(!ends_midsentence("说明已完成。 ⟦NT_0⟧"));
        assert!(!ends_midsentence("   "));
        assert!(ends_in_open_link("…页面。\n\n["));
        assert!(!ends_in_open_link("见 [桌面预览]("));
        assert!(!ends_in_open_link(""));
    }
}
