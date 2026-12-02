//! Pure-Rust `EvidenceBundle` finalization helpers: default empty app-signals,
//! `max()` tool-count merge, and `[optimizer_audit]` excerpt formatting.

use crate::error::StudioResult;
use crate::optimizer::common::py_to_i64;
use crate::util::char_prefix;
use serde_json::{json, Map, Value};

pub fn op_finalize_evidence_bundle(payload: &Value) -> StudioResult<Value> {
    let window_hours = payload
        .get("window_hours")
        .and_then(py_to_i64)
        .unwrap_or(24);
    let generated_at = payload
        .get("generated_at")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let empty_obj = Map::new();
    let app_signals = payload
        .get("app_signals")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);

    let mut tool_call_counts: Map<String, Value> = app_signals
        .get("tool_call_counts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let tool_error_counts: Map<String, Value> = app_signals
        .get("tool_error_counts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let irrelevant_dropped_domains = app_signals
        .get("irrelevant_dropped_domains")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut warn_log_excerpts: Vec<Value> = app_signals
        .get("warn_excerpts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let fetch_timeout_count = app_signals
        .get("fetch_timeout_count")
        .and_then(py_to_i64)
        .unwrap_or(0);
    let fetch_failure_count = app_signals
        .get("fetch_failure_count")
        .and_then(py_to_i64)
        .unwrap_or(0);
    let rate_limit_429_count = app_signals
        .get("rate_limit_429_count")
        .and_then(py_to_i64)
        .unwrap_or(0);
    let prompt_too_long_count = app_signals
        .get("prompt_too_long_count")
        .and_then(py_to_i64)
        .unwrap_or(0);
    let context_near_full_count = app_signals
        .get("context_near_full_count")
        .and_then(py_to_i64)
        .unwrap_or(0);
    let compaction_trigger_count = app_signals
        .get("compaction_trigger_count")
        .and_then(py_to_i64)
        .unwrap_or(0);

    let audit_evidence = payload
        .get("audit_evidence")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let model_switch_events = audit_evidence
        .get("model_switch_events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let audit_event_counts = audit_evidence
        .get("audit_event_counts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let optimizer_audit = audit_evidence
        .get("optimizer_events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let sched = payload
        .get("sched")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let failing_scheduled_tasks = sched
        .get("failing_scheduled_tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let idle_proactive_tasks = sched
        .get("idle_proactive_tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let cost = payload
        .get("cost")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let top_cost_conversations = cost
        .get("top_cost_conversations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut top_search_domains: Vec<Value> = Vec::new();
    if let Some(conv) = payload.get("conv_signals").and_then(Value::as_object) {
        if let Some(conv_counts) = conv.get("tool_counts").and_then(Value::as_object) {
            for (k, v) in conv_counts {
                let cv = py_to_i64(v).unwrap_or(0);
                let existing = tool_call_counts.get(k).and_then(py_to_i64).unwrap_or(0);
                tool_call_counts.insert(k.clone(), Value::from(existing.max(cv)));
            }
        }
        if let Some(urls) = conv.get("search_urls").and_then(Value::as_array) {
            top_search_domains = urls.clone();
        }
    }

    for row in optimizer_audit.iter().take(10) {
        let preview = row
            .as_object()
            .and_then(|o| o.get("details_preview"))
            .and_then(Value::as_str)
            .unwrap_or("");
        warn_log_excerpts.push(Value::String(format!(
            "[optimizer_audit] {}",
            char_prefix(preview, 240)
        )));
    }

    Ok(json!({
        "window_hours": window_hours,
        "generated_at": generated_at,
        "tool_call_counts": Value::Object(tool_call_counts),
        "tool_error_counts": Value::Object(tool_error_counts),
        "top_search_domains": Value::Array(top_search_domains),
        "irrelevant_dropped_domains": Value::Array(irrelevant_dropped_domains),
        "audit_event_counts": Value::Object(audit_event_counts),
        "error_log_excerpts": payload.get("error_log_excerpts").cloned().unwrap_or_else(|| json!([])),
        "warn_log_excerpts": Value::Array(warn_log_excerpts),
        "daily_report_snippets": payload.get("daily_report_snippets").cloned().unwrap_or_else(|| json!([])),
        "prior_actions": payload.get("prior_actions").cloned().unwrap_or_else(|| json!([])),
        "fetch_timeout_count": fetch_timeout_count,
        "fetch_failure_count": fetch_failure_count,
        "rate_limit_429_count": rate_limit_429_count,
        "prompt_too_long_count": prompt_too_long_count,
        "context_near_full_count": context_near_full_count,
        "compaction_trigger_count": compaction_trigger_count,
        "model_switch_events": Value::Array(model_switch_events),
        "top_cost_conversations": Value::Array(top_cost_conversations),
        "cache_read_share_divergence": payload.get("cache_read_share_divergence").cloned().unwrap_or_else(|| json!([])),
        "failing_scheduled_tasks": Value::Array(failing_scheduled_tasks),
        "idle_proactive_tasks": Value::Array(idle_proactive_tasks),
        "recurring_issues": payload.get("recurring_issues").cloned().unwrap_or_else(|| json!([])),
        "unavailable_signals": payload.get("unavailable_signals").cloned().unwrap_or_else(|| json!([])),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_finalize_evidence_bundle_merges_counts_and_audit_excerpts() {
        let res = op_finalize_evidence_bundle(&json!({
            "window_hours": 24,
            "generated_at": "2026-06-28T00:00:00",
            "app_signals": {
                "tool_call_counts": {"web_search": 5, "fetch_url": 1},
                "warn_excerpts": ["w1"],
            },
            "conv_signals": {
                "tool_counts": {"web_search": 2, "fetch_url": 4, "run_command": 3},
                "search_urls": [{"domain": "example.com", "count": 2}],
            },
            "audit_evidence": {
                "audit_event_counts": {"optimizer_run": 1},
                "optimizer_events": [{"details_preview": "hello audit"}],
                "model_switch_events": [],
            },
        }))
        .unwrap();
        assert_eq!(
            res["tool_call_counts"],
            json!({"web_search": 5, "fetch_url": 4, "run_command": 3})
        );
        assert_eq!(
            res["warn_log_excerpts"],
            json!(["w1", "[optimizer_audit] hello audit"])
        );
        assert_eq!(
            res["top_search_domains"],
            json!([{"domain": "example.com", "count": 2}])
        );
    }
}
