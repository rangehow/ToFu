//! Content-free transformation lineage tracking (`lib/llm_sanitize/lineage.py`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::py_compat::{py_char_slice, py_char_slice_clamped, py_truthy, sha256_hex};

pub const SPAN_FIELD: &str = "_contextLineageSpans";

pub struct MergeContentShape {
    pub old_is_list: bool,
    pub new_is_list: bool,
    pub old_len: usize,
    pub old_truthy: bool,
    pub new_truthy: bool,
}

pub fn part_text(part: &Value) -> Option<&str> {
    match part {
        Value::String(s) => Some(s.as_str()),
        Value::Object(obj) => {
            let kind = obj.get("type").and_then(Value::as_str)?;
            if matches!(kind, "text" | "input_text" | "output_text") {
                obj.get("text").and_then(Value::as_str)
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn text_parts(content: Option<&Value>) -> Vec<(usize, String)> {
    let Some(val) = content else {
        return Vec::new();
    };
    match val {
        Value::Array(parts) => parts
            .iter()
            .enumerate()
            .filter_map(|(i, p)| part_text(p).map(|t| (i, t.to_owned())))
            .collect(),
        other => part_text(other)
            .map(|t| vec![(0, t.to_owned())])
            .unwrap_or_default(),
    }
}

pub fn span_hash(text: &str) -> String {
    sha256_hex(text.as_bytes())
}

pub fn location_value(
    message: Option<usize>,
    part: usize,
    start: usize,
    end: usize,
    region: &str,
) -> Value {
    json!({
        "region": region,
        "message": message,
        "part": part,
        "start": start,
        "end": end,
    })
}

fn receipt_hash(receipt: &Map<String, Value>) -> Option<String> {
    let value = receipt.get("hash").and_then(Value::as_str)?;
    if value.len() == 16
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Some(value.to_owned())
    } else {
        None
    }
}

/// Shift right-side spans during same-role concatenation.
pub fn merge_spans_values(
    left_spans: &[Value],
    right_spans: &[Value],
    shape: &MergeContentShape,
) -> Option<Vec<Value>> {
    if left_spans.is_empty() && right_spans.is_empty() {
        return None;
    }
    let mut combined = Vec::with_capacity(left_spans.len() + right_spans.len());
    combined.extend_from_slice(left_spans);
    let part_shift = if shape.old_is_list {
        shape.old_len
    } else {
        usize::from(shape.old_truthy)
    };
    let text_offset = shape.old_len
        + if shape.old_truthy && shape.new_truthy {
            2
        } else {
            0
        };
    for span_val in right_spans {
        let Some(span_obj) = span_val.as_object() else {
            combined.push(span_val.clone());
            continue;
        };
        let mut shifted = span_obj.clone();
        if shape.old_is_list || shape.new_is_list {
            let part = span_obj.get("part").and_then(Value::as_u64).unwrap_or(0) as usize;
            shifted.insert("part".to_owned(), json!(part + part_shift));
        } else {
            let start = span_obj.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
            let end = span_obj.get("end").and_then(Value::as_u64).unwrap_or(0) as usize;
            shifted.insert("start".to_owned(), json!(start + text_offset));
            shifted.insert("end".to_owned(), json!(end + text_offset));
        }
        combined.push(Value::Object(shifted));
    }
    Some(combined)
}

/// Merge `_contextLineageSpans` from `right` into `left` after content concat.
pub fn merge_spans_into_map(
    left: &mut Map<String, Value>,
    right: &Map<String, Value>,
    old_content: &Value,
    new_content: &Value,
) {
    let left_spans = left
        .get(SPAN_FIELD)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let right_spans = right
        .get(SPAN_FIELD)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let old_len = match old_content {
        Value::Array(items) => items.len(),
        Value::String(s) => s.chars().count(),
        _ => 0,
    };
    let shape = MergeContentShape {
        old_is_list: old_content.is_array(),
        new_is_list: new_content.is_array(),
        old_len,
        old_truthy: py_truthy(Some(old_content)),
        new_truthy: py_truthy(Some(new_content)),
    };
    if let Some(combined) = merge_spans_values(left_spans, right_spans, &shape) {
        left.insert(SPAN_FIELD.to_owned(), Value::Array(combined));
    }
}

/// Update lineage spans in place for exact `text.replace(old, new)`.
pub fn replace_spans_in_place(spans: &mut [Value], part: usize, text: &str, old: &str, new: &str) {
    if old.is_empty() {
        return;
    }
    let old_chars = old.chars().count();
    let new_chars = new.chars().count();
    let delta: isize = new_chars as isize - old_chars as isize;

    let mut edits: Vec<(usize, usize)> = Vec::new();
    let mut byte_cursor = 0usize;
    let mut char_cursor = 0usize;
    while let Some(rel) = text[byte_cursor..].find(old) {
        let match_byte = byte_cursor + rel;
        char_cursor += text[byte_cursor..match_byte].chars().count();
        let match_start = char_cursor;
        let match_end = match_start + old_chars;
        edits.push((match_start, match_end));
        byte_cursor = match_byte + old.len();
        char_cursor = match_end;
    }

    for span_val in spans.iter_mut() {
        let Some(span) = span_val.as_object_mut() else {
            continue;
        };
        let span_part = span.get("part").and_then(Value::as_u64).map(|v| v as usize);
        if span_part != Some(part) {
            continue;
        }
        let has_hash = span
            .get("spanHash")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !has_hash {
            continue;
        }
        let start = span.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
        let end = span.get("end").and_then(Value::as_u64).unwrap_or(0) as usize;

        if edits
            .iter()
            .any(|&(a, b)| (a < start && start < b) || (a < end && end < b))
        {
            span.insert("spanHash".to_owned(), Value::String(String::new()));
            continue;
        }
        let start_before = edits.iter().filter(|&&(_, b)| b <= start).count() as isize;
        let end_before = edits.iter().filter(|&&(_, b)| b <= end).count() as isize;
        let new_start = (start as isize + delta * start_before).max(0) as usize;
        let new_end = (end as isize + delta * end_before).max(0) as usize;
        let sliced = py_char_slice_clamped(text, start, end);
        let rewritten = sliced.replace(old, new);
        span.insert("start".to_owned(), json!(new_start));
        span.insert("end".to_owned(), json!(new_end));
        span.insert("spanHash".to_owned(), Value::String(span_hash(&rewritten)));
    }
}

pub fn op_span_hash(payload: &Value) -> CoreUtilsResult<Value> {
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("text must be a str"))?;
    Ok(Value::String(span_hash(text)))
}

pub fn op_text_parts(payload: &Value) -> CoreUtilsResult<Value> {
    let parts: Vec<Value> = text_parts(payload.get("content"))
        .into_iter()
        .map(|(i, t)| json!([i, t]))
        .collect();
    Ok(Value::Array(parts))
}

pub fn op_slice_part_text(payload: &Value) -> CoreUtilsResult<Value> {
    let part = payload.get("part").unwrap_or(&Value::Null);
    let start = payload.get("start").and_then(Value::as_u64);
    let end = payload.get("end").and_then(Value::as_u64);
    let (Some(start), Some(end)) = (start, end) else {
        return Ok(json!({"text": null, "slice": null}));
    };
    let start = start as usize;
    let end = end as usize;
    let Some(text) = part_text(part) else {
        return Ok(json!({"text": null, "slice": null}));
    };
    let Some(slice) = py_char_slice(text, start, end) else {
        return Ok(json!({"text": null, "slice": null}));
    };
    Ok(json!({
        "text": text,
        "slice": slice,
    }))
}

pub fn op_merge_spans(payload: &Value) -> CoreUtilsResult<Value> {
    let left_spans = payload
        .get("left_spans")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let right_spans = payload
        .get("right_spans")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let shape = if let (Some(ol), Some(nl)) = (
        payload.get("old_is_list").and_then(Value::as_bool),
        payload.get("new_is_list").and_then(Value::as_bool),
    ) {
        MergeContentShape {
            old_is_list: ol,
            new_is_list: nl,
            old_len: payload.get("old_len").and_then(Value::as_u64).unwrap_or(0) as usize,
            old_truthy: payload
                .get("old_truthy")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            new_truthy: payload
                .get("new_truthy")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    } else {
        let old_c = payload.get("old_content").unwrap_or(&Value::Null);
        let new_c = payload.get("new_content").unwrap_or(&Value::Null);
        let old_len = match old_c {
            Value::Array(a) => a.len(),
            Value::String(s) => s.chars().count(),
            _ => 0,
        };
        MergeContentShape {
            old_is_list: old_c.is_array(),
            new_is_list: new_c.is_array(),
            old_len,
            old_truthy: py_truthy(Some(old_c)),
            new_truthy: py_truthy(Some(new_c)),
        }
    };
    Ok(match merge_spans_values(left_spans, right_spans, &shape) {
        Some(combined) => Value::Array(combined),
        None => Value::Null,
    })
}

pub fn op_replace_spans(payload: &Value) -> CoreUtilsResult<Value> {
    let mut spans = payload
        .get("spans")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::type_error("spans must be a list"))?
        .clone();
    let part = payload
        .get("part")
        .and_then(Value::as_u64)
        .ok_or_else(|| CoreUtilsError::type_error("part must be an integer"))?
        as usize;
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("text must be a str"))?;
    let old = payload
        .get("old")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("old must be a str"))?;
    let new = payload
        .get("new")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("new must be a str"))?;
    replace_spans_in_place(&mut spans, part, text, old, new);
    Ok(Value::Array(spans))
}

/// Seed canonical `MessageLineage` source entries and per-message transient spans.
pub fn op_lineage_seed(payload: &Value) -> CoreUtilsResult<Value> {
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::type_error("entries must be a list"))?;

    let mut sources: Vec<Value> = Vec::new();
    let mut message_spans: Vec<Value> = Vec::new();

    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let input_index = obj.get("input_index").and_then(Value::as_u64).unwrap_or(0) as usize;
        let clean_index = obj.get("clean_index").and_then(Value::as_u64).unwrap_or(0) as usize;
        let metadata = obj
            .get("context_blocks")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut spans_for_msg: Vec<Value> = Vec::new();

        if let Some(sections) = obj.get("sections").and_then(Value::as_array) {
            for sec in sections {
                let Some(sobj) = sec.as_object() else {
                    continue;
                };
                let Some(sec_id) = sobj.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let Some(sec_hash) = sobj.get("content_hash").and_then(Value::as_str) else {
                    continue;
                };
                let Some(digest) = sobj.get("span_hash").and_then(Value::as_str) else {
                    continue;
                };
                let part = sobj.get("part").and_then(Value::as_u64).unwrap_or(0) as usize;
                let start = sobj.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
                let end = sobj.get("end").and_then(Value::as_u64).unwrap_or(0) as usize;

                let rhash = metadata
                    .iter()
                    .filter_map(Value::as_object)
                    .find(|row| row.get("id").and_then(Value::as_str) == Some(sec_id))
                    .and_then(receipt_hash);

                let ordinal = sources.len();
                spans_for_msg.push(json!({
                    "source": ordinal,
                    "part": part,
                    "start": start,
                    "end": end,
                    "spanHash": digest,
                }));
                sources.push(json!({
                    "id": sec_id,
                    "hash": sec_hash,
                    "evidence": "managed_carrier",
                    "receiptHash": rhash,
                    "input": location_value(Some(input_index), part, start, end, "messages"),
                    "spanHash": digest,
                    "status": "located",
                }));
            }
        }

        seed_event_receipt(obj, input_index, &mut sources, &mut spans_for_msg);

        if !spans_for_msg.is_empty() {
            message_spans.push(json!({
                "clean_index": clean_index,
                "spans": spans_for_msg,
            }));
        }
    }

    Ok(json!({
        "sources": sources,
        "message_spans": message_spans,
    }))
}

fn seed_event_receipt(
    obj: &Map<String, Value>,
    input_index: usize,
    sources: &mut Vec<Value>,
    spans_for_msg: &mut Vec<Value>,
) {
    if !obj
        .get("content_is_str")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return;
    }
    let Some(receipt) = obj.get("context_injection").and_then(Value::as_object) else {
        return;
    };
    let Some(rid) = receipt
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    if obj.get("context_injection_id").and_then(Value::as_str) != Some(rid) {
        return;
    }
    let Some(digest) = obj.get("event_span_hash").and_then(Value::as_str) else {
        return;
    };
    let content_len = obj.get("content_len").and_then(Value::as_u64).unwrap_or(0) as usize;
    let event_id = receipt
        .get("eventId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let short_hash = if digest.len() >= 16 {
        &digest[..16]
    } else {
        digest
    };
    let rhash = receipt_hash(receipt);
    let ordinal = sources.len();
    spans_for_msg.push(json!({
        "source": ordinal,
        "part": 0,
        "start": 0,
        "end": content_len,
        "spanHash": digest,
    }));
    sources.push(json!({
        "id": rid,
        "eventId": event_id,
        "hash": short_hash,
        "receiptHash": rhash,
        "evidence": "event_receipt",
        "input": location_value(Some(input_index), 0, 0, content_len, "messages"),
        "spanHash": digest,
        "status": "located",
    }));
}

/// Apply one `MessageLineage.observe(stage, messages)` step in Rust.
pub fn op_lineage_observe(payload: &Value) -> CoreUtilsResult<Value> {
    let mut sources = payload
        .get("sources")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::type_error("sources must be a list"))?
        .clone();
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("stage must be a str"))?;
    let observations = payload
        .get("observations")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::type_error("observations must be a list"))?;

    let mut seen: HashSet<usize> = HashSet::new();
    for obs in observations {
        let Some(obs_obj) = obs.as_object() else {
            continue;
        };
        let msg_index = obs_obj.get("message").and_then(Value::as_u64).unwrap_or(0) as usize;
        let Some(spans) = obs_obj.get("spans").and_then(Value::as_array) else {
            continue;
        };
        for span in spans {
            let Some(sobj) = span.as_object() else {
                continue;
            };
            let Some(ordinal) = sobj
                .get("source")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
            else {
                continue;
            };
            let Some(row) = sources.get_mut(ordinal).and_then(Value::as_object_mut) else {
                continue;
            };
            if row.get("status").and_then(Value::as_str) != Some("located") {
                continue;
            }
            let expected_hash = sobj.get("spanHash").and_then(Value::as_str);
            let actual_hash = sobj.get("actualHash").and_then(Value::as_str);
            let (Some(exp), Some(act)) = (expected_hash, actual_hash) else {
                continue;
            };
            if exp != act {
                continue;
            }
            let part = sobj.get("part").and_then(Value::as_u64).unwrap_or(0) as usize;
            let start = sobj.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
            let end = sobj.get("end").and_then(Value::as_u64).unwrap_or(0) as usize;

            seen.insert(ordinal);
            if row.get("spanHash").and_then(Value::as_str) != Some(exp)
                && !row.contains_key("changedAt")
            {
                row.insert("changedAt".to_owned(), Value::String(stage.to_owned()));
            }
            row.insert("spanHash".to_owned(), Value::String(exp.to_owned()));
            row.insert(
                "output".to_owned(),
                location_value(Some(msg_index), part, start, end, "messages"),
            );
        }
    }

    for (ordinal, row_val) in sources.iter_mut().enumerate() {
        let Some(row) = row_val.as_object_mut() else {
            continue;
        };
        if row.get("status").and_then(Value::as_str) == Some("located") && !seen.contains(&ordinal)
        {
            row.insert("status".to_owned(), json!("unmapped"));
            row.insert("lostAt".to_owned(), Value::String(stage.to_owned()));
            row.shift_remove("output");
        }
    }

    Ok(Value::Array(sources))
}

/// Apply `verify_lineage(trace, document, stage)` using pre-checked observed hashes.
pub fn op_verify_lineage(payload: &Value) -> CoreUtilsResult<Value> {
    let mut sources = payload
        .get("sources")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::type_error("sources must be a list"))?
        .clone();
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("stage must be a str"))?;
    let observed_hashes = payload
        .get("observed_hashes")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::type_error("observed_hashes must be a dict"))?;

    for (ordinal, row_val) in sources.iter_mut().enumerate() {
        let Some(row) = row_val.as_object_mut() else {
            continue;
        };
        if row.get("status").and_then(Value::as_str) != Some("located") {
            continue;
        }
        let key = ordinal.to_string();
        let observed = observed_hashes.get(&key).and_then(Value::as_str);
        let expected = row.get("spanHash").and_then(Value::as_str);
        if observed.is_none() || observed != expected {
            row.insert("status".to_owned(), json!("unmapped"));
            row.insert("lostAt".to_owned(), Value::String(stage.to_owned()));
            row.shift_remove("output");
        }
    }

    Ok(Value::Array(sources))
}

/// Compute `ProjectionLineage.emit` candidate range mappings in Rust.
pub fn op_projection_emit(payload: &Value) -> CoreUtilsResult<Value> {
    let source_content = payload.get("source_content");
    let target_content = payload.get("target_content");
    let sources = payload
        .get("sources")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::type_error("sources must be a list"))?;
    let message = payload
        .get("message")
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    let region = payload
        .get("region")
        .and_then(Value::as_str)
        .unwrap_or("messages");
    let part_offset = payload
        .get("part_offset")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;

    let old_parts = text_parts(source_content);
    let new_parts = text_parts(target_content);
    let new_text: HashMap<usize, &str> = new_parts
        .iter()
        .map(|(idx, text)| (*idx, text.as_str()))
        .collect();

    let mut positions: HashMap<usize, (usize, usize)> = HashMap::new();
    let collapsed_str = target_content.and_then(Value::as_str).filter(|&tstr| {
        let joined: String = old_parts.iter().map(|(_, t)| t.as_str()).collect();
        joined == tstr
    });
    if collapsed_str.is_some() {
        let mut offset = 0usize;
        for (part, text) in &old_parts {
            positions.insert(*part, (0, offset));
            offset += text.chars().count();
        }
    } else if old_parts.len() == new_parts.len() {
        for ((part, old), (target_part, new)) in old_parts.iter().zip(new_parts.iter()) {
            if old == new {
                positions.insert(*part, (*target_part, 0));
            }
        }
    }

    let mut candidates = Vec::new();
    for item in sources {
        let Some(iobj) = item.as_object() else {
            continue;
        };
        let Some(ordinal) = iobj
            .get("ordinal")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
        else {
            continue;
        };
        let Some(src) = iobj.get("source").and_then(Value::as_object) else {
            continue;
        };
        let Some(old_loc) = src.get("output").and_then(Value::as_object) else {
            continue;
        };
        let Some(old_part) = old_loc
            .get("part")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
        else {
            continue;
        };
        let Some(&(target_part, offset)) = positions.get(&old_part) else {
            continue;
        };
        let Some(&text) = new_text.get(&target_part) else {
            continue;
        };
        let old_start = old_loc.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
        let old_end = old_loc.get("end").and_then(Value::as_u64).unwrap_or(0) as usize;
        let start = old_start + offset;
        let end = old_end + offset;
        let expected_hash = src.get("spanHash").and_then(Value::as_str).unwrap_or("");
        candidates.push(json!({
            "ordinal": ordinal,
            "target_part": target_part,
            "text": text,
            "start": start,
            "end": end,
            "expected_hash": expected_hash,
            "output": location_value(message, target_part + part_offset, start, end, region),
        }));
    }

    Ok(Value::Array(candidates))
}

/// Finalize `ProjectionLineage.finish(output)` by marking unmapped located sources.
pub fn op_projection_finish(payload: &Value) -> CoreUtilsResult<Value> {
    let mut trace = payload
        .get("trace")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::type_error("trace must be a dict"))?
        .clone();
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("stage must be a str"))?;
    let mapped: HashSet<usize> = payload
        .get("mapped")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .map(|v| v as usize)
                .collect()
        })
        .unwrap_or_default();

    if let Some(Value::Array(sources)) = trace.get_mut("sources") {
        for (ordinal, src_val) in sources.iter_mut().enumerate() {
            let Some(src) = src_val.as_object_mut() else {
                continue;
            };
            if src.get("status").and_then(Value::as_str) == Some("located")
                && !mapped.contains(&ordinal)
            {
                src.insert("status".to_owned(), json!("unmapped"));
                src.insert("lostAt".to_owned(), Value::String(stage.to_owned()));
                src.shift_remove("output");
            }
        }
    }
    trace.insert("stage".to_owned(), Value::String(stage.to_owned()));
    Ok(Value::Object(trace))
}
