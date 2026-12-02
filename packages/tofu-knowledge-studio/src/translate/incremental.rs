//! Incremental preview deadline arithmetic, per-kind circuit-breaker /
//! contention / failure / recovery transitions, thinking-key parser, admission
//! check, translation finalizer, push-envelope builders, and rehydration filter
//! (`lib/translate/incremental.py`).

use crate::error::{StudioError, StudioResult};
use crate::translate::commit::is_py_truthy;
use crate::translate::engine_core::first_byte_timeout_seconds;
use crate::translate::notranslate::{
    extract_notranslate_blocks, has_translatable_text, parse_blocks_value,
    reattach_notranslate_blocks,
};
use crate::translate::text_ratios::py_strip;
use crate::util::{char_prefix, opt_str, py_fmt_fixed};
use serde_json::{json, Map, Value};

pub const PREVIEW_SOURCE_CHARS_PER_SECOND: f64 = 180.0;
pub const PREVIEW_DEADLINE_CAP_SECONDS: f64 = 120.0;
pub const PREVIEW_FAILURE_LIMIT: i64 = 3;
pub const PREVIEW_PAUSE_BASE_SECONDS: f64 = 60.0;
pub const PREVIEW_PAUSE_CAP_SECONDS: f64 = 600.0;
pub const PREVIEW_MAX_ATTEMPTS_PER_BLOCK: i64 = 3;

pub fn preview_deadline_seconds(source_chars: usize, floor_seconds: f64) -> f64 {
    let needed = first_byte_timeout_seconds(source_chars, None)
        + (source_chars as f64) / PREVIEW_SOURCE_CHARS_PER_SECOND;
    floor_seconds.max(PREVIEW_DEADLINE_CAP_SECONDS.min(needed))
}

fn next_pause_in_circuit(
    circuit: &mut Map<String, Value>,
    now: f64,
    pause_base: f64,
    pause_cap: f64,
) -> f64 {
    let previous = circuit.get("pauseSeconds").and_then(Value::as_f64);
    let pause = match previous {
        None => pause_base,
        Some(prev) => pause_cap.min(prev * 2.0),
    };
    circuit.insert("pauseSeconds".to_string(), json!(pause));
    circuit.insert("pausedUntil".to_string(), json!(now + pause));
    pause
}

pub fn op_incremental_preview_deadline(payload: &Value) -> StudioResult<Value> {
    let source_chars = payload
        .get("source_chars")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let floor_seconds = payload
        .get("floor_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(30.0);
    Ok(json!(preview_deadline_seconds(source_chars, floor_seconds)))
}

pub fn op_incremental_check_admission(payload: &Value) -> StudioResult<Value> {
    let env_flag = opt_str(payload, "env_flag").unwrap_or("1").to_lowercase();
    if matches!(env_flag.as_str(), "0" | "false" | "no" | "off") {
        return Ok(json!(false));
    }
    let has_task = payload
        .get("has_task")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_id = payload
        .get("has_id")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_conv_id = payload
        .get("has_conv_id")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_turn_id = payload
        .get("has_turn_id")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let auto_translate = payload
        .get("auto_translate")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(json!(
        has_task && has_id && has_conv_id && has_turn_id && auto_translate
    ))
}

pub fn op_incremental_parse_thinking_key(payload: &Value) -> StudioResult<Value> {
    let raw = opt_str(payload, "block_id").unwrap_or("");
    let key = py_strip(raw);
    if key.is_empty() {
        return Ok(json!({"valid": false}));
    }
    if let Some(rest) = key.strip_prefix("thinking:llm-") {
        if let Ok(round_number) = py_strip(rest).parse::<i64>() {
            return Ok(json!({
                "valid": true,
                "needs_batch_key": true,
                "round_number": round_number,
                "key": key,
            }));
        }
    }
    Ok(json!({
        "valid": true,
        "needs_batch_key": false,
        "key": key,
    }))
}

pub fn op_incremental_preview_paused(payload: &Value) -> StudioResult<Value> {
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let paused_until = payload
        .get("circuit")
        .and_then(Value::as_object)
        .and_then(|c| c.get("pausedUntil"))
        .and_then(Value::as_f64);
    Ok(json!(paused_until.is_some_and(|until| now < until)))
}

pub fn op_incremental_on_contention(payload: &Value) -> StudioResult<Value> {
    let mut circuit = payload
        .get("circuit")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let request_dispatched = payload
        .get("request_dispatched")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let retry_after_s = payload.get("retry_after_s").and_then(Value::as_f64);
    let failure_limit = payload
        .get("failure_limit")
        .and_then(Value::as_i64)
        .unwrap_or(PREVIEW_FAILURE_LIMIT);
    let pause_base = payload
        .get("pause_base")
        .and_then(Value::as_f64)
        .unwrap_or(PREVIEW_PAUSE_BASE_SECONDS);
    let pause_cap = payload
        .get("pause_cap")
        .and_then(Value::as_f64)
        .unwrap_or(PREVIEW_PAUSE_CAP_SECONDS);
    let task_tag = opt_str(payload, "task_tag").unwrap_or("");
    let kind = opt_str(payload, "kind").unwrap_or("");

    let mut pause: Option<f64> = None;
    if request_dispatched {
        let failures = circuit.get("failures").and_then(Value::as_i64).unwrap_or(0) + 1;
        circuit.insert("failures".to_string(), json!(failures));
        if failures >= failure_limit {
            pause = Some(next_pause_in_circuit(
                &mut circuit,
                now,
                pause_base,
                pause_cap,
            ));
        }
    }
    if pause.is_none() {
        if let Some(ra) = retry_after_s {
            if ra > 0.0 {
                pause = Some(ra);
            }
        }
    }
    let final_pause = match pause {
        None => next_pause_in_circuit(&mut circuit, now, pause_base, pause_cap),
        Some(p) => {
            let existing = circuit
                .get("pausedUntil")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            circuit.insert("pausedUntil".to_string(), json!(existing.max(now + p)));
            p
        }
    };

    let log_message = format!(
        "[IncTranslate] task={task_tag} {kind} preview yielded to shared contention for {}s; \
         original retained; terminal translation remains enabled",
        py_fmt_fixed(final_pause, 0)
    );

    Ok(json!({
        "circuit": Value::Object(circuit),
        "pause": final_pause,
        "defer_failed": request_dispatched,
        "log_message": log_message,
    }))
}

pub fn op_incremental_on_failure(payload: &Value) -> StudioResult<Value> {
    let terminal_reasoning = payload
        .get("terminal_reasoning")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut circuit = payload
        .get("circuit")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let failure_limit = payload
        .get("failure_limit")
        .and_then(Value::as_i64)
        .unwrap_or(PREVIEW_FAILURE_LIMIT);
    let pause_base = payload
        .get("pause_base")
        .and_then(Value::as_f64)
        .unwrap_or(PREVIEW_PAUSE_BASE_SECONDS);
    let pause_cap = payload
        .get("pause_cap")
        .and_then(Value::as_f64)
        .unwrap_or(PREVIEW_PAUSE_CAP_SECONDS);
    let task_tag = opt_str(payload, "task_tag").unwrap_or("");
    let key_str = opt_str(payload, "key_str").unwrap_or("");
    let kind = opt_str(payload, "kind").unwrap_or("");
    let exc_str = opt_str(payload, "exc_str").unwrap_or("");

    let mut pause: Option<f64> = None;
    let mut failures: i64 = 0;
    if !terminal_reasoning {
        failures = circuit.get("failures").and_then(Value::as_i64).unwrap_or(0) + 1;
        circuit.insert("failures".to_string(), json!(failures));
        if failures >= failure_limit {
            pause = Some(next_pause_in_circuit(
                &mut circuit,
                now,
                pause_base,
                pause_cap,
            ));
        }
    }

    let label = if terminal_reasoning {
        "terminal reasoning"
    } else {
        "preview retrying after"
    };
    let mut warnings = vec![format!(
        "[IncTranslate] task={task_tag} {label} segment {key_str} failed \
         ({kind} consecutive={failures}/{failure_limit}); terminal translation remains enabled: {}",
        char_prefix(exc_str, 300)
    )];
    if let Some(p) = pause {
        warnings.push(format!(
            "[IncTranslate] task={task_tag} {kind} previews paused for {}s; \
             missed blocks retry after the pause",
            py_fmt_fixed(p, 0)
        ));
    }

    Ok(json!({
        "circuit": Value::Object(circuit),
        "failures": failures,
        "pause": pause,
        "should_defer": !terminal_reasoning,
        "warnings": warnings,
    }))
}

pub fn op_incremental_on_success(payload: &Value) -> StudioResult<Value> {
    let terminal_reasoning = payload
        .get("terminal_reasoning")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut circuit = payload
        .get("circuit")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let task_tag = opt_str(payload, "task_tag").unwrap_or("");
    let kind = opt_str(payload, "kind").unwrap_or("");

    if terminal_reasoning {
        return Ok(json!({
            "circuit": Value::Object(circuit),
            "pop_attempt": false,
            "resumed_log": Value::Null,
        }));
    }

    circuit.remove("failures");
    let had_pause = circuit
        .remove("pauseSeconds")
        .is_some_and(|v| is_py_truthy(&v));
    let resumed_log = if had_pause {
        circuit.remove("pausedUntil");
        Value::String(format!(
            "[IncTranslate] task={task_tag} {kind} previews resumed after a pause"
        ))
    } else {
        Value::Null
    };

    Ok(json!({
        "circuit": Value::Object(circuit),
        "pop_attempt": true,
        "resumed_log": resumed_log,
    }))
}

pub fn op_incremental_defer_plan(payload: &Value) -> StudioResult<Value> {
    let cancelled = payload
        .get("cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if cancelled {
        return Ok(json!({"action": "cancelled"}));
    }
    let failed = payload
        .get("failed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let current_attempts = payload
        .get("current_attempts")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let max_attempts = payload
        .get("max_attempts")
        .and_then(Value::as_i64)
        .unwrap_or(PREVIEW_MAX_ATTEMPTS_PER_BLOCK);
    let spent = current_attempts + i64::from(failed);
    if spent >= max_attempts {
        return Ok(json!({
            "action": "exhausted",
            "update_attempts": failed,
            "spent": spent,
        }));
    }
    Ok(json!({
        "action": "store",
        "update_attempts": failed,
        "spent": spent,
    }))
}

pub fn op_incremental_prepare_translate(payload: &Value) -> StudioResult<Value> {
    let original = opt_str(payload, "original").unwrap_or("");
    let (body, protected) = extract_notranslate_blocks(original);
    if !protected.is_empty() && !has_translatable_text(&body) {
        let (restored, warnings) = reattach_notranslate_blocks(&body, &protected);
        return Ok(json!({
            "short_circuit": true,
            "translated": py_strip(&restored),
            "model": "skipped",
            "warnings": warnings,
        }));
    }
    Ok(json!({
        "short_circuit": false,
        "body": body,
        "protected": protected,
    }))
}

pub fn op_incremental_finalize_translate(payload: &Value) -> StudioResult<Value> {
    let raw = opt_str(payload, "translated").unwrap_or("");
    let blocks = parse_blocks_value(payload.get("protected"));
    let mut translated = py_strip(raw).to_string();
    let mut warnings = Vec::new();
    if !blocks.is_empty() {
        let (restored, warns) = reattach_notranslate_blocks(&translated, &blocks);
        translated = restored;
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
    if translated.is_empty() {
        return Err(StudioError::runtime_error(
            "Incremental translation produced empty content",
        ));
    }
    Ok(json!({
        "translated": translated,
        "model": model,
        "warnings": warnings,
    }))
}

pub fn op_incremental_push_payload(payload: &Value) -> StudioResult<Value> {
    let conv_id = opt_str(payload, "conversation_id").unwrap_or("");
    let turn_id = opt_str(payload, "turn_id").unwrap_or("");
    let msg_id = opt_str(payload, "message_id").unwrap_or("");

    if payload
        .get("segment_progress")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let key_str = opt_str(payload, "key_str").unwrap_or("");
        let partial = opt_str(payload, "partial").unwrap_or("");
        if py_strip(partial).is_empty() {
            return Ok(json!({"emit": false}));
        }
        return Ok(json!({
            "emit": true,
            "latest_value_key": key_str,
            "payload": {
                "type": "running",
                "status": "running",
                "statusKind": "in_progress",
                "partialByRound": { key_str: partial },
            },
        }));
    }

    let mut merged = payload
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    merged.insert("convId".to_string(), Value::String(conv_id.to_string()));
    merged.insert("turnId".to_string(), Value::String(turn_id.to_string()));
    merged.insert("msgId".to_string(), Value::String(msg_id.to_string()));
    merged.insert("field".to_string(), json!("translatedContent"));
    Ok(Value::Object(merged))
}

pub fn op_incremental_rehydrate_filter(payload: &Value) -> StudioResult<Value> {
    let conversation_id = opt_str(payload, "conversation_id").unwrap_or("");
    let mut previews: Vec<Value> = Vec::new();
    if let Some(tasks) = payload.get("tasks").and_then(Value::as_array) {
        for task in tasks {
            let Some(obj) = task.as_object() else {
                continue;
            };
            let conv = obj.get("convId").and_then(Value::as_str).unwrap_or("");
            let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
            let aborted = obj.get("aborted").is_some_and(is_py_truthy);
            let turn_id = obj.get("turnId").and_then(Value::as_str).unwrap_or("");
            if conv != conversation_id
                || !matches!(status, "pending" | "running")
                || aborted
                || turn_id.is_empty()
            {
                continue;
            }
            if let Some(trans) = obj.get("translations").and_then(Value::as_object) {
                if !trans.is_empty() {
                    previews.push(json!({
                        "turnId": turn_id,
                        "partialByRound": Value::Object(trans.clone()),
                    }));
                }
            }
        }
    }
    Ok(Value::Array(previews))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preview_deadline_and_circuit_doubling() {
        assert_eq!(preview_deadline_seconds(0, 30.0), 30.0);
        assert_eq!(preview_deadline_seconds(40_000, 30.0), 120.0);
        assert_eq!(preview_deadline_seconds(40_000, 300.0), 300.0);

        let mut circuit = json!({});
        let mut now = 1000.0;
        for _ in 0..3 {
            let res = op_incremental_on_failure(&json!({
                "terminal_reasoning": false,
                "circuit": circuit,
                "now": now,
                "task_tag": "t1",
                "key_str": "thinking:llm-1",
                "kind": "reasoning",
                "exc_str": "down",
            }))
            .unwrap();
            circuit = res["circuit"].clone();
        }
        let mut pauses = Vec::new();
        for _ in 0..6 {
            let until = circuit["pausedUntil"].as_f64().unwrap();
            pauses.push(until - now);
            now = until;
            let res = op_incremental_on_failure(&json!({
                "terminal_reasoning": false,
                "circuit": circuit,
                "now": now,
                "task_tag": "t1",
                "key_str": "thinking:probe",
                "kind": "reasoning",
                "exc_str": "down",
            }))
            .unwrap();
            circuit = res["circuit"].clone();
        }
        assert_eq!(pauses, vec![60.0, 120.0, 240.0, 480.0, 600.0, 600.0]);
    }

    #[test]
    fn test_parse_thinking_key() {
        let p = op_incremental_parse_thinking_key(&json!({"block_id": "thinking:llm-7"})).unwrap();
        assert_eq!(p["valid"], true);
        assert_eq!(p["needs_batch_key"], true);
        assert_eq!(p["round_number"], 7);

        let p2 =
            op_incremental_parse_thinking_key(&json!({"block_id": "thinking:terminal"})).unwrap();
        assert_eq!(p2["valid"], true);
        assert_eq!(p2["needs_batch_key"], false);
        assert_eq!(p2["key"], "thinking:terminal");
    }
}
