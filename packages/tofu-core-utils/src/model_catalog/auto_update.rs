//! Scheduled model-intelligence auto-update pure planning & report formatting helpers.

use serde_json::{json, Map, Value};

pub const MODEL_INTELLIGENCE_UPDATE_MAX_RUNTIME: i64 = 300;
pub const MAX_APPLIED_KEYS_IN_SUMMARY: usize = 32;
const MAX_ERROR_CHARS: usize = 200;

pub fn compute_budget(max_runtime: f64, now_monotonic: f64) -> Value {
    let limit = MODEL_INTELLIGENCE_UPDATE_MAX_RUNTIME as f64;
    let clamped = if max_runtime.is_finite() {
        max_runtime.clamp(1.0, limit)
    } else {
        limit
    };
    json!({
        "runtime_budget": clamped,
        "deadline": now_monotonic + clamped,
    })
}

pub fn format_pricing_report(block: &Value, applied: &[Value]) -> Value {
    let sample: Vec<Value> = applied
        .iter()
        .take(MAX_APPLIED_KEYS_IN_SUMMARY)
        .cloned()
        .collect();
    let mut report = Map::new();
    report.insert(
        "status".to_owned(),
        block.get("status").cloned().unwrap_or(Value::Null),
    );
    report.insert("applied".to_owned(), json!(applied.len()));
    report.insert("applied_sample".to_owned(), Value::Array(sample));
    if let Some(summary) = block.get("summary").and_then(Value::as_object) {
        for (k, v) in summary {
            report.insert(k.clone(), v.clone());
        }
    }
    Value::Object(report)
}

pub fn format_scores_report(block: &Value, key_source: &Value) -> Value {
    let scores_count = block
        .get("scores")
        .and_then(Value::as_object)
        .map_or(0, Map::len);
    json!({
        "status": block.get("status").cloned().unwrap_or(Value::Null),
        "key_source": key_source,
        "scores": scores_count,
        "index_version": block.get("index_version").cloned().unwrap_or(Value::Null),
    })
}

pub fn format_catalog_report(catalog: &Value) -> Value {
    json!({
        "added": catalog.get("added").cloned().unwrap_or_else(|| json!(0)),
        "creators_added": catalog.get("creators_added").cloned().unwrap_or_else(|| json!(0)),
        "pruned": catalog.get("pruned").cloned().unwrap_or_else(|| json!(0)),
    })
}

pub fn format_phase_error(error: &str) -> Value {
    let truncated: String = error.chars().take(MAX_ERROR_CHARS).collect();
    json!({
        "status": "error",
        "error": truncated,
    })
}

pub fn audit_fields(summary: &Value) -> Value {
    let pricing = summary.get("pricing").and_then(Value::as_object);
    let scores = summary.get("scores").and_then(Value::as_object);
    json!({
        "catalog": summary.get("catalog").cloned().unwrap_or(Value::Null),
        "pricing_status": pricing.and_then(|p| p.get("status")).cloned().unwrap_or(Value::Null),
        "pricing_applied": pricing.and_then(|p| p.get("applied")).cloned().unwrap_or(Value::Null),
        "scores_status": scores.and_then(|s| s.get("status")).cloned().unwrap_or(Value::Null),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn budget_and_reports_bound_values() {
        let budget = compute_budget(9999.0, 100.0);
        assert_eq!(budget["runtime_budget"], 300.0);
        assert_eq!(budget["deadline"], 400.0);

        let low = compute_budget(-5.0, 50.0);
        assert_eq!(low["runtime_budget"], 1.0);
        assert_eq!(low["deadline"], 51.0);

        let applied: Vec<Value> = (0..50).map(|i| json!(format!("acme::m{i}"))).collect();
        let pricing = format_pricing_report(
            &json!({"status": "ok", "summary": {"models": 50, "priced": 0}}),
            &applied,
        );
        assert_eq!(pricing["applied"], 50);
        assert_eq!(pricing["applied_sample"].as_array().expect("arr").len(), 32);
        assert_eq!(pricing["models"], 50);

        let long_err = "x".repeat(500);
        let err_rep = format_phase_error(&long_err);
        assert_eq!(err_rep["error"].as_str().expect("str").len(), 200);
    }
}
