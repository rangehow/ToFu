//! Application-facing report assembly over the existing cost-experiment scan and analyzer.

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::experiments::{builtins, contracts, decision, service};
use crate::server_config::static_document;

use super::{aggregate, config, outcome, repository, storage_protocol_error};

// Public report row cap from docs/contracts/API_CONTRACT.md.
const ROW_CAP: usize = 5_000;

fn shipped_spec() -> &'static Value {
    &static_document()["default_cost_experiment"]["spec"]
}

fn context_cost_spec(parameters: &Value) -> CoreUtilsResult<Value> {
    let raw = builtins::build_context_cost_raw_spec(parameters)?;
    let prepared = contracts::prepare_spec_resolution(&raw)?;
    // The shipped spec pins the provider fingerprints used in existing outcomes.
    // Configuration changes allocation and analysis settings, not the providers.
    let native = shipped_spec();
    let arms = raw["arms"]
        .as_array()
        .ok_or_else(|| CoreUtilsError::value_error("context-cost specification has no arms"))?;
    let installed = native["arms"]
        .as_array()
        .ok_or_else(|| CoreUtilsError::value_error("context-cost providers are unavailable"))?;
    let resolved_arms = arms
        .iter()
        .map(|arm| {
            let mut resolved = installed
                .iter()
                .find(|candidate| {
                    candidate["id"] == arm["id"]
                        && candidate["strategy"]["pluginId"] == arm["strategy"]["pluginId"]
                        && candidate["strategy"]["strategyId"] == arm["strategy"]["strategyId"]
                        && candidate["strategy"]["pluginVersion"]
                            == arm["strategy"]["pluginVersion"]
                })
                .cloned()
                .ok_or_else(|| {
                    CoreUtilsError::value_error("context-cost strategy is unavailable")
                })?;
            resolved["allocationBps"] = arm["allocationBps"].clone();
            resolved["strategy"]["config"] = arm["strategy"]["config"].clone();
            Ok(resolved)
        })
        .collect::<CoreUtilsResult<Vec<_>>>()?;
    contracts::finalize_spec_resolution(&json!({
        "prepared": prepared,
        "resolvedArms": resolved_arms,
        "resolvedMetrics": native["metrics"],
        "resolvedAnalyzer": native["analyzer"],
    }))
}

fn normalize(raw: &Value) -> CoreUtilsResult<Value> {
    let parsed = config::op_normalize_config_parse(&json!({"raw": raw}))?;
    let current = context_cost_spec(&json!({
        "experiment_id": parsed["experiment_id"],
        "traffic_percent": parsed["traffic_percent"],
        "treatment_percent": parsed["treatment_percent"],
        "minimum_sample_size": parsed["min_sample_size"],
    }))?;
    let persisted = if parsed["needs_validate_spec"] == true {
        contracts::validate_resolved_spec(&raw["spec"], None).map(Some)
    } else {
        Ok(None)
    };
    let invalid = persisted.is_err();
    let normalized = config::op_normalize_config_finalize(&json!({
        "parsed": parsed,
        "current_spec": current,
        "persisted_spec": persisted.unwrap_or_default(),
        "persisted_spec_invalid": invalid,
    }))?;
    Ok(normalized["config"].clone())
}

/// Walk one owner and one experiment through the durable outcome cursor.
/// Storage is supplied by the caller, so report assembly cannot select a backend.
pub struct CostExperimentReport {
    config: Value,
    days: i64,
    now_ms: i64,
    bounds: Value,
    cursor: Value,
    scanned: Value,
    invalid: Value,
    source_capped: Value,
    rows: Vec<Value>,
    next_query: Option<Map<String, Value>>,
}

impl CostExperimentReport {
    pub fn new(raw_config: &Value, days: i64, now_ms: i64, owner: i64) -> CoreUtilsResult<Self> {
        let config = normalize(raw_config)?;
        let cutoff_ms = config["started_at_ms"]
            .as_i64()
            .filter(|&started| started > 0)
            .unwrap_or_else(|| (now_ms - days * 86_400_000).max(0));
        let mut bounds = repository::op_repo_validate_bounds(&json!({
            "user_id": owner,
            "completed_at_gte": cutoff_ms,
            "experiment_id": config["experiment_id"],
            "limit": ROW_CAP + 1,
        }))?;
        let query = bounds["next_query"]
            .take()
            .as_object()
            .cloned()
            .ok_or_else(|| storage_protocol_error("Cost-experiment scan query is unavailable"))?;
        Ok(Self {
            config,
            days,
            now_ms,
            bounds,
            cursor: json!(""),
            scanned: json!(0),
            invalid: json!(0),
            source_capped: json!(false),
            rows: Vec::new(),
            next_query: Some(query),
        })
    }

    pub fn next_query(&self) -> Option<&Map<String, Value>> {
        self.next_query.as_ref()
    }

    pub fn accept_page(&mut self, page: Value) -> CoreUtilsResult<()> {
        if self.next_query.is_none() {
            return Err(storage_protocol_error(
                "Cost-experiment scan has already ended",
            ));
        }
        if !page["records"].is_array()
            || page["scanned"].as_u64().is_none()
            || page["invalid"].as_u64().is_none()
            || !page["capped"].is_boolean()
        {
            return Err(storage_protocol_error(
                "Malformed cost-experiment scan response",
            ));
        }
        let mut step = repository::op_repo_step_page(&json!({
            "bounds": self.bounds,
            "cursor": self.cursor,
            "scanned": self.scanned,
            "invalid": self.invalid,
            "source_capped": self.source_capped,
            "result": page,
        }))?;
        self.cursor = step["cursor"].take();
        self.scanned = step["scanned"].take();
        self.invalid = step["invalid"].take();
        self.source_capped = step["source_capped"].take();
        if let Value::Array(rows) = step["valid_rows"].take() {
            self.rows.extend(rows);
        }
        self.next_query = step["next_query"].take().as_object().cloned();
        Ok(())
    }

    pub fn finish(self) -> CoreUtilsResult<Value> {
        if self.next_query.is_some() {
            return Err(storage_protocol_error("Cost-experiment scan is incomplete"));
        }
        let mut scan = repository::op_repo_finalize_scan(&json!({
            "rows": self.rows,
            "limit": self.bounds["limit"],
            "invalid": self.invalid,
            "scanned": self.scanned,
            "source_capped": self.source_capped,
        }))?;
        let Value::Array(mut records) = scan["records"].take() else {
            return Err(storage_protocol_error(
                "Cost-experiment scan records are unavailable",
            ));
        };
        let truncated = scan["capped"] == true || records.len() > ROW_CAP;
        records.truncate(ROW_CAP);
        let projection = outcome::op_task_outcome_report_rows(&json!({"records": records}))?;
        let rows: Vec<_> = projection["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| {
                let outcome = if item["parsed_outcome"].is_null() {
                    item["source_index"]
                        .as_u64()
                        .and_then(|index| records.get(index as usize))
                        .map(|record| &record["outcome"])
                        .unwrap_or(&Value::Null)
                } else {
                    &item["parsed_outcome"]
                };
                json!({
                    "id": item["id"],
                    "updated_at": item["updated_at"],
                    "messages": [{"role":"assistant", "costExperiment": outcome}],
                })
            })
            .collect();
        self.aggregate(
            rows,
            scan["invalid"].as_i64().unwrap_or(0) + projection["invalid"].as_i64().unwrap_or(0),
            truncated,
        )
    }

    fn aggregate(&self, rows: Vec<Value>, invalid: i64, truncated: bool) -> CoreUtilsResult<Value> {
        let experiment_id = &self.config["experiment_id"];
        let scan = aggregate::op_scan_experiment_rows(&json!({
            "rows": rows,
            "experiment_id": experiment_id,
            "days": self.days,
            "now_ms": self.now_ms,
            "analysis_start_ms": self.config["started_at_ms"],
            "analysis_sealed_ms": self.config["sealed_at_ms"],
            "source_invalid_rows": invalid,
        }))?;
        let configured_spec = &self.config["spec"];
        let mut analysis_error = String::new();
        let spec = if configured_spec["experimentId"] == *experiment_id
            && configured_spec["metrics"]
                .as_array()
                .is_some_and(|metrics| {
                    shipped_spec()["metrics"]
                        .as_array()
                        .is_some_and(|installed| {
                            metrics.iter().all(|metric| installed.contains(metric))
                        })
                }) {
            configured_spec.clone()
        } else {
            analysis_error =
                "The saved metric providers differ from the installed context-cost providers"
                    .to_owned();
            context_cost_spec(&json!({
                "experiment_id": experiment_id,
                "traffic_percent": 100,
                "treatment_percent": 50,
                "minimum_sample_size": configured_spec["analysis"]["minimumSampleSizePerArm"]
                    .as_i64().unwrap_or_else(|| self.config["min_sample_size"].as_i64().unwrap_or(20)),
            }))?
        };
        let metrics = spec["metrics"]
            .as_array()
            .ok_or_else(|| CoreUtilsError::value_error("context-cost metrics are unavailable"))?;
        let extracted: Vec<_> = scan["extract_inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|outcome| match extract_metrics(metrics, outcome) {
                Ok(values) => json!({"ok": true, "values": values}),
                Err(_) => json!({"ok": false, "values": {}}),
            })
            .collect();
        let closed = self.config["lifecycle"] == "sealed";
        let mut built = aggregate::op_build_analysis_input(&json!({
            "state": scan["state"],
            "extracted": extracted,
            "experiment_id": experiment_id,
            "min_sample_size": spec["analysis"]["minimumSampleSizePerArm"],
            "fixed_horizon": spec["analysis"]["maximumAssignmentUnits"],
            "spec_digest": spec["specDigest"],
            "analysis_closed": closed,
            "analysis_start_ms": self.config["started_at_ms"],
            "analysis_sealed_ms": self.config["sealed_at_ms"],
            "truncated": truncated,
        }))?;
        let mut decision = Value::Null;
        if analysis_error.is_empty() {
            if spec["analyzer"] == shipped_spec()["analyzer"] {
                let mut payload = built["analysis_payload"].take();
                payload["spec"] = spec.clone();
                match decision::analyze_context_cost(&payload) {
                    Ok(result) => decision = result,
                    Err(error) => analysis_error = error.message,
                }
            } else {
                analysis_error =
                    "The saved analyzer differs from the installed context-cost analyzer"
                        .to_owned();
            }
        }
        let mut report = aggregate::op_finalize_report(&json!({
            "report_shell": built["report_shell"],
            "decision": decision,
            "analysis_error": analysis_error,
            "analysis_closed": closed,
            "analysis_start_ms": self.config["started_at_ms"],
            "analysis_sealed_ms": self.config["sealed_at_ms"],
            "fixed_horizon_reached": built["fixed_horizon_reached"],
            "fixed_horizon": spec["analysis"]["maximumAssignmentUnits"],
        }))?;
        report["enabled"] = self.config["enabled"].clone();
        report["lifecycle"] = self.config["lifecycle"].clone();
        if let Some(reason) = self.config.get("invalid_reason") {
            report["configurationError"] = reason.clone();
        }
        report["rowCap"] = json!(ROW_CAP);
        report["source"] = json!("task_results");
        Ok(report)
    }
}

fn extract_metrics(metrics: &[Value], outcome: &Value) -> CoreUtilsResult<Value> {
    let mut values = Map::new();
    for metric in metrics {
        let id = metric["metricId"]
            .as_str()
            .ok_or_else(|| CoreUtilsError::value_error("context-cost metric has no identity"))?;
        let value =
            builtins::context_cost_extract_metric(&json!({"metric_id":id, "outcome": outcome}))?;
        values.insert(format!("{}/{id}", builtins::CONTEXT_COST_PLUGIN_ID), value);
    }
    service::validate_metric_values(&json!({"values": values}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_report_keeps_the_shipped_spec_and_requires_a_terminal_page() {
        let mut request =
            CostExperimentReport::new(&Value::Null, 14, 1_800_000_000_000, 7).unwrap();
        assert_eq!(request.config["spec"], *shipped_spec());
        assert_eq!(request.next_query().unwrap()["user_id"], 7);
        assert!(request.accept_page(json!({})).is_err());
        request.accept_page(json!({
            "records":[],"invalid":0,"scanned":0,"capped":false,"exhausted":true,"next_cursor":"",
        })).unwrap();
        let report = request.finish().unwrap();
        assert_eq!(report["lifecycle"], "draft");
        assert_eq!(report["specDigest"], shipped_spec()["specDigest"]);
        assert_eq!(report["observedAssignmentUnits"], 0);
        assert_eq!(report["decision"]["promotionEligible"], false);
    }
}
