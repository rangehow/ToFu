//! Schema-guided broken object-array salvage.

use std::collections::{HashMap, HashSet};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::RpcResult;

fn is_free_text_item_key(k: &str) -> bool {
    matches!(
        k,
        "search"
            | "replace"
            | "content"
            | "anchor"
            | "new_string"
            | "old_string"
            | "new_content"
            | "body"
            | "text"
            | "code"
    )
}

fn quoted_string_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""((?:[^"\\]|\\.)*)""#).expect("static regex"))
}

fn number_frag_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"-?\d+(?:\.\d+)?").expect("static regex"))
}

pub fn parse_value_fragment(frag: &str, json_type: &str) -> Option<Value> {
    if json_type == "string" {
        if let Some(caps) = quoted_string_re().captures(frag) {
            let inner = caps
                .get(1)
                .map(|m| m.as_str())
                .unwrap_or("")
                .replace("\\\"", "\"")
                .replace("\\\\", "\\");
            return Some(Value::String(inner));
        }
        let stripped = frag.trim().trim_start_matches('"');
        let cut = stripped
            .split(['"', ']', ',', '}'])
            .next()
            .unwrap_or("")
            .trim();
        return if cut.is_empty() {
            None
        } else {
            Some(Value::String(cut.to_owned()))
        };
    }
    if matches!(json_type, "integer" | "number") {
        let m = number_frag_re().find(frag)?;
        let raw = m.as_str();
        if json_type == "integer" && !raw.contains('.') {
            return raw.parse::<i64>().ok().map(|n| json!(n));
        }
        return raw
            .parse::<f64>()
            .ok()
            .and_then(|f| serde_json::Number::from_f64(f).map(Value::Number));
    }
    if json_type == "boolean" {
        let low = frag.to_ascii_lowercase();
        let t = low.find("true");
        let f = low.find("false");
        return match (t, f) {
            (None, None) => None,
            (Some(_), None) => Some(Value::Bool(true)),
            (None, Some(_)) => Some(Value::Bool(false)),
            (Some(ti), Some(fi)) => Some(Value::Bool(ti < fi)),
        };
    }
    None
}

pub fn salvage_object_array(
    raw: &str,
    item_types: &HashMap<String, String>,
    required: &HashSet<String>,
) -> Option<Vec<Value>> {
    if item_types.is_empty() {
        return None;
    }
    let mut keys: Vec<String> = item_types.keys().map(|k| regex::escape(k)).collect();
    keys.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    let pat = format!(r#""({})"\s*:?"#, keys.join("|"));
    let key_re = Regex::new(&pat).ok()?;
    let matches: Vec<(usize, usize, String)> = key_re
        .captures_iter(raw)
        .filter_map(|c| {
            let full = c.get(0)?;
            let key = c.get(1)?.as_str().to_owned();
            Some((full.start(), full.end(), key))
        })
        .collect();
    if matches.is_empty() {
        return None;
    }

    let mut records: Vec<Map<String, Value>> = Vec::new();
    let mut cur: Map<String, Value> = Map::new();
    for (idx, (_, end, k)) in matches.iter().enumerate() {
        let val_end = if idx + 1 < matches.len() {
            matches[idx + 1].0
        } else {
            raw.len()
        };
        let Some(jtype) = item_types.get(k) else {
            continue;
        };
        let Some(val) = parse_value_fragment(&raw[*end..val_end], jtype) else {
            continue;
        };
        if cur.contains_key(k) {
            records.push(std::mem::take(&mut cur));
        }
        cur.insert(k.clone(), val);
    }
    if !cur.is_empty() {
        records.push(cur);
    }
    let kept: Vec<Value> = records
        .into_iter()
        .filter(|r| required.iter().all(|req| r.contains_key(req)))
        .map(Value::Object)
        .collect();
    if kept.is_empty() {
        None
    } else {
        Some(kept)
    }
}

pub fn try_schema_array_salvage(
    value: &str,
    item_types: &HashMap<String, String>,
    required: &HashSet<String>,
) -> Option<Vec<Value>> {
    if item_types.keys().any(|k| is_free_text_item_key(k)) {
        return None;
    }
    if !value.contains('"') {
        return None;
    }
    salvage_object_array(value, item_types, required)
}

pub fn op_parse_value_fragment(payload: &Value) -> RpcResult<Value> {
    let frag = payload.get("frag").and_then(Value::as_str).unwrap_or("");
    let jt = payload
        .get("json_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    match parse_value_fragment(frag, jt) {
        Some(v) => Ok(json!({"found": true, "value": v})),
        None => Ok(json!({"found": false, "value": Value::Null})),
    }
}

fn extract_item_schema(payload: &Value) -> (HashMap<String, String>, HashSet<String>) {
    let item_types: HashMap<String, String> = payload
        .get("item_types")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let required: HashSet<String> = payload
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    (item_types, required)
}

pub fn op_salvage_object_array(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    let (item_types, required) = extract_item_schema(payload);
    Ok(match salvage_object_array(raw, &item_types, &required) {
        Some(recs) => Value::Array(recs),
        None => Value::Null,
    })
}

pub fn op_try_schema_array_salvage(payload: &Value) -> RpcResult<Value> {
    let value = payload.get("value").and_then(Value::as_str).unwrap_or("");
    let (item_types, required) = extract_item_schema(payload);
    Ok(
        match try_schema_array_salvage(value, &item_types, &required) {
            Some(recs) => Value::Array(recs),
            None => Value::Null,
        },
    )
}
