//! Task traces from owned Attempt lifecycle timestamps and model-round receipts.

use super::{
    compact_trace_document, current_attempt, read_persisted_task_trace, round_receipt,
    TRACE_CONTRACT_VERSION,
};
use crate::routes::{NativeRoutes, RouteStorageError};
use serde_json::{json, Value};

pub(super) async fn read(
    routes: &NativeRoutes,
    owner: i64,
    task_id: &str,
    attempt_id: &str,
) -> Result<Option<Value>, RouteStorageError> {
    let Some(attempt) = current_attempt::owned_attempt(routes, owner, task_id, attempt_id).await?
    else {
        return Ok(None);
    };
    let attempt_status = attempt["status"].as_str();
    let active = matches!(attempt_status, Some("pending" | "running"));
    let saved = read_persisted_task_trace(routes, task_id, owner).await;
    let settled_trace = saved
        .as_ref()
        .filter(|document| !active && document["running"] == false);
    if settled_trace.is_some_and(|document| document["summary"].is_object()) {
        return Ok(saved);
    }

    let rounds = match round_receipt::read_owned_rounds(routes, owner, task_id, None).await {
        Ok(rounds) => rounds,
        Err(_) if settled_trace.is_some() => return Ok(saved),
        Err(error) => return Err(error),
    };
    let mut document = saved
        .and_then(|trace| trace.as_object().cloned())
        .unwrap_or_default();
    let status = match attempt_status {
        Some("running") => Some("running"),
        Some("completed") => Some("done"),
        Some("interrupted" | "truncated" | "failed") => Some("error"),
        Some("superseded") => Some("aborted"),
        _ => None,
    };
    document.insert("version".into(), json!(TRACE_CONTRACT_VERSION));
    document.insert("taskId".into(), json!(task_id));
    document.insert("running".into(), json!(status == Some("running")));
    if let Some(status) = status {
        document.insert("status".into(), json!(status));
    } else {
        document.remove("status");
    }
    let mut used_wall_clock = false;
    if let Some(start) = attempt["startedAt"]
        .as_u64()
        .filter(|_| !document.contains_key("tStart"))
    {
        document.insert("tStart".to_owned(), json!(start));
        used_wall_clock = true;
    }
    let end = attempt["settledAt"].as_u64();
    if active {
        document.insert("tEnd".to_owned(), Value::Null);
    } else if document
        .get("tEnd")
        .is_none_or(|prior| prior.is_null() && end.is_some())
    {
        document.insert("tEnd".to_owned(), json!(end));
        used_wall_clock |= end.is_some();
    }

    let mut entries: Vec<_> = rounds
        .iter()
        .filter_map(|(&round, receipt)| receipt["ts"].as_u64().map(|at| (at, round)))
        .collect();
    entries.sort_unstable();
    if document
        .get("statusHistory")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
        && !entries.is_empty()
    {
        document.insert(
            "statusHistory".into(),
            Value::Array(
                entries
                    .into_iter()
                    .map(|(at, round)| {
                        json!({
                            "id": format!("round-start-{round}"),
                            "phase": "round_start",
                            "attention": "progress",
                            "tStart": at,
                            "lastObservedAt": at,
                            "count": 1,
                        })
                    })
                    .collect(),
            ),
        );
        used_wall_clock = true;
    }
    let has_evidence = document.get("eventsAvailable") == Some(&Value::Bool(true))
        || document.get("tStart").is_some_and(Value::is_u64)
        || document.get("tEnd").is_some_and(Value::is_u64)
        || !rounds.is_empty();
    document.insert("eventsAvailable".into(), json!(has_evidence));
    document.insert("eventLogAvailable".into(), json!(false));
    document.insert("coverage".into(), json!("partial"));
    document
        .entry("coverageReason".to_owned())
        .or_insert(json!("clock-unavailable"));
    if used_wall_clock {
        let clock_source = match document.get("clockSource").and_then(Value::as_str) {
            Some("server-monotonic" | "mixed") => "mixed",
            _ => "legacy-wall",
        };
        document.insert("clockSource".to_owned(), json!(clock_source));
    }

    Ok(Some(compact_trace_document(
        &document,
        Some("attempt-receipts"),
    )))
}
