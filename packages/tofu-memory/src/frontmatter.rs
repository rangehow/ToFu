//! YAML-like frontmatter parsing, serialization, and package metadata extraction.
//!
//! Pure-Rust owner replacing `packages/tofu-memory/src` and the
//! `agents/openai.yaml` sidecar policy parser.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

// Include the newline before the fence so YAML can apply its chomping rules.
// Accepts optional CRLF line endings and closing `---` at EOF without a trailing newline.
static FM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)\A---\s*\r?\n(.*?\r?\n)---\s*(?:\r?\n|\z)").expect("valid FM_RE")
});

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

/// Parse a package document without copying its Markdown body.
pub fn parse_frontmatter_ref(text: &str) -> (Map<String, Value>, &str) {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let Some(cap) = FM_RE.captures(text) else {
        return (Map::new(), text);
    };
    let (matched, [header]) = cap.extract();
    let (meta, _) = parse_fields(header);
    (meta, &text[matched.len()..])
}

pub fn parse_frontmatter(text: &str) -> (Map<String, Value>, String) {
    let (meta, body) = parse_frontmatter_ref(text);
    (meta, body.to_owned())
}

/// Parse a delimited header including its final line break. The nested flag
/// protects fields outside the flat memory editor's schema during updates.
pub fn parse_fields(mut header: &str) -> (Map<String, Value>, bool) {
    let mut meta = Map::new();
    let mut nested = false;
    while let Some(raw) = take_line(&mut header) {
        if raw.starts_with(' ') || raw.trim_start().starts_with('#') {
            continue;
        }
        let Some((key, val)) = raw.split_once(':') else {
            continue;
        };
        let (key, val) = (key.trim(), val.trim());
        let value = match val {
            ">" | "|" => {
                let lines = take_indented(&mut header)
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .collect::<Vec<_>>();
                Value::String(lines.join(if val == ">" { " " } else { "\n" }))
            }
            "" => {
                let block = take_indented(&mut header);
                if block.trim().is_empty() {
                    Value::String(String::new())
                } else {
                    nested = true;
                    serde_yaml::from_str(block)
                        .map(yaml_to_json)
                        .unwrap_or_else(|_| Value::String(String::new()))
                }
            }
            _ if val.starts_with('{') => parse_object(val, &mut header),
            _ if val.eq_ignore_ascii_case("true") || val.eq_ignore_ascii_case("yes") => {
                Value::Bool(true)
            }
            _ if val.eq_ignore_ascii_case("false") || val.eq_ignore_ascii_case("no") => {
                Value::Bool(false)
            }
            _ if val.starts_with('[') && val.ends_with(']') => comma_list(&val[1..val.len() - 1]),
            _ if COMMA_LIST_KEYS.contains(&key) && val.contains(',') => comma_list(val),
            _ if val.len() >= 2
                && ((val.starts_with('"') && val.ends_with('"'))
                    || (val.starts_with('\'') && val.ends_with('\''))) =>
            {
                Value::String(val[1..val.len() - 1].to_owned())
            }
            _ => Value::String(val.to_owned()),
        };
        meta.insert(key.to_owned(), value);
    }
    (meta, nested)
}

fn take_line<'a>(input: &mut &'a str) -> Option<&'a str> {
    let line = input.split_inclusive('\n').next()?;
    *input = &input[line.len()..];
    Some(line)
}

fn take_indented<'a>(input: &mut &'a str) -> &'a str {
    let len = input
        .split_inclusive('\n')
        .take_while(|line| line.starts_with([' ', '\t']) || line.trim().is_empty())
        .map(str::len)
        .sum();
    let (block, rest) = input.split_at(len);
    *input = rest;
    block
}

fn comma_list(input: &str) -> Value {
    Value::Array(
        input
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(|item| Value::String(item.trim_matches(['"', '\'']).to_owned()))
            .collect(),
    )
}

/// Only structural braces extend an object onto the next line. JSON strings
/// cannot span physical lines, so quoting state is local to each line.
fn brace_delta(line: &str) -> isize {
    let mut bytes = line.bytes();
    let mut quoted = false;
    let mut depth = 0;
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' if quoted => {
                bytes.next();
            }
            b'"' => quoted = !quoted,
            b'{' if !quoted => depth += 1,
            b'}' if !quoted => depth -= 1,
            _ => {}
        }
    }
    depth
}

fn parse_object(first: &str, header: &mut &str) -> Value {
    let mut object = std::borrow::Cow::Borrowed(first);
    let mut depth = brace_delta(first);
    while depth > 0 {
        let Some(line) = take_line(header) else { break };
        depth += brace_delta(line);
        object.to_mut().push(' ');
        object.to_mut().push_str(line.trim());
    }
    serde_json::from_str(&object).unwrap_or_else(|_| Value::String(object.into_owned()))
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
    tofu_contracts::py_compat::py_json_dumps(value, sort_keys, false, compact)
}

fn escape_braces_in_json_strings(raw_json: &str) -> String {
    let mut out = String::with_capacity(raw_json.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in raw_json.chars() {
        if in_string {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                out.push(ch);
                escaped = true;
            } else if ch == '"' {
                out.push(ch);
                in_string = false;
            } else if ch == '{' {
                out.push_str("\\u007b");
            } else if ch == '}' {
                out.push_str("\\u007d");
            } else {
                out.push(ch);
            }
        } else {
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
        }
    }
    out
}

/// One-line JSON object escaping `{` and `}` ONLY inside string literals so
/// nested JSON objects stay valid JSON while line-oriented parsers stay safe.
pub fn json_object_line(value: &Map<String, Value>) -> String {
    let mut parts = Vec::with_capacity(value.len());
    for (key, item) in value {
        let key_json = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned());
        let item_json = escape_braces_in_json_strings(&py_json_dumps(item, false, false));
        parts.push(format!("{key_json}: {item_json}"));
    }
    format!("{{{}}}", parts.join(", "))
}

fn format_frontmatter_scalar(raw: &str) -> String {
    let needs_quote = raw.contains('\n')
        || raw.contains('\r')
        || raw.starts_with([' ', '\t', '-', '[', '{', '"', '\''])
        || raw.ends_with([' ', '\t'])
        || raw == "---";
    if needs_quote {
        serde_json::to_string(raw).unwrap_or_else(|_| "\"\"".to_owned())
    } else {
        raw.to_owned()
    }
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
                let inner: Vec<String> = arr
                    .iter()
                    .map(|item| {
                        let s = value_to_py_str(item);
                        if s.contains([',', '[', ']', '\n', '\r']) {
                            serde_json::to_string(&s).unwrap_or_else(|_| "\"\"".to_owned())
                        } else {
                            s
                        }
                    })
                    .collect();
                lines.push(format!("{key}: [{}]", inner.join(", ")));
            }
            other => {
                let rendered = value_to_py_str(other);
                lines.push(format!("{key}: {}", format_frontmatter_scalar(&rendered)));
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
    fn multiline_objects_do_not_consume_keys_after_quoted_braces() {
        let (meta, body) = parse_frontmatter(concat!(
            "---\nprovenance: {\n",
            "  \"note\": \"quoted \\\"} and { {\",\n",
            "  \"inner\": {\"id\": 1}\n",
            "}\ntags: ['a', b, , \"c\"]\n---\nbody"
        ));
        assert_eq!(meta["provenance"]["inner"]["id"], 1);
        assert_eq!(meta["tags"], json!(["a", "b", "c"]));
        assert_eq!(body, "body");
    }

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
