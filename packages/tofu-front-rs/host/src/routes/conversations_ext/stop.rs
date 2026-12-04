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

pub(super) async fn abort_before(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let stop_at = SystemTime::now();
    let Ok(elapsed) = stop_at.duration_since(UNIX_EPOCH) else {
        return v4_internal_error(method, "Cannot determine the Stop time", path, request_id);
    };
    let Ok(command) = random_hex(16) else {
        return v4_internal_error(method, "Cannot assign a Stop identity", path, request_id);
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
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        let version = if current.is_null() {
            0
        } else {
            let Ok(previous) = validate_pending_abort_record(&current, owner, conversation) else {
                return malformed("Invalid conversation Stop record");
            };
            let Some(version) = current["version"].as_u64().filter(|v| *v > 0) else {
                return malformed("Conversation Stop record has no version");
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
            Ok(_) => return malformed("Invalid conversation Stop receipt"),
            Err(error) if error.code == "database_conflict" => continue,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    }
    let aborted = routes.task_execution().map_or(0, |execution| {
        execution.abort_conversation_before(owner, conversation, stop_at)
    });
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
