//! Native Rust handler for background activity reads
//! (mirrors `routes/api_v1/activity.py:background_activity`):
//! - `GET` / `HEAD` `/api/v4/activity/background`
//!
//! Dynamic fallthrough invariant:
//! - In non-split mode (`TOFU_PROCESS_ROLE != "api"`), when no execution route
//!   has been proxied since boot and the owner has zero active durable worker
//!   jobs in `worker_job.active.list`, neither running swarms nor detached
//!   background shell commands can exist; returns `{"swarms": [], "backgroundCommands": []}`.
//! - In split-API mode or after any execution traffic (or with any active
//!   durable worker job), falls through cleanly to Python's live registries /
//!   execution control channel.

use crate::auth::AuthContext;
use crate::routes::{
    is_split_execution, require_owner_id, v4_conditional_read_response, v4_unauthorized,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};

pub(crate) async fn handle(
    _routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let routes = _routes;
    let activity_read = path == "/api/v4/activity/background"
        && matches!(*method, Method::GET | Method::HEAD);
    if activity_read {
        if let (Some(execution), Some(owner_user_id)) =
            (routes.task_execution(), require_owner_id(principal))
        {
            return Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "swarms": [],
                    "backgroundCommands": execution.list_background_commands(owner_user_id),
                }),
                request_id,
            ));
        }
    }
    if !activity_read {
        return None;
    }
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if is_split_execution() || routes.has_execution_activity() {
        return None;
    }

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("task_kinds".to_owned(), json!(["conversation"]));
    let active_jobs = match routes.query("worker_job.active.list", payload).await {
        Ok(Value::Array(items)) => items,
        Ok(Value::Object(obj)) => obj
            .get("jobs")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Ok(Value::Null) => Vec::new(),
        Ok(_) | Err(_) => return None,
    };
    if !active_jobs.is_empty() {
        return None;
    }

    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "swarms": [],
            "backgroundCommands": [],
        }),
        request_id,
    ))
}
