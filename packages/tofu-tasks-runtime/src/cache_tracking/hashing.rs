//! Pure-Rust prompt-cache hashing & prefix-field diffing.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::crypto::{md5_16, py_json_dumps};
use crate::rpc::RpcError;

pub const PREFIX_FIELD_NAMES: [&str; 7] = [
    "content",
    "reasoning_content",
    "reasoning_details",
    "role",
    "thinking_signature",
    "tool_call_id",
    "tool_calls",
];

fn hash_i64(bytes: &[u8]) -> i64 {
    let digest = Sha256::digest(bytes);
    i64::from_le_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

fn value_is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => py_json_dumps(other, false, false, false),
    }
}

pub fn hash_system_prompt(messages: &[Value]) -> String {
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) == Some("system") {
            let text = match obj.get("content") {
                None => String::new(),
                Some(Value::Array(blocks)) => {
                    let mut buf = String::new();
                    for b in blocks {
                        if let Some(bo) = b.as_object() {
                            if bo.get("type").and_then(Value::as_str) == Some("text") {
                                if let Some(t) = bo.get("text").and_then(Value::as_str) {
                                    buf.push_str(t);
                                }
                            }
                        }
                    }
                    buf
                }
                Some(other) => py_str(other),
            };
            return md5_16(&text);
        }
    }
    String::new()
}

pub fn hash_tools(tools: Option<&Value>) -> String {
    let Some(Value::Array(arr)) = tools else {
        return String::new();
    };
    if arr.is_empty() {
        return String::new();
    }
    md5_16(&py_json_dumps(
        &Value::Array(arr.clone()),
        true,
        false,
        false,
    ))
}

pub fn hash_tools_per_tool(tools: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(Value::Array(arr)) = tools else {
        return out;
    };
    for tool in arr {
        let name = tool
            .get("function")
            .and_then(Value::as_object)
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let digest = md5_16(&py_json_dumps(tool, true, false, false));
        out.insert(name, Value::String(digest));
    }
    out
}

pub fn diff_tool_hashes(old: &Map<String, Value>, new: &Map<String, Value>) -> Vec<String> {
    let mut names = BTreeSet::new();
    for k in old.keys() {
        names.insert(k.as_str());
    }
    for k in new.keys() {
        names.insert(k.as_str());
    }
    let mut changes = Vec::new();
    for name in names {
        match (old.get(name), new.get(name)) {
            (None, Some(_)) => changes.push(format!("+{name}")),
            (Some(_), None) => changes.push(format!("-{name}")),
            (Some(a), Some(b)) if a != b => changes.push(format!("~{name}")),
            _ => {}
        }
    }
    changes
}

pub type PrefixFieldRow = [Option<i64>; 7];

pub fn hash_prefix_fields(messages: &[Value], prefix_count: usize) -> Vec<PrefixFieldRow> {
    if prefix_count == 0 || messages.is_empty() {
        return Vec::new();
    }
    let limit = prefix_count.min(messages.len());
    let mut out = Vec::with_capacity(limit);
    for msg in &messages[..limit] {
        let Some(obj) = msg.as_object() else {
            out.push([None, None, None, Some(hash_i64(b"role:")), None, None, None]);
            continue;
        };
        let content_hash = match obj.get("content") {
            None => Some(hash_i64(b"str:")),
            Some(Value::String(s)) => {
                let mut buf = Vec::with_capacity(4 + s.len());
                buf.extend_from_slice(b"str:");
                buf.extend_from_slice(s.as_bytes());
                Some(hash_i64(&buf))
            }
            Some(Value::Array(blocks)) => {
                let mut parts: Vec<Value> = Vec::new();
                for block in blocks {
                    if let Some(bo) = block.as_object() {
                        let txt = bo.get("text").filter(|v| value_is_truthy(v));
                        let picked = match txt {
                            Some(v) => v.clone(),
                            None => bo
                                .get("type")
                                .cloned()
                                .unwrap_or(Value::String(String::new())),
                        };
                        parts.push(picked);
                    }
                }
                let encoded = py_json_dumps(&Value::Array(parts), false, false, true);
                let mut buf = Vec::with_capacity(5 + encoded.len());
                buf.extend_from_slice(b"list:");
                buf.extend_from_slice(encoded.as_bytes());
                Some(hash_i64(&buf))
            }
            Some(_) => None,
        };

        let tool_calls_hash = match obj.get("tool_calls") {
            Some(Value::Array(tcs)) if !tcs.is_empty() => {
                let mut tp: Vec<Value> = Vec::new();
                for tc in tcs {
                    if let Some(tco) = tc.as_object() {
                        tp.push(
                            tco.get("id")
                                .cloned()
                                .unwrap_or(Value::String(String::new())),
                        );
                        if let Some(fno) = tco.get("function").and_then(Value::as_object) {
                            tp.push(
                                fno.get("name")
                                    .cloned()
                                    .unwrap_or(Value::String(String::new())),
                            );
                            tp.push(
                                fno.get("arguments")
                                    .cloned()
                                    .unwrap_or(Value::String(String::new())),
                            );
                        }
                    }
                }
                let encoded = py_json_dumps(&Value::Array(tp), false, false, true);
                let mut buf = Vec::with_capacity(3 + encoded.len());
                buf.extend_from_slice(b"tc:");
                buf.extend_from_slice(encoded.as_bytes());
                Some(hash_i64(&buf))
            }
            _ => None,
        };

        let rc_hash = obj.get("reasoning_content").and_then(|v| {
            if value_is_truthy(v) {
                let s = py_str(v);
                Some(hash_i64(format!("rc:{s}").as_bytes()))
            } else {
                None
            }
        });
        let rd_hash = obj.get("reasoning_details").and_then(|v| {
            if value_is_truthy(v) {
                let canon = py_json_dumps(v, true, false, true);
                Some(hash_i64(format!("rd:{canon}").as_bytes()))
            } else {
                None
            }
        });
        let role_val = obj.get("role").map(py_str).unwrap_or_default();
        let role_hash = Some(hash_i64(format!("role:{role_val}").as_bytes()));
        let sig_hash = obj.get("thinking_signature").and_then(|v| {
            if value_is_truthy(v) {
                Some(hash_i64(format!("sig:{}", py_str(v)).as_bytes()))
            } else {
                None
            }
        });
        let tcid_hash = obj.get("tool_call_id").and_then(|v| {
            if value_is_truthy(v) {
                Some(hash_i64(format!("tcid:{}", py_str(v)).as_bytes()))
            } else {
                None
            }
        });

        out.push([
            content_hash,
            rc_hash,
            rd_hash,
            role_hash,
            sig_hash,
            tcid_hash,
            tool_calls_hash,
        ]);
    }
    out
}

fn row_values(val: &Value) -> [Value; 7] {
    match val {
        Value::Array(arr) if arr.len() == 7 => [
            arr[0].clone(),
            arr[1].clone(),
            arr[2].clone(),
            arr[3].clone(),
            arr[4].clone(),
            arr[5].clone(),
            arr[6].clone(),
        ],
        Value::Object(map) => [
            map.get(PREFIX_FIELD_NAMES[0])
                .cloned()
                .unwrap_or(Value::Null),
            map.get(PREFIX_FIELD_NAMES[1])
                .cloned()
                .unwrap_or(Value::Null),
            map.get(PREFIX_FIELD_NAMES[2])
                .cloned()
                .unwrap_or(Value::Null),
            map.get(PREFIX_FIELD_NAMES[3])
                .cloned()
                .unwrap_or(Value::Null),
            map.get(PREFIX_FIELD_NAMES[4])
                .cloned()
                .unwrap_or(Value::Null),
            map.get(PREFIX_FIELD_NAMES[5])
                .cloned()
                .unwrap_or(Value::Null),
            map.get(PREFIX_FIELD_NAMES[6])
                .cloned()
                .unwrap_or(Value::Null),
        ],
        _ => [
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ],
    }
}

pub fn is_current_prefix_field_snapshot(snapshot: &[Value]) -> bool {
    let Some(first) = snapshot.first() else {
        return true;
    };
    matches!(first, Value::Array(arr) if arr.len() == 7)
}

pub fn diff_prefix_fields(old: &[Value], new: &[Value], max_report: usize) -> Vec<String> {
    let mut changes = Vec::new();
    let n = old.len().min(new.len());
    for i in 0..n {
        let ov = row_values(&old[i]);
        let nv = row_values(&new[i]);
        for (field_idx, field) in PREFIX_FIELD_NAMES.iter().enumerate() {
            if ov[field_idx] != nv[field_idx] {
                changes.push(format!("msg[{i}].{field}"));
                if changes.len() >= max_report {
                    changes.push("…".into());
                    return changes;
                }
            }
        }
    }
    if old.len() != new.len() {
        changes.push(format!("len {}→{}", old.len(), new.len()));
    }
    changes
}

pub fn first_changed_prefix_index(old: &[Value], new: &[Value]) -> i64 {
    if old.is_empty() && new.is_empty() {
        return -1;
    }
    if !is_current_prefix_field_snapshot(old) || !is_current_prefix_field_snapshot(new) {
        return -1;
    }
    let n = old.len().min(new.len());
    for i in 0..n {
        if row_values(&old[i]) != row_values(&new[i]) {
            return i as i64;
        }
    }
    if old.len() != new.len() {
        return n as i64;
    }
    -1
}

pub fn dispatch_hashing(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "cache.md5" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(md5_16(text)))
        }
        "cache.hash_system_prompt" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::String(hash_system_prompt(msgs)))
        }
        "cache.hash_tools" => Ok(Value::String(hash_tools(payload.get("tools")))),
        "cache.hash_tools_per_tool" => Ok(Value::Object(hash_tools_per_tool(payload.get("tools")))),
        "cache.diff_tool_hashes" => {
            let empty = Map::new();
            let old = payload
                .get("old_hashes")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let new = payload
                .get("new_hashes")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(json!(diff_tool_hashes(old, new)))
        }
        "cache.hash_prefix_fields" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let prefix_count = payload
                .get("prefix_count")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let count = if prefix_count <= 0 {
                0
            } else {
                prefix_count as usize
            };
            let rows = hash_prefix_fields(msgs, count);
            Ok(json!(rows))
        }
        "cache.diff_prefix_fields" => {
            let old = payload
                .get("old")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let new = payload
                .get("new")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let max_report = payload
                .get("max_report")
                .and_then(Value::as_u64)
                .unwrap_or(6) as usize;
            Ok(json!(diff_prefix_fields(old, new, max_report)))
        }
        "cache.first_changed_prefix_index" => {
            let old = payload
                .get("old")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let new = payload
                .get("new")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(json!(first_changed_prefix_index(old, new)))
        }
        _ => Err(RpcError::value(format!("unknown cache hashing op: {op}"))),
    }
}
