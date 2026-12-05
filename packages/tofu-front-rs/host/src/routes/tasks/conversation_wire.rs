//! Reconstruct the Request Inspector feed from the owner's durable task streams.

use super::MAX_DURABLE_EVENT_READ;
use crate::routes::{NativeRoutes, RouteStorageError};
use serde_json::{json, Map, Value};
use tofu_contracts::conversation_task_read::WIRE_SNAPSHOT_TYPES;
use tofu_tasks_core::deep_trace_replay_inspector::WireSnapshots;
use tofu_tasks_core::request_inspector::{fold_conv_wire_assemble, group_wire_turns};

const CHILD_SNAPSHOT_LIMIT: usize = 32; // Request Inspector child-merge bound.

fn invalid_snapshot_page() -> RouteStorageError {
    RouteStorageError::new(
        "database_protocol_error",
        "Invalid conversation wire snapshot page",
        false,
        None,
        Some("event.list".into()),
    )
}

pub(super) async fn read_snapshot_page(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    task: &str,
    cursor: i64,
    limit: &mut usize,
) -> Result<Vec<Value>, RouteStorageError> {
    let mut request = Map::from_iter([
        ("task_id".into(), json!(task)),
        ("conversation_id".into(), json!(conversation)),
        ("user_id".into(), json!(owner)),
        ("types".into(), json!(WIRE_SNAPSHOT_TYPES)),
        ("after_sequence".into(), json!(cursor)),
        ("limit".into(), json!(*limit)),
    ]);
    loop {
        match routes.query("event.list", request.clone()).await {
            Ok(Value::Array(rows)) => return Ok(rows),
            Ok(_) => return Err(invalid_snapshot_page()),
            Err(error) if error.is_resource_bound_refusal() && *limit > 1 => {
                *limit /= 2;
                request.insert("limit".into(), json!(*limit));
            }
            Err(error) => return Err(error),
        }
    }
}

async fn snapshots(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    task: &str,
) -> (Value, bool, Value) {
    match read_snapshots(routes, owner, conversation, task).await {
        Ok(result) => result,
        Err(_) => (Value::Null, true, Value::Null),
    }
}

async fn read_snapshots(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    task: &str,
) -> Result<(Value, bool, Value), RouteStorageError> {
    let mut cursor = -1;
    let mut limit = 500;
    let mut read = 0;
    let mut snapshots = WireSnapshots::default();
    loop {
        let rows =
            read_snapshot_page(routes, owner, conversation, task, cursor, &mut limit).await?;
        let full = rows.len() >= limit;
        for mut row in rows {
            cursor = row["sequence"]
                .as_i64()
                .filter(|sequence| *sequence > cursor)
                .ok_or_else(invalid_snapshot_page)?;
            let event = row["event"].take();
            if !event.is_object() {
                return Err(invalid_snapshot_page());
            }
            snapshots.observe(event);
            read += 1;
            if read == MAX_DURABLE_EVENT_READ {
                return Ok((
                    Value::Null,
                    true,
                    json!({"taskId":task,"reason":"event-limit"}),
                ));
            }
        }
        if !full {
            let (messages, incomplete) = snapshots.finish();
            let bound = if incomplete {
                json!({"taskId":task,"reason":"snapshot-lineage"})
            } else {
                Value::Null
            };
            let messages = if incomplete {
                Value::Null
            } else {
                json!(messages)
            };
            return Ok((messages, incomplete, bound));
        }
    }
}

pub(super) async fn project(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    page: &Value,
) -> Value {
    let tasks = page["tasks"].as_array().map_or(&[][..], Vec::as_slice);
    let mut entries = Vec::new();
    for group in group_wire_turns(tasks) {
        let row = &group["auth"];
        let Some(task) = row["taskId"].as_str() else {
            continue;
        };
        let (messages, failed, read_bound) = if row["hasEvents"] == true || row["live"] == true {
            snapshots(routes, owner, conversation, task).await
        } else {
            (Value::Null, false, Value::Null)
        };
        let mut children = Vec::new();
        let mut child_limit = false;
        if messages.as_array().is_some_and(|rows| !rows.is_empty()) {
            let child_prefix = format!("{task}#agent:");
            let mut ids: Vec<&str> = tasks
                .iter()
                .filter(|candidate| candidate["parentTaskId"] == task)
                .filter_map(|candidate| candidate["taskId"].as_str())
                .filter(|id| {
                    id.strip_prefix(&child_prefix)
                        .is_some_and(|child| !child.is_empty())
                })
                .collect();
            ids.sort_unstable();
            ids.dedup();
            child_limit = ids.len() > CHILD_SNAPSHOT_LIMIT;
            for id in ids.into_iter().take(CHILD_SNAPSHOT_LIMIT) {
                let (messages, failed, bound) = snapshots(routes, owner, conversation, id).await;
                children.push(json!({
                    "taskId":id,"messages":messages,"readFailed":failed,"readBound":bound,
                }));
            }
        }
        entries.push(json!({
            "turnId":group["turnId"],"taskId":task,"createdAt":row["createdAt"],
            "live":row["live"],"status":row["status"],"readError":row["readError"],
            "snapshotReadFailed":failed,"readBound":read_bound,"messages":messages,
            "childDiscoveryFailed":row["readError"],"childLimit":child_limit,"children":children,
        }));
    }
    fold_conv_wire_assemble(
        conversation,
        page["readError"] == true,
        page["hasMore"] == true,
        &entries,
    )
}
