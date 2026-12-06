//! Storage projections of owned historical replay checkpoints and day receipts.

use serde::Deserialize;
use serde_json::{json, Map, Value};

pub const STATUS_ONLY: &str = "trading_replay_status_v1";
pub const PERFORMANCE_HEADER: &str = "trading_replay_performance_header_v1";
pub const PERFORMANCE_STEPS: &str = "trading_replay_performance_steps_v1";
pub const RUN_TABLE: &str = "trading_replay_runs";
pub const STEP_TABLE: &str = "trading_replay_steps";

const INVALID: &str = "Invalid retained trading replay record";

#[derive(Clone, Copy)]
pub enum Projection<'a> {
    Status,
    PerformanceHeader,
    PerformanceSteps(&'a str),
}

impl<'a> Projection<'a> {
    pub fn requested(
        namespace: &str,
        action: &str,
        payload: &'a Map<String, Value>,
    ) -> Result<Option<Self>, &'static str> {
        const INVALID_PROJECTION: &str = "Invalid trading replay projection";
        let (status, header, steps) = (
            payload.get(STATUS_ONLY),
            payload.get(PERFORMANCE_HEADER),
            payload.get(PERFORMANCE_STEPS),
        );
        match (status, header, steps) {
            (None, None, None) => Ok(None),
            (Some(Value::Bool(true)), None, None)
                if namespace == "tofu.trading" && action == "get" =>
            {
                Ok(Some(Self::Status))
            }
            (None, Some(Value::Bool(true)), None)
                if namespace == "tofu.trading" && action == "get" =>
            {
                Ok(Some(Self::PerformanceHeader))
            }
            (None, None, Some(Value::String(run)))
                if namespace == "tofu.trading" && action == "list" =>
            {
                let filters = payload
                    .get("filters")
                    .and_then(Value::as_object)
                    .ok_or(INVALID_PROJECTION)?;
                if run.len() != 36
                    || filters.len() != 2
                    || filters.get("logical_table").and_then(Value::as_str) != Some(STEP_TABLE)
                    || !filters
                        .get("owner_user_id")
                        .and_then(Value::as_u64)
                        .is_some_and(|owner| owner > 0)
                    || !payload
                        .get("key_prefix")
                        .and_then(Value::as_str)
                        .is_some_and(|prefix| !prefix.is_empty())
                {
                    return Err(INVALID_PROJECTION);
                }
                Ok(Some(Self::PerformanceSteps(run)))
            }
            _ => Err(INVALID_PROJECTION),
        }
    }

    /// Retain the original envelope and omit checkpoints, holdings and order bodies.
    pub fn project(self, document: &mut Map<String, Value>) -> Result<(), &'static str> {
        let source = document
            .get("row")
            .and_then(Value::as_object)
            .ok_or(INVALID)?;
        let owner = document
            .get("owner_user_id")
            .and_then(Value::as_u64)
            .filter(|owner| *owner > 0)
            .ok_or(INVALID)?;
        let table = if matches!(self, Self::PerformanceSteps(_)) {
            STEP_TABLE
        } else {
            RUN_TABLE
        };
        if document.get("logical_table").and_then(Value::as_str) != Some(table)
            || document.get("schema_version").and_then(Value::as_u64) != Some(1)
            || source
                .get("user_id")
                .is_some_and(|user| user.as_u64() != Some(owner))
        {
            return Err(INVALID);
        }
        let run_id = source
            .get("run_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or(INVALID)?;
        let row = if let Self::PerformanceSteps(expected_run) = self {
            let date = source.get("date").and_then(Value::as_str).ok_or(INVALID)?;
            let encoded = source
                .get("receipt")
                .and_then(Value::as_str)
                .ok_or(INVALID)?;
            let receipt: PerformanceStep = serde_json::from_str(encoded).map_err(|_| INVALID)?;
            if run_id != expected_run || receipt.date != date || receipt.report.date != date {
                return Err(INVALID);
            }
            json!({
                "run_id": run_id, "date": date, "request_id": receipt.request_id,
                "status": receipt.status, "report": receipt.report,
            })
        } else {
            let state = source.get("state").ok_or(INVALID)?;
            let status = state["status"].as_str().ok_or(INVALID)?;
            if !matches!(status, "running" | "complete" | "cancelled") {
                return Err(INVALID);
            }
            let mut row = json!({"run_id": run_id, "state": {"status": status}});
            if matches!(self, Self::PerformanceHeader) && status != "running" {
                row["settled_through"] = match &state["checkpoint"] {
                    Value::Null if status == "cancelled" && state.get("checkpoint").is_some() => {
                        Value::Null
                    }
                    Value::String(encoded) => {
                        let checkpoint: SettlementFrontier =
                            serde_json::from_str(encoded).map_err(|_| INVALID)?;
                        if checkpoint.version != 1 {
                            return Err(INVALID);
                        }
                        json!(checkpoint.settled_through)
                    }
                    _ => return Err(INVALID),
                };
            }
            row
        };
        document.insert("row".into(), row);
        Ok(())
    }
}

#[derive(Deserialize)]
struct SettlementFrontier {
    version: u16,
    settled_through: String,
}

#[derive(Deserialize)]
struct PerformanceStep {
    request_id: String,
    date: String,
    status: String,
    report: EquityObservation,
}

#[derive(Deserialize, serde::Serialize)]
pub struct EquityObservation {
    pub date: String,
    pub cash: f64,
    pub equity: f64,
    pub total_fees: f64,
    pub closed_trades: u64,
    pub winning_trades: u64,
}
