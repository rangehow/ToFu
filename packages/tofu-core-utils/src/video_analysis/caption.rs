//! Visual storyboard slot ranking, frame byte sizing, batch planning, VLM
//! content-block assembly, and response parsing.

use std::fs;

use base64::Engine as _;
use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::video_analysis::fmt_video_ts;

const STORYBOARD_OUTPUT_TOKENS: i64 = 4096;
const ESTIMATED_TOKENS_PER_FRAME: i64 = 256;

pub fn op_rank_vision_slots(payload: &Value) -> CoreUtilsResult<Value> {
    let pinned = payload
        .get("pinned_provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    let slots = payload
        .get("slots")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut ranked: Vec<(f64, String)> = slots
        .iter()
        .filter_map(|slot| {
            let obj = slot.as_object()?;
            let has_vision = obj
                .get("has_vision")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_vision {
                return None;
            }
            let provider_id = obj.get("provider_id").and_then(Value::as_str).unwrap_or("");
            if !pinned.is_empty() && provider_id != pinned {
                return None;
            }
            let model = obj
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let score = obj
                .get("score")
                .and_then(Value::as_f64)
                .unwrap_or(f64::INFINITY);
            Some((score, model))
        })
        .collect();

    ranked.sort_by(|a, b| a.0.total_cmp(&b.0));
    let models: Vec<Value> = ranked.into_iter().map(|(_, m)| Value::String(m)).collect();
    Ok(Value::Array(models))
}

pub fn op_avg_frame_bytes(payload: &Value) -> CoreUtilsResult<Value> {
    let frames = payload
        .get("frames")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let count = frames.len().max(1) as u64;
    let total: u64 = frames
        .iter()
        .map(|frame| {
            if let Some(b) = frame
                .get("bytes")
                .and_then(Value::as_u64)
                .filter(|&b| b > 0)
            {
                return b;
            }
            if let Some(b) = frame
                .get("bytes")
                .and_then(Value::as_f64)
                .filter(|&b| b > 0.0)
            {
                return b as u64;
            }
            let path = frame.get("path").and_then(Value::as_str).unwrap_or("");
            if path.is_empty() {
                0
            } else {
                fs::metadata(path).map_or(0, |m| m.len())
            }
        })
        .sum();
    Ok(json!(total / count))
}

pub fn op_storyboard_plan(payload: &Value) -> CoreUtilsResult<Value> {
    let frame_count = payload
        .get("frame_count")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let raw_budget = payload
        .get("raw_budget")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    if raw_budget <= 0 {
        return Ok(json!({
            "ok": false,
            "status": "no_vision_slot",
            "output_tokens": STORYBOARD_OUTPUT_TOKENS,
            "batch_ranges": [],
        }));
    }

    let token_cap = ((STORYBOARD_OUTPUT_TOKENS - 256) / ESTIMATED_TOKENS_PER_FRAME).max(1);
    let batch_size = raw_budget.min(token_cap) as usize;
    let mut ranges: Vec<[usize; 2]> = Vec::new();
    let mut offset = 0usize;
    while offset < frame_count {
        let end = (offset + batch_size).min(frame_count);
        ranges.push([offset, end]);
        offset = end;
    }

    Ok(json!({
        "ok": true,
        "status": "ok",
        "output_tokens": STORYBOARD_OUTPUT_TOKENS,
        "batch_ranges": ranges,
    }))
}

pub fn op_storyboard_build_batch(payload: &Value) -> CoreUtilsResult<Value> {
    let frames = payload
        .get("frames")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("video");
    let duration_s = payload
        .get("duration_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    let mut blocks: Vec<Value> = Vec::with_capacity(frames.len() * 2 + 1);
    for frame in &frames {
        let url = frame.get("url").and_then(Value::as_str).unwrap_or("");
        let image_url = if !url.is_empty() {
            url.to_string()
        } else if let Some(path) = frame
            .get("path")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
        {
            let raw = fs::read(path).map_err(|e| {
                CoreUtilsError::os_error(format!("failed to read storyboard frame {path}: {e}"))
            })?;
            let encoded = base64::engine::general_purpose::STANDARD.encode(raw);
            format!("data:image/jpeg;base64,{encoded}")
        } else {
            return Err(CoreUtilsError::value_error(
                "Storyboard frame has no readable image source",
            ));
        };

        let t = frame.get("t").and_then(Value::as_f64).unwrap_or(0.0);
        blocks.push(json!({
            "type": "image_url",
            "image_url": { "url": image_url },
        }));
        blocks.push(json!({
            "type": "text",
            "text": format!("[frame at {}]", fmt_video_ts(t)),
        }));
    }

    let dur_txt = if duration_s != 0.0 {
        let rounded = duration_s.round_ties_even();
        let clean = if rounded == 0.0 { 0.0 } else { rounded };
        format!("{clean:.0}s")
    } else {
        "unknown-length".to_string()
    };

    let prompt = format!(
        "You are given {} consecutive sampled frames from a {dur_txt} video \"{name}\", \
         each labeled with its timestamp. Write a compact visual storyboard of this portion: \
         for EVERY frame in timestamp order output one line `- [MM:SS] <visible objects, \
         people, actions, scene changes and legible on-screen text>`. After the last frame \
         output one line `Overall: <one-sentence arc of this portion>`. Be strictly factual; \
         never invent content.",
        frames.len()
    );
    blocks.push(json!({ "type": "text", "text": prompt }));

    Ok(Value::Array(blocks))
}

pub fn op_storyboard_parse_batch(payload: &Value) -> CoreUtilsResult<Value> {
    let content = payload
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if content.is_empty() {
        return Err(CoreUtilsError::value_error("Empty storyboard batch result"));
    }

    let prev_model = payload
        .get("prev_model")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut model = prev_model.to_string();
    if let Some(usage) = payload.get("usage").and_then(Value::as_object) {
        let dispatch_model = usage
            .get("_dispatch")
            .and_then(Value::as_object)
            .and_then(|d| d.get("model"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let top_model = usage
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(picked) = dispatch_model.or(top_model) {
            model = picked.to_string();
        }
    }

    Ok(json!({ "text": content, "model": model }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rank_vision_slots_filters_and_sorts() {
        let res = op_rank_vision_slots(&json!({
            "pinned_provider": "",
            "slots": [
                {"model": "text-only", "provider_id": "p1", "has_vision": false, "score": 0.1},
                {"model": "slow-vl", "provider_id": "p2", "has_vision": true, "score": 5.0},
                {"model": "fast-vl", "provider_id": "p1", "has_vision": true, "score": 1.0},
            ]
        }))
        .unwrap();
        assert_eq!(res, json!(["fast-vl", "slow-vl"]));

        let pinned = op_rank_vision_slots(&json!({
            "pinned_provider": "p2",
            "slots": [
                {"model": "slow-vl", "provider_id": "p2", "has_vision": true, "score": 5.0},
                {"model": "fast-vl", "provider_id": "p1", "has_vision": true, "score": 1.0},
            ]
        }))
        .unwrap();
        assert_eq!(pinned, json!(["slow-vl"]));
    }

    #[test]
    fn test_storyboard_plan_batches_beyond_old_ceiling() {
        let plan = op_storyboard_plan(&json!({
            "frame_count": 193,
            "raw_budget": 200,
        }))
        .unwrap();
        assert_eq!(plan["ok"], true);
        let ranges = plan["batch_ranges"].as_array().unwrap();
        assert_eq!(ranges.len(), 13);
        assert_eq!(ranges[0], json!([0, 15]));
        assert_eq!(ranges[12], json!([180, 193]));
    }

    #[test]
    fn test_storyboard_build_and_parse_batch() {
        let blocks = op_storyboard_build_batch(&json!({
            "frames": [
                {"url": "/api/images/f0.jpg", "t": 0.0},
                {"url": "/api/images/f1.jpg", "t": 3.0},
            ],
            "name": "demo.mp4",
            "duration_s": 15.0,
        }))
        .unwrap();
        let arr = blocks.as_array().unwrap();
        assert_eq!(arr.len(), 5);
        assert_eq!(arr[1]["text"], "[frame at 00:00]");
        assert_eq!(arr[3]["text"], "[frame at 00:03]");
        assert!(arr[4]["text"]
            .as_str()
            .unwrap()
            .contains("15s video \"demo.mp4\""));

        let parsed = op_storyboard_parse_batch(&json!({
            "content": "  - [00:00] red  ",
            "usage": {"_dispatch": {"model": "vl-test"}},
            "prev_model": "",
        }))
        .unwrap();
        assert_eq!(parsed["text"], "- [00:00] red");
        assert_eq!(parsed["model"], "vl-test");

        assert!(op_storyboard_parse_batch(&json!({
            "content": "   ",
            "usage": {},
            "prev_model": "",
        }))
        .is_err());
    }
}
