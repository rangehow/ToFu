//! Async translation worker validation, frame builders, progress throttle +
//! partial reattachment, finalization, error classification, and commit-retry
//! schedule (`lib/translate/runtime/_worker.py`).

use crate::error::StudioResult;
use crate::translate::commit::is_py_truthy;
use crate::translate::errors::CONTENT_GUARD_REFUSAL_KIND;
use crate::translate::notranslate::{
    extract_notranslate_blocks, has_translatable_text, parse_blocks_value,
    reattach_notranslate_blocks, reattach_notranslate_blocks_partial,
};
use crate::translate::prompt::strip_notranslate_tags;
use crate::translate::text_ratios::py_strip;
use crate::util::{char_prefix, opt_str};
use serde_json::{json, Map, Value};

pub const TERMINAL_DELIVERABLE_BLOCK_ID: &str = "text:terminal";

pub fn build_frame_identity(
    conversation_id: &str,
    turn_id: &str,
    message_id: &str,
    field: &str,
    extra: Option<&Map<String, Value>>,
) -> Value {
    let mut map = Map::new();
    if let Some(ex) = extra {
        for (k, v) in ex {
            map.insert(k.clone(), v.clone());
        }
    }
    map.insert(
        "convId".to_string(),
        Value::String(conversation_id.to_string()),
    );
    map.insert("turnId".to_string(), Value::String(turn_id.to_string()));
    map.insert("msgId".to_string(), Value::String(message_id.to_string()));
    map.insert("field".to_string(), Value::String(field.to_string()));
    Value::Object(map)
}

pub fn op_worker_validate_binding(payload: &Value) -> StudioResult<Value> {
    let conv_id = opt_str(payload, "conversation_id").unwrap_or("");
    let turn_id = opt_str(payload, "turn_id").unwrap_or("");
    let user_id_present = payload
        .get("user_id_present")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let bound_to_turn = !conv_id.is_empty() || !turn_id.is_empty();
    let valid = !bound_to_turn || (!conv_id.is_empty() && !turn_id.is_empty() && user_id_present);
    let error_message = if valid {
        Value::Null
    } else {
        json!("conversation-bound translation requires conversationId, turnId, and userId")
    };
    Ok(json!({
        "bound_to_turn": bound_to_turn,
        "valid": valid,
        "error_message": error_message,
    }))
}

pub fn op_worker_frame_identity(payload: &Value) -> StudioResult<Value> {
    let conv_id = opt_str(payload, "conversation_id").unwrap_or("");
    let turn_id = opt_str(payload, "turn_id").unwrap_or("");
    let msg_id = opt_str(payload, "message_id").unwrap_or("");
    let field = opt_str(payload, "field").unwrap_or("");
    let extra = payload.get("extra").and_then(Value::as_object);
    Ok(build_frame_identity(conv_id, turn_id, msg_id, field, extra))
}

pub fn op_worker_prepare_text(payload: &Value) -> StudioResult<Value> {
    let text = opt_str(payload, "text").unwrap_or("");
    let (translatable_text, protected_blocks) = extract_notranslate_blocks(text);
    let is_protected_only =
        !protected_blocks.is_empty() && !has_translatable_text(&translatable_text);
    let stripped_original = if is_protected_only {
        strip_notranslate_tags(text)
    } else {
        String::new()
    };
    Ok(json!({
        "translatable_text": translatable_text,
        "protected_blocks": protected_blocks,
        "is_protected_only": is_protected_only,
        "stripped_original": stripped_original,
    }))
}

pub fn op_worker_progress_plan(payload: &Value) -> StudioResult<Value> {
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let last_partial_at = payload
        .get("last_partial_at")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if now - last_partial_at < 0.10 {
        return Ok(json!({"emit": false}));
    }
    let partial = opt_str(payload, "partial").unwrap_or("");
    let blocks = parse_blocks_value(payload.get("protected_blocks"));
    let visible_partial = reattach_notranslate_blocks_partial(partial, &blocks);
    let bound_to_turn = payload
        .get("bound_to_turn")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let conv_id = opt_str(payload, "conversation_id").unwrap_or("");
    let turn_id = opt_str(payload, "turn_id").unwrap_or("");
    let msg_id = opt_str(payload, "message_id").unwrap_or("");
    let field = opt_str(payload, "field").unwrap_or("");

    let mut fields = Map::new();
    fields.insert(
        "partial".to_string(),
        Value::String(visible_partial.clone()),
    );
    fields.insert("partialUpdatedAt".to_string(), json!(now));
    let by_block = if bound_to_turn {
        let m = json!({ TERMINAL_DELIVERABLE_BLOCK_ID: visible_partial });
        fields.insert("partialByRound".to_string(), m.clone());
        Some(m)
    } else {
        None
    };

    let frame = if !conv_id.is_empty() {
        let mut ex = Map::new();
        ex.insert("type".to_string(), json!("running"));
        ex.insert("status".to_string(), json!("running"));
        ex.insert("partial".to_string(), Value::String(visible_partial));
        if let Some(bb) = by_block {
            ex.insert("partialByRound".to_string(), bb);
        }
        build_frame_identity(conv_id, turn_id, msg_id, field, Some(&ex))
    } else {
        Value::Null
    };

    Ok(json!({
        "emit": true,
        "last_partial_at": now,
        "fields": Value::Object(fields),
        "frame": frame,
    }))
}

pub fn op_worker_finalize_translation(payload: &Value) -> StudioResult<Value> {
    let raw = opt_str(payload, "translated").unwrap_or("");
    let blocks = parse_blocks_value(payload.get("protected_blocks"));
    let mut translated = py_strip(raw).to_string();
    let mut warnings = Vec::new();
    if !blocks.is_empty() {
        let (restored, warns) = reattach_notranslate_blocks(&translated, &blocks);
        translated = py_strip(&restored).to_string();
        warnings = warns;
    }
    let model = payload
        .get("usage")
        .and_then(Value::as_object)
        .and_then(|u| {
            u.get("_dispatch")
                .and_then(Value::as_object)
                .and_then(|d| d.get("model"))
                .filter(|v| is_py_truthy(v))
                .and_then(Value::as_str)
                .or_else(|| {
                    u.get("model")
                        .filter(|v| is_py_truthy(v))
                        .and_then(Value::as_str)
                })
        })
        .unwrap_or("unknown")
        .to_string();

    Ok(json!({
        "translated": translated,
        "model": model,
        "empty": translated.is_empty(),
        "warnings": warnings,
    }))
}

pub fn op_worker_classify_error(payload: &Value) -> StudioResult<Value> {
    let error_class = opt_str(payload, "error_class").unwrap_or("other");
    let exc_str = opt_str(payload, "exc_str").unwrap_or("");
    let conv_id = opt_str(payload, "conversation_id").unwrap_or("");
    let turn_id = opt_str(payload, "turn_id").unwrap_or("");
    let msg_id = opt_str(payload, "message_id").unwrap_or("");
    let field = opt_str(payload, "field").unwrap_or("");
    let has_system_prompt = payload
        .get("has_system_prompt")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let target = opt_str(payload, "target").unwrap_or("");
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (refused, kind): (bool, Option<&'static str>) = match error_class {
        "content_refused" => (true, Some(CONTENT_GUARD_REFUSAL_KIND)),
        "no_admissible_provider" => (false, Some("no_slot")),
        "deadline_exhausted" => (false, Some("timeout")),
        _ => (false, None),
    };

    let task_uid = payload.get("task_user_id");
    let meta_uid = payload.get("meta_user_id");
    let arg_uid = payload.get("arg_user_id");
    let owner = task_uid
        .filter(|v| is_py_truthy(v))
        .or_else(|| meta_uid.filter(|v| is_py_truthy(v)))
        .or(arg_uid)
        .cloned()
        .unwrap_or(Value::Null);
    let owner_present = !owner.is_null() && owner.as_str() != Some("");

    let is_bound_translated =
        !conv_id.is_empty() && !turn_id.is_empty() && field == "translatedContent" && owner_present;
    let err_short = char_prefix(exc_str, 300).to_string();
    let mark_reason = kind.unwrap_or("worker_error");

    let mut ex = Map::new();
    ex.insert("type".to_string(), json!("error"));
    ex.insert("status".to_string(), json!("error"));
    ex.insert("errorMessage".to_string(), Value::String(err_short.clone()));
    let error_frame = build_frame_identity(conv_id, turn_id, msg_id, field, Some(&ex));

    let should_enrich_if_finished =
        is_bound_translated && has_system_prompt && !target.is_empty() && !aborted;

    Ok(json!({
        "refused": refused,
        "kind": kind,
        "owner": owner,
        "should_mark_failed": is_bound_translated,
        "mark_reason": mark_reason,
        "error_message": err_short,
        "error_frame": error_frame,
        "should_enrich_if_finished": should_enrich_if_finished,
    }))
}

pub fn op_worker_commit_retry_delay(payload: &Value) -> StudioResult<Value> {
    let attempt = payload.get("attempt").and_then(Value::as_u64).unwrap_or(1) as usize;
    let delays: Vec<f64> = payload
        .get("delays")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_else(|| vec![30.0, 120.0, 300.0]);
    if attempt == 0 || attempt > delays.len() {
        return Ok(json!({
            "should_retry": false,
            "delay": 0.0,
            "total": delays.len(),
        }));
    }
    Ok(json!({
        "should_retry": true,
        "delay": delays[attempt - 1],
        "total": delays.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_worker_progress_and_error_classification() {
        let skipped = op_worker_progress_plan(&json!({
            "now": 10.05,
            "last_partial_at": 10.0,
            "partial": "hi",
        }))
        .unwrap();
        assert_eq!(skipped["emit"], false);

        let emitted = op_worker_progress_plan(&json!({
            "now": 10.2,
            "last_partial_at": 10.0,
            "partial": "译文 ⟦NT_0⟧",
            "protected_blocks": [{"placeholder": "⟦NT_0⟧", "content": "CODE", "kind": "notranslate"}],
            "bound_to_turn": true,
            "conversation_id": "c1",
            "turn_id": "t1",
            "message_id": "m1",
            "field": "translatedContent",
        }))
        .unwrap();
        assert_eq!(emitted["emit"], true);
        assert_eq!(emitted["fields"]["partial"], "译文 CODE");
        assert_eq!(
            emitted["fields"]["partialByRound"]["text:terminal"],
            "译文 CODE"
        );

        let err = op_worker_classify_error(&json!({
            "error_class": "content_refused",
            "exc_str": "refused",
            "conversation_id": "c1",
            "turn_id": "t1",
            "field": "translatedContent",
            "arg_user_id": 7,
            "has_system_prompt": true,
            "target": "Chinese",
            "aborted": false,
        }))
        .unwrap();
        assert_eq!(err["refused"], true);
        assert_eq!(err["kind"], "content_refused");
        assert_eq!(err["should_mark_failed"], true);
        assert_eq!(err["should_enrich_if_finished"], true);
    }
}
