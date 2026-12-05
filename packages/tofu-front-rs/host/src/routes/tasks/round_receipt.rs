//! Owner-scoped metadata for resident model rounds. The event query selects
//! only durable round entry and usage receipts, never request snapshots.

use super::{current_attempt, read_event_bounds};
use crate::routes::{NativeRoutes, RouteStorageError};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use tofu_contracts::conversation_task_read::ROUND_RECEIPT_TYPES;

fn invalid_receipt() -> RouteStorageError {
    RouteStorageError::new(
        "database_integrity",
        "Invalid conversation model round receipt",
        false,
        None,
        None,
    )
}

pub(super) async fn read(
    routes: &NativeRoutes,
    owner: i64,
    task_id: &str,
    attempt_id: &str,
    round: u64,
) -> Result<Option<Value>, RouteStorageError> {
    Ok(read_rounds(routes, owner, task_id, attempt_id, Some(round))
        .await?
        .and_then(|mut receipts| receipts.remove(&round)))
}

pub(super) async fn list(
    routes: &NativeRoutes,
    owner: i64,
    task_id: &str,
    attempt_id: &str,
) -> Result<Option<Value>, RouteStorageError> {
    let Some(receipts) = read_rounds(routes, owner, task_id, attempt_id, None).await? else {
        return Ok(None);
    };
    let requests: Vec<_> = receipts.into_values().collect();
    Ok(Some(json!({
        "taskId": task_id,
        "requestCount": requests.len(),
        "eventsAvailable": !requests.is_empty(),
        "coverage": "full",
        "requests": requests,
    })))
}

async fn read_rounds(
    routes: &NativeRoutes,
    owner: i64,
    task_id: &str,
    attempt_id: &str,
    selected_round: Option<u64>,
) -> Result<Option<BTreeMap<u64, Value>>, RouteStorageError> {
    if current_attempt::owned_attempt(routes, owner, task_id, attempt_id)
        .await?
        .is_none()
    {
        return Ok(None);
    }

    read_owned_rounds(routes, owner, task_id, selected_round)
        .await
        .map(Some)
}

/// Read receipts after the caller verifies this exact task and Attempt.
pub(super) async fn read_owned_rounds(
    routes: &NativeRoutes,
    owner: i64,
    task_id: &str,
    selected_round: Option<u64>,
) -> Result<BTreeMap<u64, Value>, RouteStorageError> {
    let (_, base_cursor, next_cursor) = read_event_bounds(routes, task_id).await?;
    let mut after = base_cursor - 1;
    let mut receipts = BTreeMap::new();
    'scan: while after < next_cursor - 1 {
        let payload = Map::from_iter([
            ("task_id".into(), json!(task_id)),
            ("user_id".into(), json!(owner)),
            ("after_sequence".into(), json!(after)),
            ("types".into(), json!(ROUND_RECEIPT_TYPES)),
        ]);
        let Value::Array(rows) = routes.query("event.list", payload).await? else {
            return Err(invalid_receipt());
        };
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let sequence = row["sequence"]
                .as_i64()
                .filter(|&sequence| sequence > after)
                .ok_or_else(invalid_receipt)?;
            if sequence >= next_cursor {
                break 'scan;
            }
            after = sequence;

            let event = &row["event"];
            let Some(round) = event["roundNum"].as_u64().filter(|&round| {
                round > 0 && selected_round.is_none_or(|selected| selected == round)
            }) else {
                continue;
            };
            match event["type"].as_str() {
                Some("round_start") => {
                    receipts.insert(
                        round,
                        json!({
                            "taskId": task_id,
                            "roundNum": round,
                            "kind": "request",
                            "ts": row["created_at_ms"].as_i64().ok_or_else(invalid_receipt)?,
                            "metadataOnly": true,
                        }),
                    );
                }
                Some("round_usage") if event["tag"] != "SUMMARY" => {
                    if let Some(receipt) = receipts.get_mut(&round) {
                        if let Some(model) =
                            event["model"].as_str().filter(|model| !model.is_empty())
                        {
                            receipt["model"] = json!(model);
                        }
                        for field in ["tokensIn", "tokensOut"] {
                            if let Some(count) = event[field].as_u64() {
                                receipt[field] = json!(count);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(receipts)
}
