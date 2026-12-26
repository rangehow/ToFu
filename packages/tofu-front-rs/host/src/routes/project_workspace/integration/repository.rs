//! Authenticated integration operations on the selected repository.

use super::*;
use tofu_project::git_lanes_engine::{prune_integration_worktrees, IntegrationRefAction};

pub(in crate::routes::project_workspace) async fn update_refs(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match integration_owner(principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return *response,
    };
    let promote = path == "/api/v4/project/integration/promote";
    let fields: &[&str] = if promote {
        &["path", "acknowledgeHeadDivergence"]
    } else {
        &["path"]
    };
    let input = match parse_json_body(body, headers, false, false, Some(fields)) {
        Ok(input) => input,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let explicit = input
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(project) = active_project_path_opt(routes, principal, explicit) else {
        return v4_bad_request(method, "No project path is active", path, request_id);
    };
    let action = if promote {
        let acknowledge_head_divergence = match input.get("acknowledgeHeadDivergence") {
            None => false,
            Some(Value::Bool(value)) => *value,
            _ => {
                return v4_bad_request(
                    method,
                    "acknowledgeHeadDivergence must be a boolean",
                    path,
                    request_id,
                )
            }
        };
        IntegrationRefAction::Promote {
            acknowledge_head_divergence,
        }
    } else {
        IntegrationRefAction::ReconcileHead
    };
    let Some(port) = routes.task_execution().cloned() else {
        return v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "integration_execution_unavailable",
            "The native Git verification service is unavailable",
            path,
            request_id,
        );
    };
    let project_for_push = project.to_string_lossy().into_owned();
    match crate::spawn_blocking(move || {
        port.update_project_integration_refs(owner, &project, action)
    })
    .await
    {
        Ok(Ok(value)) => {
            routes.notify_project_integration(owner, &project_for_push);
            v4_json_response(method, StatusCode::OK, &value, request_id)
        }
        Ok(Err(error)) => v4_problem_with_code(
            method,
            error.status,
            &error.code,
            &error.detail,
            path,
            request_id,
        ),
        Err(_) => v4_internal_error(method, "internal_error", path, request_id),
    }
}

pub(in crate::routes::project_workspace) async fn prune(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match integration_owner(principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return *response,
    };
    let input = match parse_json_body(body, headers, false, false, Some(&["path"])) {
        Ok(input) => input,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let explicit = input
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(project) = active_project_path_opt(routes, principal, explicit) else {
        return v4_bad_request(method, "No project path is active", path, request_id);
    };
    let project_for_push = project.to_string_lossy().into_owned();
    match crate::spawn_blocking(move || prune_integration_worktrees(&project)).await {
        Ok(Ok(())) => {
            routes.notify_project_integration(owner, &project_for_push);
            v4_json_response(method, StatusCode::OK, &json!({"ok":true}), request_id)
        }
        Ok(Err(error)) => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "integration_prune_refused",
            &error.to_string(),
            path,
            request_id,
        ),
        Err(_) => v4_internal_error(method, "internal_error", path, request_id),
    }
}
