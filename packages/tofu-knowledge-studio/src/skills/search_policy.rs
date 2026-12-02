//! Pure bounded query recovery shared by online discovery.

use crate::error::StudioResult;
use crate::skills::py_val_to_str_or_empty;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;

static WORDS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[a-z0-9]+|[\u{3400}-\u{9fff}]+").expect("valid WORDS_RE"));

pub fn words(value: &str) -> Vec<String> {
    let normalized: String = value.nfkc().collect::<String>().to_lowercase();
    WORDS_RE
        .find_iter(&normalized)
        .map(|m| m.as_str().to_string())
        .collect()
}

pub fn fallback_queries(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut tokens = Vec::new();
    for token in words(query) {
        if token.chars().count() >= 3 && seen.insert(token.clone()) {
            tokens.push(token);
        }
    }
    if tokens.len() < 4 {
        return Vec::new();
    }
    vec![tokens[0].clone(), tokens[tokens.len() / 2].clone()]
}

fn candidate_field_text(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| candidate_field_text(Some(v)))
            .collect::<Vec<_>>()
            .join(" "),
        Some(other) => py_val_to_str_or_empty(other),
    }
}

pub fn prefix_only_match(query: &str, candidate: &Value) -> bool {
    let tokens = words(query);
    if tokens.len() != 1 {
        return false;
    }
    let term = &tokens[0];
    let fields = ["catalog_id", "name", "description", "tags"]
        .iter()
        .map(|k| candidate_field_text(candidate.get(*k)))
        .collect::<Vec<_>>()
        .join(" ");
    let candidate_words = words(&fields);
    !candidate_words.iter().any(|w| w == term)
        && candidate_words
            .iter()
            .any(|w| w.starts_with(term.as_str()) && w != term)
}

pub fn op_words(payload: &Value) -> StudioResult<Value> {
    let val = payload
        .get("value")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    Ok(json!(words(&val)))
}

pub fn op_fallback_queries(payload: &Value) -> StudioResult<Value> {
    let query = payload
        .get("query")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    Ok(json!(fallback_queries(&query)))
}

pub fn op_prefix_only_match(payload: &Value) -> StudioResult<Value> {
    let query = payload
        .get("query")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let candidate = payload.get("candidate").unwrap_or(&Value::Null);
    Ok(Value::Bool(prefix_only_match(&query, candidate)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_words_and_fallback() {
        assert_eq!(
            words("Frida-Tools 123 翻译"),
            vec!["frida", "tools", "123", "翻译"]
        );
        assert_eq!(fallback_queries("frida tools"), Vec::<String>::new());
        assert_eq!(
            fallback_queries("Android reverse engineering Frida jadx dynamic instrumentation"),
            vec!["android", "frida"]
        );
    }

    #[test]
    fn test_prefix_only_match() {
        let friday = json!({"catalog_id": "clawhub.alice.friday", "name": "Friday", "description": "Calendar"});
        let frida = json!({"catalog_id": "clawhub.alice.frida-tools", "name": "Frida tools"});
        assert!(prefix_only_match("frida", &friday));
        assert!(!prefix_only_match("frida", &frida));
        assert!(!prefix_only_match("frida android", &friday));
    }
}
