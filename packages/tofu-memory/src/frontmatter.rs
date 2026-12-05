//! YAML-like frontmatter parsing, serialization, and package metadata extraction.
//!
//! Pure-Rust owner replacing `lib/memory/storage/_frontmatter.py` and the
//! `agents/openai.yaml` sidecar policy parser.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

static FM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\A---\s*\n(.*?)\n---\s*\n").expect("valid FM_RE"));

const COMMA_LIST_KEYS: &[&str] = &["tags", "keywords"];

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

/// Parse YAML-like frontmatter from markdown text, returning `(meta, body)`.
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

        // Case A: folded/literal scalar (`key: >` or `key: |`)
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

        // Case A2: nested YAML block (`key:` + indented lines)
        if val.is_empty() {
            let mut has_content = false;
            let mut j = i + 1;
            while j < raw_lines.len() {
                let nxt = raw_lines[j];
                let nonblank = !nxt.trim().is_empty();
                if nonblank && !nxt.starts_with(' ') && !nxt.starts_with('\t') {
                    break;
                }
                has_content |= nonblank;
                j += 1;
            }
            if has_content {
                let mut block = raw_lines[i + 1..j].join("\n");
                // The following key or frontmatter delimiter ends the last line.
                block.push('\n');
                let parsed = match serde_yaml::from_str::<serde_yaml::Value>(&block) {
                    Ok(v) => yaml_to_json(v),
                    Err(_) => Value::String(String::new()),
                };
                meta.insert(key, parsed);
                i = j;
                continue;
            }
        }

        // Case B: JSON object (single- or multi-line)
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

        // Case C: scalar / list / boolean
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

pub fn value_to_py_str(val: &Value) -> String {
    match val {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub fn coerce_str_list(val: Option<&Value>) -> Vec<String> {
    match val {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) if s.is_empty() => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .filter(|x| match x {
                Value::Null => false,
                Value::Bool(false) => false,
                Value::String(s) => !s.is_empty(),
                Value::Array(a) => !a.is_empty(),
                Value::Object(m) => !m.is_empty(),
                Value::Number(n) => n.as_f64() != Some(0.0),
                _ => true,
            })
            .map(value_to_py_str)
            .collect(),
        Some(other) => vec![value_to_py_str(other)],
    }
}

pub fn extract_package_metadata(meta: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("requires_bins".into(), Value::Array(Vec::new()));
    out.insert("requires_env".into(), Value::Array(Vec::new()));
    out.insert("requires_any_bins".into(), Value::Array(Vec::new()));
    out.insert("requires_tools".into(), Value::Array(Vec::new()));
    out.insert("requires_os".into(), Value::Array(Vec::new()));
    out.insert("homepage".into(), Value::String(String::new()));
    out.insert("always".into(), Value::Bool(false));
    out.insert("primary_env".into(), Value::String(String::new()));
    out.insert("install_specs".into(), Value::Array(Vec::new()));

    let Some(Value::Object(md)) = meta.get("metadata") else {
        return out;
    };
    let block = match md.get("openclaw") {
        Some(Value::Object(m)) if !m.is_empty() => Some(m),
        _ => match md.get("clawdbot") {
            Some(Value::Object(m)) => Some(m),
            _ => None,
        },
    };
    let Some(block) = block else {
        return out;
    };

    if let Some(Value::Object(requires)) = block.get("requires") {
        let to_arr = |v: Vec<String>| Value::Array(v.into_iter().map(Value::String).collect());
        out.insert(
            "requires_bins".into(),
            to_arr(coerce_str_list(requires.get("bins"))),
        );
        out.insert(
            "requires_any_bins".into(),
            to_arr(coerce_str_list(requires.get("anyBins"))),
        );
        out.insert(
            "requires_env".into(),
            to_arr(coerce_str_list(requires.get("env"))),
        );
        out.insert(
            "requires_tools".into(),
            to_arr(coerce_str_list(requires.get("tools"))),
        );
    }
    let to_arr = |v: Vec<String>| Value::Array(v.into_iter().map(Value::String).collect());
    out.insert(
        "requires_os".into(),
        to_arr(coerce_str_list(block.get("os"))),
    );

    let homepage = block
        .get("homepage")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .or_else(|| {
            meta.get("homepage")
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        })
        .map(value_to_py_str)
        .unwrap_or_default();
    out.insert("homepage".into(), Value::String(homepage));

    let always = match block.get("always") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        _ => false,
    };
    out.insert("always".into(), Value::Bool(always));

    let primary_env = block
        .get("primaryEnv")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .map(value_to_py_str)
        .unwrap_or_default();
    out.insert("primary_env".into(), Value::String(primary_env));

    if let Some(Value::Array(install)) = block.get("install") {
        out.insert("install_specs".into(), Value::Array(install.clone()));
    }
    out
}

/// Format JSON matching Python's `json.dumps(val, ensure_ascii=False)` (with `, ` and `: `).
pub fn py_json_dumps(value: &Value, sort_keys: bool, compact: bool) -> String {
    let mut out = String::new();
    write_py_json(value, sort_keys, compact, &mut out);
    out
}

fn write_py_json(value: &Value, sort_keys: bool, compact: bool, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).expect("string serialization"));
        }
        Value::Array(items) => {
            out.push('[');
            let sep = if compact { "," } else { ", " };
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push_str(sep);
                }
                write_py_json(item, sort_keys, compact, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let item_sep = if compact { "," } else { ", " };
            let kv_sep = if compact { ":" } else { ": " };
            let mut keys: Vec<&String> = map.keys().collect();
            if sort_keys {
                keys.sort_unstable();
            }
            for (idx, key) in keys.into_iter().enumerate() {
                if idx > 0 {
                    out.push_str(item_sep);
                }
                out.push_str(&serde_json::to_string(key).expect("key serialization"));
                out.push_str(kv_sep);
                write_py_json(&map[key], sort_keys, compact, out);
            }
            out.push('}');
        }
    }
}

/// One-line JSON object whose inner values escape `{` and `}` as `\u007b`/`\u007d`.
pub fn json_object_line(value: &Map<String, Value>) -> String {
    let mut parts = Vec::with_capacity(value.len());
    for (key, item) in value {
        let key_json = serde_json::to_string(key).expect("key json");
        let item_json = py_json_dumps(item, false, false)
            .replace('{', "\\u007b")
            .replace('}', "\\u007d");
        parts.push(format!("{key_json}: {item_json}"));
    }
    format!("{{{}}}", parts.join(", "))
}

/// Build YAML-like frontmatter string from an ordered metadata map.
pub fn build_frontmatter(meta: &Map<String, Value>) -> String {
    let mut lines = Vec::with_capacity(meta.len() + 2);
    lines.push("---".to_string());
    for (key, val) in meta {
        match val {
            Value::Bool(b) => {
                lines.push(format!("{key}: {}", if *b { "true" } else { "false" }));
            }
            Value::Object(obj) => {
                lines.push(format!("{key}: {}", json_object_line(obj)));
            }
            Value::Array(arr) => {
                let inner: Vec<String> = arr.iter().map(value_to_py_str).collect();
                lines.push(format!("{key}: [{}]", inner.join(", ")));
            }
            other => {
                lines.push(format!("{key}: {}", value_to_py_str(other)));
            }
        }
    }
    lines.push("---".to_string());
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Parse Codex `agents/openai.yaml` sidecar `policy.allow_implicit_invocation`.
pub fn parse_openai_yaml_policy(text: &str) -> Option<bool> {
    let parsed: serde_yaml::Value = serde_yaml::from_str(text).ok()?;
    let policy = parsed.as_mapping()?.get("policy")?.as_mapping()?;
    policy.get("allow_implicit_invocation")?.as_bool()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_bare_comma_tags_and_json_and_folded() {
        let text = "---\nname: Test\ndescription: >\n  line one\n  line two\ntags: a, b, c\nenabled: true\nprovenance: {\"source_class\": \"agent_report\", \"note\": \"a \\u007bb\\u007d\"}\n---\n\nhello\n";
        let (meta, body) = parse_frontmatter(text);
        assert_eq!(meta["name"], json!("Test"));
        assert_eq!(meta["description"], json!("line one line two"));
        assert_eq!(meta["tags"], json!(["a", "b", "c"]));
        assert_eq!(meta["enabled"], json!(true));
        assert_eq!(meta["provenance"]["note"], json!("a {b}"));
        assert_eq!(body, "hello\n");
    }

    #[test]
    fn parses_nested_yaml_metadata() {
        let text = "---\nname: pkg\nmetadata:\n  openclaw:\n    requires:\n      env: [API_KEY]\n      bins: [git]\n    always: true\n---\nbody\n";
        let (meta, _) = parse_frontmatter(text);
        let pkg = extract_package_metadata(&meta);
        assert_eq!(pkg["requires_env"], json!(["API_KEY"]));
        assert_eq!(pkg["requires_bins"], json!(["git"]));
        assert_eq!(pkg["always"], json!(true));
    }

    #[test]
    fn nested_yaml_metadata_preserves_literal_paragraph_and_trailing_breaks() {
        let text = concat!(
            "---\n",
            "name: pkg\n",
            "metadata:\n",
            "  description: |\n",
            "    first paragraph\n",
            "\n",
            "    second paragraph\n",
            "  notes: |+\n",
            "    final line\n",
            "\n",
            "---\n",
            "body\n",
        );
        for document in [text.to_owned(), text.replace('\n', "\r\n")] {
            let (meta, _) = parse_frontmatter(&document);
            assert_eq!(
                meta["metadata"]["description"],
                json!("first paragraph\n\nsecond paragraph\n")
            );
            assert_eq!(meta["metadata"]["notes"], json!("final line\n\n"));
        }
    }

    #[test]
    fn builds_frontmatter_escaping_inner_braces() {
        let mut meta = Map::new();
        meta.insert("name".into(), json!("demo"));
        meta.insert("enabled".into(), json!(true));
        meta.insert("tags".into(), json!(["x", "y"]));
        meta.insert("provenance".into(), json!({"evidence": "x {y}"}));
        let built = build_frontmatter(&meta);
        assert!(built.contains(r"\u007by\u007d"));
        let (reparsed, _) = parse_frontmatter(&format!("{built}\nbody\n"));
        assert_eq!(reparsed["provenance"]["evidence"], json!("x {y}"));
    }
}
