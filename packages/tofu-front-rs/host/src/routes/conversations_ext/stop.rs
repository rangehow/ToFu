//! Persist Stop for a send whose Attempt the caller does not have yet.

use std::time::{SystemTime, UNIX_EPOCH};

use http::{Method, Response, StatusCode};
use serde_json::{json, Map};
use tofu_conversation_sync::broker_state::{
    build_pending_abort_put_record, validate_pending_abort_record,
};

use crate::routes::{
    random_hex, v4_internal_error, v4_json_response, v4_storage_problem, NativeRoutes,
    RouteStorageError,
};
use crate::BoxBody;

const NAMESPACE: &str = "conversation.pending_abort.v1";

/// Persist the durable monotonic `conversation.pending_abort.v1` stop fence so
/// concurrent/racing sends and pre-stop background command wakes cannot revive
/// an explicitly stopped conversation.
pub(crate) async fn persist_conversation_stop_fence(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    stop_at: SystemTime,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Result<f64, Response<BoxBody>> {
    let Ok(elapsed) = stop_at.duration_since(UNIX_EPOCH) else {
        return Err(v4_internal_error(
            method,
            "Cannot determine the Stop time",
            path,
            request_id,
        ));
    };
    let Ok(command) = random_hex(16) else {
        return Err(v4_internal_error(
            method,
            "Cannot assign a Stop identity",
            path,
            request_id,
        ));
    };
    let timestamp = elapsed.as_secs_f64();
    let record = build_pending_abort_put_record(conversation, owner, timestamp);
    let key = &record["key"];
    let malformed = |message: &str| {
        let error = RouteStorageError::new("database_integrity", message, false, None, None);
        v4_storage_problem(method, &error, path, request_id, false)
    };
    let lookup = Map::from_iter([
        ("namespace".into(), json!(NAMESPACE)),
        ("key".into(), key.clone()),
        ("user_id".into(), json!(owner)),
    ]);
    // A Stop may arrive before this conversation's first send creates a row.
    loop {
        let current = match routes.query("record.get", lookup.clone()).await {
            Ok(current) => current,
            Err(error) => return Err(v4_storage_problem(method, &error, path, request_id, false)),
        };
        let version = if current.is_null() {
            0
        } else {
            let Ok(previous) = validate_pending_abort_record(&current, owner, conversation) else {
                return Err(malformed("Invalid conversation Stop record"));
            };
            let Some(version) = current["version"].as_u64().filter(|v| *v > 0) else {
                return Err(malformed("Conversation Stop record has no version"));
            };
            if previous >= timestamp {
                break;
            }
            version
        };
        let mut put = lookup.clone();
        put.insert("value".into(), record["value"].clone());
        put.insert("expected_version".into(), json!(version));
        let command_id = format!("conversation-stop-fence:{command}:{version}");
        match routes.command("record.put", put, Some(command_id)).await {
            Ok(receipt)
                if receipt["key"] == *key
                    && version
                        .checked_add(1)
                        .is_some_and(|next| receipt["version"].as_u64() == Some(next)) =>
            {
                break;
            }
            Ok(_) => return Err(malformed("Invalid conversation Stop receipt")),
            Err(error) if error.code == "database_conflict" => continue,
            Err(error) => return Err(v4_storage_problem(method, &error, path, request_id, false)),
        }
    }
    Ok(timestamp)
}

pub(super) async fn abort_before(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let stop_at = SystemTime::now();
    let timestamp = match persist_conversation_stop_fence(
        routes,
        owner,
        conversation,
        stop_at,
        method,
        path,
        request_id,
    )
    .await
    {
        Ok(ts) => ts,
        Err(resp) => return resp,
    };
    let mut aborted = if let Some(execution) = routes.task_execution().cloned() {
        let conv_owned = conversation.to_owned();
        crate::spawn_blocking(move || {
            execution.abort_conversation_before(owner, &conv_owned, stop_at)
        })
        .await
        .unwrap_or(0)
    } else {
        0
    };
    // Also cancel any active durable conversation worker jobs directly when no
    // local TaskExecutionPort is attached (e.g., stateless front-host mode).
    if routes.task_execution().is_none() {
        let query = Map::from_iter([
            ("user_id".into(), json!(owner)),
            (
                "task_kinds".into(),
                json!(["conversation-attempt", "conversation-plan"]),
            ),
        ]);
        if let Ok(serde_json::Value::Array(rows)) =
            routes.query("worker_job.active.list", query).await
        {
            let now_ms = crate::routes::now_millis();
            for row in rows.iter().filter_map(serde_json::Value::as_object) {
                let matches = row
                    .get("conversationId")
                    .or_else(|| row.get("convId"))
                    .and_then(serde_json::Value::as_str)
                    == Some(conversation);
                if !matches {
                    continue;
                }
                if let Some(task_id) = row
                    .get("taskId")
                    .or_else(|| row.get("task_id"))
                    .and_then(serde_json::Value::as_str)
                {
                    let cancel = Map::from_iter([
                        ("task_id".into(), json!(task_id)),
                        ("user_id".into(), json!(owner)),
                        ("now_ms".into(), json!(now_ms)),
                        ("reason".into(), json!("conversation_aborted_by_user")),
                    ]);
                    let cid = format!("conv-stop-cancel:{owner}:{task_id}:{now_ms}");
                    if let Ok(res) = routes
                        .command("worker_job.request_cancel", cancel, Some(cid))
                        .await
                    {
                        if res["accepted"] == true {
                            aborted += 1;
                        }
                    }
                }
            }
        }
    }
    if aborted > 0 {
        routes.notify_conv_changed(owner, conversation, None, false);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"aborted":aborted,"convId":conversation,"timestamp":timestamp}),
        request_id,
    )
}
