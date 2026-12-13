//! Pure-Rust `cost_experiments` domain module.
//!
//! Owns all pure business logic for `lib/cost_experiments/`:
//! - Config parsing, validation, digest-drift detection, and lifecycle sealing
//! - Immutable experiment transition checks
//! - Assignment eligibility and exposure envelopes
//! - Outcome construction, precise component cost sums, and telemetry rollups
//! - Task-result row projection and bounded pagination/sorting
//! - Row scanning, precommitted fixed-horizon cohort slicing, arm aggregation,
//!   comparison deltas, and report finalization

mod aggregate;
mod config;
mod outcome;
mod report;
mod repository;

pub use config::{normalize_config, update_config};
pub use report::CostExperimentReport;

use serde_json::{Map, Value};

use crate::error::CoreUtilsError;

pub(crate) fn bad_request(message: impl Into<String>, field: &str) -> CoreUtilsError {
    let mut err = CoreUtilsError::new("CostExperimentBadRequest", message);
    if !field.is_empty() {
        err = err.with_extra("field", Value::String(field.to_owned()));
    }
    err
}

pub(crate) fn transition_error(message: impl Into<String>) -> CoreUtilsError {
    CoreUtilsError::new("CostExperimentTransitionError", message)
}

pub(crate) fn storage_protocol_error(message: impl Into<String>) -> CoreUtilsError {
    CoreUtilsError::new("CostExperimentStorageProtocolError", message)
}

pub(crate) fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub(crate) fn py_str_from_value(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub(crate) fn py_str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(val) if py_truthy(val) => py_str_from_value(val),
        _ => String::new(),
    }
}

pub(crate) enum ParsedInt {
    Value(i64),
    OutOfRange,
    Invalid,
}

pub(crate) fn parse_bounded_int(val: &Value) -> ParsedInt {
    match val {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                ParsedInt::Value(i)
            } else if n.as_u64().is_some() {
                ParsedInt::OutOfRange
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() || f.fract() != 0.0 {
                    ParsedInt::Invalid
                } else if f < i64::MIN as f64 || f >= i64::MAX as f64 {
                    ParsedInt::OutOfRange
                } else {
                    ParsedInt::Value(f as i64)
                }
            } else {
                ParsedInt::Invalid
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            let digits = trimmed
                .strip_prefix('+')
                .or_else(|| trimmed.strip_prefix('-'))
                .unwrap_or(trimmed);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return ParsedInt::Invalid;
            }
            match trimmed.parse::<i64>() {
                Ok(v) => ParsedInt::Value(v),
                Err(_) => ParsedInt::OutOfRange,
            }
        }
        _ => ParsedInt::Invalid,
    }
}

pub(crate) fn py_int_trunc(val: &Value) -> Result<i64, ()> {
    match val {
        Value::Bool(b) => Ok(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).map_err(|_| ())
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() || f < i64::MIN as f64 || f >= i64::MAX as f64 {
                    Err(())
                } else {
                    Ok(f.trunc() as i64)
                }
            } else {
                Err(())
            }
        }
        Value::String(s) => s.trim().parse::<i64>().map_err(|_| ()),
        _ => Err(()),
    }
}

pub(crate) fn py_int_or_zero_trunc(val: Option<&Value>) -> Result<i64, ()> {
    match val {
        Some(v) if py_truthy(v) => py_int_trunc(v),
        _ => Ok(0),
    }
}

pub(crate) fn safe_int(value: Option<&Value>) -> i64 {
    let Some(val) = value else {
        return 0;
    };
    match val {
        Value::Null | Value::Bool(_) => 0,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.max(0)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(i64::MAX)
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() || f <= 0.0 {
                    0
                } else if f >= i64::MAX as f64 {
                    i64::MAX
                } else {
                    f.trunc() as i64
                }
            } else {
                0
            }
        }
        Value::String(s) => {
            if s.is_empty() {
                return 0;
            }
            s.trim().parse::<i64>().map(|i| i.max(0)).unwrap_or(0)
        }
        _ => 0,
    }
}

pub(crate) fn safe_number(value: Option<&Value>) -> Option<f64> {
    let val = value?;
    match val {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|x| x.is_finite()),
        _ => None,
    }
}

pub(crate) fn optional_number(map: &Map<String, Value>, key: &str) -> Option<f64> {
    safe_number(map.get(key))
}

pub(crate) fn py_round(val: f64, places: i32) -> f64 {
    if !val.is_finite() {
        return val;
    }
    if places == 0 {
        let r = val.round_ties_even();
        return if r == 0.0 { 0.0 } else { r };
    }
    let factor = 10_f64.powi(places);
    let r = (val * factor).round_ties_even() / factor;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

pub(crate) fn rounded_ratio(numerator: f64, denominator: f64, places: i32) -> Option<f64> {
    if denominator <= 0.0 {
        return None;
    }
    Some(py_round(numerator / denominator, places))
}

pub(crate) fn f64_to_json(v: f64) -> Value {
    let normalized = if v == 0.0 { 0.0 } else { v };
    serde_json::Number::from_f64(normalized)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

pub(crate) fn f64_opt_to_json(v: Option<f64>) -> Value {
    v.map(f64_to_json).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn config_parse_and_finalize_defaults_and_strict_rejections() {
        let parsed = config::op_normalize_config_parse(&json!({
            "raw": {}, "raw_is_dict": true, "strict": false
        }))
        .unwrap();
        assert_eq!(parsed["enabled"], false);
        assert_eq!(parsed["lifecycle"], "draft");
        assert_eq!(parsed["experiment_id"], "context-cost-v1");
        assert_eq!(parsed["traffic_percent"], 10);
        assert_eq!(parsed["treatment_percent"], 50);
        assert_eq!(parsed["min_sample_size"], 20);

        let err = config::op_normalize_config_parse(&json!({
            "raw": "on", "raw_is_dict": false, "strict": true
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "CostExperimentBadRequest");
        assert_eq!(err.message, "cost_experiment must be a JSON object");

        let err_frac = config::op_normalize_config_parse(&json!({
            "raw": {"traffic_percent": 10.5}, "raw_is_dict": true, "strict": true
        }))
        .unwrap_err();
        assert_eq!(err_frac.error_type, "CostExperimentBadRequest");
        assert_eq!(err_frac.message, "traffic_percent must be an integer");

        let err_empty = config::op_normalize_config_parse(&json!({
            "raw": {"enabled": true, "treatment_percent": 0}, "raw_is_dict": true, "strict": true
        }))
        .unwrap_err();
        assert!(err_empty.message.contains("between 1 and 99"));

        let drift_parsed = config::op_normalize_config_parse(&json!({
            "raw": {"enabled": true, "experiment_id": "context-cost-v1", "spec_digest": "0".repeat(64)},
            "raw_is_dict": true,
            "strict": false,
        }))
        .unwrap();
        let finalized = config::op_normalize_config_finalize(&json!({
            "parsed": drift_parsed,
            "strict": false,
            "capability_failed": false,
            "current_spec": {"contractVersion": "tofu.experiment/v1", "specDigest": "a".repeat(64)},
            "persisted_spec": null,
            "persisted_spec_invalid": false,
        }))
        .unwrap();
        assert_eq!(finalized["config"]["enabled"], false);
        assert_eq!(finalized["config"]["lifecycle"], "sealed");
        assert_eq!(
            finalized["config"]["invalid_reason"],
            "strategy_spec_changed"
        );
    }

    #[test]
    fn transition_enforces_immutability_and_sealing() {
        let prev = json!({
            "enabled": true,
            "lifecycle": "running",
            "experiment_id": "exp-1",
            "traffic_percent": 10,
            "treatment_percent": 50,
            "min_sample_size": 20,
            "spec_digest": "a".repeat(64),
            "started_at_ms": 1000,
            "sealed_at_ms": 0,
        });
        let changed = json!({
            "enabled": true,
            "lifecycle": "running",
            "experiment_id": "exp-1",
            "traffic_percent": 20,
            "treatment_percent": 50,
            "min_sample_size": 20,
            "spec_digest": "a".repeat(64),
            "started_at_ms": 0,
            "sealed_at_ms": 0,
        });
        let err = config::op_validate_transition(&json!({
            "previous": &prev, "current": &changed, "transition_time": 2000
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "CostExperimentTransitionError");
        assert!(err.message.contains("traffic_percent"));

        let stop = json!({
            "enabled": false,
            "lifecycle": "draft",
            "experiment_id": "exp-1",
            "traffic_percent": 10,
            "treatment_percent": 50,
            "min_sample_size": 20,
            "spec_digest": "a".repeat(64),
            "started_at_ms": 0,
            "sealed_at_ms": 0,
        });
        let sealed = config::op_validate_transition(&json!({
            "previous": &prev, "current": &stop, "transition_time": 5000
        }))
        .unwrap();
        assert_eq!(sealed["lifecycle"], "sealed");
        assert_eq!(sealed["started_at_ms"], 1000);
        assert_eq!(sealed["sealed_at_ms"], 5000);

        let restart = config::op_validate_transition(&json!({
            "previous": &sealed, "current": &prev, "transition_time": 6000
        }))
        .unwrap_err();
        assert_eq!(restart.error_type, "CostExperimentTransitionError");
        assert!(restart.message.contains("cannot be restarted"));
    }

    #[test]
    fn outcome_uses_precise_components_and_benchmark_fallback() {
        let res = outcome::op_build_outcome(&json!({
            "assignment": {"experiment_id": "context-cost-v1", "arm": "optimized", "status": "assigned"},
            "usage_parts": {"output": 1, "cache_read": 0, "cache_write": 0, "thinking": 0, "uncached": 10, "total_input": 10},
            "cost": {
                "costUsd": 0.0,
                "costCny": 0.0001,
                "pricingSource": "model_table",
                "inputCostUsd": 0.000009,
                "outputCostUsd": 0.000002,
                "cacheWriteCostUsd": 0.0,
                "cacheReadCostUsd": 0.0,
                "inputCostCny": 0.000065,
                "outputCostCny": 0.000014,
                "cacheWriteCostCny": 0.0,
                "cacheReadCostCny": 0.0,
            },
            "api_rounds": [],
            "round_usage_parts": [],
            "finish_reason": "stop",
            "has_error": false,
            "elapsed_ms": 10,
            "compactions": 0,
            "model": "gpt-4o",
            "provider_id": "openai",
            "completed_at_ms": 1_000_000,
        }))
        .unwrap();
        let usd = res["metrics"]["costUsd"].as_f64().unwrap();
        let cny = res["metrics"]["costCny"].as_f64().unwrap();
        assert!((usd - 0.000011).abs() < 1e-12);
        assert!((cny - 0.000079).abs() < 1e-12);
        assert_eq!(res["quality"]["terminalWithoutError"], true);

        let bench = outcome::op_build_outcome(&json!({
            "assignment": null,
            "task": {
                "id": "task-no-ab",
                "_benchmark": {"runId": "confirm-100", "experimentArm": "tofu-routed", "oraclePassed": true}
            },
            "usage_parts": {"output": 1, "cache_read": 0, "cache_write": 0, "thinking": 0, "uncached": 10, "total_input": 10},
            "cost": {},
            "api_rounds": [],
            "round_usage_parts": [],
            "finish_reason": "stop",
            "has_error": false,
            "elapsed_ms": 5,
            "compactions": 0,
            "completed_at_ms": 2_000,
        }))
        .unwrap();
        assert_eq!(bench["experiment_id"], "confirm-100");
        assert_eq!(bench["arm"], "tofu-routed");
        assert_eq!(bench["quality"]["oraclePassed"], true);
    }

    #[test]
    fn task_outcome_report_rows_and_aggregation_pipeline() {
        let now_ms = 1_700_000_000_000_i64;
        let outcome_opt = json!({
            "experiment_id": "context-cost-v1",
            "arm": "optimized",
            "status": "assigned",
            "completedAt": now_ms,
            "latencyMs": 1000,
            "metrics": {"costUsd": 0.10, "costCny": 0.70, "promptTokens": 1000, "uncachedInputTokens": 500, "outputTokens": 100, "cacheReadTokens": 500, "cacheWriteTokens": 0, "rounds": 2},
            "quality": {"terminalWithoutError": true, "compactions": 0},
        });
        let outcome_ctrl = json!({
            "experiment_id": "context-cost-v1",
            "arm": "control",
            "status": "assigned",
            "completedAt": now_ms,
            "latencyMs": 1000,
            "metrics": {"costUsd": 0.20, "costCny": 1.40, "promptTokens": 1000, "uncachedInputTokens": 500, "outputTokens": 100, "cacheReadTokens": 500, "cacheWriteTokens": 0, "rounds": 2},
            "quality": {"terminalWithoutError": true, "compactions": 0},
        });
        let proj = outcome::op_task_outcome_report_rows(&json!({
            "records": [
                {"task_id": "t1", "conv_id": "c1", "completed_at": now_ms, "outcome": &outcome_opt},
                {"task_id": "t2", "conv_id": "c2", "completed_at": now_ms, "outcome": outcome_ctrl.to_string()},
                {"task_id": "t3", "conv_id": "c3", "completed_at": now_ms, "outcome": "{broken"},
                {"task_id": "t4", "conv_id": "c4", "completed_at": now_ms, "outcome": null},
                "not-a-record",
            ]
        }))
        .unwrap();
        assert_eq!(proj["invalid"], 3);
        assert_eq!(proj["items"].as_array().unwrap().len(), 2);
        assert!(proj["items"][0]["parsed_outcome"].is_null());
        assert!(proj["items"][1]["parsed_outcome"].is_object());

        let scan = aggregate::op_scan_experiment_rows(&json!({
            "rows": [
                {"id": "c1", "updated_at": now_ms, "messages": [{"role": "assistant", "costExperiment": &outcome_opt}]},
                {"id": "c2", "updated_at": now_ms, "messages": serde_json::to_string(&json!([{"role": "assistant", "costExperiment": &outcome_ctrl}])).unwrap()},
            ],
            "experiment_id": "context-cost-v1",
            "days": 14,
            "now_ms": now_ms,
            "analysis_start_ms": 0,
            "analysis_sealed_ms": 0,
            "source_invalid_rows": 0,
        }))
        .unwrap();
        assert_eq!(scan["extract_inputs"].as_array().unwrap().len(), 2);

        let analysis_res = aggregate::op_build_analysis_input(&json!({
            "state": &scan["state"],
            "extracted": [
                {"ok": true, "values": {
                    "tofu.context-cost/cost.usd": 0.10,
                    "tofu.context-cost/quality.oracle_passed": null,
                    "tofu.context-cost/latency.ms": 1000.0,
                    "tofu.context-cost/health.terminal_without_error": true,
                }},
                {"ok": true, "values": {
                    "tofu.context-cost/cost.usd": 0.20,
                    "tofu.context-cost/quality.oracle_passed": null,
                    "tofu.context-cost/latency.ms": 1000.0,
                    "tofu.context-cost/health.terminal_without_error": true,
                }},
            ],
            "experiment_id": "context-cost-v1",
            "min_sample_size": 20,
            "fixed_horizon": 80,
            "spec_digest": "a".repeat(64),
            "analysis_closed": false,
            "analysis_start_ms": 0,
            "analysis_sealed_ms": 0,
            "truncated": false,
        }))
        .unwrap();
        let report = aggregate::op_finalize_report(&json!({
            "report_shell": &analysis_res["report_shell"],
            "decision": {"contractVersion": "tofu.experiment-decision/v1", "status": "collecting", "decisionEligible": false, "promotionEligible": false},
            "analysis_error": "",
            "analysis_closed": false,
            "analysis_start_ms": 0,
            "analysis_sealed_ms": 0,
            "fixed_horizon_reached": false,
            "fixed_horizon": 80,
        }))
        .unwrap();
        assert_eq!(report["arms"]["control"]["costPerPricedTurnUsd"], 0.2);
        assert_eq!(report["arms"]["optimized"]["costPerPricedTurnUsd"], 0.1);
        assert_eq!(report["comparison"]["costPerPricedTurnDeltaPct"], -50.0);
        assert_eq!(report["comparison"]["pointEstimateOptimizedCheaper"], true);
        assert_eq!(report["comparison"]["optimizedIsCheaper"], false);

        let err_report = aggregate::op_finalize_report(&json!({
            "report_shell": &analysis_res["report_shell"],
            "decision": null,
            "analysis_error": "boom",
            "analysis_closed": true,
            "analysis_start_ms": 100,
            "analysis_sealed_ms": 200,
            "fixed_horizon_reached": true,
            "fixed_horizon": 80,
        }))
        .unwrap();
        assert_eq!(err_report["decision"]["status"], "invalid_data");
        assert_eq!(err_report["decision"]["analysisError"], "boom");
        assert_eq!(err_report["ready"], false);
    }

    #[test]
    fn repository_bounds_pagination_and_finalize() {
        let bounds = repository::op_repo_validate_bounds(&json!({
            "user_id": 7,
            "completed_at_gte": 50,
            "experiment_id": "exp-v1",
            "limit": 5000,
        }))
        .unwrap();
        assert_eq!(bounds["next_query"]["scan_limit"], 256);
        assert_eq!(bounds["next_query"]["after_key"], "");

        let step1 = repository::op_repo_step_page(&json!({
            "bounds": &bounds,
            "cursor": "",
            "scanned": 0,
            "invalid": 0,
            "source_capped": false,
            "result_is_mapping": true,
            "result": {
                "records": [{"task_id": "older", "conv_id": "conv-a", "completed_at": 100, "outcome": {"arm": "control"}}],
                "invalid": 1,
                "scanned": 256,
                "capped": false,
                "exhausted": false,
                "next_cursor": "task-page-1",
            },
        }))
        .unwrap();
        assert_eq!(step1["done"], false);
        assert_eq!(step1["next_query"]["after_key"], "task-page-1");

        let step2 = repository::op_repo_step_page(&json!({
            "bounds": &bounds,
            "cursor": &step1["cursor"],
            "scanned": &step1["scanned"],
            "invalid": &step1["invalid"],
            "source_capped": &step1["source_capped"],
            "result_is_mapping": true,
            "result": {
                "records": [{"task_id": "newer", "conv_id": "conv-b", "completed_at": 200, "outcome": {"arm": "optimized"}}],
                "invalid": 2,
                "scanned": 11,
                "capped": false,
                "exhausted": true,
                "next_cursor": "",
            },
        }))
        .unwrap();
        assert_eq!(step2["done"], true);

        let mut all_rows = step1["valid_rows"].as_array().unwrap().clone();
        all_rows.extend(step2["valid_rows"].as_array().unwrap().clone());
        let final_res = repository::op_repo_finalize_scan(&json!({
            "rows": all_rows,
            "limit": 5000,
            "invalid": &step2["invalid"],
            "scanned": &step2["scanned"],
            "source_capped": &step2["source_capped"],
        }))
        .unwrap();
        assert_eq!(final_res["records"][0]["task_id"], "newer");
        assert_eq!(final_res["records"][1]["task_id"], "older");
        assert_eq!(final_res["invalid"], 3);
        assert_eq!(final_res["scanned"], 267);
        assert_eq!(final_res["capped"], false);

        let stalled = repository::op_repo_step_page(&json!({
            "bounds": &bounds,
            "cursor": "task-page-1",
            "scanned": 256,
            "invalid": 0,
            "source_capped": false,
            "result_is_mapping": true,
            "result": {
                "records": [],
                "invalid": 0,
                "scanned": 10,
                "exhausted": false,
                "next_cursor": "task-page-1",
            },
        }))
        .unwrap_err();
        assert_eq!(stalled.error_type, "CostExperimentStorageProtocolError");
    }

    #[test]
    fn assignment_envelope_modes_and_rounding_match_python() {
        let cfg = json!({
            "enabled": true,
            "experiment_id": "context-cost-v1",
            "contract_version": "tofu.experiment/v1",
            "spec_digest": "b".repeat(64),
        });
        let assign_missing = config::op_assignment_envelope(&json!({
            "config": &cfg, "mode": "assign", "conv_id": "   "
        }))
        .unwrap();
        assert_eq!(assign_missing["proceed"], false);
        assert_eq!(
            assign_missing["assignment"]["exposureStatus"],
            "not_applicable"
        );
        assert_eq!(
            assign_missing["assignment"]["reason"],
            "missing_conversation_id"
        );

        let apply_missing = config::op_assignment_envelope(&json!({
            "config": &cfg, "mode": "apply", "conv_id": "", "owner_missing": false
        }))
        .unwrap();
        assert_eq!(apply_missing["proceed"], false);
        assert_eq!(apply_missing["attach"], true);
        assert_eq!(apply_missing["assignment"]["exposureStatus"], "not_applied");
        assert_eq!(
            apply_missing["assignment"]["reason"],
            "missing_conversation_id"
        );

        assert_eq!(py_round(2.5, 0), 2.0);
        assert_eq!(py_round(3.5, 0), 4.0);
        assert_eq!(rounded_ratio(1.0, 2.0, 4), Some(0.5));
        assert_eq!(rounded_ratio(1.0, 0.0, 4), None);
    }

    #[test]
    fn public_normalize_and_update_config_manage_lifecycle_and_noop_saves() {
        let default_cfg = normalize_config(&Value::Null, false).unwrap();
        assert_eq!(default_cfg["enabled"], false);
        assert_eq!(default_cfg["lifecycle"], "draft");
        assert!(default_cfg["spec"]["specDigest"].is_string());

        // Saving identical default over None returns Ok(None) (no-op)
        let noop = update_config(None, &json!({"enabled": false}), 1_700_000_000_000).unwrap();
        assert_eq!(noop, None);

        // Enabling transitions draft -> running and stamps started_at_ms
        let running = update_config(
            None,
            &json!({
                "enabled": true,
                "experiment_id": "cost-live-v1",
                "traffic_percent": 25,
                "treatment_percent": 50,
                "min_sample_size": 20,
            }),
            1_700_000_001_000,
        )
        .unwrap()
        .expect("enabling should produce updated config");
        assert_eq!(running["lifecycle"], "running");
        assert_eq!(running["started_at_ms"], 1_700_000_001_000_i64);

        // Disabling transitions running -> sealed and stamps sealed_at_ms
        let sealed = update_config(
            Some(&running),
            &json!({
                "enabled": false,
                "experiment_id": "cost-live-v1",
                "traffic_percent": 25,
                "treatment_percent": 50,
                "min_sample_size": 20,
            }),
            1_700_000_009_000,
        )
        .unwrap()
        .expect("sealing should produce updated config");
        assert_eq!(sealed["lifecycle"], "sealed");
        assert_eq!(sealed["sealed_at_ms"], 1_700_000_009_000_i64);

        // Corrupt persisted spec matching experimentId is rejected under strict=true and neutralized under strict=false
        let bad_spec_raw = json!({
            "enabled": true,
            "experiment_id": "cost-live-v1",
            "spec": {"experimentId": "cost-live-v1", "contractVersion": "broken"},
        });
        let err = normalize_config(&bad_spec_raw, true).unwrap_err();
        assert_eq!(err.error_type, "CostExperimentBadRequest");
        assert!(err.message.contains("invalid persisted experiment spec"));

        let degraded = normalize_config(&bad_spec_raw, false).unwrap();
        assert_eq!(degraded["enabled"], false);
        assert_eq!(degraded["lifecycle"], "sealed");
        assert_eq!(degraded["invalid_reason"], "invalid_persisted_spec");
    }

    #[test]
    fn repository_rejects_invalid_bounds_and_malformed_storage_pages() {
        let err = repository::op_repo_validate_bounds(&json!({
            "user_id": 0, "completed_at_gte": 0, "experiment_id": "exp", "limit": 10
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "CostExperimentStorageProtocolError");

        let err = repository::op_repo_validate_bounds(&json!({
            "user_id": 1, "completed_at_gte": -5, "experiment_id": "exp", "limit": 10
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "CostExperimentStorageProtocolError");

        let bounds = repository::op_repo_validate_bounds(&json!({
            "user_id": 1, "completed_at_gte": 0, "experiment_id": "exp", "limit": 10
        }))
        .unwrap();
        let err = repository::op_repo_step_page(&json!({
            "bounds": &bounds,
            "cursor": "",
            "scanned": 0,
            "invalid": 0,
            "source_capped": false,
            "result_is_mapping": false,
            "result": [],
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "CostExperimentStorageProtocolError");
    }

    #[test]
    fn scan_and_aggregate_detect_cross_arm_units_pending_exposures_and_extraction_failures() {
        let now_ms = 1_700_000_000_000_i64;
        let opt = json!({
            "experiment_id": "context-cost-v1",
            "arm": "optimized",
            "status": "assigned",
            "completedAt": now_ms,
            "metrics": {"costUsd": 0.10, "promptTokens": 100, "uncachedInputTokens": 100, "outputTokens": 10, "cacheReadTokens": 0, "cacheWriteTokens": 0, "rounds": 1},
            "quality": {"terminalWithoutError": true, "compactions": 0},
        });
        let ctrl = json!({
            "experiment_id": "context-cost-v1",
            "arm": "control",
            "status": "assigned",
            "completedAt": now_ms + 100,
            "metrics": {"costUsd": 0.20, "promptTokens": 100, "uncachedInputTokens": 100, "outputTokens": 10, "cacheReadTokens": 0, "cacheWriteTokens": 0, "rounds": 1},
            "quality": {"terminalWithoutError": true, "compactions": 0},
        });
        let scan = aggregate::op_scan_experiment_rows(&json!({
            "rows": [
                {
                    "id": "conv-cross",
                    "updated_at": now_ms,
                    "messages": [
                        {"role": "assistant", "costExperiment": &opt},
                        {"role": "assistant", "costExperiment": &ctrl},
                    ],
                },
                {
                    "id": "conv-pending",
                    "updated_at": now_ms,
                    "messages": [
                        {
                            "role": "assistant",
                            "costExperiment": {
                                "experiment_id": "context-cost-v1",
                                "arm": "optimized",
                                "status": "assigned",
                                "exposureStatus": "applied",
                                "exposedAt": now_ms,
                            }
                        }
                    ],
                },
            ],
            "experiment_id": "context-cost-v1",
            "days": 14,
            "now_ms": now_ms + 200,
            "analysis_start_ms": now_ms - 1000,
            "analysis_sealed_ms": now_ms + 5000,
            "source_invalid_rows": 1,
        }))
        .unwrap();
        let analysis = aggregate::op_build_analysis_input(&json!({
            "state": &scan["state"],
            "extracted": [
                {"ok": false, "error": "extractor boom"},
                {"ok": true, "values": {"tofu.context-cost/cost.usd": 0.20}},
            ],
            "experiment_id": "context-cost-v1",
            "min_sample_size": 10,
            "fixed_horizon": 40,
            "spec_digest": "a".repeat(64),
            "analysis_closed": false,
            "analysis_start_ms": now_ms - 1000,
            "analysis_sealed_ms": now_ms + 5000,
            "truncated": false,
        }))
        .unwrap();
        let shell = &analysis["report_shell"];
        assert!(shell["invalidRows"].as_i64().unwrap() >= 1);
        assert!(shell["funnel"]["crossArmUnits"].as_i64().unwrap() >= 1);
        assert!(shell["funnel"]["metricExtractionErrors"].as_i64().unwrap() >= 1);
    }
}
