//! Pure-Rust skills domain module (`lib/skills/**`).

pub mod automation_artifacts;
pub mod automation_cli;
pub mod automation_records;
pub mod installer;
pub mod zip_safe;

use regex::Regex;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::LazyLock;
use uuid::Uuid;

// ── Shared pure helpers ─────────────────────────────────────────────────────

static FM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\A---\s*\n(.*?)\n---\s*\n").expect("valid FM_RE"));
static NON_ID_CHARS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\w\s-]").expect("valid NON_ID_CHARS_RE"));
static WS_RUN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("valid WS_RUN_RE"));

const COMMA_LIST_KEYS: &[&str] = &["tags", "keywords"];
const MEMORY_GENERATED_ID_MAX_BYTES: usize = 192;

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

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
                out.push(quote);
            }
            c if (c as u32) < 0x20 || c == '\x7f' => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn py_repr_str_list(items: &[String]) -> String {
    let inner = items
        .iter()
        .map(|s| py_repr_str(s))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}

fn sort_value_keys(val: &Value) -> Value {
    match val {
        Value::Array(items) => Value::Array(items.iter().map(sort_value_keys).collect()),
        Value::Object(map) => {
            let sorted: BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, sort_value_keys(v))).collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Exact equivalent of Python `json.dumps(v, ensure_ascii=False, sort_keys=True, separators=(',', ':'))`.
pub fn to_sorted_compact_json(val: &Value) -> String {
    let sorted = sort_value_keys(val);
    serde_json::to_string(&sorted).unwrap_or_else(|_| "null".into())
}

/// Exact equivalent of Python `json.dumps(v, ensure_ascii=False, sort_keys=True)` (default `", "` / `": "` separators).
pub fn to_sorted_python_json(val: &Value) -> String {
    fn write_val(v: &Value, out: &mut String) {
        match v {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => out.push_str(&n.to_string()),
            Value::String(s) => {
                out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()));
            }
            Value::Array(arr) => {
                out.push('[');
                for (i, item) in arr.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_val(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                let sorted: BTreeMap<&String, &Value> = map.iter().collect();
                out.push('{');
                for (i, (k, val)) in sorted.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
                    out.push_str(": ");
                    write_val(val, out);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    write_val(val, &mut out);
    out
}

/// Exact equivalent of Python `json.dumps(v, ensure_ascii=True)`.
pub fn to_python_ascii_json(val: &Value) -> String {
    fn write_escaped_ascii(s: &str, out: &mut String) {
        out.push('"');
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{0008}' => out.push_str("\\b"),
                '\u{000C}' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c if (c as u32) < 0x80 => out.push(c),
                c => {
                    let mut buf = [0u16; 2];
                    for unit in c.encode_utf16(&mut buf) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
            }
        }
        out.push('"');
    }
    fn write_val(v: &Value, out: &mut String) {
        match v {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => out.push_str(&n.to_string()),
            Value::String(s) => write_escaped_ascii(s, out),
            Value::Array(arr) => {
                out.push('[');
                for (i, item) in arr.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_val(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                out.push('{');
                for (i, (k, val)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_escaped_ascii(k, out);
                    out.push_str(": ");
                    write_val(val, out);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    write_val(val, &mut out);
    out
}

fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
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

fn yaml_to_json(val: serde_yaml::Value) -> Value {
    match val {
        serde_yaml::Value::Null => Value::Null,
        serde_yaml::Value::Bool(b) => Value::Bool(b),
        serde_yaml::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Number(i.into())
            } else if let Some(u) = n.as_u64() {
                Value::Number(u.into())
            } else if let Some(f) = n.as_f64() {
                serde_json::Number::from_f64(f)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        }
        serde_yaml::Value::String(s) => Value::String(s),
        serde_yaml::Value::Sequence(seq) => {
            Value::Array(seq.into_iter().map(yaml_to_json).collect())
        }
        serde_yaml::Value::Mapping(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                let key = match k {
                    serde_yaml::Value::String(s) => s,
                    serde_yaml::Value::Bool(b) => (if b { "True" } else { "False" }).to_string(),
                    serde_yaml::Value::Number(n) => n.to_string(),
                    serde_yaml::Value::Null => "None".to_string(),
                    other => format!("{other:?}"),
                };
                out.insert(key, yaml_to_json(v));
            }
            Value::Object(out)
        }
        serde_yaml::Value::Tagged(tagged) => yaml_to_json(tagged.value),
    }
}

/// Exact port of `packages/tofu-memory/src/frontmatter.rs::parse_frontmatter`.
pub fn parse_frontmatter(text: &str) -> (Map<String, Value>, String) {
    let Some(cap) = FM_RE.captures(text) else {
        return (Map::new(), text.to_string());
    };
    let full = cap.get(0).expect("group 0");
    let fm_text = cap.get(1).expect("group 1").as_str();
    let body = text[full.end()..].to_string();
    let mut meta = Map::new();

    let raw_lines: Vec<&str> = fm_text.split('\n').collect();
    let mut i = 0;
    while i < raw_lines.len() {
        let raw = raw_lines[i];
        let stripped = raw.trim();
        if stripped.is_empty() || stripped.starts_with('#') || !raw.contains(':') {
            i += 1;
            continue;
        }
        let leading = raw.len() - raw.trim_start_matches(' ').len();
        if leading > 0 {
            i += 1;
            continue;
        }
        let Some((key_raw, val_raw)) = raw.split_once(':') else {
            i += 1;
            continue;
        };
        let key = key_raw.trim().to_string();
        let val = val_raw.trim();

        if val == ">" || val == "|" {
            let mut buf: Vec<&str> = Vec::new();
            let mut j = i + 1;
            while j < raw_lines.len() {
                let nxt = raw_lines[j];
                if nxt.trim().is_empty() {
                    j += 1;
                    continue;
                }
                if !nxt.starts_with(' ') && !nxt.starts_with('\t') {
                    break;
                }
                buf.push(nxt.trim());
                j += 1;
            }
            let joined = if val == ">" {
                buf.join(" ")
            } else {
                buf.join("\n")
            };
            meta.insert(key, Value::String(joined));
            i = j;
            continue;
        }

        if val.is_empty() {
            let mut buf: Vec<&str> = Vec::new();
            let mut j = i + 1;
            while j < raw_lines.len() {
                let nxt = raw_lines[j];
                if !nxt.trim().is_empty() && !nxt.starts_with(' ') && !nxt.starts_with('\t') {
                    break;
                }
                if !nxt.trim().is_empty() {
                    buf.push(nxt);
                }
                j += 1;
            }
            if !buf.is_empty() {
                let block = buf.join("\n");
                let parsed = match serde_yaml::from_str::<serde_yaml::Value>(&block) {
                    Ok(v) => yaml_to_json(v),
                    Err(_) => Value::String(String::new()),
                };
                meta.insert(key, parsed);
                i = j;
                continue;
            }
        }

        if val.starts_with('{') {
            let mut buf: Vec<&str> = vec![val];
            let mut depth: i64 = val.matches('{').count() as i64 - val.matches('}').count() as i64;
            let mut j = i + 1;
            while depth > 0 && j < raw_lines.len() {
                let nxt = raw_lines[j];
                buf.push(nxt.trim());
                depth += nxt.matches('{').count() as i64 - nxt.matches('}').count() as i64;
                j += 1;
            }
            let joined = buf.join(" ");
            match serde_json::from_str::<Value>(&joined) {
                Ok(parsed) => {
                    meta.insert(key, parsed);
                }
                Err(_) => {
                    meta.insert(key, Value::String(joined));
                }
            }
            i = j;
            continue;
        }

        let lower = val.to_lowercase();
        let value = if lower == "true" || lower == "yes" {
            Value::Bool(true)
        } else if lower == "false" || lower == "no" {
            Value::Bool(false)
        } else if val.starts_with('[') && val.ends_with(']') {
            let inner = &val[1..val.len() - 1];
            let list: Vec<Value> = inner
                .split(',')
                .filter_map(|v| {
                    let trimmed = v.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(Value::String(
                            trimmed.trim_matches(|c| c == '"' || c == '\'').to_string(),
                        ))
                    }
                })
                .collect();
            Value::Array(list)
        } else if COMMA_LIST_KEYS.contains(&key.as_str()) && val.contains(',') {
            let list: Vec<Value> = val
                .split(',')
                .filter_map(|v| {
                    let trimmed = v.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(Value::String(
                            trimmed.trim_matches(|c| c == '"' || c == '\'').to_string(),
                        ))
                    }
                })
                .collect();
            Value::Array(list)
        } else if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            Value::String(val[1..val.len() - 1].to_string())
        } else {
            Value::String(val.to_string())
        };
        meta.insert(key, value);
        i += 1;
    }

    (meta, body)
}

#[cfg(test)]
mod tests {
    use super::*;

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
