//! Pure-Rust tool-input JSON repair, salvage, parameter alias normalization,
//! and JSON Schema coercion/validation (matching `packages/tofu-mcp-and-tooling`
//! `tool_input_repair`).
//!
//! Runs BEFORE any mutating `tool_effect` entry so malformed provider JSON
//! (markdown code fences, trailing commas, single-quoted strings, Python
//! `True`/`False`/`None`, unquoted object keys, unescaped control newlines,
//! truncated closing braces) is salvaged cleanly, while irreconcilable or
//! schema-violating calls fail fast with an actionable `schema_hint`!

#![forbid(unsafe_code)]

use serde_json::{json, Map, Value};

/// Outcome of repairing and validating one tool call's argument string.
#[derive(Debug, Clone, PartialEq)]
pub struct RepairedToolInput {
    pub args: Value,
    pub repaired: bool,
    pub notes: Vec<String>,
}

/// Typed validation/repair failure before tool entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolInputError {
    pub message: String,
    pub schema_hint: Option<String>,
}

impl ToolInputError {
    pub fn to_model_message(&self, tool_name: &str) -> String {
        match &self.schema_hint {
            Some(hint) if !hint.is_empty() => {
                format!(
                    "Error: invalid arguments for {tool_name}: {}. {hint}",
                    self.message
                )
            }
            _ => format!("Error: invalid arguments for {tool_name}: {}", self.message),
        }
    }
}

/// Strip markdown code fences, leaked XML/special tool-call tokens, and stray
/// prefix/suffix text outside the outermost JSON object.
pub fn strip_leaked_tool_call_syntax(raw: &str) -> String {
    let mut s = raw.trim().to_owned();
    // Remove common special end-of-call tokens emitted by open-weight models.
    for marker in [
        "<|tool_call|>",
        "<|/tool_call|>",
        "<|im_end|>",
        "<|eot_id|>",
        "</tool_call>",
        "</function>",
        "</invoke>",
        "<tool_call>",
    ] {
        if s.contains(marker) {
            s = s.replace(marker, "");
        }
    }
    let trimmed = s.trim();
    // Strip markdown ```json ... ``` or ``` ... ``` fences.
    let unfenced = if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.split_once('\n').map(|(_, body)| body).unwrap_or(rest);
        after_lang
            .trim_end()
            .strip_suffix("```")
            .unwrap_or(after_lang)
            .trim()
    } else {
        trimmed
    };
    // If there is leading prose before `{`, slice starting from the first `{`.
    if !unfenced.starts_with('{') {
        if let Some(start) = unfenced.find('{') {
            return unfenced[start..].trim().to_owned();
        }
    }
    unfenced.to_owned()
}

/// Repair common malformed JSON patterns produced by streaming LLMs:
/// - unescaped literal newlines/tabs inside strings,
/// - single-quoted strings/keys,
/// - unquoted object keys (`{path: "foo"}`),
/// - Python literals (`True`, `False`, `None`),
/// - trailing commas (`{"a": 1,}`),
/// - truncated closing quotes/brackets/braces (`{"path": "a.rs"` -> `{"path": "a.rs"}`).
fn salvage_json_text(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() + 16);
    let mut i = 0;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    while i < chars.len() {
        let ch = chars[i];
        if in_double {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                out.push(ch);
                escaped = true;
            } else if ch == '"' {
                out.push('"');
                in_double = false;
            } else if ch == '\n' {
                out.push_str("\\n");
            } else if ch == '\r' {
                out.push_str("\\r");
            } else if ch == '\t' {
                out.push_str("\\t");
            } else {
                out.push(ch);
            }
            i += 1;
            continue;
        }
        if in_single {
            if escaped {
                if ch == '\'' {
                    out.push('\'');
                } else {
                    out.push('\\');
                    out.push(ch);
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                out.push('"');
                in_single = false;
            } else if ch == '"' {
                out.push_str("\\\"");
            } else if ch == '\n' {
                out.push_str("\\n");
            } else if ch == '\r' {
                out.push_str("\\r");
            } else if ch == '\t' {
                out.push_str("\\t");
            } else {
                out.push(ch);
            }
            i += 1;
            continue;
        }

        if ch == '"' {
            in_double = true;
            out.push('"');
            i += 1;
            continue;
        }
        if ch == '\'' {
            in_single = true;
            out.push('"');
            i += 1;
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '-')
            {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let mut look = i;
            while look < chars.len() && chars[look].is_whitespace() {
                look += 1;
            }
            let is_unquoted_key = look < chars.len() && chars[look] == ':';
            if is_unquoted_key {
                out.push('"');
                out.push_str(&word);
                out.push('"');
            } else {
                match word.as_str() {
                    "True" => out.push_str("true"),
                    "False" => out.push_str("false"),
                    "None" => out.push_str("null"),
                    _ => out.push_str(&word),
                }
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }

    if in_double || in_single {
        if escaped {
            out.push('\\');
        }
        out.push('"');
    }

    // Remove trailing commas before `}` or `]` outside strings.
    let no_trailing = remove_trailing_commas(&out);
    // Balance any truncated `{` / `[` delimiters.
    balance_delimiters(&no_trailing)
}

fn remove_trailing_commas(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut in_str = false;
    let mut escaped = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_str {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_str = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ',' {
            let mut look = i + 1;
            while look < chars.len() && chars[look].is_whitespace() {
                look += 1;
            }
            if look >= chars.len() || matches!(chars[look], '}' | ']') {
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn balance_delimiters(input: &str) -> String {
    let mut stack: Vec<char> = Vec::new();
    let mut in_str = false;
    let mut escaped = false;
    let mut end_idx = input.len();
    for (byte_idx, ch) in input.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => stack.push('}'),
            '[' => stack.push(']'),
            '}' | ']' if stack.last() == Some(&ch) => {
                stack.pop();
                if stack.is_empty() {
                    end_idx = byte_idx + ch.len_utf8();
                    break;
                }
            }
            _ => {}
        }
    }
    let mut result = input[..end_idx].trim_end().to_owned();
    while result.ends_with(',') {
        result.pop();
        result = result.trim_end().to_owned();
    }
    while let Some(closer) = stack.pop() {
        result.push(closer);
    }
    result
}

/// Apply canonical parameter aliases for built-in and domain tools.
pub fn apply_parameter_aliases(
    tool_name: &str,
    obj: &mut Map<String, Value>,
    notes: &mut Vec<String>,
) {
    let alias_if_missing = |obj: &mut Map<String, Value>,
                            canonical: &str,
                            aliases: &[&str],
                            notes: &mut Vec<String>| {
        if obj.contains_key(canonical) {
            return;
        }
        for &alias in aliases {
            if let Some(val) = obj.shift_remove(alias) {
                obj.insert(canonical.to_owned(), val);
                notes.push(format!("alias:{alias}->{canonical}"));
                return;
            }
        }
    };

    match tool_name {
        "read_file" | "read_files" | "write_file" | "edit_file" | "multi_edit" | "delete_file"
        | "pdf_extract" | "pdf_read" | "pdf_to_markdown" | "pptx_read" | "pptx_create"
        | "docx_read" | "docx_create" | "doc_extract" => {
            alias_if_missing(
                obj,
                "path",
                &["file_path", "filepath", "filePath", "filename", "file"],
                notes,
            );
        }
        _ => {}
    }

    if matches!(tool_name, "edit_file" | "multi_edit") {
        alias_if_missing(
            obj,
            "target",
            &["old_str", "old_string", "oldText", "old_text", "search"],
            notes,
        );
        alias_if_missing(
            obj,
            "replacement",
            &["new_str", "new_string", "newText", "new_text", "replace"],
            notes,
        );
    }
    if tool_name == "write_file" {
        alias_if_missing(
            obj,
            "content",
            &["text", "body", "data", "file_content"],
            notes,
        );
    }
    if tool_name == "run_command" {
        alias_if_missing(obj, "command", &["cmd", "shell_command", "script"], notes);
        alias_if_missing(obj, "cwd", &["working_directory", "workdir", "dir"], notes);
    }
    if matches!(tool_name, "glob" | "find_files") {
        alias_if_missing(obj, "pattern", &["glob", "file_pattern", "name"], notes);
        if !obj.contains_key("pattern") && !obj.contains_key("searches") {
            for alias in ["patterns", "queries"] {
                if let Some(raw) = obj.shift_remove(alias) {
                    let json_parsed = raw
                        .as_str()
                        .and_then(|s| serde_json::from_str::<Value>(s.trim()).ok());
                    let candidate = json_parsed.as_ref().unwrap_or(&raw);
                    match candidate {
                        Value::Array(items) => {
                            let mut converted = Vec::with_capacity(items.len());
                            for item in items {
                                match item {
                                    Value::String(p) if !p.trim().is_empty() => {
                                        let mut entry = Map::new();
                                        entry.insert(
                                            "pattern".to_owned(),
                                            Value::String(p.trim().to_owned()),
                                        );
                                        if let Some(path) = obj
                                            .get("path")
                                            .and_then(Value::as_str)
                                            .filter(|s| !s.is_empty())
                                        {
                                            entry.insert(
                                                "path".to_owned(),
                                                Value::String(path.to_owned()),
                                            );
                                        }
                                        converted.push(Value::Object(entry));
                                    }
                                    Value::Object(map) => {
                                        let mut entry = map.clone();
                                        if !entry.contains_key("pattern") {
                                            for k in ["glob", "file_pattern", "name", "query"] {
                                                if let Some(v) = entry.shift_remove(k) {
                                                    entry.insert("pattern".to_owned(), v);
                                                    break;
                                                }
                                            }
                                        }
                                        converted.push(Value::Object(entry));
                                    }
                                    _ => {}
                                }
                            }
                            if !converted.is_empty() {
                                obj.insert("searches".to_owned(), Value::Array(converted));
                                notes.push(format!("alias:{alias}->searches"));
                            } else {
                                notes.push(format!("dropped:{alias}"));
                            }
                        }
                        Value::Object(item) => {
                            let mut entry = item.clone();
                            if !entry.contains_key("pattern") {
                                for k in ["glob", "file_pattern", "name", "query"] {
                                    if let Some(v) = entry.shift_remove(k) {
                                        entry.insert("pattern".to_owned(), v);
                                        break;
                                    }
                                }
                            }
                            obj.insert(
                                "searches".to_owned(),
                                Value::Array(vec![Value::Object(entry)]),
                            );
                            notes.push(format!("alias:{alias}->searches"));
                        }
                        Value::String(s) if !s.trim().is_empty() => {
                            obj.insert("pattern".to_owned(), Value::String(s.trim().to_owned()));
                            notes.push(format!("alias:{alias}->pattern"));
                        }
                        _ => notes.push(format!("dropped:{alias}")),
                    }
                    break;
                }
            }
        }
    }
    if matches!(tool_name, "grep_search" | "search_files") {
        alias_if_missing(
            obj,
            "query",
            &["pattern", "regex", "search_term", "text"],
            notes,
        );
        // Models sometimes reuse web_search's `queries` batch field for
        // grep_search and send the array as a JSON-encoded string. Map that
        // near-miss onto the canonical single/batch fields before schema
        // coercion turns a JSON-encoded array string into a real array.
        if !obj.contains_key("query") && !obj.contains_key("searches") {
            if let Some(raw) = obj.remove("queries") {
                let json_parsed = raw
                    .as_str()
                    .and_then(|s| serde_json::from_str::<Value>(s.trim()).ok());
                let candidate = json_parsed.as_ref().unwrap_or(&raw);
                match candidate {
                    Value::Array(items) => {
                        obj.insert("searches".to_owned(), Value::Array(items.clone()));
                        notes.push("alias:queries->searches".into());
                    }
                    Value::Object(item) => {
                        obj.insert(
                            "searches".to_owned(),
                            Value::Array(vec![Value::Object(item.clone())]),
                        );
                        notes.push("alias:queries->searches".into());
                    }
                    Value::String(s) if !s.trim().is_empty() => {
                        obj.insert("query".to_owned(), Value::String(s.trim().to_owned()));
                        notes.push("alias:queries->query".into());
                    }
                    _ => notes.push("dropped:queries".into()),
                }
            }
        }
    }
    if tool_name == "web_search" {
        alias_if_missing(obj, "query", &["q", "search_query"], notes);
    }
    if matches!(tool_name, "web_fetch" | "fetch_url") {
        alias_if_missing(obj, "url", &["href", "link", "uri"], notes);
    }
    if matches!(tool_name, "create_memory" | "save_memory") {
        alias_if_missing(obj, "body", &["content", "text", "value"], notes);
        alias_if_missing(obj, "name", &["title", "key"], notes);
    }
}

/// Extract the primary non-null JSON Schema type from `"type": "integer"`,
/// `"type": ["integer", "null"]`, or `"anyOf"/"oneOf": [{"type": "integer"}, {"type": "null"}]`.
fn resolve_schema_primary_type(prop_schema: &Value) -> Option<&str> {
    if let Some(t) = prop_schema.get("type").and_then(Value::as_str) {
        return (t != "null").then_some(t);
    }
    if let Some(arr) = prop_schema.get("type").and_then(Value::as_array) {
        let non_null: Vec<&str> = arr
            .iter()
            .filter_map(Value::as_str)
            .filter(|t| *t != "null")
            .collect();
        if non_null.len() == 1 {
            return Some(non_null[0]);
        }
    }
    for union_key in ["anyOf", "oneOf"] {
        if let Some(branches) = prop_schema.get(union_key).and_then(Value::as_array) {
            let non_null: Vec<&str> = branches
                .iter()
                .filter_map(|b| b.get("type").and_then(Value::as_str))
                .filter(|t| *t != "null")
                .collect();
            if non_null.len() == 1 {
                return Some(non_null[0]);
            }
        }
    }
    None
}

fn to_snake_case_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for (idx, ch) in s.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if idx > 0 && !out.ends_with('_') {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn to_camel_case_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut upper_next = false;
    for ch in s.chars() {
        if ch == '_' {
            upper_next = true;
        } else if upper_next {
            out.push(ch.to_ascii_uppercase());
            upper_next = false;
        } else {
            out.push(ch);
        }
    }
    out
}

fn coerce_object_properties(
    obj: &mut Map<String, Value>,
    schema_obj: &Map<String, Value>,
    notes: &mut Vec<String>,
    depth: u8,
) {
    let Some(props) = schema_obj.get("properties").and_then(Value::as_object) else {
        return;
    };
    let required: std::collections::HashSet<&str> = schema_obj
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    // Schema-guided camelCase <-> snake_case normalization for missing declared keys.
    let prop_keys: Vec<String> = props.keys().cloned().collect();
    for key in &prop_keys {
        if obj.contains_key(key) {
            continue;
        }
        let camel = to_camel_case_ascii(key);
        let snake = to_snake_case_ascii(key);
        for alt in [camel, snake] {
            if alt != *key && !props.contains_key(&alt) {
                if let Some(val) = obj.remove(&alt) {
                    obj.insert(key.clone(), val);
                    notes.push(format!("alias:{alt}->{key}"));
                    break;
                }
            }
        }
    }

    // Strip explicit `null` on optional fields (unless the schema explicitly allows null
    // and nothing else, or the field is required) so handlers checking `.is_some()` or
    // `#[serde(default)]` never misinterpret `"field": null` as an invalid present value.
    let null_optional_keys: Vec<String> = props
        .keys()
        .filter(|k| !required.contains(k.as_str()) && obj.get(*k).is_some_and(Value::is_null))
        .cloned()
        .collect();
    for key in null_optional_keys {
        obj.remove(&key);
        notes.push(format!("strip_null:{key}"));
    }

    for (key, prop_schema) in props {
        let Some(expected_type) = resolve_schema_primary_type(prop_schema) else {
            continue;
        };
        let Some(val) = obj.get_mut(key) else {
            continue;
        };
        match (expected_type, val.clone()) {
            ("integer", Value::String(s)) => {
                let trimmed = s.trim();
                if let Ok(parsed) = trimmed.parse::<i64>() {
                    *val = json!(parsed);
                    notes.push(format!("coerce:{key}:str->int"));
                } else if let Ok(f) = trimmed.parse::<f64>() {
                    if f.is_finite()
                        && f.fract() == 0.0
                        && f >= i64::MIN as f64
                        && f <= i64::MAX as f64
                    {
                        *val = json!(f as i64);
                        notes.push(format!("coerce:{key}:str_float->int"));
                    }
                }
            }
            ("integer", Value::Number(n)) if n.as_i64().is_none() && n.as_u64().is_none() => {
                if let Some(f) = n.as_f64() {
                    if f.is_finite()
                        && f.fract() == 0.0
                        && f >= i64::MIN as f64
                        && f <= i64::MAX as f64
                    {
                        *val = json!(f as i64);
                        notes.push(format!("coerce:{key}:float->int"));
                    }
                }
            }
            ("number", Value::String(s)) => {
                if let Ok(parsed) = s.trim().parse::<f64>() {
                    if parsed.is_finite() {
                        *val = json!(parsed);
                        notes.push(format!("coerce:{key}:str->num"));
                    }
                }
            }
            ("boolean", Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => {
                    *val = Value::Bool(true);
                    notes.push(format!("coerce:{key}:str->bool"));
                }
                "false" | "0" | "no" => {
                    *val = Value::Bool(false);
                    notes.push(format!("coerce:{key}:str->bool"));
                }
                _ => {}
            },
            ("boolean", Value::Number(n)) => {
                if n.as_i64() == Some(1) {
                    *val = Value::Bool(true);
                    notes.push(format!("coerce:{key}:int->bool"));
                } else if n.as_i64() == Some(0) {
                    *val = Value::Bool(false);
                    notes.push(format!("coerce:{key}:int->bool"));
                }
            }
            ("string", Value::Number(n)) => {
                *val = Value::String(n.to_string());
                notes.push(format!("coerce:{key}:num->str"));
            }
            ("string", Value::Bool(b)) => {
                *val = Value::String(b.to_string());
                notes.push(format!("coerce:{key}:bool->str"));
            }
            ("array", other) if !other.is_array() && !other.is_null() => {
                // Try parsing JSON-encoded array string first.
                if let Value::String(ref s) = other {
                    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(s.trim()) {
                        *val = Value::Array(arr);
                        notes.push(format!("coerce:{key}:json_str->array"));
                        continue;
                    }
                }
                *val = Value::Array(vec![other]);
                notes.push(format!("coerce:{key}:scalar->array"));
            }
            ("object", Value::String(s)) => {
                if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(s.trim()) {
                    *val = Value::Object(map);
                    notes.push(format!("coerce:{key}:json_str->object"));
                }
            }
            _ => {}
        }

        // Recursively coerce nested objects and arrays of objects (e.g. `reads[]`,
        // `edits[]`, `searches[]`), bounded to depth 4.
        if depth < 4 {
            if expected_type == "object" {
                if let (Some(sub_schema), Some(sub_obj)) =
                    (prop_schema.as_object(), val.as_object_mut())
                {
                    coerce_object_properties(sub_obj, sub_schema, notes, depth + 1);
                }
            } else if expected_type == "array" {
                if let (Some(item_schema), Some(items)) = (
                    prop_schema.get("items").and_then(Value::as_object),
                    val.as_array_mut(),
                ) {
                    if item_schema.get("properties").is_some() {
                        for item in items.iter_mut() {
                            if let Some(item_obj) = item.as_object_mut() {
                                coerce_object_properties(item_obj, item_schema, notes, depth + 1);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Coerce primitive field types (`"42"` -> `42`, `10.0` -> `10`, `"true"` -> `true`,
/// scalar -> `[scalar]`), normalize camelCase/snake_case keys, strip optional `null`s,
/// recurse into nested object arrays (`reads[]`, `edits[]`, `searches[]`), and check
/// required properties against an optional JSON Schema `parameters` object.
pub fn coerce_and_validate_schema(
    obj: &mut Map<String, Value>,
    schema: Option<&Value>,
    notes: &mut Vec<String>,
) -> Result<(), ToolInputError> {
    let Some(schema_obj) = schema.and_then(Value::as_object) else {
        return Ok(());
    };
    coerce_object_properties(obj, schema_obj, notes, 0);
    if let Some(props) = schema_obj.get("properties").and_then(Value::as_object) {
        // Promote shared top-level fields into batch array items and drop
        // irrecoverably incomplete trailing items (e.g. `reads`, `edits`,
        // `searches`), matching `tools_catalog::gateway_search`.
        let source_snapshot = obj.clone();
        for (key, prop_schema) in props {
            if resolve_schema_primary_type(prop_schema) != Some("array") {
                continue;
            }
            let Some(item_schema) = prop_schema.get("items").and_then(Value::as_object) else {
                continue;
            };
            let Some(arr) = obj.get(key).and_then(Value::as_array) else {
                continue;
            };
            let mut batch_repairs = Vec::new();
            match crate::tools_catalog::gateway_search::normalize_batch_array(
                arr,
                item_schema,
                &format!("$.arguments.{key}"),
                &mut batch_repairs,
                &source_snapshot,
            ) {
                Ok(normalized) => {
                    if !batch_repairs.is_empty() {
                        obj.insert(key.clone(), Value::Array(normalized));
                        for r in &batch_repairs {
                            let kind = r
                                .get("kind")
                                .and_then(Value::as_str)
                                .unwrap_or("batch_repair");
                            let path = r.get("path").and_then(Value::as_str).unwrap_or(key);
                            notes.push(format!("{kind}:{path}"));
                        }
                    }
                }
                Err(detail) => {
                    let msg = detail
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("all batch items missing required fields")
                        .to_owned();
                    let hint = detail
                        .get("retry_hint")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    return Err(ToolInputError {
                        message: msg,
                        schema_hint: hint,
                    });
                }
            }
        }
    }

    if let Some(required) = schema_obj.get("required").and_then(Value::as_array) {
        let missing: Vec<&str> = required
            .iter()
            .filter_map(Value::as_str)
            .filter(|req| !obj.contains_key(*req) || obj[*req].is_null())
            .collect();
        if !missing.is_empty() {
            let properties = schema_obj.get("properties").and_then(Value::as_object);
            let allows_extra_fields = matches!(
                schema_obj.get("additionalProperties"),
                Some(Value::Bool(true)) | Some(Value::Object(_))
            );
            let mut unexpected: Vec<&str> = match properties {
                Some(properties) if !allows_extra_fields => obj
                    .keys()
                    .map(String::as_str)
                    .filter(|key| !properties.contains_key(*key))
                    .collect(),
                _ => Vec::new(),
            };
            unexpected.sort_unstable();
            let unexpected_clause = if unexpected.is_empty() {
                String::new()
            } else {
                format!("; unexpected parameter(s): {}", unexpected.join(", "))
            };
            let props_hint: Vec<String> = properties
                .map(|p| {
                    p.iter()
                        .map(|(k, v)| {
                            let ty = v.get("type").and_then(Value::as_str).unwrap_or("any");
                            format!("{k}: {ty}")
                        })
                        .collect()
                })
                .unwrap_or_default();
            return Err(ToolInputError {
                message: format!(
                    "missing required parameter(s): {}{unexpected_clause}",
                    missing.join(", ")
                ),
                schema_hint: (!props_hint.is_empty())
                    .then(|| format!("Expected fields: {{{}}}", props_hint.join(", "))),
            });
        }
    }
    Ok(())
}

/// Repair, alias-normalize, coerce, and validate raw tool-call JSON arguments.
pub fn parse_and_repair_tool_arguments(
    tool_name: &str,
    raw_arguments: &str,
    schema: Option<&Value>,
) -> Result<RepairedToolInput, ToolInputError> {
    parse_and_repair_tool_arguments_for_finish(tool_name, raw_arguments, schema, false)
}

/// Repair, alias-normalize, coerce, and validate raw tool-call JSON arguments,
/// disabling delimiter-balancing JSON salvage when the provider stream ended
/// with `finish_reason == "length"` (max-tokens truncation) so half-truncated
/// mutating arguments are refused cleanly before entry rather than silently
/// synthesized and executed.
pub fn parse_and_repair_tool_arguments_for_finish(
    tool_name: &str,
    raw_arguments: &str,
    schema: Option<&Value>,
    truncated_at_length: bool,
) -> Result<RepairedToolInput, ToolInputError> {
    let trimmed = raw_arguments.trim();
    let mut notes = Vec::new();
    let mut repaired = false;

    let mut value: Value = if trimmed.is_empty() {
        if truncated_at_length {
            return Err(truncated_tool_call_error(tool_name));
        }
        Value::Object(Map::new())
    } else if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        v
    } else {
        repaired = true;
        let stripped = strip_leaked_tool_call_syntax(trimmed);
        if let Ok(v) = serde_json::from_str::<Value>(&stripped) {
            notes.push("stripped_leaked_syntax".into());
            v
        } else if truncated_at_length {
            return Err(truncated_tool_call_error(tool_name));
        } else {
            let salvaged = salvage_json_text(&stripped);
            match serde_json::from_str::<Value>(&salvaged) {
                Ok(v) => {
                    notes.push("salvaged_malformed_json".into());
                    v
                }
                Err(err) => {
                    return Err(ToolInputError {
                        message: format!("malformed tool arguments JSON: {err}"),
                        schema_hint: Some(
                            "Provide a valid JSON object matching the tool schema.".into(),
                        ),
                    });
                }
            }
        }
    };

    // Unwrap double-encoded JSON string (e.g. `"{\"path\":\"a.txt\"}"`).
    if let Value::String(inner) = &value {
        let stripped = strip_leaked_tool_call_syntax(inner);
        let candidate = if truncated_at_length {
            serde_json::from_str::<Value>(&stripped)
        } else {
            serde_json::from_str::<Value>(&stripped)
                .or_else(|_| serde_json::from_str::<Value>(&salvage_json_text(&stripped)))
        };
        if let Ok(Value::Object(map)) = candidate {
            value = Value::Object(map);
            repaired = true;
            notes.push("unwrapped_stringified_object".into());
        } else if truncated_at_length {
            return Err(truncated_tool_call_error(tool_name));
        }
    }

    let Some(obj) = value.as_object_mut() else {
        if truncated_at_length {
            return Err(truncated_tool_call_error(tool_name));
        }
        return Err(ToolInputError {
            message: "tool arguments must decode to a JSON object".into(),
            schema_hint: Some("Pass named parameters as a JSON object `{...}`.".into()),
        });
    };

    // Refuse legacy compacted L1 history pseudo-parameters or standalone
    // omission stubs if a model mimics them from older persisted ledger spans.
    let echoed_stub_keys: Vec<&str> = [
        "_l1_omitted_bytes",
        "_recall_hint",
        "_l1_truncated_raw_args",
    ]
    .into_iter()
    .filter(|k| obj.contains_key(*k))
    .collect();
    if !echoed_stub_keys.is_empty() {
        return Err(ToolInputError {
            message: format!(
                "arguments echoed compacted history placeholder key(s): {}",
                echoed_stub_keys.join(", ")
            ),
            schema_hint: Some(format!(
                "Do not copy compacted history stubs into `{tool_name}` arguments; supply the complete real parameters matching the tool schema (or call `recall_span` if you need earlier content)."
            )),
        });
    }
    let echoed_placeholder_value = obj.iter().find_map(|(k, v)| {
        let s = v.as_str()?.trim();
        (s.starts_with("[omitted ") && s.contains("recall_span(seq_start=") && s.ends_with(")]"))
            .then_some(k.as_str())
    });
    if let Some(key) = echoed_placeholder_value {
        return Err(ToolInputError {
            message: format!(
                "parameter `{key}` echoed a compacted history omission placeholder instead of real content"
            ),
            schema_hint: Some(format!(
                "Supply the actual `{key}` value for `{tool_name}` rather than copying `[omitted ...; recall_span(...)]` from earlier compacted turns."
            )),
        });
    }

    let before_notes = notes.len();
    apply_parameter_aliases(tool_name, obj, &mut notes);
    coerce_and_validate_schema(obj, schema, &mut notes)?;
    if notes.len() > before_notes {
        repaired = true;
    }

    Ok(RepairedToolInput {
        args: value,
        repaired,
        notes,
    })
}

pub(crate) fn truncated_tool_call_error(tool_name: &str) -> ToolInputError {
    ToolInputError {
        message: format!(
            "tool call `{tool_name}` arguments were truncated because the response hit max_tokens (finish_reason=length); refusing to execute incomplete arguments"
        ),
        schema_hint: Some(
            "Your output reached the max_tokens limit before completing this tool call. Split large writes or edits into smaller incremental chunks or targeted edits and retry."
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn salvages_fenced_trailing_comma_single_quote_python_bool_and_truncated_json() {
        let fenced = "```json\n{'file_path': 'src/lib.rs', start_line: '10', include_hidden: True,}\n```</tool_call>";
        let schema = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "start_line": {"type": "integer"},
                "include_hidden": {"type": "boolean"}
            },
            "required": ["path"]
        });
        let out = parse_and_repair_tool_arguments("read_file", fenced, Some(&schema)).unwrap();
        assert!(out.repaired);
        assert_eq!(out.args["path"], "src/lib.rs");
        assert_eq!(out.args["start_line"], 10);
        assert_eq!(out.args["include_hidden"], true);

        // Truncated closing brace & quote.
        let truncated = r#"{"command": "cargo test --locked"#;
        let out2 = parse_and_repair_tool_arguments("run_command", truncated, None).unwrap();
        assert!(out2.repaired);
        assert_eq!(out2.args["command"], "cargo test --locked");
    }

    #[test]
    fn refuses_missing_required_schema_field_with_actionable_hint() {
        let schema = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
            "required": ["path", "content"]
        });
        let err =
            parse_and_repair_tool_arguments("write_file", r#"{"path":"a.txt"}"#, Some(&schema))
                .unwrap_err();
        assert_eq!(err.message, "missing required parameter(s): content");
        assert!(err
            .schema_hint
            .as_deref()
            .unwrap()
            .contains("content: string"));
    }

    #[test]
    fn missing_required_field_names_unexpected_supplied_parameters() {
        let schemas = crate::engine::tools::registry::builtin_tool_schemas();
        let schema = &schemas["apply_patch"];
        let err = parse_and_repair_tool_arguments(
            "apply_patch",
            r#"{"input":"const target = 'old'; return {target, replacement: 'new'};"}"#,
            Some(schema),
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "missing required parameter(s): patch; unexpected parameter(s): input"
        );
        assert_eq!(
            err.schema_hint.as_deref(),
            Some("Expected fields: {patch: string}")
        );
        assert_eq!(
            err.to_model_message("apply_patch"),
            "Error: invalid arguments for apply_patch: missing required parameter(s): patch; unexpected parameter(s): input. Expected fields: {patch: string}"
        );
    }

    #[test]
    fn unexpected_parameters_are_sorted_and_respect_open_schemas() {
        let schema = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
            "required": ["path", "content"]
        });
        let err =
            parse_and_repair_tool_arguments("write_file", r#"{"zeta":1,"alpha":2}"#, Some(&schema))
                .unwrap_err();
        assert_eq!(
            err.message,
            "missing required parameter(s): path, content; unexpected parameter(s): alpha, zeta"
        );

        let err = parse_and_repair_tool_arguments(
            "write_file",
            r#"{"path":"a.txt","extra":1}"#,
            Some(&schema),
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "missing required parameter(s): content; unexpected parameter(s): extra"
        );

        let open = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
            "required": ["path", "content"],
            "additionalProperties": true
        });
        let err = parse_and_repair_tool_arguments(
            "write_file",
            r#"{"path":"a.txt","meta":1}"#,
            Some(&open),
        )
        .unwrap_err();
        assert_eq!(err.message, "missing required parameter(s): content");
    }

    #[test]
    fn refuses_truncated_tool_call_when_finish_reason_is_length() {
        let schema = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
            "required": ["path", "content"]
        });
        let truncated = r#"{"path":"src/app.rs","content":"fn main() {\n    println!(\"half"#;
        // Normal finish allows salvage for slightly malformed quotes/braces.
        let salvaged = parse_and_repair_tool_arguments_for_finish(
            "write_file",
            truncated,
            Some(&schema),
            false,
        )
        .expect("normal finish allows balanced salvage");
        assert_eq!(salvaged.args["path"], "src/app.rs");
        assert!(salvaged.repaired);

        // `finish_reason == "length"` MUST refuse incomplete JSON instead of
        // synthesizing closing quotes/braces and executing a corrupted write.
        let refused = parse_and_repair_tool_arguments_for_finish(
            "write_file",
            truncated,
            Some(&schema),
            true,
        )
        .unwrap_err();
        assert!(
            refused.message.contains("max_tokens") || refused.message.contains("length"),
            "{refused:?}"
        );
        assert!(
            refused
                .schema_hint
                .as_deref()
                .unwrap_or("")
                .contains("smaller"),
            "{refused:?}"
        );

        // Complete valid JSON object still succeeds even when `finish_reason == "length"`.
        let complete = r#"{"path":"src/app.rs","content":"fn main() {}\n"}"#;
        let ok =
            parse_and_repair_tool_arguments_for_finish("write_file", complete, Some(&schema), true)
                .unwrap();
        assert_eq!(ok.args["path"], "src/app.rs");
    }

    #[test]
    fn repairs_grep_search_queries_batch_alias_from_web_search_shape() {
        let schemas = crate::engine::tools::registry::builtin_tool_schemas();
        let schema = &schemas["grep_search"];
        let batch = json!({
            "queries": "[{\"query\": \"cited\", \"path\": \"frontend/src\", \"glob\": \"!**/locales/**\", \"max_results\": 40}, {\"query\": \"evidence-pill|sources\", \"path\": \"frontend/src\", \"max_results\": 40}]"
        })
        .to_string();
        let out = parse_and_repair_tool_arguments("grep_search", &batch, Some(schema)).unwrap();
        assert!(out.repaired);
        let searches = out.args["searches"]
            .as_array()
            .expect("repaired searches array");
        assert_eq!(searches.len(), 2);
        assert_eq!(searches[0]["query"], "cited");
        assert_eq!(searches[1]["query"], "evidence-pill|sources");
        assert!(out.args.get("queries").is_none());

        let single = parse_and_repair_tool_arguments(
            "grep_search",
            r#"{"queries":"evidence-pill"}"#,
            Some(schema),
        )
        .unwrap();
        assert_eq!(single.args["query"], "evidence-pill");
        assert!(single.args.get("queries").is_none());
    }

    #[test]
    fn repairs_glob_searches_batch_and_patterns_aliases() {
        let schemas = crate::engine::tools::registry::builtin_tool_schemas();
        let schema = &schemas["glob"];

        // 1. Canonical searches[] batch without top-level pattern passes cleanly.
        let batch = json!({
            "searches": [
                {"pattern": "**/*", "path": "frontend/src/conversation"},
                {"path": "frontend/src/styles", "pattern": "*tool*"},
                {"path": "docs", "pattern": "*FRONTEND*"}
            ]
        })
        .to_string();
        let out = parse_and_repair_tool_arguments("glob", &batch, Some(schema)).unwrap();
        assert!(!out.repaired);
        assert_eq!(out.args["searches"].as_array().map(Vec::len), Some(3));

        // 2. JSON-encoded `patterns` / `queries` strings or string arrays normalize to `searches[]`.
        let patterns_str = json!({
            "patterns": "[\"*.rs\", \"*.toml\"]",
            "path": "packages"
        })
        .to_string();
        let repaired =
            parse_and_repair_tool_arguments("glob", &patterns_str, Some(schema)).unwrap();
        assert!(repaired.repaired);
        let searches = repaired.args["searches"]
            .as_array()
            .expect("repaired searches");
        assert_eq!(searches.len(), 2);
        assert_eq!(searches[0]["pattern"], "*.rs");
        assert_eq!(searches[0]["path"], "packages");
        assert_eq!(searches[1]["pattern"], "*.toml");
        assert!(repaired.args.get("patterns").is_none());

        // 3. Single-pattern aliases (`glob`, `file_pattern`, `name`) map to `pattern`.
        let single_alias =
            parse_and_repair_tool_arguments("glob", r#"{"file_pattern":"*.ts"}"#, Some(schema))
                .unwrap();
        assert!(single_alias.repaired);
        assert_eq!(single_alias.args["pattern"], "*.ts");

        // 4. Scalar string `queries` maps to `pattern`.
        let single_q =
            parse_and_repair_tool_arguments("find_files", r#"{"queries":"*.md"}"#, Some(schema))
                .unwrap();
        assert!(single_q.repaired);
        assert_eq!(single_q.args["pattern"], "*.md");
    }

    #[test]
    fn refuses_echoed_l1_compaction_stub_keys_and_standalone_placeholders() {
        let schemas = crate::engine::tools::registry::builtin_tool_schemas();
        let edit_schema = &schemas["edit_file"];

        // 1. Legacy compacted pseudo-keys `_l1_omitted_bytes` / `_recall_hint` are refused fast.
        let echoed_keys = json!({
            "path": "src/lib.rs",
            "_l1_omitted_bytes": 5570,
            "_recall_hint": "call recall_span(seq_start=231, seq_end=231)"
        })
        .to_string();
        let err = parse_and_repair_tool_arguments("edit_file", &echoed_keys, Some(edit_schema))
            .expect_err("echoed L1 pseudo-keys must be refused before entry");
        assert!(err.message.contains("_l1_omitted_bytes"));
        assert!(err.message.contains("_recall_hint"));

        // 2. Standalone `[omitted ...; recall_span(...)]` value echoed into a real key is refused.
        let echoed_val = json!({
            "path": "src/lib.rs",
            "old_str": "[omitted 5570 bytes; recall_span(seq_start=231, seq_end=231)]",
            "new_str": "fn fixed() {}"
        })
        .to_string();
        let err2 = parse_and_repair_tool_arguments("edit_file", &echoed_val, Some(edit_schema))
            .expect_err("standalone echoed omission placeholder must be refused");
        assert!(err2.message.contains("old_str"));

        // 3. Legitimate code edits referencing `recall_span` inside normal Rust source still pass.
        let legitimate = json!({
            "path": "packages/tofu-compaction/src/context_ledger/l1_skeleton.rs",
            "old_str": "let hint = \"recall_span(seq_start=1, seq_end=1)\";",
            "new_str": "let hint = \"updated\";"
        })
        .to_string();
        parse_and_repair_tool_arguments("edit_file", &legitimate, Some(edit_schema))
            .expect("legitimate code edit mentioning recall_span must pass");
    }
}
