//! Pure-Rust skills domain module (`lib/skills/**`).

pub mod automation_artifacts;
pub mod automation_cli;
pub mod automation_records;
pub mod installer;
pub mod zip_safe;

use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;
use uuid::Uuid;

// ── Shared pure helpers ─────────────────────────────────────────────────────

static NON_ID_CHARS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\w\s-]").expect("valid NON_ID_CHARS_RE"));
static WS_RUN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("valid WS_RUN_RE"));

const MEMORY_GENERATED_ID_MAX_BYTES: usize = 192;

pub use tofu_bytes_util::constant_time_eq;
pub use tofu_memory::frontmatter::parse_frontmatter;

pub fn json_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub fn py_val_to_str_or_empty(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub fn py_repr_str(s: &str) -> String {
    tofu_contracts::py_compat::py_str_repr(s)
}

pub fn py_repr_str_list(items: &[String]) -> String {
    let inner = items
        .iter()
        .map(|s| py_repr_str(s))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}

/// Exact equivalent of Python `json.dumps(v, ensure_ascii=False, sort_keys=True, separators=(',', ':'))`.
pub fn to_sorted_compact_json(val: &Value) -> String {
    tofu_contracts::py_compat::py_json_dumps(val, true, false, true)
}

/// Exact equivalent of Python `json.dumps(v, ensure_ascii=False, sort_keys=True)` (default `", "` / `": "` separators).
pub fn to_sorted_python_json(val: &Value) -> String {
    tofu_contracts::py_compat::py_json_dumps(val, true, false, false)
}

/// Exact equivalent of Python `json.dumps(v, ensure_ascii=True)`.
pub fn to_python_ascii_json(val: &Value) -> String {
    tofu_contracts::py_compat::py_json_dumps(val, false, true, false)
}

fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    tofu_bytes_util::truncate_utf8_prefix_str(value, max_bytes)
}

pub fn make_memory_id(name: &str) -> String {
    let lowered = name.to_lowercase();
    let stripped = NON_ID_CHARS_RE.replace_all(&lowered, "");
    let underscored = WS_RUN_RE.replace_all(&stripped, "_");
    let trimmed = underscored.trim_matches('_');
    let bounded = truncate_utf8(trimmed, MEMORY_GENERATED_ID_MAX_BYTES);
    let safe = bounded.trim_end_matches(['_', '-']);
    if safe.is_empty() {
        Uuid::new_v4().simple().to_string()[..8].to_string()
    } else {
        safe.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_metadata_keeps_yaml_paragraphs_and_final_line_breaks() {
        let skill = "---\nmetadata:\n  notes: |+\n    one\n\n    two\n\n---\n\n# Skill\n";
        for text in [skill.to_owned(), skill.replace('\n', "\r\n")] {
            let (meta, body) = parse_frontmatter(&text);
            assert_eq!(meta["metadata"]["notes"], "one\n\ntwo\n\n");
            assert_eq!(body, text[text.find('#').unwrap()..]);
        }
    }

    #[test]
    fn test_make_memory_id_and_py_repr() {
        assert_eq!(make_memory_id("Zip Skill"), "zip_skill");
        assert_eq!(make_memory_id("Test ClawHub Skill"), "test_clawhub_skill");
        assert_eq!(make_memory_id("sample-skill"), "sample-skill");
        assert_eq!(py_repr_str("MYPKG"), "'MYPKG'");
        assert_eq!(py_repr_str("it's"), "\"it's\"");
        assert_eq!(
            py_repr_str_list(&["android".into(), "frida".into()]),
            "['android', 'frida']"
        );
    }
}
