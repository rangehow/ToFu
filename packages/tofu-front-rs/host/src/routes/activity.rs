//! Owner-scoped background activity from the composed live execution registries.

use crate::auth::AuthContext;
use crate::routes::{
    is_split_execution, require_owner_id, v4_conditional_read_response,
    v4_native_runtime_unavailable, v4_problem, v4_service_unavailable, v4_storage_problem,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, principal, request_id,
    ))
}

async fn handle_inner(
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
            match crate::spawn_blocking(move || execution.background_activity(owner_user_id)).await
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
    if is_split_execution() {
        return Some(v4_native_runtime_unavailable(
            method,
            "Resident execution host is required to inspect live background activity.",
            path,
            request_id,
        ));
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
        Ok(_) => {
            return Some(v4_native_runtime_unavailable(
                method,
                "Background activity state could not be decoded.",
                path,
                request_id,
            ));
        }
        Err(error) => {
            return Some(v4_storage_problem(method, &error, path, request_id, false));
        }
    };
    if !active_jobs.is_empty() {
        return Some(v4_native_runtime_unavailable(
            method,
            "Active execution host is required to inspect running background activity.",
            path,
            request_id,
        ));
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
