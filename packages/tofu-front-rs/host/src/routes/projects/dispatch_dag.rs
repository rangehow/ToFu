//! Project dispatch DAG verification, admission, lifecycle, topology, and memo/decision endpoints.

use super::*;

pub(super) const DAG_VERIFICATION_PATH: &str = "/api/v4/projects/dags/verify";

pub(super) const DAG_ADMISSION_PATH: &str = "/api/v4/projects/dags";

pub(super) const LIFECYCLE_PATH: &str = "/api/v4/project/coordination/lifecycle";

const TOPOLOGY_BOARD_PATH: &str = "/api/v4/projects/topology-board";

const DECISION_RESOLVE_PREFIX: &str = "/api/v4/projects/decisions/";

const MEMO_REWORK_PREFIX: &str = "/api/v4/projects/memos/";

const DIRECTIVE_REVOKE_PREFIX: &str = "/api/v4/projects/directives/";

/// `<prefix><id><suffix>` with a non-empty id of the dispatch identity charset.
fn dispatch_path_id<'a>(path: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(prefix)?.strip_suffix(suffix)?;
    if rest.is_empty()
        || rest.len() > 256
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return None;
    }
    Some(rest)
}

pub(super) fn claims_dispatch_dag_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && (dispatch_path_id(path, DECISION_RESOLVE_PREFIX, "/resolve").is_some()
            || dispatch_path_id(path, MEMO_REWORK_PREFIX, "/rework").is_some()
            || dispatch_path_id(path, DIRECTIVE_REVOKE_PREFIX, "/revoke").is_some())
}

fn dispatch_error_response(
    method: &Method,
    error: &crate::project_dispatch_service::DispatchError,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    use crate::project_dispatch_service::DispatchError;
    match error {
        DispatchError::Invalid(message) => v4_bad_request(method, message, path, request_id),
        DispatchError::NotFound(message) => v4_not_found(method, message, path, request_id),
        DispatchError::Conflict(message) => v4_conflict(method, message, path, request_id),
        DispatchError::Unavailable(message) => crate::routes::v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "execution_host_unavailable",
            message,
            path,
            request_id,
        ),
        DispatchError::Storage(storage) => {
            v4_storage_problem(method, storage, path, request_id, false)
        }
    }
}

fn dispatch_body_option(body: &[u8], headers: &HeaderMap) -> Result<String, String> {
    let parsed = parse_json_body(body, headers, false, true, None)?;
    parsed
        .get("chosenOptionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "chosenOptionId is required".to_owned())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_dispatch_dag_endpoints(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    use crate::project_dispatch_service as service;

    let is_read = *method == Method::GET || *method == Method::HEAD;
    if path == LIFECYCLE_PATH && (is_read || *method == Method::POST) {
        let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
            Ok(owner) => owner,
            Err(response) => return Some(*response),
        };
        let project = match service::query_project_path(query) {
            Ok(project) => project,
            Err(error) => return Some(dispatch_error_response(method, &error, path, request_id)),
        };
        match read_coordination_binding(routes, owner, &project).await {
            Ok(binding) if !binding.conversation_id.is_empty() => {}
            Ok(_) => {
                return Some(v4_not_found(
                    method,
                    "Project coordinator is not bound",
                    path,
                    request_id,
                ))
            }
            Err(error) => return Some(project_error_response(method, path, request_id, error)),
        }
        let result = if is_read {
            service::project_lifecycle(routes, owner, &project).await
        } else {
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["action", "expectedRevision", "reason"]),
            ) {
                Ok(parsed) => parsed,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let action = parsed
                .get("action")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok());
            let expected_revision = parsed.get("expectedRevision").and_then(Value::as_u64);
            let reason = parsed
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|reason| !reason.is_empty() && reason.chars().count() <= 4096);
            let command_id = headers
                .get("idempotency-key")
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.trim().is_empty() && value.chars().count() <= 256);
            let (Some(action), Some(expected_revision), Some(reason), Some(command_id)) =
                (action, expected_revision, reason, command_id)
            else {
                return Some(v4_bad_request(
                    method,
                    "A valid action, expectedRevision, reason and Idempotency-Key are required",
                    path,
                    request_id,
                ));
            };
            service::change_project_lifecycle(
                routes,
                owner,
                &project,
                service::FollowUpChange {
                    action,
                    expected_revision,
                    reason,
                    command_id,
                    delegated: None,
                },
            )
            .await
        };
        return Some(match result {
            Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Err(error) => dispatch_error_response(method, &error, path, request_id),
        });
    }
    if is_read && path == TOPOLOGY_BOARD_PATH {
        let Some(owner_id) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let project_path = match service::query_project_path(query) {
            Ok(project_path) => project_path,
            Err(error) => {
                return Some(dispatch_error_response(method, &error, path, request_id));
            }
        };
        let data =
            match service::topology_board(routes, owner_id, &project_path, now_millis()).await {
                Ok(data) => data,
                Err(error) => {
                    return Some(dispatch_error_response(method, &error, path, request_id));
                }
            };
        return Some(v4_json_response(method, StatusCode::OK, &data, request_id));
    }

    if *method == Method::POST && path == DAG_VERIFICATION_PATH {
        let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
            Ok(owner) => owner,
            Err(response) => return Some(*response),
        };
        let project = match service::query_project_path(query) {
            Ok(project) => project,
            Err(error) => return Some(dispatch_error_response(method, &error, path, request_id)),
        };
        let receipt = parse_json_body(body, headers, false, false, None).and_then(|parsed| {
            serde_json::from_value(Value::Object(parsed)).map_err(|error| error.to_string())
        });
        let result = match receipt {
            Ok(receipt) => service::verify_dag_node(routes, owner, &project, receipt).await,
            Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
        };
        return Some(match result {
            Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Err(error) => dispatch_error_response(method, &error, path, request_id),
        });
    }
    if *method == Method::POST && path == DAG_ADMISSION_PATH {
        let owner = match require_scope_owner(method, path, principal, "chat", request_id) {
            Ok(owner) => owner,
            Err(response) => return Some(*response),
        };
        let project = match service::query_project_path(query) {
            Ok(project) => project,
            Err(error) => return Some(dispatch_error_response(method, &error, path, request_id)),
        };
        if coordinator_conversation_id(routes, owner, &project)
            .await
            .is_none()
        {
            return Some(v4_not_found(
                method,
                "Available project coordinator not found",
                path,
                request_id,
            ));
        }
        let parsed = match parse_json_body(
            body,
            headers,
            false,
            false,
            Some(&[
                "expectedDagRevision",
                "nodes",
                "resumePaused",
                "reconcile",
                "sourceDirectiveId",
            ]),
        ) {
            Ok(parsed) => parsed,
            Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
        };
        let specs = parsed.get("nodes").cloned().and_then(|nodes| {
            serde_json::from_value::<Vec<tofu_project::dag_pump::NodeInputSpec>>(nodes).ok()
        });
        let expected = parsed.get("expectedDagRevision").and_then(Value::as_u64);
        let key = headers
            .get("idempotency-key")
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.trim().is_empty() && value.chars().count() <= 256);
        let (Some(specs), Some(expected), Some(key)) = (specs, expected, key) else {
            return Some(v4_bad_request(
                method,
                "nodes, expectedDagRevision and Idempotency-Key are required",
                path,
                request_id,
            ));
        };
        let resume = parsed.get("resumePaused") == Some(&Value::Bool(true));
        let reconcile = parsed.get("reconcile") == Some(&Value::Bool(true));
        let source_directive_id = parsed
            .get("sourceDirectiveId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let result = service::admit_dag(
            routes,
            owner,
            &project,
            expected,
            resume,
            reconcile,
            source_directive_id,
            &specs,
            key,
        )
        .await;
        return Some(match result {
            Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Err(error) => dispatch_error_response(method, &error, path, request_id),
        });
    }
    if !claims_dispatch_dag_mutation(method, path) {
        return None;
    }
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let project_path = match service::query_project_path(query) {
        Ok(project_path) => project_path,
        Err(error) => return Some(dispatch_error_response(method, &error, path, request_id)),
    };

    if let Some(decision_id) = dispatch_path_id(path, DECISION_RESOLVE_PREFIX, "/resolve") {
        let chosen = match dispatch_body_option(body, headers) {
            Ok(chosen) => chosen,
            Err(message) => return Some(v4_bad_request(method, &message, path, request_id)),
        };
        let data = match service::resolve_decision(
            routes,
            owner_id,
            &project_path,
            decision_id,
            &chosen,
            routes.dispatch_effects(),
            now_millis(),
        )
        .await
        {
            Ok(data) => data,
            Err(error) => {
                return Some(dispatch_error_response(method, &error, path, request_id));
            }
        };
        return Some(v4_json_response(method, StatusCode::OK, &data, request_id));
    }

    if let Some(memo_id) = dispatch_path_id(path, MEMO_REWORK_PREFIX, "/rework") {
        let chosen = match dispatch_body_option(body, headers) {
            Ok(chosen) => chosen,
            Err(message) => return Some(v4_bad_request(method, &message, path, request_id)),
        };
        let parsed = match parse_json_body(body, headers, false, true, None) {
            Ok(parsed) => parsed,
            Err(message) => return Some(v4_bad_request(method, &message, path, request_id)),
        };
        // The caller may omit it; otherwise resolve the owner's Global Router
        // conversation from the single coordination binding.
        let source_router_conv_id = match parsed
            .get("sourceRouterConvId")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            Some(value) => value,
            None => crate::routes::router::global_router_conversation_id(routes, owner_id)
                .await
                .unwrap_or_default(),
        };
        let data = match service::rework_memo(
            routes,
            owner_id,
            &project_path,
            memo_id,
            &chosen,
            source_router_conv_id,
            routes.dispatch_effects(),
            now_millis(),
        )
        .await
        {
            Ok(data) => data,
            Err(error) => {
                return Some(dispatch_error_response(method, &error, path, request_id));
            }
        };
        return Some(v4_json_response(method, StatusCode::OK, &data, request_id));
    }

    let directive_id = dispatch_path_id(path, DIRECTIVE_REVOKE_PREFIX, "/revoke")?;
    let parsed = match parse_json_body(body, headers, false, true, None) {
        Ok(parsed) => parsed,
        Err(message) => return Some(v4_bad_request(method, &message, path, request_id)),
    };
    let reason = match parsed
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(reason) => reason.to_owned(),
        None => {
            return Some(v4_bad_request(
                method,
                "reason is required",
                path,
                request_id,
            ))
        }
    };
    let data = match service::revoke_directive(
        routes,
        owner_id,
        &project_path,
        directive_id,
        &reason,
        routes.dispatch_effects(),
        now_millis(),
    )
    .await
    {
        Ok(data) => data,
        Err(error) => return Some(dispatch_error_response(method, &error, path, request_id)),
    };
    Some(v4_json_response(method, StatusCode::OK, &data, request_id))
}
