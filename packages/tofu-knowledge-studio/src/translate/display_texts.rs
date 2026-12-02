//! Display-text batch planning and result assembly (`lib/translate/display_texts.py`).

use crate::error::StudioResult;
use crate::translate::segments::segment_enrichment_deadline_seconds;
use indexmap::IndexSet;
use serde_json::{json, Map, Value};

pub fn op_display_texts_dedup(payload: &Value) -> StudioResult<Value> {
    let mut seen: IndexSet<String> = IndexSet::new();
    if let Some(arr) = payload.get("texts").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                seen.insert(s.to_string());
            }
        }
    }
    let unique: Vec<String> = seen.into_iter().collect();
    Ok(json!(unique))
}

pub fn op_display_texts_build_plan(payload: &Value) -> StudioResult<Value> {
    let mut segments: Vec<Value> = Vec::new();
    let mut total_chars: usize = 0;
    if let Some(arr) = payload.get("pending").and_then(Value::as_array) {
        for (index, item) in arr.iter().enumerate() {
            if let Some(text) = item.as_str() {
                total_chars += text.chars().count();
                segments.push(json!({
                    "type": "text",
                    "blockId": index.to_string(),
                    "text": text,
                }));
            }
        }
    }
    let deadline = segment_enrichment_deadline_seconds(total_chars as i64);
    Ok(json!({
        "segments": segments,
        "total_chars": total_chars,
        "overall_deadline": deadline,
    }))
}

pub fn op_display_texts_assemble(payload: &Value) -> StudioResult<Value> {
    let mut result: Map<String, Value> = payload
        .get("result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let translated = payload.get("translated").and_then(Value::as_object);
    if let (Some(segs), Some(tmap)) = (
        payload.get("segments").and_then(Value::as_array),
        translated,
    ) {
        for seg in segs {
            let Some(block_id) = seg.get("blockId").and_then(Value::as_str) else {
                continue;
            };
            let Some(orig_text) = seg.get("text").and_then(Value::as_str) else {
                continue;
            };
            if let Some(val) = tmap.get(block_id).and_then(Value::as_str) {
                if !val.is_empty() {
                    result.insert(orig_text.to_string(), Value::String(val.to_string()));
                }
            }
        }
    }
    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_display_texts_pipeline() {
        let deduped = op_display_texts_dedup(&json!({"texts": ["a", "b", "a"]})).unwrap();
        assert_eq!(deduped, json!(["a", "b"]));

        let plan = op_display_texts_build_plan(&json!({"pending": ["hello", "world"]})).unwrap();
        assert_eq!(plan["segments"][0]["blockId"], "0");
        assert_eq!(plan["segments"][1]["blockId"], "1");
        assert_eq!(plan["total_chars"], 10);

        let assembled = op_display_texts_assemble(&json!({
            "result": {"already": "already"},
            "segments": plan["segments"],
            "translated": {"0": "你好", "1": ""},
        }))
        .unwrap();
        assert_eq!(assembled, json!({"already": "already", "hello": "你好"}));
    }
}
