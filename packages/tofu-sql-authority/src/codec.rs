//! `_dump` / `_load` and the lossless projection storage codec
//! (`operations_pkg/_common`, `projection_codec`).

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use crate::error::{fail, OpResult, StorageError};
use crate::json;
use crate::session::SqlValue;

pub const STORAGE_PROJECTION_CODEC_KEY: &str = "_tofuStorageProjectionCodec";
pub const STORAGE_PROJECTION_CODEC_VERSION: i64 = 1;

/// Python `==` between two JSON objects without wrapping/cloning into `Value`.
pub fn py_eq_obj(left: &Map<String, Value>, right: &Map<String, Value>) -> bool {
    left.len() == right.len() && left.iter().all(|(key, value)| right.get(key).is_some_and(|other| py_eq(value, other)))
}

/// Python `==` between two JSON-decoded values (`1 == 1.0 == True`).
pub fn py_eq(left: &Value, right: &Value) -> bool {
    fn numeric(value: &Value) -> Option<f64> {
        match value {
            Value::Bool(flag) => Some(*flag as i64 as f64),
            Value::Number(number) => number.as_f64(),
            _ => None,
        }
    }
    match (left, right) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(key, value)| b.get(key).is_some_and(|other| py_eq(value, other)))
        }
        (Value::Array(a), Value::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(x, y)| py_eq(x, y)),
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Null, Value::Null) => true,
        _ => match (numeric(left), numeric(right)) {
            (Some(a), Some(b)) => match (left.as_i64(), right.as_i64()) {
                (Some(x), Some(y)) => x == y,
                _ => a == b,
            },
            _ => false,
        },
    }
}

fn codec_error() -> StorageError {
    StorageError::new("database_integrity", "Stored turn projection encoding is invalid")
}

fn segment_tool_call_id(segment: &Map<String, Value>) -> &str {
    let id = segment.get("id").filter(|value| json::truthy(value)).or_else(|| segment.get("toolCallId"));
    match id {
        Some(Value::String(text)) => text.as_str(),
        _ => "",
    }
}

fn unique_tool_rounds_by_id(tool_rounds: &[Value]) -> HashMap<&str, &Map<String, Value>> {
    let mut indexed: HashMap<&str, &Map<String, Value>> = HashMap::with_capacity(tool_rounds.len());
    let mut duplicates: HashSet<&str> = HashSet::new();
    for candidate in tool_rounds {
        let Value::Object(round) = candidate else { continue };
        let Some(Value::String(id)) = round.get("toolCallId") else { continue };
        if id.is_empty() {
            continue;
        }
        let id = id.as_str();
        if indexed.contains_key(id) {
            duplicates.insert(id);
            continue;
        }
        indexed.insert(id, round);
    }
    for id in duplicates {
        indexed.remove(id);
    }
    indexed
}

fn is_projection_map_shape(map: &Map<String, Value>) -> bool {
    map.get("segments").is_some_and(Value::is_array) && map.get("toolRounds").is_some_and(Value::is_array)
}

pub fn is_projection_shape(value: &Value) -> bool {
    matches!(value, Value::Object(map) if is_projection_map_shape(map))
}

fn sorted(map: Map<String, Value>) -> Map<String, Value> {
    if map.len() <= 1 {
        return map;
    }
    let mut already_sorted = true;
    let mut prev: Option<&[u8]> = None;
    for key in map.keys() {
        let kb = key.as_bytes();
        if let Some(p) = prev {
            if p > kb {
                already_sorted = false;
                break;
            }
        }
        prev = Some(kb);
    }
    if already_sorted {
        return map;
    }
    let len = map.len();
    let mut entries: Vec<(String, Value)> = Vec::with_capacity(len);
    entries.extend(map);
    entries.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut out = Map::with_capacity(len);
    for (k, v) in entries {
        out.insert(k, v);
    }
    out
}

/// The public projection used the reserved codec namespace.
#[derive(Debug)]
pub struct ReservedCodecKey;

fn encode_projection_map(map: &Map<String, Value>) -> Result<Option<Value>, ReservedCodecKey> {
    if !is_projection_map_shape(map) {
        return Ok(None);
    }
    if map.contains_key(STORAGE_PROJECTION_CODEC_KEY) {
        return Err(ReservedCodecKey);
    }
    let segments = map["segments"].as_array().expect("segments");
    let tool_rounds = unique_tool_rounds_by_id(map["toolRounds"].as_array().expect("toolRounds"));
    let mut counts: HashMap<&str, usize> = HashMap::with_capacity(segments.len());
    for candidate in segments {
        if let Value::Object(segment) = candidate {
            let id = segment_tool_call_id(segment);
            if !id.is_empty() {
                *counts.entry(id).or_default() += 1;
            }
        }
    }
    let mut encoded_segments: Option<Vec<Value>> = None;
    let mut references = Vec::new();
    for (index, candidate) in segments.iter().enumerate() {
        let Value::Object(segment) = candidate else { continue };
        let id = segment_tool_call_id(segment);
        if counts.get(id) != Some(&1) {
            continue;
        }
        let Some(round) = tool_rounds.get(id) else { continue };
        let input_from_round = segment.contains_key("input")
            && round.contains_key("toolArgs")
            && py_eq(&segment["input"], &round["toolArgs"]);
        let result = segment.get("result");
        let content_from_round = matches!(result, Some(Value::Object(result))
            if result.contains_key("content") && round.contains_key("toolContent")
            && py_eq(&result["content"], &round["toolContent"]));
        if !input_from_round && !content_from_round {
            continue;
        }
        let encoded = encoded_segments.get_or_insert_with(|| segments.clone());
        let mut encoded_segment = segment.clone();
        let mut reference = Map::new();
        reference.insert("segmentIndex".into(), Value::from(index as i64));
        reference.insert("toolCallId".into(), Value::String(id.to_owned()));
        if input_from_round {
            encoded_segment.shift_remove("input");
            reference.insert("inputFromToolRound".into(), Value::Bool(true));
        }
        if content_from_round {
            let mut encoded_result = result.and_then(Value::as_object).cloned().unwrap_or_default();
            encoded_result.shift_remove("content");
            encoded_segment.insert("result".into(), Value::Object(encoded_result));
            reference.insert("resultContentFromToolRound".into(), Value::Bool(true));
        }
        encoded[index] = Value::Object(encoded_segment);
        references.push(Value::Object(reference));
    }
    let Some(encoded_segments) = encoded_segments else { return Ok(None) };
    if references.is_empty() {
        return Ok(None);
    }
    let mut encoded = map.clone();
    encoded.insert("segments".into(), Value::Array(encoded_segments));
    let mut codec = Map::new();
    codec.insert("version".into(), Value::from(STORAGE_PROJECTION_CODEC_VERSION));
    codec.insert("segmentToolRoundReferences".into(), Value::Array(references));
    encoded.insert(STORAGE_PROJECTION_CODEC_KEY.into(), Value::Object(codec));
    Ok(Some(Value::Object(encoded)))
}

/// `encode_projection_for_storage`; `Ok(None)` keeps the projection verbatim.
pub fn encode_projection(projection: &Value) -> Result<Option<Value>, ReservedCodecKey> {
    let Value::Object(map) = projection else { return Ok(None) };
    encode_projection_map(map)
}

/// `decode_projection_from_storage`.
pub fn decode_projection(projection: Value) -> Result<Value, StorageError> {
    let Value::Object(mut map) = projection else { return Ok(projection) };
    if !map.contains_key(STORAGE_PROJECTION_CODEC_KEY) {
        return Ok(Value::Object(map));
    }
    if !is_projection_map_shape(&map) {
        return Err(codec_error()); // projection shape is missing
    }
    let Some(Value::Object(codec)) = map.shift_remove(STORAGE_PROJECTION_CODEC_KEY) else {
        return Err(codec_error()); // codec envelope
    };
    if json::as_strict_int(codec.get("version").unwrap_or(&Value::Null)) != Some(STORAGE_PROJECTION_CODEC_VERSION)
        || matches!(codec.get("version"), Some(Value::Bool(_)))
    {
        return Err(codec_error()); // unsupported codec version
    }
    let Some(Value::Array(mut decoded_segments)) = map.shift_remove("segments") else {
        return Err(codec_error()); // projection segments must be a list
    };
    let references = match codec.get("segmentToolRoundReferences") {
        Some(Value::Array(references)) if !references.is_empty() && references.len() <= decoded_segments.len() => {
            references
        }
        _ => return Err(codec_error()), // reference list is invalid
    };
    let Some(tool_rounds_raw) = map.get("toolRounds").and_then(Value::as_array) else {
        return Err(codec_error()); // projection toolRounds must be a list
    };
    let tool_rounds = unique_tool_rounds_by_id(tool_rounds_raw);
    let mut seen_indexes = HashSet::with_capacity(references.len());
    let mut seen_ids: HashSet<&str> = HashSet::with_capacity(references.len());
    for reference in references {
        let Value::Object(reference) = reference else {
            return Err(codec_error()); // reference
        };
        let index = match reference.get("segmentIndex") {
            Some(Value::Number(number)) => number.as_i64(),
            _ => None,
        };
        let Some(index) = index.filter(|i| *i >= 0 && (*i as usize) < decoded_segments.len()) else {
            return Err(codec_error()); // segment index
        };
        if !seen_indexes.insert(index) {
            return Err(codec_error()); // segment index
        }
        let id = match reference.get("toolCallId") {
            Some(Value::String(id)) if !id.is_empty() && !seen_ids.contains(id.as_str()) => id.as_str(),
            _ => return Err(codec_error()), // tool-call identity
        };
        seen_ids.insert(id);
        let Value::Object(segment) = &mut decoded_segments[index as usize] else {
            return Err(codec_error()); // segment identity
        };
        if segment_tool_call_id(segment) != id {
            return Err(codec_error()); // segment identity
        }
        let Some(round) = tool_rounds.get(id) else {
            return Err(codec_error()); // tool round
        };
        let restore_input = reference.get("inputFromToolRound") == Some(&Value::Bool(true));
        let restore_content = reference.get("resultContentFromToolRound") == Some(&Value::Bool(true));
        if !restore_input && !restore_content {
            return Err(codec_error()); // no restorable field
        }
        if restore_input && !segment.contains_key("input") {
            let Some(args) = round.get("toolArgs") else {
                return Err(codec_error()); // tool args
            };
            segment.insert("input".into(), args.clone());
        }
        if restore_content {
            let Some(Value::Object(result)) = segment.get_mut("result") else {
                return Err(codec_error()); // segment result
            };
            if !result.contains_key("content") {
                let Some(content) = round.get("toolContent") else {
                    return Err(codec_error()); // tool result
                };
                result.insert("content".into(), content.clone());
            }
            let taken = std::mem::take(result);
            *result = sorted(taken);
        }
        let taken = std::mem::take(segment);
        *segment = sorted(taken);
    }
    map.insert("segments".into(), Value::Array(decoded_segments));
    Ok(Value::Object(sorted(map)))
}

/// `_dump(value)`: orjson sorted bytes of the storage-encoded projection,
/// bound as a BLOB like Python's `JsonBytes`.
pub fn dump(value: &Value) -> OpResult<Vec<u8>> {
    match encode_projection(value) {
        Ok(Some(encoded)) => Ok(json::dumps_sorted(&encoded)),
        Ok(None) => Ok(json::dumps_sorted(value)),
        Err(ReservedCodecKey) => fail("database_protocol_error", "Projection storage encoding is invalid"),
    }
}

/// `_dump(map)` without cloning `Map<String, Value>` into a temporary `Value::Object`.
pub fn dump_map(map: &Map<String, Value>) -> OpResult<Vec<u8>> {
    match encode_projection_map(map) {
        Ok(Some(encoded)) => Ok(json::dumps_sorted(&encoded)),
        Ok(None) => Ok(json::dumps_map_sorted(map)),
        Err(ReservedCodecKey) => fail("database_protocol_error", "Projection storage encoding is invalid"),
    }
}

pub fn dump_param(value: &Value) -> OpResult<SqlValue> {
    Ok(SqlValue::JsonBytes(dump(value)?))
}

pub fn dump_map_param(map: &Map<String, Value>) -> OpResult<SqlValue> {
    Ok(SqlValue::JsonBytes(dump_map(map)?))
}

/// `_load(column)`: decode stored JSON text/bytes and hydrate projections.
pub fn load(value: &SqlValue) -> OpResult<Value> {
    let decoded = match value {
        SqlValue::Null => return Ok(Value::Null),
        SqlValue::Bool(flag) => return Ok(Value::Bool(*flag)),
        SqlValue::Integer(integer) => return Ok(Value::from(*integer)),
        SqlValue::Real(real) => return Ok(json::float_value(*real)),
        SqlValue::Text(text) => json::loads(text.as_bytes()),
        SqlValue::Blob(bytes) | SqlValue::JsonBytes(bytes) => json::loads(bytes),
    };
    let decoded = match decoded {
        Ok(decoded) => decoded,
        Err(_) => return crate::error::internal("orjson.JSONDecodeError"),
    };
    Ok(decode_projection(decoded)?)
}

/// `_load` of an already decoded value (PostgreSQL/in-memory hand-off).
pub fn load_value(value: Value) -> OpResult<Value> {
    Ok(decode_projection(value)?)
}

/// `_wire_document` for one `bytes` value: `{"$bytes": base64}`.
pub fn wire_bytes(bytes: &[u8]) -> Value {
    use base64::Engine;
    let mut map = Map::new();
    map.insert("$bytes".into(), Value::String(base64::engine::general_purpose::STANDARD.encode(bytes)));
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn projection_round_trip_interns_and_restores() {
        let projection = json!({
            "segments": [{"type": "tool", "id": "c1", "input": {"a": 1}, "result": {"content": "x", "ok": true}}],
            "toolRounds": [{"toolCallId": "c1", "toolArgs": {"a": 1}, "toolContent": "x"}],
        });
        let stored = dump(&projection).unwrap();
        let text = String::from_utf8(stored.clone()).unwrap();
        assert!(text.contains(STORAGE_PROJECTION_CODEC_KEY));
        assert!(!text.contains("\"input\""));
        let loaded = load(&SqlValue::Blob(stored)).unwrap();
        assert!(py_eq(&loaded, &projection));
    }

    #[test]
    fn python_equality_is_numeric() {
        assert!(py_eq(&json!(1), &json!(1.0)));
        assert!(py_eq(&json!(true), &json!(1)));
        assert!(!py_eq(&json!("1"), &json!(1)));
    }

    #[test]
    #[ignore = "perf benchmark"]
    fn bench_decode_projection_large() {
        use std::time::Instant;

        let payload_text = "x".repeat(16 * 1024);
        let mut segments = Vec::with_capacity(100);
        let mut tool_rounds = Vec::with_capacity(100);
        for i in 0..100usize {
            let cid = format!("call-{i:04}");
            segments.push(json!({
                "type": "tool",
                "id": cid,
                "name": "read_file",
                "input": {"path": format!("/repo/src/file_{i}.rs"), "start": 1, "end": 400},
                "result": {"ok": true, "content": payload_text},
            }));
            tool_rounds.push(json!({
                "toolCallId": cid,
                "toolName": "read_file",
                "toolArgs": {"path": format!("/repo/src/file_{i}.rs"), "start": 1, "end": 400},
                "toolContent": payload_text,
            }));
        }
        let projection = json!({
            "role": "assistant",
            "content": "Completed inspecting all files.".repeat(200),
            "segments": segments,
            "toolRounds": tool_rounds,
        });
        let stored_bytes = dump(&projection).unwrap();
        let encoded_val = json::loads(&stored_bytes).unwrap();

        let iters = 50usize;
        let mut total_ms = 0.0f64;
        let mut last_seg_len = 0usize;
        for _ in 0..iters {
            let input = encoded_val.clone();
            let start = Instant::now();
            let decoded = decode_projection(input).unwrap();
            total_ms += start.elapsed().as_secs_f64() * 1000.0;
            last_seg_len = decoded["segments"].as_array().unwrap().len();
        }
        assert_eq!(last_seg_len, 100);
        eprintln!(
            "[BENCH] tofu-sql-authority::codec::decode_projection (100 tool segs, {}B stored): {:.3} ms/call",
            stored_bytes.len(),
            total_ms / iters as f64
        );
    }
}
