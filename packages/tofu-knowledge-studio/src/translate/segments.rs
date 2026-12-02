//! Segment-level enrichment budget math, item preparation, bounded batch
//! packing, strict boundary validation + reattachment, and source collection
//! (`lib/translate/runtime/_segments.py`).

use crate::error::{StudioError, StudioResult};
use crate::translate::commit::is_py_truthy;
use crate::translate::engine_core::first_byte_timeout_seconds;
use crate::translate::notranslate::{
    extract_notranslate_blocks, has_translatable_text, parse_blocks_value,
    reattach_notranslate_blocks, NotranslateBlock,
};
use crate::translate::text_ratios::{py_strip, value_to_py_str, TaggedKey};
use crate::util::opt_str;
use serde_json::{json, Value};
use std::collections::HashSet;

pub const SEGMENT_ENRICHMENT_DEADLINE_FLOOR_SECONDS: f64 = 15.0;
pub const SEGMENT_ENRICHMENT_DEADLINE_CEILING_SECONDS: f64 = 180.0;
pub const SEGMENT_ENRICHMENT_CHARS_PER_SECOND: f64 = 80.0;

pub fn segment_enrichment_deadline_seconds(total_chars: i64) -> f64 {
    let clamped = total_chars.max(0) as f64;
    let raw =
        SEGMENT_ENRICHMENT_DEADLINE_FLOOR_SECONDS + clamped / SEGMENT_ENRICHMENT_CHARS_PER_SECOND;
    SEGMENT_ENRICHMENT_DEADLINE_CEILING_SECONDS
        .min(SEGMENT_ENRICHMENT_DEADLINE_FLOOR_SECONDS.max(raw))
}

pub fn op_segment_enrichment_deadline(payload: &Value) -> StudioResult<Value> {
    let total_chars = payload
        .get("total_chars")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0);
    Ok(json!(segment_enrichment_deadline_seconds(total_chars)))
}

pub fn op_segment_pass_budget_admits(payload: &Value) -> StudioResult<Value> {
    let remaining = payload.get("remaining").and_then(Value::as_f64);
    let calls_started = payload
        .get("calls_started")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let chars = payload.get("chars").and_then(Value::as_u64).unwrap_or(0) as usize;
    let admits = match remaining {
        None => true,
        Some(rem) if calls_started == 0 => rem > 0.0,
        Some(rem) => rem >= first_byte_timeout_seconds(chars, None),
    };
    Ok(json!(admits))
}

fn value_to_tagged_key(v: &Value) -> Option<TaggedKey> {
    if let Some(i) = v.as_i64() {
        Some(TaggedKey::Int(i))
    } else {
        v.as_str().map(|s| TaggedKey::Str(s.to_string()))
    }
}

pub fn op_segment_prepare_item(payload: &Value) -> StudioResult<Value> {
    let seg = payload.get("segment").unwrap_or(&Value::Null);
    let Some(obj) = seg.as_object() else {
        return Ok(json!({"eligible": false}));
    };
    let seg_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    let key_val = if seg_type == "thinking" {
        match obj.get("blockId").filter(|v| is_py_truthy(v)) {
            Some(v) => v,
            None => return Ok(json!({"eligible": false})),
        }
    } else {
        if seg_type != "text" || obj.get("deliverable").is_some_and(is_py_truthy) {
            return Ok(json!({"eligible": false}));
        }
        match obj
            .get("blockId")
            .filter(|v| is_py_truthy(v))
            .or_else(|| obj.get("llmRound").filter(|v| !v.is_null()))
        {
            Some(v) => v,
            None => return Ok(json!({"eligible": false})),
        }
    };
    let Some(key) = value_to_tagged_key(key_val) else {
        return Ok(json!({"eligible": false}));
    };

    let translated_text = obj
        .get("translatedText")
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();
    if !py_strip(&translated_text).is_empty() {
        return Ok(json!({"eligible": false}));
    }

    let original_raw = obj
        .get("text")
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();
    let original = py_strip(&original_raw).to_string();
    if original.is_empty() {
        return Ok(json!({"eligible": false}));
    }

    let (body, blocks) = extract_notranslate_blocks(&original);
    let has_translatable = has_translatable_text(&body);
    let (restored_protected_only, warnings) = if !has_translatable {
        let (r, w) = reattach_notranslate_blocks(&body, &blocks);
        (py_strip(&r).to_string(), w)
    } else {
        (String::new(), Vec::new())
    };

    Ok(json!({
        "eligible": true,
        "key": key.to_value(),
        "original": original,
        "body": body,
        "blocks": blocks,
        "has_translatable": has_translatable,
        "restored_protected_only": restored_protected_only,
        "warnings": warnings,
    }))
}

pub fn op_segment_batch_would_overflow(payload: &Value) -> StudioResult<Value> {
    let pending_lengths: Vec<usize> = payload
        .get("pending_lengths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .map(|n| n as usize)
                .collect()
        })
        .unwrap_or_default();
    let candidate_len = payload
        .get("candidate_len")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let max_items = payload
        .get("max_items")
        .and_then(Value::as_u64)
        .unwrap_or(16) as usize;
    let max_chars = payload
        .get("max_chars")
        .and_then(Value::as_u64)
        .unwrap_or(6000) as usize;
    let overhead_chars = payload
        .get("overhead_chars")
        .and_then(Value::as_u64)
        .unwrap_or(32) as usize;

    if pending_lengths.len() >= max_items {
        return Ok(json!(true));
    }
    let current_chars: usize = pending_lengths.iter().sum();
    let separator_chars = overhead_chars * pending_lengths.len();
    let overflow =
        !pending_lengths.is_empty() && current_chars + separator_chars + candidate_len > max_chars;
    Ok(json!(overflow))
}

pub fn op_segment_batch_pack(payload: &Value) -> StudioResult<Value> {
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| StudioError::value_error("missing 'entries' array"))?;
    if entries.len() < 2 {
        return Err(StudioError::value_error(
            "segment batch requires at least two entries",
        ));
    }

    let mut next_marker_index: usize = 0;
    let mut globalized: Vec<Value> = Vec::with_capacity(entries.len());
    let mut bodies: Vec<String> = Vec::with_capacity(entries.len());

    for entry in entries {
        let key_val = entry
            .get("key")
            .ok_or_else(|| StudioError::value_error("entry missing key"))?;
        let mut body = entry
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let blocks = parse_blocks_value(entry.get("protected_blocks"));

        let mut marker_pairs: Vec<[String; 2]> = Vec::with_capacity(blocks.len());
        for block in &blocks {
            if block.placeholder.is_empty() || !body.contains(&block.placeholder) {
                return Err(StudioError::segment_batch_validation_error(
                    "protected placeholder missing before batching",
                ));
            }
            let global_marker = format!("⟦NT_{next_marker_index}⟧");
            next_marker_index += 1;
            body = body.replacen(&block.placeholder, &global_marker, 1);
            marker_pairs.push([global_marker, block.placeholder.clone()]);
        }

        bodies.push(body);
        globalized.push(json!({
            "key": key_val,
            "marker_pairs": marker_pairs,
            "protected_blocks": blocks,
        }));
    }

    let mut boundary_markers: Vec<String> = Vec::with_capacity(entries.len().saturating_sub(1));
    let mut combined_parts: Vec<String> = Vec::with_capacity(entries.len() * 4);
    for (index, body) in bodies.into_iter().enumerate() {
        if index > 0 {
            let boundary = format!("⟦NT_{next_marker_index}⟧");
            next_marker_index += 1;
            boundary_markers.push(boundary.clone());
            combined_parts.push(String::new());
            combined_parts.push(boundary);
            combined_parts.push(String::new());
        }
        combined_parts.push(body);
    }
    let combined = combined_parts.join("\n");

    Ok(json!({
        "combined": combined,
        "boundary_markers": boundary_markers,
        "globalized": globalized,
    }))
}

pub fn op_segment_batch_unpack(payload: &Value) -> StudioResult<Value> {
    let raw_translated = opt_str(payload, "translated").unwrap_or("");
    let translated = py_strip(raw_translated);
    if translated.is_empty() {
        return Err(StudioError::segment_batch_validation_error(
            "segment batch produced empty content",
        ));
    }
    let boundary_markers: Vec<&str> = payload
        .get("boundary_markers")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let globalized = payload
        .get("globalized")
        .and_then(Value::as_array)
        .ok_or_else(|| StudioError::value_error("missing 'globalized' array"))?;

    let mut translated_parts: Vec<String> = Vec::with_capacity(globalized.len());
    let mut cursor: usize = 0;
    for &boundary in &boundary_markers {
        if translated.matches(boundary).count() != 1 {
            return Err(StudioError::segment_batch_validation_error(
                "segment boundary was dropped or duplicated",
            ));
        }
        let Some(rel_pos) = translated[cursor..].find(boundary) else {
            return Err(StudioError::segment_batch_validation_error(
                "segment boundaries were reordered",
            ));
        };
        let pos = cursor + rel_pos;
        translated_parts.push(py_strip(&translated[cursor..pos]).to_string());
        cursor = pos + boundary.len();
    }
    translated_parts.push(py_strip(&translated[cursor..]).to_string());

    if translated_parts.len() != globalized.len() || translated_parts.iter().any(String::is_empty) {
        return Err(StudioError::segment_batch_validation_error(
            "segment batch returned an empty or missing segment",
        ));
    }

    let mut results: Vec<Value> = Vec::with_capacity(globalized.len());
    let mut all_warnings: Vec<String> = Vec::new();
    for (entry, part) in globalized.iter().zip(translated_parts.iter()) {
        let key_val = entry
            .get("key")
            .ok_or_else(|| StudioError::value_error("globalized entry missing key"))?;
        let blocks: Vec<NotranslateBlock> = parse_blocks_value(entry.get("protected_blocks"));
        let mut local_part = part.clone();
        if let Some(pairs) = entry.get("marker_pairs").and_then(Value::as_array) {
            for pair in pairs {
                let Some(arr) = pair.as_array() else {
                    continue;
                };
                if arr.len() != 2 {
                    continue;
                }
                let global_marker = arr[0].as_str().unwrap_or("");
                let local_marker = arr[1].as_str().unwrap_or("");
                if translated.matches(global_marker).count() != 1 {
                    return Err(StudioError::segment_batch_validation_error(
                        "protected marker was dropped or duplicated",
                    ));
                }
                if !local_part.contains(global_marker) {
                    return Err(StudioError::segment_batch_validation_error(
                        "protected marker crossed a segment boundary",
                    ));
                }
                local_part = local_part.replacen(global_marker, local_marker, 1);
            }
        }
        let (restored_raw, mut warns) = reattach_notranslate_blocks(&local_part, &blocks);
        all_warnings.append(&mut warns);
        let restored = py_strip(&restored_raw).to_string();
        if restored.is_empty() {
            return Err(StudioError::segment_batch_validation_error(
                "segment batch restored empty content",
            ));
        }
        results.push(json!([key_val, restored]));
    }

    Ok(json!({
        "results": results,
        "warnings": all_warnings,
    }))
}

pub fn op_segment_collect_sources(payload: &Value) -> StudioResult<Value> {
    let segs = payload.get("segments").and_then(Value::as_array);
    let mut total_chars: usize = 0;
    let mut map_keys: HashSet<TaggedKey> = HashSet::new();
    let collect_map = payload.get("seg_map_keys").is_some_and(Value::is_array);
    if let Some(arr) = payload.get("seg_map_keys").and_then(Value::as_array) {
        for item in arr {
            map_keys.insert(TaggedKey::from_value(item)?);
        }
    }

    let mut sources: Vec<Value> = Vec::new();
    if let Some(arr) = segs {
        for seg in arr {
            let Some(obj) = seg.as_object() else {
                continue;
            };
            let text = obj
                .get("text")
                .filter(|v| !v.is_null())
                .map(value_to_py_str)
                .unwrap_or_default();
            total_chars += text.chars().count();
            if collect_map {
                let mut key_val = obj.get("blockId").filter(|v| is_py_truthy(v));
                if key_val.is_none() && obj.get("type").and_then(Value::as_str) == Some("text") {
                    key_val = obj.get("llmRound").filter(|v| !v.is_null());
                }
                if let Some(tk) = key_val.and_then(value_to_tagged_key) {
                    if map_keys.contains(&tk) {
                        sources.push(json!([tk.to_value(), text]));
                    }
                }
            }
        }
    }

    Ok(json!({
        "total_chars": total_chars,
        "sources": sources,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deadline_and_batch_roundtrip() {
        assert_eq!(segment_enrichment_deadline_seconds(0), 15.0);
        assert_eq!(segment_enrichment_deadline_seconds(10_000_000), 180.0);
        assert!(
            segment_enrichment_deadline_seconds(7000) > segment_enrichment_deadline_seconds(500)
        );

        let packed = op_segment_batch_pack(&json!({
            "entries": [
                {
                    "key": ["s", "thinking:llm-1"],
                    "body": "reason ⟦NT_0⟧",
                    "protected_blocks": [{"placeholder": "⟦NT_0⟧", "content": "foo()", "kind": "notranslate"}],
                },
                {
                    "key": ["s", "text:llm-1"],
                    "body": "narration two",
                    "protected_blocks": [],
                },
            ]
        }))
        .unwrap();
        let combined = packed["combined"].as_str().unwrap();
        let translated = combined
            .replace("reason", "推理")
            .replace("narration two", "旁白二");
        let unpacked = op_segment_batch_unpack(&json!({
            "translated": translated,
            "boundary_markers": packed["boundary_markers"],
            "globalized": packed["globalized"],
        }))
        .unwrap();
        assert_eq!(
            unpacked["results"],
            json!([
                [["s", "thinking:llm-1"], "推理 foo()"],
                [["s", "text:llm-1"], "旁白二"],
            ])
        );
    }

    #[test]
    fn test_batch_unpack_detects_damaged_boundary() {
        let packed = op_segment_batch_pack(&json!({
            "entries": [
                {"key": ["i", 1], "body": "one", "protected_blocks": []},
                {"key": ["i", 2], "body": "two", "protected_blocks": []},
            ]
        }))
        .unwrap();
        let err = op_segment_batch_unpack(&json!({
            "translated": "only one part",
            "boundary_markers": packed["boundary_markers"],
            "globalized": packed["globalized"],
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "SegmentBatchValidationError");
    }
}
