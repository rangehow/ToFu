//! Native task reads use the owned Attempt and its committed Turn projection.

use super::{nonneg_i64, read_event_bounds, DurableSnapshot, TURN_PROJECTION_PUBLIC_FIELDS};
use crate::routes::{NativeRoutes, RouteStorageError};
use serde_json::{json, Map, Value};

pub(super) enum View {
    Durable,
    CurrentOrDurable,
}

pub(super) enum Read {
    Snapshot(Box<DurableSnapshot>),
    Missing,
    Fallback,
}

fn invalid_projection() -> RouteStorageError {
    RouteStorageError::new(
        "database_integrity",
        "Invalid current conversation Attempt projection",
        false,
        None,
        None,
    )
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, RouteStorageError> {
    value[key]
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(invalid_projection)
}

pub(super) async fn owned_attempt(
    routes: &NativeRoutes,
    owner: i64,
    task_id: &str,
    attempt_id: &str,
) -> Result<Option<Value>, RouteStorageError> {
    let attempt = routes
        .query(
            "turn.attempt.get",
            Map::from_iter([
                ("user_id".into(), json!(owner)),
                ("attempt_id".into(), json!(attempt_id)),
            ]),
        )
        .await?;
    if attempt.is_null() {
        return Ok(None);
    }
    if attempt["attemptId"] != attempt_id || attempt["taskId"] != task_id {
        return Err(invalid_projection());
    }
    Ok(Some(attempt))
}

pub(super) async fn read(
    routes: &NativeRoutes,
    owner: i64,
    task_id: &str,
    attempt_id: &str,
    view: View,
) -> Result<Read, RouteStorageError> {
    let Some(attempt) = owned_attempt(routes, owner, task_id, attempt_id).await? else {
        return Ok(Read::Missing);
    };
    let attempt_status = text(&attempt, "status")?;
    let terminal_status = match (attempt_status, view) {
        ("completed", View::Durable | View::CurrentOrDurable) => Some("done"),
        ("interrupted", View::Durable | View::CurrentOrDurable) => Some("interrupted"),
        ("pending" | "running", View::CurrentOrDurable) => None,
        _ => return Ok(Read::Fallback),
    };
    let conversation = text(&attempt, "conversationId")?;
    let turn_id = text(&attempt, "turnId")?;
    let turn = routes
        .query(
            "turn.get",
            Map::from_iter([
                ("user_id".into(), json!(owner)),
                ("conversation_id".into(), json!(conversation)),
                ("turn_id".into(), json!(turn_id)),
            ]),
        )
        .await?;
    if turn.is_null() {
        return Ok(Read::Missing);
    }
    if turn["conversationId"] != conversation || turn["turnId"] != turn_id {
        return Err(invalid_projection());
    }
    if turn["currentAttemptId"] != attempt_id {
        return Ok(Read::Fallback);
    }
    let turn_status = text(&turn, "status")?;
    let status = match terminal_status {
        Some(status) if turn_status == attempt_status => status,
        None if matches!(turn_status, "pending" | "running") => turn_status,
        _ => return Ok(Read::Fallback),
    };
    let projection = &turn["projection"];
    let metadata = TURN_PROJECTION_PUBLIC_FIELDS
        .into_iter()
        .filter_map(|field| {
            projection
                .get(field)
                .map(|value| (field.into(), value.clone()))
        })
        .collect();
    let (retained_count, base_cursor, next_cursor) = read_event_bounds(routes, task_id).await?;
    Ok(Read::Snapshot(Box::new(DurableSnapshot {
        task_id: task_id.into(),
        user_id: owner,
        status: status.into(),
        conv_id: conversation.into(),
        content: projection["content"].as_str().unwrap_or("").into(),
        thinking: projection["thinking"].as_str().unwrap_or("").into(),
        error: None,
        metadata,
        created_at_ms: nonneg_i64(attempt.get("createdAt")),
        updated_at_ms: nonneg_i64(turn.get("updatedAt")),
        completed_at_ms: nonneg_i64(attempt.get("settledAt")),
        retained_count,
        base_cursor,
        next_cursor,
    })))
}
