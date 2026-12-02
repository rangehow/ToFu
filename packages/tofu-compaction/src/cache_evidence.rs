//! Current-attempt cache evidence for economic decisions (`_cache_evidence.py`).

use serde_json::{json, Value};

use crate::common::coerce_count;

pub const COLD_ROUTE_READBACK_FAILURES: i64 = 2;
pub const READBACK_SUCCESS_SHARE: f64 = 0.5;
pub const READBACK_EVIDENCE_FLOOR_TOKENS: i64 = 4096;

pub fn route_observation(task: &Value) -> Option<&serde_json::Map<String, Value>> {
    let task_obj = task.as_object()?;
    let evidence = task_obj.get("_compactionCacheObservation")?.as_object()?;
    let ev_task_id = evidence.get("taskId");
    let task_id = task_obj.get("id");
    if ev_task_id != task_id {
        return None;
    }
    let config = task_obj.get("config").and_then(Value::as_object);
    let model = first_truthy_value(task_obj.get("model"), config.and_then(|c| c.get("model")));
    let provider = first_truthy_value(
        task_obj.get("provider_id"),
        first_truthy_value(
            config.and_then(|c| c.get("provider_id")),
            config.and_then(|c| c.get("providerId")),
        ),
    );
    let model = model?;
    if evidence.get("model") != Some(model) {
        return None;
    }
    let provider = provider?;
    if evidence.get("providerId") != Some(provider) {
        return None;
    }
    Some(evidence)
}

fn first_truthy_value<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if let Some(v) = a {
        if crate::common::py_is_truthy(v) {
            return Some(v);
        }
    }
    if let Some(v) = b {
        if crate::common::py_is_truthy(v) {
            return Some(v);
        }
    }
    None
}

pub fn current_cache_read(task: &Value) -> i64 {
    match route_observation(task) {
        Some(ev) => coerce_count(ev.get("cacheReadTokens")),
        None => 0,
    }
}

pub fn current_route_cache_cold(task: &Value) -> bool {
    match route_observation(task) {
        Some(ev) => coerce_count(ev.get("readbackFailures")) >= COLD_ROUTE_READBACK_FAILURES,
        None => false,
    }
}

pub fn current_warm_prefix_tokens(task: &Value) -> i64 {
    let Some(ev) = route_observation(task) else {
        return 0;
    };
    let read = coerce_count(ev.get("cacheReadTokens"));
    if current_route_cache_cold(task) {
        return read;
    }
    read + coerce_count(ev.get("cacheWriteTokens"))
}

pub fn next_cache_observation(
    previous: Option<&Value>,
    task_id: &Value,
    model: &Value,
    provider_id: &Value,
    cache_read: Option<&Value>,
    cache_write: Option<&Value>,
) -> Value {
    let read = coerce_count(cache_read);
    let write = coerce_count(cache_write);
    let mut failures = 0_i64;
    if let Some(prev) = previous.and_then(Value::as_object) {
        let same_task = prev.get("taskId").unwrap_or(&Value::Null) == task_id;
        let same_model = prev.get("model").unwrap_or(&Value::Null) == model;
        let same_provider = prev.get("providerId").unwrap_or(&Value::Null) == provider_id;
        if same_task && same_model && same_provider {
            let prior_warm = coerce_count(prev.get("cacheReadTokens"))
                + coerce_count(prev.get("cacheWriteTokens"));
            if prior_warm >= READBACK_EVIDENCE_FLOOR_TOKENS
                && (read as f64) < (prior_warm as f64) * READBACK_SUCCESS_SHARE
            {
                failures = coerce_count(prev.get("readbackFailures")) + 1;
            }
        }
    }
    json!({
        "taskId": task_id,
        "model": model,
        "providerId": provider_id,
        "cacheReadTokens": read,
        "cacheWriteTokens": write,
        "readbackFailures": failures,
    })
}
