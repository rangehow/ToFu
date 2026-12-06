//! Thin replay status responses from a retained plugin checkpoint.

use serde_json::{json, Map, Value};

pub const STATUS_ONLY: &str = "trading_replay_status_v1";

/// An omitted flag preserves the existing plugin response. The flag selects
/// only the retained run-status shape of the trading get operation.
pub fn requested(
    namespace: &str,
    action: &str,
    payload: &Map<String, Value>,
) -> Result<bool, &'static str> {
    match payload.get(STATUS_ONLY) {
        None => Ok(false),
        Some(Value::Bool(true)) if namespace == "tofu.trading" && action == "get" => Ok(true),
        Some(_) => Err("Invalid trading replay status projection"),
    }
}

/// Retain the same key, owner, and version envelope while reducing its row to
/// the public run identity and status. The original checkpoint is untouched.
pub fn project(document: &mut Map<String, Value>) -> Result<(), &'static str> {
    const INVALID: &str = "Invalid retained trading replay run";
    let source = document
        .get("row")
        .and_then(Value::as_object)
        .ok_or(INVALID)?;
    let owner = document
        .get("owner_user_id")
        .and_then(Value::as_u64)
        .filter(|owner| *owner > 0)
        .ok_or(INVALID)?;
    if document.get("logical_table").and_then(Value::as_str) != Some("trading_replay_runs")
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
    let status = source
        .get("state")
        .and_then(|state| state["status"].as_str())
        .ok_or(INVALID)?;
    if !matches!(status, "running" | "complete" | "cancelled") {
        return Err(INVALID);
    }
    let row = json!({"run_id": run_id, "state": {"status": status}});
    document.insert("row".into(), row);
    Ok(())
}
