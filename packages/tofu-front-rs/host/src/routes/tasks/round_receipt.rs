//! Owner-scoped metadata for resident model rounds. The event query selects
//! only durable round entry and usage receipts, never request snapshots.

use super::{current_attempt, read_event_bounds};
use crate::routes::{NativeRoutes, RouteStorageError};
use serde_json::{json, Map, Value};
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
    if current_attempt::owned_attempt(routes, owner, task_id, attempt_id)
        .await?
        .is_none()
    {
        return Ok(None);
    }

    let (_, base_cursor, next_cursor) = read_event_bounds(routes, task_id).await?;
    let mut after = base_cursor - 1;
    let mut receipt = None;
    while after < next_cursor - 1 {
        let payload = Map::from_iter([
            ("task_id".into(), json!(task_id)),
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
                return Ok(receipt);
            }
            after = sequence;

            let event = &row["event"];
            if event["roundNum"].as_u64() != Some(round) {
                continue;
            }
            match event["type"].as_str() {
                Some("round_start") => {
                    receipt = Some(json!({
                        "taskId": task_id,
                        "roundNum": round,
                        "kind": "request",
                        "ts": row["created_at_ms"].as_i64().ok_or_else(invalid_receipt)?,
                        "metadataOnly": true,
                    }));
                }
                Some("round_usage") if event["tag"] != "SUMMARY" => {
                    if let Some(receipt) = &mut receipt {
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
    Ok(receipt)
}
