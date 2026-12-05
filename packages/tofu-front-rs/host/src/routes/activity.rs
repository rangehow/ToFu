//! Owner-scoped background activity from the composed live execution registries.

use crate::auth::AuthContext;
use crate::routes::{
    is_split_execution, require_owner_id, v4_conditional_read_response, v4_problem,
    v4_service_unavailable, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path != "/api/v4/activity/background" || !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if let Some(execution) = routes.task_execution().cloned() {
        return Some(
            match tokio::task::spawn_blocking(move || execution.background_activity(owner_user_id))
                .await
            {
                Ok(Ok(data)) => v4_conditional_read_response(method, headers, &data, request_id),
                Ok(Err(error)) => v4_problem(
                    method,
                    error.status,
                    &error.code,
                    &error.title,
                    &error.detail,
                    path,
                    request_id,
                ),
                Err(_) => v4_service_unavailable(
                    method,
                    "Background activity could not be confirmed.",
                    path,
                    request_id,
                ),
            },
        );
    }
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
