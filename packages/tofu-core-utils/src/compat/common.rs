//! Shared compatibility request/attribution/thinking logic (Rust port of `lib/compat/_common.py`).

use indexmap::IndexSet;
use serde_json::{json, Map, Value};

use crate::compat::json_fmt::{payload_object, py_str, py_truthy};
use crate::error::{CoreUtilsError, CoreUtilsResult};

pub const EFFORT_RUNGS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// Filter `apiRounds` to this task's adopted, authoring provider responses in ledger order.
pub fn answer_rows(task_id: Option<&Value>, rounds: Option<&Value>) -> Vec<Value> {
    let Some(arr) = rounds.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for row in arr {
        let Some(obj) = row.as_object() else {
            continue;
        };
        if obj.get("kind").is_some_and(py_truthy) || obj.contains_key("sourceRound") {
            continue;
        }
        if let Some(row_tid) = obj.get("taskId") {
            if !row_tid.is_null() {
                match task_id {
                    Some(tid) if row_tid == tid => {}
                    _ => continue,
                }
            }
        }
        if obj.get("responseAuthoring") == Some(&Value::Bool(false)) {
            continue;
        }
        let tag = match obj.get("tag") {
            Some(v) if py_truthy(v) => py_str(v).to_ascii_uppercase(),
            _ => String::new(),
        };
        if tag.contains("REFUSED") || tag.contains("DISCARDED") {
            continue;
        }
        if let Some(model) = obj.get("model").and_then(Value::as_str) {
            if !model.trim().is_empty() {
                rows.push(row.clone());
            }
        }
    }
    rows
}

/// True when no answer row exists yet billed attempts or a model switch occurred.
pub fn attribution_unknowable(
    fallback_model: Option<&Value>,
    terminal_fallback_model: Option<&Value>,
    rounds: Option<&Value>,
    event_types: Option<&Value>,
) -> bool {
    if fallback_model.is_some_and(py_truthy) || terminal_fallback_model.is_some_and(py_truthy) {
        return true;
    }
    if let Some(arr) = rounds.and_then(Value::as_array) {
        if arr.iter().any(|row| {
            row.as_object()
                .is_some_and(|obj| !obj.get("kind").is_some_and(py_truthy))
        }) {
            return true;
        }
    }
    if let Some(arr) = event_types.and_then(Value::as_array) {
        for item in arr {
            if item.as_str() == Some("model_fallback") {
                return true;
            }
            if item
                .as_object()
                .and_then(|obj| obj.get("type"))
                .and_then(Value::as_str)
                == Some("model_fallback")
            {
                return true;
            }
        }
    }
    false
}

/// Resolve `(answering_model, served_models)` from paid ledger evidence, or fail closed.
pub fn responding_models(payload: &Value) -> CoreUtilsResult<(String, Vec<String>)> {
    let task_id = payload.get("task_id");
    let requested_model = payload
        .get("requested_model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let rounds = match payload.get("event_rounds") {
        Some(v) if py_truthy(v) => Some(v),
        _ => match payload.get("task_rounds") {
            Some(v) if py_truthy(v) => Some(v),
            _ => payload.get("rounds"),
        },
    };
    let rows = answer_rows(task_id, rounds);
    if !rows.is_empty() {
        let mut seen: IndexSet<String> = IndexSet::new();
        let mut last = String::new();
        for row in &rows {
            if let Some(m) = row
                .as_object()
                .and_then(|o| o.get("model"))
                .and_then(Value::as_str)
            {
                let trimmed = m.trim().to_string();
                seen.insert(trimmed.clone());
                last = trimmed;
            }
        }
        return Ok((last, seen.into_iter().collect()));
    }
    if attribution_unknowable(
        payload.get("fallback_model"),
        payload.get("terminal_fallback_model"),
        rounds,
        payload.get("event_types"),
    ) {
        return Err(CoreUtilsError::new(
            "CompatModelAttributionUnknown",
            "A model switch occurred during this turn, but no paid response record identifies the model that produced the answer.",
        ));
    }
    Ok((requested_model.clone(), vec![requested_model]))
}

/// Compute the shared cfg fields common to OpenAI and Anthropic compat requests.
pub fn common_cfg_updates(body: &Map<String, Value>) -> Map<String, Value> {
    let mut updates = Map::new();
    if let Some(model) = body.get("model") {
        if py_truthy(model) {
            updates.insert("model".into(), model.clone());
            updates.insert("preset".into(), model.clone());
        }
    }
    if let Some(v) = body.get("temperature") {
        updates.insert("temperature".into(), v.clone());
    }
    if let Some(v) = body.get("max_tokens") {
        updates.insert("maxTokens".into(), v.clone());
    }
    if let Some(v) = body.get("top_p") {
        updates.insert("topP".into(), v.clone());
    }
    if let Some(v) = body.get("tools") {
        updates.insert("tools".into(), v.clone());
    }
    if let Some(v) = body.get("tool_choice") {
        updates.insert("toolChoice".into(), v.clone());
    }
    updates
}

/// Extract normalized effort rung from `output_config.effort`, `effort`,
/// `reasoning_effort`, or `reasoning.effort`.
///
/// Returns `(rung, ignored_raw)` where `ignored_raw` is `Some(raw)` when a
/// non-empty unrecognized string rung was dropped (for caller debug logging).
pub fn extract_effort(body: &Map<String, Value>) -> (String, Option<Value>) {
    let raw = body
        .get("output_config")
        .and_then(Value::as_object)
        .and_then(|oc| oc.get("effort"))
        .filter(|v| py_truthy(v))
        .or_else(|| body.get("effort").filter(|v| py_truthy(v)))
        .or_else(|| body.get("reasoning_effort").filter(|v| py_truthy(v)))
        .or_else(|| {
            body.get("reasoning")
                .and_then(Value::as_object)
                .and_then(|r| r.get("effort"))
                .filter(|v| py_truthy(v))
        });
    let Some(raw_val) = raw else {
        return (String::new(), None);
    };
    let Some(raw_str) = raw_val.as_str() else {
        return (String::new(), None);
    };
    let lowered = raw_str.trim().to_ascii_lowercase();
    let rung = if lowered == "minimal" {
        "low".to_string()
    } else {
        lowered
    };
    if !rung.is_empty() && !EFFORT_RUNGS.contains(&rung.as_str()) {
        return (String::new(), Some(raw_val.clone()));
    }
    (rung, None)
}

/// Apply inbound thinking + effort semantics onto `cfg` in place.
/// Returns `Some(raw)` if an unrecognized effort rung was ignored.
pub fn apply_thinking_cfg_to_map(
    cfg: &mut Map<String, Value>,
    body: &Map<String, Value>,
    is_claude_opus_47: bool,
    is_claude: bool,
) -> Option<Value> {
    let thinking_obj = body.get("thinking").and_then(Value::as_object);
    let t_type = thinking_obj
        .and_then(|obj| obj.get("type"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    if t_type == "disabled" {
        cfg.insert("thinkingEnabled".into(), Value::Bool(false));
        return None;
    }

    if t_type == "adaptive" || t_type == "enabled" {
        cfg.insert("thinkingEnabled".into(), Value::Bool(true));
        if t_type == "enabled" {
            if let Some(budget_val) = thinking_obj.and_then(|obj| obj.get("budget_tokens")) {
                // Match Python `isinstance(budget, int) and budget > 0`
                // (accepting JSON integers and bool True -> 1, rejecting floats/strings).
                let budget_opt = match budget_val {
                    Value::Number(n) => n.as_i64(),
                    Value::Bool(b) => Some(i64::from(*b)),
                    _ => None,
                };
                if let Some(budget) = budget_opt {
                    if budget > 0 {
                        let depth = if budget <= 8192 {
                            "medium"
                        } else if budget <= 16384 {
                            "high"
                        } else if budget <= 32768 {
                            "xhigh"
                        } else {
                            "max"
                        };
                        cfg.insert("thinkingDepth".into(), Value::String(depth.into()));
                    }
                }
            }
        }
    } else if t_type.is_empty() {
        if is_claude_opus_47 {
            cfg.insert("thinkingEnabled".into(), Value::Bool(true));
        } else if is_claude {
            cfg.insert("thinkingEnabled".into(), Value::Bool(false));
        }
    }

    let (rung, ignored) = extract_effort(body);
    if !rung.is_empty() {
        cfg.insert("thinkingDepth".into(), Value::String(rung));
        cfg.entry("thinkingEnabled".to_string())
            .or_insert(Value::Bool(true));
    }
    ignored
}

/// Apply the auto-tool disable defaults when the caller supplied an explicit `tools` field.
pub fn apply_tools_defaults_to_map(cfg: &mut Map<String, Value>, body: &Map<String, Value>) {
    if body.contains_key("tools") {
        cfg.entry("searchMode".to_string())
            .or_insert_with(|| Value::String("off".into()));
        cfg.entry("fetchEnabled".to_string())
            .or_insert(Value::Bool(false));
        cfg.entry("mcpEnabled".to_string())
            .or_insert(Value::Bool(false));
    }
}

// ── RPC entry points ────────────────────────────────────────────────

pub fn op_answer_rows(payload: &Value) -> CoreUtilsResult<Value> {
    let rows = answer_rows(payload.get("task_id"), payload.get("rounds"));
    Ok(Value::Array(rows))
}

pub fn op_attribution_unknowable(payload: &Value) -> CoreUtilsResult<Value> {
    let unknowable = attribution_unknowable(
        payload.get("fallback_model"),
        payload.get("terminal_fallback_model"),
        payload.get("rounds"),
        payload.get("event_types"),
    );
    Ok(Value::Bool(unknowable))
}

pub fn op_responding_models(payload: &Value) -> CoreUtilsResult<Value> {
    let (model, served) = responding_models(payload)?;
    Ok(json!({
        "model": model,
        "served_models": served,
    }))
}

pub fn op_apply_common_cfg(payload: &Value) -> CoreUtilsResult<Value> {
    let body = payload_object(payload, "body")?;
    Ok(Value::Object(common_cfg_updates(body)))
}

pub fn op_extract_effort(payload: &Value) -> CoreUtilsResult<Value> {
    let body = payload_object(payload, "body")?;
    let (rung, ignored) = extract_effort(body);
    Ok(json!({
        "rung": rung,
        "ignored_effort": ignored,
    }))
}

pub fn op_apply_thinking_cfg(payload: &Value) -> CoreUtilsResult<Value> {
    let body = payload_object(payload, "body")?;
    let is_opus47 = payload
        .get("is_claude_opus_47")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_cl = payload
        .get("is_claude")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_existing_thinking_enabled = payload
        .get("has_thinking_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut updates = Map::new();
    let ignored = apply_thinking_cfg_to_map(&mut updates, body, is_opus47, is_cl);

    // If the caller's cfg already had thinkingEnabled and the only reason
    // thinkingEnabled was added was the effort-rung setdefault (i.e. thinking
    // was absent on a non-Claude model), do not overwrite the caller's value.
    let thinking_obj = body.get("thinking").and_then(Value::as_object);
    let t_type = thinking_obj
        .and_then(|obj| obj.get("type"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let explicit_or_vendor = matches!(t_type.as_str(), "disabled" | "adaptive" | "enabled")
        || (t_type.is_empty() && (is_opus47 || is_cl));
    if has_existing_thinking_enabled && !explicit_or_vendor {
        updates.remove("thinkingEnabled");
    }

    Ok(json!({
        "updates": updates,
        "ignored_effort": ignored,
    }))
}

pub fn op_apply_tools_defaults(payload: &Value) -> CoreUtilsResult<Value> {
    let body = payload_object(payload, "body")?;
    let mut cfg = payload
        .get("cfg")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    apply_tools_defaults_to_map(&mut cfg, body);
    Ok(Value::Object(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_attribution_uses_last_adopted_answer_row() {
        let payload = json!({
            "task_id": "task-a",
            "requested_model": "requested-model",
            "task_rounds": [
                {"round": 1, "model": "requested-model", "tag": "R1-REFUSED", "responseAuthoring": false},
                {"round": 1, "model": "fallback-model", "tag": "R1-FALLBACK"},
                {"round": 2, "model": "discarded", "tag": "R2-DISCARDED"},
                {"round": 2, "model": "requested-model", "tag": "R2"},
                {"round": 3, "model": "child-model", "taskId": "child", "sourceRound": 1},
                {"round": "fallback", "model": "synthesis-model", "tag": "FALLBACK"},
                {"round": "compaction-1", "kind": "compaction", "model": "compactor"}
            ],
            "event_types": []
        });
        let (model, served) = responding_models(&payload).unwrap();
        assert_eq!(model, "synthesis-model");
        assert_eq!(
            served,
            vec!["fallback-model", "requested-model", "synthesis-model"]
        );
    }

    #[test]
    fn attribution_without_ledger_and_with_switch_fails_closed() {
        let payload = json!({
            "task_id": "t1",
            "requested_model": "req",
            "fallback_model": "fb",
            "task_rounds": [],
            "event_types": []
        });
        let err = responding_models(&payload).unwrap_err();
        assert_eq!(err.error_type, "CompatModelAttributionUnknown");
    }

    #[test]
    fn attribution_without_ledger_or_switch_keeps_requested() {
        let payload = json!({
            "task_id": "t1",
            "requested_model": "req",
            "task_rounds": [],
            "event_types": []
        });
        let (model, served) = responding_models(&payload).unwrap();
        assert_eq!(model, "req");
        assert_eq!(served, vec!["req"]);
    }

    #[test]
    fn thinking_semantics_all_four_shapes_and_effort_precedence() {
        let mut cfg = Map::new();
        let body: Map<String, Value> = serde_json::from_value(json!({
            "thinking": {"type": "disabled"},
            "output_config": {"effort": "max"}
        }))
        .unwrap();
        apply_thinking_cfg_to_map(&mut cfg, &body, true, true);
        assert_eq!(cfg.get("thinkingEnabled"), Some(&json!(false)));
        assert!(!cfg.contains_key("thinkingDepth"));

        let mut cfg2 = Map::new();
        let body2: Map<String, Value> = serde_json::from_value(json!({
            "thinking": {"type": "enabled", "budget_tokens": 4096},
            "output_config": {"effort": "max"},
            "effort": "low"
        }))
        .unwrap();
        apply_thinking_cfg_to_map(&mut cfg2, &body2, true, true);
        assert_eq!(cfg2.get("thinkingEnabled"), Some(&json!(true)));
        assert_eq!(cfg2.get("thinkingDepth"), Some(&json!("max")));

        let mut cfg3 = Map::new();
        let body3: Map<String, Value> = serde_json::from_value(json!({})).unwrap();
        apply_thinking_cfg_to_map(&mut cfg3, &body3, false, false);
        assert!(!cfg3.contains_key("thinkingEnabled"));

        let mut cfg4 = Map::new();
        let body4: Map<String, Value> = serde_json::from_value(json!({
            "reasoning_effort": "minimal"
        }))
        .unwrap();
        apply_thinking_cfg_to_map(&mut cfg4, &body4, true, true);
        assert_eq!(cfg4.get("thinkingDepth"), Some(&json!("low")));

        let mut cfg5 = Map::new();
        let body5: Map<String, Value> = serde_json::from_value(json!({
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "turbo"}
        }))
        .unwrap();
        let ignored = apply_thinking_cfg_to_map(&mut cfg5, &body5, true, true);
        assert_eq!(ignored, Some(json!("turbo")));
        assert!(!cfg5.contains_key("thinkingDepth"));
        assert_eq!(cfg5.get("thinkingEnabled"), Some(&json!(true)));
    }
}
