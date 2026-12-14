//! Pure-Rust execution consumption limits validation, deadline clamping, and counting.
//!
//! Mirrors `packages/tofu-core-rs/src` and limit helpers in `execution_budget`.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExecutionLimits {
    pub max_tokens: Option<u64>,
    pub max_tool_calls: Option<u64>,
    pub deadline: Option<f64>,
}

impl ExecutionLimits {
    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert(
            "max_tokens".into(),
            self.max_tokens.map(Value::from).unwrap_or(Value::Null),
        );
        m.insert(
            "max_tool_calls".into(),
            self.max_tool_calls.map(Value::from).unwrap_or(Value::Null),
        );
        m.insert(
            "deadline".into(),
            match self.deadline {
                Some(d) => serde_json::Number::from_f64(d)
                    .map(Value::Number)
                    .unwrap_or(Value::Null),
                None => Value::Null,
            },
        );
        Value::Object(m)
    }

    pub fn is_bounded(&self) -> bool {
        self.max_tokens.is_some() || self.max_tool_calls.is_some() || self.deadline.is_some()
    }
}

pub fn parse_exact_u64(val: &Value) -> Option<u64> {
    if val.is_boolean() {
        return None;
    }
    val.as_u64()
}

pub fn parse_exact_nonneg_f64(val: &Value) -> Option<f64> {
    if val.is_boolean() {
        return None;
    }
    let n = val.as_number()?;
    let f = n.as_f64()?;
    if f.is_finite() && f >= 0.0 {
        Some(f)
    } else {
        None
    }
}

/// Validate `executionLimits` exactly matching `packages/tofu-core-rs/src`.
pub fn validate_execution_limits(limits: &Value) -> Result<Option<ExecutionLimits>, String> {
    if limits.is_null() {
        return Ok(None);
    }
    let Some(obj) = limits.as_object() else {
        return Err("executionLimits must be an object".to_owned());
    };
    let max_tokens = match obj.get("max_tokens") {
        None => {
            return Err(
                "executionLimits.max_tokens must be null or a nonnegative integer".to_owned(),
            )
        }
        Some(Value::Null) => None,
        Some(v) => Some(parse_exact_u64(v).ok_or_else(|| {
            "executionLimits.max_tokens must be null or a nonnegative integer".to_owned()
        })?),
    };
    let max_tool_calls = match obj.get("max_tool_calls") {
        None => {
            return Err(
                "executionLimits.max_tool_calls must be null or a nonnegative integer".to_owned(),
            )
        }
        Some(Value::Null) => None,
        Some(v) => Some(parse_exact_u64(v).ok_or_else(|| {
            "executionLimits.max_tool_calls must be null or a nonnegative integer".to_owned()
        })?),
    };
    let deadline = match obj.get("deadline") {
        None => {
            return Err(
                "executionLimits.deadline must be null or a finite nonnegative timestamp"
                    .to_owned(),
            )
        }
        Some(Value::Null) => None,
        Some(v) => Some(parse_exact_nonneg_f64(v).ok_or_else(|| {
            "executionLimits.deadline must be null or a finite nonnegative timestamp".to_owned()
        })?),
    };
    Ok(Some(ExecutionLimits {
        max_tokens,
        max_tool_calls,
        deadline,
    }))
}

/// Preserve extra keys (if any) on `limits` while clamping `deadline` to the earliest expiry.
pub fn with_run_deadline(limits: &Value, deadline_val: &Value) -> Result<Value, String> {
    validate_execution_limits(limits)?;
    let mut merged: Map<String, Value> = match limits.as_object() {
        Some(obj) => obj.clone(),
        None => {
            let mut m = Map::new();
            m.insert("max_tokens".into(), Value::Null);
            m.insert("max_tool_calls".into(), Value::Null);
            m.insert("deadline".into(), Value::Null);
            m
        }
    };
    let mut candidate = merged.clone();
    candidate.insert("deadline".into(), deadline_val.clone());
    validate_execution_limits(&Value::Object(candidate))?;

    let new_d = parse_exact_nonneg_f64(deadline_val).ok_or_else(|| {
        "executionLimits.deadline must be null or a finite nonnegative timestamp".to_owned()
    })?;
    let replace = match merged.get("deadline") {
        None | Some(Value::Null) => true,
        Some(existing) => parse_exact_nonneg_f64(existing).is_none_or(|cur| new_d < cur),
    };
    if replace {
        merged.insert("deadline".into(), deadline_val.clone());
    }
    Ok(Value::Object(merged))
}

/// Evaluate local task limit reason given normalized usage input/output totals and admitted tool calls.
pub fn evaluate_local_limit_reason(
    limits: &Value,
    usage_total_tokens: u64,
    tool_calls_admitted: u64,
    pending_tools: u64,
    now_epoch_s: f64,
) -> Option<&'static str> {
    let obj = limits.as_object()?;
    if let Some(d) = obj.get("deadline").and_then(parse_exact_nonneg_f64) {
        if now_epoch_s >= d {
            return Some("execution_deadline_exceeded");
        }
    }
    if let Some(cap) = obj.get("max_tokens").and_then(parse_exact_u64) {
        if usage_total_tokens >= cap {
            return Some("execution_token_budget_exhausted");
        }
    }
    if pending_tools > 0 {
        if let Some(cap) = obj.get("max_tool_calls").and_then(parse_exact_u64) {
            if tool_calls_admitted.saturating_add(pending_tools) > cap {
                return Some("execution_tool_budget_exhausted");
            }
        }
    }
    None
}

/// Evaluate local & per-call tool admission for `admit_tool_execution`.
pub fn evaluate_admit_tool(
    limits: &Value,
    budget_reason: Option<&str>,
    usage_total_tokens: u64,
    control_tool_calls: u64,
    admitted: u64,
    now_s: f64,
) -> Value {
    if let Some(r) = budget_reason.filter(|s| !s.is_empty()) {
        return json!({ "admitted": false, "reason": r });
    }
    if let Some(r) =
        evaluate_local_limit_reason(limits, usage_total_tokens, control_tool_calls, 0, now_s)
    {
        return json!({ "admitted": false, "reason": r });
    }
    if let Some(cap) = limits
        .as_object()
        .and_then(|o| o.get("max_tool_calls"))
        .and_then(parse_exact_u64)
    {
        if admitted >= cap {
            return json!({
                "admitted": false,
                "reason": "execution_tool_budget_exhausted",
            });
        }
    }
    json!({
        "admitted": true,
        "next_admitted": admitted.saturating_add(1),
    })
}

/// Intersect two validated execution limit objects (taking the tighter bound per dimension).
pub fn narrow_limits_maps(current: &Map<String, Value>, incoming: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for key in ["max_tokens", "max_tool_calls"] {
        let a = current.get(key).and_then(parse_exact_u64);
        let b = incoming.get(key).and_then(parse_exact_u64);
        let narrowed = match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        };
        out.insert(key.into(), narrowed.map(Value::from).unwrap_or(Value::Null));
    }
    let da = current.get("deadline").and_then(parse_exact_nonneg_f64);
    let db = incoming.get("deadline").and_then(parse_exact_nonneg_f64);
    let narrowed_d = match (da, db) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    };
    out.insert(
        "deadline".into(),
        narrowed_d
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .unwrap_or(Value::Null),
    );
    Value::Object(out)
}

/// Count per-call receipts and legacy grouped receipts once.
pub fn count_tool_calls(tool_rounds: &[Value]) -> u64 {
    let mut count: u64 = 0;
    let mut ids: HashSet<String> = HashSet::new();
    for row in tool_rounds {
        let Some(obj) = row.as_object() else {
            continue;
        };
        if let Some(tcs) = obj.get("tool_calls").and_then(Value::as_array) {
            count += tcs.len() as u64;
        } else {
            let has_name = obj.get("toolName").is_some_and(is_truthy);
            let call_id_val = obj.get("toolCallId").filter(|v| is_truthy(v));
            if has_name || call_id_val.is_some() {
                if let Some(cid) = call_id_val {
                    let key = cid
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| cid.to_string());
                    if ids.insert(key) {
                        count += 1;
                    }
                } else {
                    count += 1;
                }
            }
        }
    }
    count
}

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Compute `execution_deadline_unix_ms` from optional task limits and tree limits.
pub fn execution_deadline_unix_ms(
    task_limits: &Value,
    tree_limits: &Value,
) -> Result<Option<u64>, String> {
    let parsed_task = validate_execution_limits(task_limits)?;
    let parsed_tree = validate_execution_limits(tree_limits)?;
    let mut deadlines = Vec::new();
    if let Some(d) = parsed_task.and_then(|l| l.deadline) {
        deadlines.push(d);
    }
    if let Some(d) = parsed_tree.and_then(|l| l.deadline) {
        deadlines.push(d);
    }
    if deadlines.is_empty() {
        return Ok(None);
    }
    let earliest = deadlines.into_iter().fold(f64::INFINITY, f64::min);
    let ms = earliest * 1000.0;
    if !ms.is_finite() || ms < 0.0 || ms > (u64::MAX as f64) {
        return Err("execution deadline exceeds native timestamp bounds".to_owned());
    }
    let floored = ms.floor();
    if floored >= 18446744073709551616.0_f64 {
        return Err("execution deadline exceeds native timestamp bounds".to_owned());
    }
    Ok(Some(floored as u64))
}

pub fn default_limits_value() -> Value {
    json!({
        "max_tokens": null,
        "max_tool_calls": null,
        "deadline": null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_execution_limits_strictly() {
        assert!(validate_execution_limits(&Value::Null).unwrap().is_none());
        let ok = json!({"max_tokens": 100, "max_tool_calls": null, "deadline": 123.5});
        let parsed = validate_execution_limits(&ok).unwrap().unwrap();
        assert_eq!(parsed.max_tokens, Some(100));
        assert_eq!(parsed.deadline, Some(123.5));

        let bad_bool = json!({"max_tokens": true, "max_tool_calls": null, "deadline": null});
        let err_bool = validate_execution_limits(&bad_bool).unwrap_err();
        assert!(
            err_bool.contains("max_tokens"),
            "expected max_tokens rejection, got: {err_bool}"
        );

        let missing = json!({"max_tokens": 10});
        let err_missing = validate_execution_limits(&missing).unwrap_err();
        assert!(
            err_missing.contains("max_tool_calls") || err_missing.contains("missing"),
            "expected missing key rejection, got: {err_missing}"
        );
    }

    #[test]
    fn counts_grouped_and_deduped_tool_calls() {
        let rounds = vec![
            json!({"tool_calls": [{"id": "1"}, {"id": "2"}]}),
            json!({"toolName": "read", "toolCallId": "c1"}),
            json!({"toolName": "read", "toolCallId": "c1"}),
            json!({"toolName": "write"}),
        ];
        assert_eq!(count_tool_calls(&rounds), 4);
    }
}
