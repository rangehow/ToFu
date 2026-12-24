//! Content-free transformation lineage tracking (`packages/tofu-core-utils/src/llm_sanitize`).

use serde_json::{json, Map, Value};

use super::py_compat::py_truthy;

pub const SPAN_FIELD: &str = "_contextLineageSpans";

pub struct MergeContentShape {
    pub old_is_list: bool,
    pub new_is_list: bool,
    pub old_len: usize,
    pub old_truthy: bool,
    pub new_truthy: bool,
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
