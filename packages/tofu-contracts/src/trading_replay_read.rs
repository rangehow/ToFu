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

#[cfg(test)]
mod tests {
    use super::*;

    const RUN_UUID: &str = "123e4567-e89b-12d3-a456-426614174000";

    #[test]
    fn requested_dispatches_all_three_projections_and_rejects_conflicting_or_bad_queries() {
        assert!(Projection::requested("tofu.trading", "get", &Map::new())
            .expect("none")
            .is_none());

        assert!(matches!(
            Projection::requested(
                "tofu.trading",
                "get",
                json!({STATUS_ONLY: true}).as_object().unwrap()
            )
            .expect("status"),
            Some(Projection::Status)
        ));
        assert!(matches!(
            Projection::requested(
                "tofu.trading",
                "get",
                json!({PERFORMANCE_HEADER: true}).as_object().unwrap()
            )
            .expect("header"),
            Some(Projection::PerformanceHeader)
        ));

        let steps_payload = json!({
            PERFORMANCE_STEPS: RUN_UUID,
            "key_prefix": "row|trading_replay_steps|00000000000000000007|",
            "filters": {"logical_table": STEP_TABLE, "owner_user_id": 7},
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(matches!(
            Projection::requested("tofu.trading", "list", &steps_payload).expect("steps"),
            Some(Projection::PerformanceSteps(RUN_UUID))
        ));

        // Conflicting flags, wrong action, or non-36-char run_id are rejected.
        assert_eq!(
            Projection::requested(
                "tofu.trading",
                "get",
                json!({STATUS_ONLY: true, PERFORMANCE_HEADER: true})
                    .as_object()
                    .unwrap()
            )
            .err(),
            Some("Invalid trading replay projection")
        );
        assert_eq!(
            Projection::requested(
                "tofu.trading",
                "list",
                json!({STATUS_ONLY: true}).as_object().unwrap()
            )
            .err(),
            Some("Invalid trading replay projection")
        );
        let mut short_run = steps_payload;
        short_run.insert(PERFORMANCE_STEPS.into(), json!("short"));
        assert_eq!(
            Projection::requested("tofu.trading", "list", &short_run).err(),
            Some("Invalid trading replay projection")
        );
    }

    #[test]
    fn project_strips_bulk_fields_and_validates_frontiers_and_step_receipts() {
        // 1. Status projection keeps only run_id and state.status.
        let mut run_doc = json!({
            "owner_user_id": 7,
            "logical_table": RUN_TABLE,
            "schema_version": 1,
            "row": {
                "user_id": 7,
                "run_id": RUN_UUID,
                "holdings": [{"symbol": "510300", "shares": 100}],
                "state": {
                    "status": "complete",
                    "checkpoint": json!({"version": 1, "settled_through": "2026-11-30"}).to_string(),
                }
            }
        })
        .as_object()
        .unwrap()
        .clone();
        let mut status_doc = run_doc.clone();
        Projection::Status
            .project(&mut status_doc)
            .expect("status ok");
        assert_eq!(
            status_doc["row"],
            json!({"run_id": RUN_UUID, "state": {"status": "complete"}})
        );

        // 2. PerformanceHeader extracts settled_through for complete runs and allows null on cancelled.
        let mut header_doc = run_doc.clone();
        Projection::PerformanceHeader
            .project(&mut header_doc)
            .expect("header ok");
        assert_eq!(header_doc["row"]["settled_through"], "2026-11-30");

        let mut cancelled_doc = run_doc.clone();
        cancelled_doc["row"]["state"] = json!({"status": "cancelled", "checkpoint": null});
        Projection::PerformanceHeader
            .project(&mut cancelled_doc)
            .expect("cancelled null checkpoint ok");
        assert_eq!(cancelled_doc["row"]["settled_through"], Value::Null);

        // Bad checkpoint version or owner mismatch fails.
        run_doc["row"]["state"]["checkpoint"] =
            json!(json!({"version": 2, "settled_through": "2026-11-30"}).to_string());
        assert_eq!(
            Projection::PerformanceHeader
                .project(&mut run_doc)
                .unwrap_err(),
            INVALID
        );

        // 3. PerformanceSteps decodes receipt and verifies run_id + date consistency.
        let receipt_json = json!({
            "request_id": "req-1",
            "date": "2026-11-30",
            "status": "ok",
            "report": {
                "date": "2026-11-30",
                "cash": 5000.0,
                "equity": 10500.0,
                "total_fees": 12.5,
                "closed_trades": 3,
                "winning_trades": 2,
            }
        })
        .to_string();
        let mut step_doc = json!({
            "owner_user_id": 7,
            "logical_table": STEP_TABLE,
            "schema_version": 1,
            "row": {
                "user_id": 7,
                "run_id": RUN_UUID,
                "date": "2026-11-30",
                "receipt": receipt_json,
                "orders": ["omitted"],
            }
        })
        .as_object()
        .unwrap()
        .clone();
        Projection::PerformanceSteps(RUN_UUID)
            .project(&mut step_doc)
            .expect("step projection ok");
        assert_eq!(step_doc["row"]["request_id"], "req-1");
        assert_eq!(step_doc["row"]["report"]["equity"], 10500.0);
        assert!(step_doc["row"].get("orders").is_none());

        // Wrong expected run_id rejected.
        let mut wrong_step = json!({
            "owner_user_id": 7,
            "logical_table": STEP_TABLE,
            "schema_version": 1,
            "row": {"user_id": 7, "run_id": RUN_UUID, "date": "2026-11-30", "receipt": receipt_json}
        })
        .as_object()
        .unwrap()
        .clone();
        assert_eq!(
            Projection::PerformanceSteps("00000000-0000-0000-0000-000000000000")
                .project(&mut wrong_step)
                .unwrap_err(),
            INVALID
        );
    }
}
