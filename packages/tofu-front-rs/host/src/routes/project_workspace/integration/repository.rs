//! Authenticated integration operations on the selected repository.

use super::*;
use tofu_project::git_lanes_engine::prune_integration_worktrees;

pub(in crate::routes::project_workspace) async fn prune(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if let Err(response) = integration_owner(principal, method, path, request_id) {
        return *response;
    }
    let input = match parse_json_body(body, headers, false, false, Some(&["path"])) {
        Ok(input) => input,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let explicit = input
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(project) = active_project_path_opt(explicit) else {
        return v4_bad_request(method, "No project path is active", path, request_id);
    };
    match tokio::task::spawn_blocking(move || prune_integration_worktrees(&project)).await {
        Ok(Ok(())) => v4_json_response(method, StatusCode::OK, &json!({"ok":true}), request_id),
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
