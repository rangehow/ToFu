//! Turn projection translation merge, segment stamping, verdict predicates, and
//! storage-retry/CAS scheduling (`lib/translate/commit.py`).

use crate::error::{StudioError, StudioResult};
use crate::translate::errors::{CONTENT_GUARD_REFUSAL, CONTENT_GUARD_REFUSAL_KIND};
use crate::translate::text_ratios::{py_strip, value_to_py_str, TaggedKey};
use crate::util::{char_prefix, opt_str};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

pub const MAX_PROJECTION_ATTEMPTS: usize = 6;
pub const MAX_STORAGE_ATTEMPTS: usize = 6;
pub const STORAGE_RETRY_INITIAL_DELAY_S: f64 = 0.5;
pub const STORAGE_RETRY_MAX_DELAY_S: f64 = 8.0;

pub fn is_py_truthy(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::Bool(true) => true,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn parse_tagged_entries(v: Option<&Value>) -> StudioResult<Option<HashMap<TaggedKey, Value>>> {
    let Some(val) = v else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(arr) = val.as_array() else {
        return Ok(None);
    };
    let mut map = HashMap::with_capacity(arr.len());
    for pair in arr {
        let Some(items) = pair.as_array() else {
            continue;
        };
        if items.len() != 2 {
            continue;
        }
        let key = TaggedKey::from_value(&items[0])?;
        map.insert(key, items[1].clone());
    }
    Ok(Some(map))
}

fn value_to_tagged_key(v: &Value) -> Option<TaggedKey> {
    if let Some(i) = v.as_i64() {
        Some(TaggedKey::Int(i))
    } else {
        v.as_str().map(|s| TaggedKey::Str(s.to_string()))
    }
}

/// Compute segment `translatedText` patches matching `commit._stamp_segment_translations`.
pub fn compute_segment_patches(
    projection: &Value,
    translations: &HashMap<TaggedKey, Value>,
    sources: Option<&HashMap<TaggedKey, Value>>,
) -> Vec<(usize, String)> {
    if translations.is_empty() {
        return Vec::new();
    }
    let Some(segments) = projection.get("segments").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut patches: Vec<(usize, String)> = Vec::new();
    for (idx, segment) in segments.iter().enumerate() {
        let Some(seg_obj) = segment.as_object() else {
            continue;
        };
        let seg_type = seg_obj.get("type").and_then(Value::as_str).unwrap_or("");
        let mut translated: Option<&Value> = None;
        let mut source_key: Option<TaggedKey> =
            seg_obj.get("blockId").and_then(value_to_tagged_key);

        if seg_type == "thinking" {
            if let Some(bid) = seg_obj.get("blockId").filter(|v| is_py_truthy(v)) {
                if let Some(tk) = value_to_tagged_key(bid) {
                    translated = translations.get(&tk).filter(|v| !v.is_null());
                    source_key = Some(tk);
                }
            }
        } else if seg_type == "text" && !seg_obj.get("deliverable").is_some_and(is_py_truthy) {
            if let Some(bid) = seg_obj.get("blockId").filter(|v| is_py_truthy(v)) {
                if let Some(tk) = value_to_tagged_key(bid) {
                    translated = translations.get(&tk).filter(|v| !v.is_null());
                    source_key = Some(tk);
                }
            }
            if translated.is_none() {
                if let Some(rn) = seg_obj.get("llmRound").filter(|v| !v.is_null()) {
                    if let Some(tk) = value_to_tagged_key(rn) {
                        source_key = Some(tk.clone());
                        translated = translations.get(&tk).filter(|v| !v.is_null());
                    }
                    if translated.is_none() {
                        let sk = TaggedKey::Str(value_to_py_str(rn));
                        source_key = Some(sk.clone());
                        translated = translations.get(&sk).filter(|v| !v.is_null());
                    }
                }
            }
        } else {
            continue;
        }

        let Some(t_str) = translated.and_then(Value::as_str) else {
            continue;
        };
        if py_strip(t_str).is_empty() {
            continue;
        }

        if let Some(src_map) = sources {
            let src_val = source_key.as_ref().and_then(|k| src_map.get(k));
            let Some(src_str) = src_val.and_then(Value::as_str) else {
                continue;
            };
            let seg_text = seg_obj
                .get("text")
                .filter(|v| !v.is_null())
                .map(value_to_py_str)
                .unwrap_or_default();
            if py_strip(&seg_text) != py_strip(src_str) {
                continue;
            }
        }

        if seg_obj.get("translatedText").and_then(Value::as_str) == Some(t_str) {
            continue;
        }
        patches.push((idx, t_str.to_string()));
    }
    patches
}

pub fn failure_marker(reason: &str, error: &str, now_ts: i64) -> Value {
    let r = if reason.is_empty() { "unknown" } else { reason };
    json!({
        "reason": char_prefix(r, 120),
        "error": char_prefix(error, 300),
        "at": now_ts,
    })
}

pub fn merge_translation(
    projection: &Value,
    field: Option<&str>,
    translated_text: &str,
    model: Option<&str>,
    translations: Option<&HashMap<TaggedKey, Value>>,
    sources: Option<&HashMap<TaggedKey, Value>>,
) -> StudioResult<(Value, bool, usize)> {
    if let Some(f) = field {
        if f != "content" && f != "translatedContent" {
            return Err(StudioError::value_error(format!(
                "Unsupported translation field: {f}"
            )));
        }
    }

    let before = match projection {
        Value::Object(m) => Value::Object(m.clone()),
        _ => Value::Object(Map::new()),
    };
    let mut updated = before.clone();
    let obj = updated.as_object_mut().expect("object");

    match field {
        Some("translatedContent") => {
            obj.insert(
                "translatedContent".to_string(),
                Value::String(translated_text.to_string()),
            );
            obj.insert("_showingTranslation".to_string(), Value::Bool(true));
            obj.insert("_translateDone".to_string(), Value::Bool(true));
            if let Some(m) = model.filter(|s| !s.is_empty()) {
                obj.insert("_translateModel".to_string(), Value::String(m.to_string()));
            }
            obj.remove("_translateFailed");
        }
        Some("content") => {
            if !obj.contains_key("originalContent") {
                let orig = obj
                    .get("content")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new()));
                obj.insert("originalContent".to_string(), orig);
            }
            obj.insert(
                "content".to_string(),
                Value::String(translated_text.to_string()),
            );
            obj.insert("_translateDone".to_string(), Value::Bool(true));
            if let Some(m) = model.filter(|s| !s.is_empty()) {
                obj.insert("_translateModel".to_string(), Value::String(m.to_string()));
            }
            obj.remove("_translateFailed");
        }
        _ => {}
    }

    let mut stamped = 0;
    if let Some(tmap) = translations {
        let patches = compute_segment_patches(&updated, tmap, sources);
        stamped = patches.len();
        if !patches.is_empty() {
            if let Some(segs) = updated.get_mut("segments").and_then(Value::as_array_mut) {
                for (idx, val) in patches {
                    if let Some(seg_obj) = segs.get_mut(idx).and_then(Value::as_object_mut) {
                        seg_obj.insert("translatedText".to_string(), Value::String(val));
                    }
                }
            }
        }
    }

    let changed = updated != before;
    Ok((updated, changed, stamped))
}

pub fn content_guard_refusal_recorded_normalized(normalized: &Value) -> bool {
    let mut markers: Vec<&Value> = Vec::with_capacity(3);
    if let Some(m) = normalized.get("_translateFailed") {
        markers.push(m);
    }
    if let Some(trans) = normalized.get("translation").and_then(Value::as_object) {
        if let Some(m) = trans.get("sendFailure") {
            markers.push(m);
        }
        if let Some(m) = trans.get("failure") {
            markers.push(m);
        }
    }
    for marker in markers {
        let Some(obj) = marker.as_object() else {
            continue;
        };
        if obj.get("reason").and_then(Value::as_str) == Some(CONTENT_GUARD_REFUSAL_KIND) {
            return true;
        }
        let err_str = obj
            .get("error")
            .filter(|v| !v.is_null())
            .map(value_to_py_str)
            .unwrap_or_default();
        if err_str.starts_with(CONTENT_GUARD_REFUSAL) {
            return true;
        }
    }
    false
}

pub fn translation_unavailable_recorded_normalized(normalized: &Value) -> bool {
    let mut markers: Vec<&Value> = Vec::with_capacity(3);
    if let Some(m) = normalized.get("_translateFailed") {
        markers.push(m);
    }
    if let Some(trans) = normalized.get("translation").and_then(Value::as_object) {
        if let Some(m) = trans.get("sendFailure") {
            markers.push(m);
        }
        if let Some(m) = trans.get("failure") {
            markers.push(m);
        }
    }
    markers.into_iter().any(|marker| {
        marker
            .as_object()
            .and_then(|obj| obj.get("reason"))
            .and_then(Value::as_str)
            .is_some_and(|r| matches!(r, "timeout" | "no_slot"))
    })
}

pub fn input_translation_verdict_recorded(projection: &Value) -> bool {
    if let Some(trans) = projection.get("translation").and_then(Value::as_object) {
        let status_settled = trans
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| matches!(s, "completed" | "skipped" | "failed"));
        let send_fail = trans.get("sendFailure").is_some_and(is_py_truthy);
        if status_settled || send_fail {
            return true;
        }
    }
    projection.get("_translateDone") == Some(&Value::Bool(true))
        || projection.get("_translateFailed").is_some_and(is_py_truthy)
        || projection
            .get("originalContent")
            .is_some_and(Value::is_string)
}

pub fn op_commit_stamp_segments(payload: &Value) -> StudioResult<Value> {
    let projection = payload.get("projection").unwrap_or(&Value::Null);
    let tmap = parse_tagged_entries(payload.get("translations"))?.unwrap_or_default();
    let smap = parse_tagged_entries(payload.get("sources"))?;
    let patches = compute_segment_patches(projection, &tmap, smap.as_ref());
    let stamped = patches.len();
    let patch_vals: Vec<Value> = patches.into_iter().map(|(i, t)| json!([i, t])).collect();
    Ok(json!({
        "stamped": stamped,
        "patches": patch_vals,
    }))
}

pub fn op_commit_merge(payload: &Value) -> StudioResult<Value> {
    let projection = payload.get("projection").unwrap_or(&Value::Null);
    let field = opt_str(payload, "field");
    let translated_text = opt_str(payload, "translated_text").unwrap_or("");
    let model = opt_str(payload, "model");
    let tmap = parse_tagged_entries(payload.get("translations"))?;
    let smap = parse_tagged_entries(payload.get("sources"))?;
    let (updated, changed, stamped) = merge_translation(
        projection,
        field,
        translated_text,
        model,
        tmap.as_ref(),
        smap.as_ref(),
    )?;
    Ok(json!({
        "projection": updated,
        "changed": changed,
        "stamped": stamped,
    }))
}

pub fn op_commit_plan_failure(payload: &Value) -> StudioResult<Value> {
    let projection = payload.get("projection").unwrap_or(&Value::Null);
    let reason = payload
        .get("reason")
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();
    let error = payload
        .get("error")
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();
    let now_ts = payload.get("now_ts").and_then(Value::as_i64).unwrap_or(0);

    let mut updated = match projection {
        Value::Object(m) => Value::Object(m.clone()),
        _ => Value::Object(Map::new()),
    };
    if updated.get("_translateDone") == Some(&Value::Bool(true)) {
        return Ok(json!({
            "changed": false,
            "projection": updated,
        }));
    }
    if let Some(obj) = updated.as_object_mut() {
        obj.insert(
            "_translateFailed".to_string(),
            failure_marker(&reason, &error, now_ts),
        );
    }
    Ok(json!({
        "changed": true,
        "projection": updated,
    }))
}

pub fn op_commit_plan_complete(payload: &Value) -> StudioResult<Value> {
    let projection = payload.get("projection").unwrap_or(&Value::Null);
    let raw_reason = payload
        .get("reason")
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();
    let reason_src = if raw_reason.is_empty() {
        "already_target_language"
    } else {
        &raw_reason
    };
    let reason = char_prefix(reason_src, 64).to_string();

    let mut updated = match projection {
        Value::Object(m) => Value::Object(m.clone()),
        _ => Value::Object(Map::new()),
    };
    if updated.get("_translateDone") == Some(&Value::Bool(true))
        && updated
            .get("_translateSkippedReason")
            .and_then(Value::as_str)
            == Some(reason.as_str())
    {
        return Ok(json!({
            "changed": false,
            "projection": updated,
        }));
    }
    if let Some(obj) = updated.as_object_mut() {
        obj.insert("_translateDone".to_string(), Value::Bool(true));
        obj.insert("_translateSkippedReason".to_string(), Value::String(reason));
        obj.remove("translatedContent");
        obj.remove("_showingTranslation");
    }
    Ok(json!({
        "changed": true,
        "projection": updated,
    }))
}

pub fn op_commit_plan_input_verdict(payload: &Value) -> StudioResult<Value> {
    let projection = payload.get("projection").unwrap_or(&Value::Null);
    let authored_text = opt_str(payload, "authored_text").unwrap_or("");
    let translated_text = payload.get("translated_text").and_then(Value::as_str);
    let model = opt_str(payload, "model");
    let failure_reason = payload.get("failure_reason").and_then(Value::as_str);
    let now_ts = payload.get("now_ts").and_then(Value::as_i64).unwrap_or(0);

    if translated_text.is_none() == failure_reason.is_none() {
        return Err(StudioError::value_error(
            "Exactly one of translated_text or failure_reason is required",
        ));
    }

    if input_translation_verdict_recorded(projection)
        || projection.get("content").and_then(Value::as_str) != Some(authored_text)
    {
        return Ok(json!({"already_settled": true}));
    }

    let updated = if let Some(tt) = translated_text {
        let (u, _, _) = merge_translation(projection, Some("content"), tt, model, None, None)?;
        u
    } else {
        let mut u = match projection {
            Value::Object(m) => Value::Object(m.clone()),
            _ => Value::Object(Map::new()),
        };
        if let Some(obj) = u.as_object_mut() {
            obj.insert(
                "_translateFailed".to_string(),
                failure_marker(failure_reason.unwrap_or(""), "", now_ts),
            );
        }
        u
    };

    Ok(json!({
        "already_settled": false,
        "projection": updated,
    }))
}

pub fn op_commit_verdict_predicates(payload: &Value) -> StudioResult<Value> {
    let mode = opt_str(payload, "mode").unwrap_or("");
    let projection = payload.get("projection").unwrap_or(&Value::Null);
    let result = match mode {
        "content_guard_refusal" => content_guard_refusal_recorded_normalized(projection),
        "translation_unavailable" => translation_unavailable_recorded_normalized(projection),
        "input_verdict" => input_translation_verdict_recorded(projection),
        _ => {
            return Err(StudioError::value_error(format!(
                "unknown commit verdict predicate mode: {mode}"
            )))
        }
    };
    Ok(json!(result))
}

pub fn op_commit_retry_plan(payload: &Value) -> StudioResult<Value> {
    let mode = opt_str(payload, "mode").unwrap_or("storage");
    if mode == "cas" {
        let attempt = payload.get("attempt").and_then(Value::as_u64).unwrap_or(0) as usize;
        let can_retry = attempt + 1 < MAX_PROJECTION_ATTEMPTS;
        return Ok(json!({
            "should_retry": can_retry,
            "delay": 0.02 * ((attempt + 1) as f64),
            "max_attempts": MAX_PROJECTION_ATTEMPTS,
        }));
    }
    let retryable = payload
        .get("retryable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let code = opt_str(payload, "code").unwrap_or("");
    let attempt = payload.get("attempt").and_then(Value::as_u64).unwrap_or(0) as usize;
    let is_retryable = retryable
        && matches!(
            code,
            "database_timeout" | "database_busy" | "database_unavailable"
        );
    let should_retry = is_retryable && attempt + 1 < MAX_STORAGE_ATTEMPTS;
    let delay = (STORAGE_RETRY_INITIAL_DELAY_S * (2_u64.pow(attempt.min(10) as u32) as f64))
        .min(STORAGE_RETRY_MAX_DELAY_S);
    Ok(json!({
        "is_retryable": is_retryable,
        "should_retry": should_retry,
        "delay": delay,
        "max_attempts": MAX_STORAGE_ATTEMPTS,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_and_stamp_int_and_str_keys() {
        let proj = json!({
            "content": "Final answer",
            "_translateFailed": {"reason": "provider", "error": "x", "at": 1},
            "segments": [
                {"type": "text", "text": "I will inspect", "deliverable": false, "llmRound": 1},
                {"type": "text", "text": "Final answer", "deliverable": true, "llmRound": 2},
                {"type": "thinking", "blockId": "thinking:llm-1", "text": "reason one", "llmRound": 1},
            ],
        });
        let res = op_commit_merge(&json!({
            "projection": proj,
            "field": "translatedContent",
            "translated_text": "最终答案",
            "model": "m1",
            "translations": [
                [["i", 1], "我会检查"],
                [["s", "thinking:llm-1"], "推理一"],
            ],
        }))
        .unwrap();
        assert_eq!(res["changed"], true);
        assert_eq!(res["stamped"], 2);
        assert!(res["projection"].get("_translateFailed").is_none());
        assert_eq!(
            res["projection"]["segments"][0]["translatedText"],
            "我会检查"
        );
        assert!(res["projection"]["segments"][1]
            .get("translatedText")
            .is_none());
        assert_eq!(res["projection"]["segments"][2]["translatedText"], "推理一");
    }

    #[test]
    fn test_verdict_predicates() {
        assert!(content_guard_refusal_recorded_normalized(&json!({
            "_translateFailed": {"reason": "content_refused", "error": "x"}
        })));
        assert!(content_guard_refusal_recorded_normalized(&json!({
            "translation": {"failure": {"reason": "worker_error", "error": "translation refused by content guard: verdict=echo"}}
        })));
        assert!(translation_unavailable_recorded_normalized(&json!({
            "translation": {"failure": {"reason": "timeout"}}
        })));
        assert!(input_translation_verdict_recorded(
            &json!({"originalContent": "hi"})
        ));
    }
}
