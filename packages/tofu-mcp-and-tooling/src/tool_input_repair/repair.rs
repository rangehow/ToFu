//! Repair primitives, validate_then_repair pipeline, schema hints, and rejection formatting.

use std::collections::{BTreeMap, HashMap, HashSet};

use indexmap::IndexSet;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::RpcResult;
use crate::tool_input_repair::salvage::try_schema_array_salvage;
use crate::tool_input_repair::transform::{
    apply_item_param_aliases, apply_param_aliases, apply_structural_transform,
};

const REJECTION_ESCALATE_THRESHOLD: i64 = 2;
const REJECTION_TOOL_LIST_CAP: usize = 60;
const ARGUMENT_WARNINGS_KEY: &str = "argument_warnings";

pub fn json_type_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "integer"
            } else {
                "number"
            }
        }
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

pub fn try_parse_json(s: &str) -> Option<Value> {
    let trimmed = s.trim();
    if trimmed.is_empty() || !matches!(trimmed.as_bytes()[0], b'[' | b'{' | b'"') {
        return None;
    }
    serde_json::from_str::<Value>(trimmed).ok()
}

fn trailing_comma_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r",\s*([}\]])").expect("static regex"))
}

fn leaked_tag_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)</?(?:antml:)?(?:parameter|invoke|function_calls)\b[^>]*>")
            .expect("static regex")
    })
}

/// Pure-Rust lenient JSON recovery matching `lib.utils.repair_json` semantics:
/// strips trailing commas, fixes invalid backslash escapes, closes odd quotes,
/// balances brackets/braces, and fixes mismatched closing brackets.
/// Deliberately refuses unescaped inner quotes so schema-guided array salvage fires.
fn lenient_json_recover(raw: &str) -> Option<Value> {
    let mut s = raw.trim().to_owned();
    if s.is_empty() {
        return Some(Value::Object(Map::new()));
    }
    s = trailing_comma_re().replace_all(&s, "$1").into_owned();
    if let Ok(v) = serde_json::from_str::<Value>(&s) {
        return Some(v);
    }

    // Escape invalid \X inside JSON strings (without collapsing valid escapes).
    let s_esc = fix_invalid_escapes(&s);
    if s_esc != s {
        if let Ok(v) = serde_json::from_str::<Value>(&s_esc) {
            return Some(v);
        }
        s = s_esc;
    }

    // Count unescaped quotes.
    let mut quote_count = 0usize;
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'"' && (i == 0 || bytes[i - 1] != b'\\') {
            quote_count += 1;
        }
    }
    if quote_count % 2 == 1 {
        s.push('"');
    }

    // Balance brackets and braces.
    let opens_curly = s.matches('{').count() as isize - s.matches('}').count() as isize;
    let opens_sq = s.matches('[').count() as isize - s.matches(']').count() as isize;
    if opens_sq > 0 {
        for _ in 0..opens_sq {
            s.push(']');
        }
    }
    if opens_curly > 0 {
        for _ in 0..opens_curly {
            s.push('}');
        }
    }
    s = trailing_comma_re().replace_all(&s, "$1").into_owned();
    if let Ok(v) = serde_json::from_str::<Value>(&s) {
        return Some(v);
    }

    // Bracket-match fix.
    let s_bm = bracket_match_fix(&s);
    if s_bm != s {
        if let Ok(v) = serde_json::from_str::<Value>(&s_bm) {
            return Some(v);
        }
    }
    None
}

fn fix_invalid_escapes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    let mut in_str = false;
    while i < chars.len() {
        let ch = chars[i];
        if !in_str {
            out.push(ch);
            if ch == '"' {
                in_str = true;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            out.push(ch);
            in_str = false;
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            let next = chars[i + 1];
            if matches!(next, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') {
                out.push('\\');
                out.push(next);
                i += 2;
                continue;
            }
            if next == 'u' {
                let has_4_hex = i + 5 < chars.len()
                    && chars[i + 2..i + 6].iter().all(|c| c.is_ascii_hexdigit());
                if has_4_hex {
                    out.push('\\');
                    out.push('u');
                    i += 2;
                } else {
                    out.push_str("\\\\u");
                    i += 2;
                }
                continue;
            }
            out.push_str("\\\\");
            out.push(next);
            i += 2;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn bracket_match_fix(s: &str) -> String {
    let mut out: Vec<char> = s.chars().collect();
    let mut stack: Vec<char> = Vec::new();
    let mut in_str = false;
    let mut escaped = false;
    for ch in &mut out {
        if in_str {
            if escaped {
                escaped = false;
            } else if *ch == '\\' {
                escaped = true;
            } else if *ch == '"' {
                in_str = false;
            }
            continue;
        }
        if *ch == '"' {
            in_str = true;
        } else if *ch == '{' || *ch == '[' {
            stack.push(*ch);
        } else if *ch == '}' || *ch == ']' {
            if let Some(open) = stack.pop() {
                let want = if open == '{' { '}' } else { ']' };
                if *ch != want {
                    *ch = want;
                }
            }
        }
    }
    let mut result: String = out.into_iter().collect();
    for open in stack.into_iter().rev() {
        result.push(if open == '{' { '}' } else { ']' });
    }
    result
}

pub fn coerce_primitive(value: &str, target: &str) -> Option<Value> {
    let s = value.trim();
    if target == "integer" {
        return s.parse::<i64>().ok().map(|n| json!(n));
    }
    if target == "number" {
        let f = s.parse::<f64>().ok()?;
        return serde_json::Number::from_f64(f).map(Value::Number);
    }
    if target == "boolean" {
        return match s.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(Value::Bool(true)),
            "false" | "0" | "no" => Some(Value::Bool(false)),
            _ => None,
        };
    }
    None
}

pub fn strip_leaked_tool_call_syntax(value: &str) -> (bool, String) {
    if !value.contains('<') {
        return (false, value.to_owned());
    }
    let re = leaked_tag_re();
    if !re.is_match(value) {
        return (false, value.to_owned());
    }
    let cleaned = re.replace_all(value, "").trim().to_owned();
    if cleaned != value {
        (true, cleaned)
    } else {
        (false, value.to_owned())
    }
}

pub enum ValueRepair {
    Unchanged,
    DeleteKey(&'static str),
    Replace(Value, &'static str),
}

pub fn repair_one_value(value: &Value, expected: &str, is_required: bool) -> ValueRepair {
    let actual = json_type_of(value);
    if actual == expected {
        return ValueRepair::Unchanged;
    }

    // 0. leaked_tool_call_syntax
    if let Value::String(s) = value {
        let (stripped, cleaned) = strip_leaked_tool_call_syntax(s);
        if stripped {
            let cleaned_val = Value::String(cleaned.clone());
            return match repair_one_value(&cleaned_val, expected, is_required) {
                ValueRepair::Replace(sub_v, _) => {
                    ValueRepair::Replace(sub_v, "leaked_tool_call_syntax")
                }
                ValueRepair::DeleteKey(_) => ValueRepair::DeleteKey("leaked_tool_call_syntax"),
                ValueRepair::Unchanged => {
                    ValueRepair::Replace(cleaned_val, "leaked_tool_call_syntax")
                }
            };
        }
    }

    // 1. null_omission
    if value.is_null() && !is_required {
        return ValueRepair::DeleteKey("null_omission");
    }

    // 2. stringified_json
    if let Value::String(s) = value {
        if matches!(expected, "array" | "object") {
            if let Some(parsed) = try_parse_json(s) {
                if json_type_of(&parsed) == expected {
                    return ValueRepair::Replace(parsed, "stringified_json");
                }
            }
            let lead = s.trim_start().as_bytes().first().copied();
            if matches!(lead, Some(b'[' | b'{')) {
                if let Some(recovered) = lenient_json_recover(s) {
                    if json_type_of(&recovered) == expected {
                        return ValueRepair::Replace(recovered, "stringified_json");
                    }
                }
            }
        }
    }

    // 3. stringified_primitive
    if let Value::String(s) = value {
        if matches!(expected, "integer" | "number" | "boolean") {
            if let Some(coerced) = coerce_primitive(s, expected) {
                return ValueRepair::Replace(coerced, "stringified_primitive");
            }
        }
    }

    // 4. bare_string_to_array
    if let Value::String(s) = value {
        if expected == "array" {
            let lead = s.trim_start().as_bytes().first().copied();
            if matches!(lead, Some(b'[' | b'{')) {
                return ValueRepair::Unchanged;
            }
            return ValueRepair::Replace(
                Value::Array(vec![Value::String(s.clone())]),
                "bare_string_to_array",
            );
        }
    }

    // 5. empty_placeholder_unwrap
    if let Value::Object(m) = value {
        if expected == "array" {
            return ValueRepair::Replace(
                Value::Array(m.values().cloned().collect()),
                "empty_placeholder_unwrap",
            );
        }
    }

    ValueRepair::Unchanged
}

fn omit_get_conversation_zero_cursor(tool_name: &str, args: &mut Map<String, Value>) -> bool {
    if tool_name != "get_conversation" {
        return false;
    }
    let Some(val) = args.get("before") else {
        return false;
    };
    let is_zero = match val {
        Value::Bool(_) => false,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.trim().parse::<i64>() == Ok(0),
        _ => false,
    };
    if !is_zero {
        return false;
    }
    args.shift_remove("before");
    true
}

fn collapse_batch_query_envelope(
    args: &Map<String, Value>,
    params: &Map<String, Value>,
) -> (Map<String, Value>, Option<&'static str>) {
    if !args.contains_key("queries") {
        return (args.clone(), None);
    }
    let Some(props) = params.get("properties").and_then(Value::as_object) else {
        return (args.clone(), None);
    };
    let Some(query_rule) = props.get("query").and_then(Value::as_object) else {
        return (args.clone(), None);
    };
    if query_rule.get("type").and_then(Value::as_str) != Some("string") {
        return (args.clone(), None);
    }
    if props.contains_key("queries") {
        return (args.clone(), None);
    }
    if let Some(existing) = args.get("query").and_then(Value::as_str) {
        if !existing.trim().is_empty() {
            if params.get("additionalProperties") != Some(&Value::Bool(false)) {
                return (args.clone(), None);
            }
            let mut out = Map::new();
            for (k, v) in args {
                if k != "queries" {
                    out.insert(k.clone(), v.clone());
                }
            }
            return (out, Some("redundant_batch_queries_dropped"));
        }
    }
    let queries_val = match args.get("queries") {
        Some(Value::String(s)) => try_parse_json(s).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => Value::Null,
    };
    let Some(queries) = queries_val.as_array() else {
        return (args.clone(), None);
    };
    let mut terms: Vec<String> = Vec::new();
    for item in queries {
        let text = match item {
            Value::String(s) => s.trim(),
            Value::Object(m) => m
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or(""),
            _ => "",
        };
        if !text.is_empty() && !terms.iter().any(|t| t == text) {
            terms.push(text.to_owned());
        }
    }
    if terms.is_empty() {
        return (args.clone(), None);
    }
    let joined = terms.join(" ");
    if let Some(limit) = query_rule.get("maxLength").and_then(Value::as_u64) {
        if joined.chars().count() > limit as usize {
            return (args.clone(), None);
        }
    }
    let mut out = Map::new();
    for (k, v) in args {
        if k != "queries" {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("query".to_owned(), Value::String(joined));
    let pat = if terms.len() == 1 {
        "batch_queries_to_query"
    } else {
        "batch_queries_joined"
    };
    (out, Some(pat))
}

fn extract_expected_types(params: &Map<String, Value>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(props) = params.get("properties").and_then(Value::as_object) {
        for (k, spec) in props {
            if let Some(t) = spec
                .as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
            {
                out.push((k.clone(), t.to_owned()));
            }
        }
    }
    out
}

type ArrayItemSchema = (Vec<(String, String)>, HashSet<String>);

fn extract_array_item_schema(params: &Map<String, Value>, key: &str) -> Option<ArrayItemSchema> {
    let spec = params
        .get("properties")
        .and_then(Value::as_object)?
        .get(key)?
        .as_object()?;
    if spec.get("type").and_then(Value::as_str) != Some("array") {
        return None;
    }
    let items = spec.get("items")?.as_object()?;
    let props = items.get("properties")?.as_object()?;
    if props.is_empty() {
        return None;
    }
    let types: Vec<(String, String)> = props
        .iter()
        .filter_map(|(k, v)| {
            v.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                .map(|t| (k.clone(), t.to_owned()))
        })
        .collect();
    if types.is_empty() {
        return None;
    }
    let req: HashSet<String> = items
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some((types, req))
}

fn py_repr_str(s: &str) -> String {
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
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn op_try_parse_json(payload: &Value) -> RpcResult<Value> {
    let s = payload.get("s").and_then(Value::as_str).unwrap_or("");
    match try_parse_json(s) {
        Some(v) => Ok(json!([true, v])),
        None => Ok(json!([false, Value::Null])),
    }
}

pub fn op_coerce_primitive(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").and_then(Value::as_str).unwrap_or("");
    let target = payload.get("target").and_then(Value::as_str).unwrap_or("");
    match coerce_primitive(value, target) {
        Some(v) => Ok(json!([true, v])),
        None => Ok(json!([false, Value::Null])),
    }
}

pub fn op_strip_leaked_tool_call_syntax(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").and_then(Value::as_str).unwrap_or("");
    let (changed, cleaned) = strip_leaked_tool_call_syntax(value);
    Ok(json!([changed, cleaned]))
}

pub fn op_json_type_of(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    Ok(Value::String(json_type_of(value).to_owned()))
}

pub fn op_repair_one_value(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").unwrap_or(&Value::Null);
    let expected = payload
        .get("expected")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_required = payload
        .get("is_required")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match repair_one_value(value, expected, is_required) {
        ValueRepair::Unchanged => {
            Ok(json!({"changed": false, "delete": false, "value": value, "pattern": Value::Null}))
        }
        ValueRepair::DeleteKey(pat) => {
            Ok(json!({"changed": true, "delete": true, "value": Value::Null, "pattern": pat}))
        }
        ValueRepair::Replace(v, pat) => {
            Ok(json!({"changed": true, "delete": false, "value": v, "pattern": pat}))
        }
    }
}

pub fn op_validate_then_repair(payload: &Value) -> RpcResult<Value> {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(orig_args) = payload.get("fn_args").and_then(Value::as_object) else {
        return Ok(json!({"args": {}, "log": [], "changed_any": false}));
    };
    let params = payload.get("schema").and_then(Value::as_object);
    let resolved_role = payload
        .get("resolved_spawnable_role")
        .and_then(Value::as_str);

    let skip_structural = payload
        .get("skip_structural")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut log: Vec<(String, String)> = Vec::new();
    let (mut repaired, shape_changed) = if skip_structural {
        (orig_args.clone(), false)
    } else {
        apply_structural_transform(tool_name, orig_args, resolved_role)
    };
    let mut mutated = &repaired != orig_args;
    if shape_changed {
        log.push((tool_name.to_owned(), "structural_transform".to_owned()));
    }

    if omit_get_conversation_zero_cursor(tool_name, &mut repaired) {
        log.push(("before".to_owned(), "zero_cursor_omission".to_owned()));
        mutated = true;
    }

    if let Some(schema) = params {
        let expected_list = extract_expected_types(schema);
        if !expected_list.is_empty() {
            let expected_map: HashMap<String, String> = expected_list.iter().cloned().collect();
            let required: HashSet<String> = schema
                .get("required")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();

            let (collapsed, qpat) = collapse_batch_query_envelope(&repaired, schema);
            if let Some(pat) = qpat {
                repaired = collapsed;
                log.push(("query".to_owned(), pat.to_owned()));
                mutated = true;
            }

            let alias_log = apply_param_aliases(tool_name, &mut repaired, &expected_map);
            if !alias_log.is_empty() {
                log.extend(alias_log);
                mutated = true;
            }

            let mut item_schemas: HashMap<String, HashMap<String, String>> = HashMap::new();
            for (k, t) in &expected_list {
                if t == "array" {
                    if let Some((types, _)) = extract_array_item_schema(schema, k) {
                        item_schemas.insert(k.clone(), types.into_iter().collect());
                    }
                }
            }
            let item_log = apply_item_param_aliases(tool_name, &mut repaired, &item_schemas);
            if !item_log.is_empty() {
                log.extend(item_log);
                mutated = true;
            }

            for (key, exp_type) in &expected_list {
                let Some(val) = repaired.get(key).cloned() else {
                    continue;
                };
                match repair_one_value(&val, exp_type, required.contains(key)) {
                    ValueRepair::DeleteKey(pat) => {
                        repaired.shift_remove(key);
                        log.push((key.clone(), pat.to_owned()));
                        mutated = true;
                    }
                    ValueRepair::Replace(new_val, pat) => {
                        repaired.insert(key.clone(), new_val);
                        log.push((key.clone(), pat.to_owned()));
                        mutated = true;
                    }
                    ValueRepair::Unchanged => {
                        if exp_type == "array" {
                            if let Value::String(s) = &val {
                                if let Some((types, item_req)) =
                                    extract_array_item_schema(schema, key)
                                {
                                    let type_map: HashMap<String, String> =
                                        types.into_iter().collect();
                                    if let Some(salvaged) =
                                        try_schema_array_salvage(s, &type_map, &item_req)
                                    {
                                        repaired.insert(key.clone(), Value::Array(salvaged));
                                        log.push((key.clone(), "schema_array_salvage".to_owned()));
                                        mutated = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(json!({
        "args": Value::Object(repaired),
        "log": log,
        "changed_any": mutated,
    }))
}

pub fn op_edit_batch_path_gap(payload: &Value) -> RpcResult<Value> {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    if tool_name != "edit_file" {
        return Ok(Value::String(String::new()));
    }
    let Some(args) = payload.get("fn_args").and_then(Value::as_object) else {
        return Ok(Value::String(String::new()));
    };
    let Some(edits) = args.get("edits").and_then(Value::as_array) else {
        return Ok(Value::String(String::new()));
    };
    if edits.is_empty() {
        return Ok(Value::String(String::new()));
    }
    let mut missing: Vec<usize> = Vec::new();
    let mut declared: IndexSet<String> = IndexSet::new();
    for (idx, edit) in edits.iter().enumerate() {
        let Some(eobj) = edit.as_object() else {
            continue;
        };
        match eobj.get("path") {
            Some(Value::String(s)) if !s.trim().is_empty() => {
                declared.insert(s.trim().to_owned());
            }
            Some(Value::String(_)) | Some(Value::Null) | None => {
                missing.push(idx);
            }
            _ => {}
        }
    }
    if missing.is_empty() {
        return Ok(Value::String(String::new()));
    }
    let has_batch_path = args
        .get("path")
        .and_then(Value::as_str)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if has_batch_path {
        return Ok(Value::String(String::new()));
    }
    let remedy = if declared.len() == 1 {
        format!(
            "this batch already names one file ({}) — repeat that exact path on every edit",
            py_repr_str(&declared[0])
        )
    } else if declared.len() > 1 {
        let shown = declared
            .iter()
            .take(4)
            .map(|s| py_repr_str(s))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "this batch spans several files ({shown}), so a blank path is ambiguous — name the file on that edit"
        )
    } else {
        "no edit or batch `path` names a file, so the target cannot be inferred — put the file once in the top-level `path`".to_owned()
    };
    let idx_list = missing
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",");
    Ok(Value::String(format!(
        "edits[{idx_list}] has no file. An edit takes its file from the top-level `path`, \
         or from its own `path` when it targets a different file; a per-edit `path` is never \
         inherited from the previous edit. {remedy}."
    )))
}

pub fn op_schema_hint(payload: &Value) -> RpcResult<Value> {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(schema) = payload.get("schema").and_then(Value::as_object) else {
        return Ok(Value::String(String::new()));
    };
    let expected = extract_expected_types(schema);
    if expected.is_empty() {
        return Ok(Value::String(String::new()));
    }
    let required: HashSet<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut parts: Vec<String> = Vec::new();
    for (key, t) in &expected {
        let mark = if required.contains(key) { "*" } else { "" };
        if t == "array" {
            if let Some((item_types, item_req)) = extract_array_item_schema(schema, key) {
                let need: Vec<String> = item_types
                    .iter()
                    .filter(|(k, _)| item_req.contains(k))
                    .map(|(k, v)| format!("{k}({v})"))
                    .collect();
                let tail = if need.is_empty() {
                    String::new()
                } else {
                    format!("; each item needs: {}", need.join(", "))
                };
                parts.push(format!("{key}{mark}(array of objects{tail})"));
                continue;
            }
        }
        parts.push(format!("{key}{mark}({t})"));
    }
    let mut req_sorted: Vec<&str> = required.iter().map(String::as_str).collect();
    req_sorted.sort();
    let req_list = if req_sorted.is_empty() {
        "none".to_owned()
    } else {
        req_sorted.join(", ")
    };
    Ok(Value::String(format!(
        "`{tool_name}` expects a JSON object — keys: {} (* = required: {req_list}).",
        parts.join(", ")
    )))
}

pub fn op_with_argument_warnings(payload: &Value) -> RpcResult<Value> {
    let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
    let warnings: Vec<String> = payload
        .get("warnings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if warnings.is_empty() {
        return Ok(Value::String(content.to_owned()));
    }
    match serde_json::from_str::<Value>(content) {
        Ok(Value::Object(mut obj)) => {
            if let Some(prior) = obj.get(ARGUMENT_WARNINGS_KEY).cloned() {
                let mut combined: Vec<Value> = match prior {
                    Value::Array(a) => a,
                    other => vec![other],
                };
                combined.extend(warnings.into_iter().map(Value::String));
                obj.insert(ARGUMENT_WARNINGS_KEY.to_owned(), Value::Array(combined));
                // Python json.dumps uses ", " and ": " separators.
                let encoded = py_json_dumps_default(&Value::Object(obj));
                return Ok(Value::String(encoded));
            }
            let body = content.trim_end();
            let trailing = &content[body.len()..];
            let warn_json = py_json_dumps_default(&Value::Array(
                warnings.into_iter().map(Value::String).collect(),
            ));
            let entry = format!("\"{ARGUMENT_WARNINGS_KEY}\": {warn_json}");
            let sep = if obj.is_empty() { "" } else { ", " };
            let prefix = &body[..body.len().saturating_sub(1)];
            Ok(Value::String(format!("{prefix}{sep}{entry}}}{trailing}")))
        }
        _ => {
            let mut out = String::new();
            for w in warnings {
                out.push_str(&format!("Warning: {w}\n"));
            }
            out.push('\n');
            out.push_str(content);
            Ok(Value::String(out))
        }
    }
}

fn py_json_dumps_default(val: &Value) -> String {
    match val {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned()),
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(py_json_dumps_default).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_owned()),
                        py_json_dumps_default(v)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

pub fn op_tool_name_drop_reason(payload: &Value) -> RpcResult<Value> {
    let Some(name) = payload.get("name").and_then(Value::as_str) else {
        return Ok(Value::String("missing".to_owned()));
    };
    if name.is_empty() {
        return Ok(Value::String("missing".to_owned()));
    }
    if name.contains(':') || name.starts_with("__") {
        return Ok(Value::String("internal_artifact".to_owned()));
    }
    let stripped: String = name.chars().filter(|&c| c != '_' && c != '-').collect();
    if stripped.is_empty() || !stripped.chars().all(char::is_alphanumeric) {
        return Ok(Value::String("malformed".to_owned()));
    }
    Ok(Value::Null)
}

pub fn op_with_legacy_insert_position(payload: &Value) -> RpcResult<Value> {
    let positioned = |item: &Value| -> Value {
        if let Some(obj) = item.as_object() {
            let has_op = obj
                .get("operation")
                .map(|v| match v {
                    Value::Null | Value::Bool(false) => false,
                    Value::String(s) => !s.is_empty(),
                    _ => true,
                })
                .unwrap_or(false);
            if obj.contains_key("anchor") && !has_op && !obj.contains_key("position") {
                let mut next = obj.clone();
                next.insert("position".to_owned(), Value::String("after".to_owned()));
                return Value::Object(next);
            }
        }
        item.clone()
    };
    let Some(args) = payload.get("fn_args").and_then(Value::as_object) else {
        return Ok(json!({}));
    };
    if let Some(edits) = args.get("edits").and_then(Value::as_array) {
        let mut next = args.clone();
        next.insert(
            "edits".to_owned(),
            Value::Array(edits.iter().map(positioned).collect()),
        );
        return Ok(Value::Object(next));
    }
    Ok(positioned(&Value::Object(args.clone())))
}

pub fn op_build_repeat_notice(payload: &Value) -> RpcResult<Value> {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let code = payload.get("code").and_then(Value::as_str).unwrap_or("");
    let next_action = payload
        .get("next_action")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut notice = format!(
        " This exact `{tool_name}` call was already refused for the same \
         reason ([{code}]) earlier in this conversation; re-sending it \
         unchanged cannot succeed."
    );
    if !next_action.is_empty() {
        notice.push_str(&format!(" Change the call first: {next_action}"));
    }
    Ok(Value::String(notice))
}

pub fn op_build_rejection_message(payload: &Value) -> RpcResult<Value> {
    let desc = payload.get("descriptor").and_then(Value::as_object);
    let attempted = desc
        .and_then(|d| d.get("attempted"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("?");
    let suggestions: Vec<&str> = desc
        .and_then(|d| d.get("suggestions"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let repeat_count = payload
        .get("repeat_count")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let mut msg = format!(
        "Error: `{attempted}` is not a real tool and was NOT executed. \
         It is not in the list of tools available to you this turn."
    );
    if !suggestions.is_empty() {
        let hint = suggestions
            .iter()
            .map(|s| format!("`{s}`"))
            .collect::<Vec<_>>()
            .join(", ");
        msg.push_str(&format!(
            " Did you mean one of: {hint}? \
             Call only tools from the provided tool list, using their exact names."
        ));
        return Ok(Value::String(msg));
    }
    if repeat_count >= REJECTION_ESCALATE_THRESHOLD {
        if let Some(known) = payload.get("known_tools").and_then(Value::as_array) {
            let mut names: Vec<&str> = known.iter().filter_map(Value::as_str).collect();
            names.sort();
            names.dedup();
            if !names.is_empty() {
                let shown: Vec<String> = names
                    .iter()
                    .take(REJECTION_TOOL_LIST_CAP)
                    .map(|n| format!("`{n}`"))
                    .collect();
                let mut listed = shown.join(", ");
                if names.len() > shown.len() {
                    listed.push_str(&format!(", … (+{} more)", names.len() - shown.len()));
                }
                msg.push_str(&format!(
                    " You have now called this non-existent tool {repeat_count} times — \
                     STOP calling `{attempted}`. The ONLY tools you may call this turn are: \
                     {listed}. Pick one of these exact names, or if none fits, reply to \
                     the user in plain text WITHOUT a tool call."
                ));
                return Ok(Value::String(msg));
            }
        }
    }
    msg.push_str(" Call only tools from the provided tool list, using their exact names.");
    Ok(Value::String(msg))
}

fn canonical_sorted(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut sorted = BTreeMap::new();
            for (k, val) in m {
                sorted.insert(k.clone(), canonical_sorted(val));
            }
            let mut out = Map::new();
            for (k, val) in sorted {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonical_sorted).collect()),
        other => other.clone(),
    }
}

pub fn op_arguments_digest(payload: &Value) -> RpcResult<Value> {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let arguments = payload.get("arguments").cloned().unwrap_or(Value::Null);
    let doc = canonical_sorted(&json!({"name": tool_name, "arguments": arguments}));
    let encoded = serde_json::to_string(&doc).unwrap_or_default();
    let digest = hex::encode(Sha256::digest(encoded.as_bytes()));
    Ok(Value::String(digest))
}
